//! Settings → Models tab ("My Models" default view + "+ Add models" flow with top HF search,
//! curated local picks, and per-harness cloud model visibility toggles).

use super::*;

impl SettingsWindow {
    pub(super) fn render_models_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let hw = &self.backend.app.hardware;
        let model_hw = self.backend.app.model_hardware();
        let all_offers = self.backend.app.catalog_offers();
        let offers: Vec<_> = all_offers
            .iter()
            .filter(|o| match self.suggested_format {
                SearchFormat::All => true,
                SearchFormat::Gguf => o.model.format == ModelFormat::Gguf,
                SearchFormat::Mlx => o.model.format == ModelFormat::Mlx,
            })
            .cloned()
            .collect();
        // Suggested picks stay simple for beginners: auto-pick from all fitting models without
        // duplicating the same model name across GGUF and MLX formats.
        let mut picks = Catalog::picks(&all_offers, hw.total_memory);
        let primary_names: std::collections::HashSet<String> = picks
            .iter()
            .filter(|p| p.role != Role::Mlx)
            .map(|p| p.offer.model.name.to_ascii_lowercase())
            .collect();
        picks.retain(|p| {
            p.role != Role::Mlx || !primary_names.contains(&p.offer.model.name.to_ascii_lowercase())
        });
        let hidden = self
            .backend
            .app
            .catalog
            .models
            .iter()
            .filter(|m| !m.format.is_mlx() || mlx::is_supported_platform())
            .count()
            .saturating_sub(all_offers.len());
        let installed = self.backend.app.installed();
        let loaded = self.backend.app.models();
        let is_chat_mode = self.backend.app.mode() == AppMode::Chat;
        let enabled_providers = self.backend.app.enabled_subscription_providers();

        if self.models_adding {
            let active_source = if is_chat_mode {
                self.add_models_source.min(1)
            } else {
                0
            };
            let kind = if hw.unified_memory {
                "This Mac"
            } else {
                "This computer"
            };
            return v_flex()
                .gap_4()
                // Add Models top header with Back button & source switcher
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_3()
                        .flex_wrap()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Button::new("models-back-to-my")
                                        .ghost()
                                        .small()
                                        .icon(IconName::ArrowLeft)
                                        .label("My Models")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.models_adding = false;
                                            this.scroll_handle
                                                .set_offset(gpui_kit::point(px(0.0), px(0.0)));
                                            cx.notify();
                                        })),
                                )
                                .child(div().w(px(1.0)).h(px(16.0)).bg(p.line))
                                .child(
                                    div()
                                        .text_lg()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .child("Add models"),
                                ),
                        )
                        .when(is_chat_mode, |row| {
                            row.child(
                                TabBar::new("add-models-source")
                                    .segmented()
                                    .selected_index(active_source)
                                    .on_click(cx.listener(|this, ix, _, cx| {
                                        this.add_models_source = *ix;
                                        if *ix == 1 {
                                            this.refresh_subscription_providers(cx);
                                        }
                                        cx.notify();
                                    }))
                                    .child(Tab::new().label("Local (GGUF & MLX)"))
                                    .child(Tab::new().label("Cloud & Harnesses")),
                            )
                        }),
                )
                // Local source: Hugging Face search RIGHT AT THE TOP, then Suggested picks, then full catalog
                .when(active_source == 0, |col| {
                    col
                        // 1. Hugging Face Search (front and center at top)
                        .child(self.render_hf_search_card(&installed, &loaded, p, cx))
                        // 2. Suggested for this Mac
                        .child(
                            v_flex()
                                .gap_2()
                                .child(
                                    v_flex()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .child(format!("Suggested for {}", kind.to_ascii_lowercase())),
                                        )
                                        .child(div().text_xs().text_color(p.muted).child(
                                            if let Some(vram) = hw.vram_total {
                                                format!(
                                                    "{kind} has {} VRAM + {} RAM · Up to {} in VRAM ({} RAM for offloaded KV/Engram) · Only models that fit are shown.",
                                                    whole_gib(vram),
                                                    whole_gib(hw.total_memory),
                                                    gib(model_hw.model_budget),
                                                    gib(model_hw.ram_budget),
                                                )
                                            } else {
                                                format!(
                                                    "{kind} has {} of memory · Up to {} for a model · Only models that fit are shown.",
                                                    whole_gib(hw.total_memory),
                                                    gib(model_hw.model_budget)
                                                )
                                            },
                                        )),
                                )
                                .child(self.render_suggested_picks_list(
                                    "add-pick",
                                    &picks,
                                    &installed,
                                    &loaded,
                                    p,
                                    cx,
                                )),
                        )
                        // 3. Collapsible full fitting catalog
                        .child(
                            v_flex()
                                .gap_2()
                                .pt_1()
                                .child(
                                    Button::new("toggle-all-models")
                                        .link()
                                        .small()
                                        .label(if self.show_all_models {
                                            format!(
                                                "▾ Hide all {} catalog models",
                                                all_offers.len()
                                            )
                                        } else {
                                            format!(
                                                "▸ Browse all {} fitting catalog models ({hidden} too large)",
                                                all_offers.len()
                                            )
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.show_all_models = !this.show_all_models;
                                            cx.notify();
                                        })),
                                )
                                .when(self.show_all_models, |more| {
                                    more.when(mlx::is_supported_platform(), |col| {
                                        let fmt = self.suggested_format;
                                        col.child(
                                            h_flex()
                                                .justify_between()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child("Filter catalog format:"),
                                                )
                                                .child(
                                                    h_flex()
                                                        .gap_1()
                                                        .items_center()
                                                        .children(
                                                            [
                                                                ("All", SearchFormat::All, "sug-fmt-all"),
                                                                ("GGUF", SearchFormat::Gguf, "sug-fmt-gguf"),
                                                                ("MLX", SearchFormat::Mlx, "sug-fmt-mlx"),
                                                            ]
                                                            .into_iter()
                                                            .map(|(lbl, target, id)| {
                                                                let btn = Button::new(id).xsmall().label(lbl);
                                                                let btn = if fmt == target {
                                                                    btn.primary()
                                                                } else {
                                                                    btn.ghost()
                                                                };
                                                                btn.on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.suggested_format = target;
                                                                        cx.notify();
                                                                    },
                                                                ))
                                                            }),
                                                        ),
                                                ),
                                        )
                                    })
                                    .child(
                                        v_flex()
                                            .gap_2()
                                            .children(offers.iter().enumerate().map(|(i, offer)| {
                                                h_flex()
                                                    .p_3()
                                                    .gap_3()
                                                    .items_center()
                                                    .rounded(px(8.0))
                                                    .bg(p.panel)
                                                    .border_1()
                                                    .border_color(p.line)
                                                    .child(
                                                        v_flex()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .gap_0p5()
                                                            .child(
                                                                h_flex()
                                                                    .gap_2()
                                                                    .items_center()
                                                                    .flex_wrap()
                                                                    .child(
                                                                        div()
                                                                            .text_sm()
                                                                            .font_weight(
                                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                                            )
                                                                            .child(offer.model.name.clone()),
                                                                    )
                                                                    .child(crate::learn::format_badge(
                                                                        ("offer-fmt", i),
                                                                        offer.model.format,
                                                                        p,
                                                                    )),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.muted)
                                                                    .child(offer.model.description.clone()),
                                                            ),
                                                    )
                                                    .child(self.info_popover(
                                                        ("offer-info", i),
                                                        &offer.model,
                                                        Some(&offer.fit),
                                                        cx,
                                                    ))
                                                    .child(self.render_model_action(
                                                        "offer-act",
                                                        i,
                                                        &offer.model,
                                                        &installed,
                                                        &loaded,
                                                        cx,
                                                    ))
                                            })),
                                    )
                                }),
                        )
                })
                // Cloud & Harnesses source
                .when(active_source == 1, |col| {
                    col.child(self.render_subscriptions_section(&enabled_providers, p, cx))
                });
        }

        // Default view: "My Models" (models & harnesses you have added)
        let is_initial_setup =
            installed.is_empty() && (!is_chat_mode || enabled_providers.is_empty());
        let discovery = self.backend.app.discovery.lock_or_recover();
        let found_gguf = discovery
            .models
            .iter()
            .filter(|m| !m.model.format.is_mlx())
            .count();
        let found_mlx = discovery
            .models
            .iter()
            .filter(|m| m.model.format.is_mlx())
            .count();
        drop(discovery);
        let mlx_status = self.mlx_status.clone();
        let (use_other, save_convs, notify_idle_unload) = {
            let s = self.backend.app.settings.lock_or_recover();
            (s.use_other_apps, s.save_conversations, s.notify_idle_unload)
        };
        let idle_unload = self.backend.app.idle_unload_minutes();
        let kv_policy = self.backend.app.kv_cache_policy();
        let kv_offload_policy = self.backend.app.kv_offload_policy();
        let context_target = self.backend.app.context_target();
        let conv_summary = &self.conv_summary;
        let kind = if hw.unified_memory {
            "This Mac"
        } else {
            "This computer"
        };

        let header_subtitle = if is_initial_setup {
            if let Some(vram) = hw.vram_total {
                format!(
                    "{kind} has {} VRAM + {} RAM · Up to {} in VRAM.",
                    whole_gib(vram),
                    whole_gib(hw.total_memory),
                    gib(model_hw.model_budget)
                )
            } else {
                format!(
                    "{kind} has {} of memory · Up to {} for a local model.",
                    whole_gib(hw.total_memory),
                    gib(model_hw.model_budget)
                )
            }
        } else {
            let mut parts = Vec::new();
            if !installed.is_empty() {
                parts.push(format!(
                    "{} local model{}",
                    installed.len(),
                    if installed.len() == 1 { "" } else { "s" }
                ));
            }
            if is_chat_mode && !enabled_providers.is_empty() {
                parts.push(format!(
                    "{} cloud harness{}",
                    enabled_providers.len(),
                    if enabled_providers.len() == 1 { "" } else { "es" }
                ));
            }
            parts.join(" · ")
        };

        v_flex()
            .gap_4()
            // Top bar: "My Models" + "+ Add models"
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("My Models"),
                            )
                            .child(div().text_xs().text_color(p.muted).child(header_subtitle)),
                    )
                    .child(
                        Button::new("models-open-add")
                            .primary()
                            .small()
                            .icon(IconName::Plus)
                            .label("Add models")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.models_adding = true;
                                this.add_models_source = 0;
                                this.scroll_handle
                                    .set_offset(gpui_kit::point(px(0.0), px(0.0)));
                                cx.notify();
                            })),
                    ),
            )
            // Initial setup state (no local models and no connected harnesses): show Suggested starter picks
            .when(is_initial_setup, |col| {
                col.child(
                    v_flex()
                        .gap_2()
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
                                        .child("SUGGESTED TO GET STARTED"),
                                )
                                .child(
                                    Button::new("empty-search-hf")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Search)
                                        .label("Search Hugging Face")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.models_adding = true;
                                            this.add_models_source = 0;
                                            this.search_input
                                                .update(cx, |s, cx| s.focus(window, cx));
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(self.render_suggested_picks_list(
                            "init-pick",
                            &picks,
                            &installed,
                            &loaded,
                            p,
                            cx,
                        )),
                )
                .when(is_chat_mode, |col| {
                    col.child(
                        h_flex()
                            .p_3()
                            .gap_3()
                            .items_center()
                            .justify_between()
                            .rounded(px(10.0))
                            .bg(p.panel)
                            .border_1()
                            .border_color(p.line)
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child("Or connect a cloud harness"),
                                    )
                                    .child(
                                        div().text_xs().text_color(p.muted).child(
                                            "Use Claude, Codex, Antigravity, or OpenCode Go inside supervised Chat and pick which models appear.",
                                        ),
                                    ),
                            )
                            .child(
                                Button::new("empty-connect-cloud")
                                    .small()
                                    .label("Connect harnesses…")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.models_adding = true;
                                        this.add_models_source = 1;
                                        this.refresh_subscription_providers(cx);
                                        cx.notify();
                                    })),
                            ),
                    )
                })
            })
            // Connected Cloud Harnesses (Chat mode, when at least one is enabled)
            .when(is_chat_mode && !enabled_providers.is_empty(), |col| {
                let any_checking = !self.providers_checking.is_empty();
                col.child(
                    v_flex()
                        .gap_2()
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
                                        .child("CONNECTED HARNESSES"),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .child(
                                            Button::new("my-subs-refresh")
                                                .ghost()
                                                .xsmall()
                                                .disabled(any_checking)
                                                .label(if any_checking {
                                                    "Checking…"
                                                } else {
                                                    "Refresh"
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.refresh_subscription_providers(cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("my-subs-add-more")
                                                .ghost()
                                                .xsmall()
                                                .label("Manage harnesses…")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.models_adding = true;
                                                    this.add_models_source = 1;
                                                    this.refresh_subscription_providers(cx);
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                        .children(enabled_providers.iter().enumerate().map(|(ix, &provider)| {
                            self.render_provider_card(provider, ix, true, "my-sub", p, cx)
                        })),
                )
            })
            // Local models on this Mac (when not in initial empty state)
            .when(!is_initial_setup, |col| {
                col.child(
                    v_flex()
                        .gap_2()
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
                                        .child(if installed.is_empty() {
                                            "LOCAL MODELS".to_string()
                                        } else {
                                            format!("LOCAL MODELS ({})", installed.len())
                                        }),
                                )
                                .when(installed.is_empty(), |row| {
                                    row.child(
                                        Button::new("my-browse-local")
                                            .ghost()
                                            .xsmall()
                                            .label("Download local model…")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.models_adding = true;
                                                this.add_models_source = 0;
                                                cx.notify();
                                            })),
                                    )
                                }),
                        )
                        .when(installed.is_empty(), |box_| {
                            box_.child(
                                div()
                                    .p_3()
                                    .rounded(px(10.0))
                                    .bg(p.panel)
                                    .border_1()
                                    .border_color(p.line)
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("No local GGUF or MLX models on this Mac yet. Click Add models to search Hugging Face or pick a suggested local model."),
                            )
                        })
                        .children(installed.iter().enumerate().map(|(i, m)| {
                    let mid = m.id.clone();
                    let mname = m.model.name.clone();
                    let loaded_entry = loaded.iter().find(|l| l.id == m.id);
                    let model_active = loaded_entry.is_some_and(|l| {
                        matches!(l.state, LoadState::Loading { .. } | LoadState::Running { .. })
                    });
                    let is_loaded = model_active;
                    let fits = self.backend.app.fit(&m.model).is_some();
                    let removable = m.source == Source::App;
                    let can_manage_addons = removable && !m.model.format.is_mlx() && !m.model.repo.is_empty();
                    let companions = self
                        .installed_companions
                        .get(&m.id)
                        .cloned()
                        .unwrap_or_default();
                    let addons_expanded = self.expanded_addons_model.as_deref() == Some(m.id.as_str());
                    let addons_loading = self.loading_addons.contains(&m.id);
                    let addons_result = self.fetched_addons.get(&m.id).cloned();
                    let confirming_del = self.confirm_delete_model.as_deref() == Some(m.id.as_str());

                    let state_badge = match loaded_entry.map(|l| &l.state) {
                        Some(LoadState::Running { context }) => Some((
                            format!(
                                "Running ({}{})",
                                format_context(*context),
                                if loaded_entry.is_some_and(|l| l.kv_in_ram) {
                                    " · KV in RAM"
                                } else {
                                    ""
                                }
                            ),
                            p.good,
                        )),
                        Some(LoadState::Loading { progress, stage }) => {
                            let text = match (stage, progress) {
                                (Some(st), Some(f)) => format!("{st} ({:.0}%)", f * 100.0),
                                (Some(st), None) => st.clone(),
                                (None, Some(f)) => format!("Loading… {:.0}%", f * 100.0),
                                (None, None) => "Loading…".into(),
                            };
                            Some((text, p.accent))
                        }
                        Some(LoadState::Failed { error }) => Some((format!("Failed: {error}"), p.bad)),
                        None => None,
                    };

                    v_flex()
                        .p_3()
                        .gap_2()
                        .rounded(px(10.0))
                        .bg(p.panel)
                        .border_1()
                        .border_color(p.line)
                        .child(
                            h_flex()
                                .gap_3()
                                .items_center()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .child(format!(
                                                    "{}{}",
                                                    m.model.name,
                                                    if is_loaded { " ●" } else { "" }
                                                )),
                                        )
                                        .child(
                                            h_flex()
                                                .flex_wrap()
                                                .gap_1()
                                                .items_center()
                                                .child(crate::learn::format_badge(
                                                    ("local-fmt", i),
                                                    m.model.format,
                                                    p,
                                                ))
                                                .child(Tag::secondary().small().child(format!(
                                                    "{} · {}",
                                                    m.model.quant.label,
                                                    gib(m.model.quant.size)
                                                )))
                                                .when(m.source == Source::App, |tags| {
                                                    tags.child(
                                                        Tag::secondary()
                                                            .small()
                                                            .child("Downloaded by app"),
                                                    )
                                                })
                                                .when(m.source != Source::App, |tags| {
                                                    tags.child(
                                                        Tag::success()
                                                            .small()
                                                            .child(format!("from {}", m.source.label())),
                                                    )
                                                })
                                                .when(companions.mmproj.is_some(), |tags| {
                                                    tags.child(Tag::success().small().child("Vision"))
                                                })
                                                .when_some(companions.engram.as_ref(), |tags, engram| {
                                                    let lbl = engram
                                                        .label
                                                        .as_deref()
                                                        .map(|l| format!("{l} Engram"))
                                                        .unwrap_or_else(|| "Upgraded Engram".into());
                                                    tags.child(Tag::success().small().child(lbl))
                                                }),
                                        )
                                        .when_some(state_badge, |col, (text, color)| {
                                            col.child(div().text_xs().text_color(color).child(text))
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(if is_loaded {
                                            let mid_u = mid.clone();
                                            Button::new(("local-unload", i))
                                                .small()
                                                .label("Unload")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.dispatch_unload(Some(mid_u.clone()), cx);
                                                }))
                                        } else {
                                            let mid_l = mid.clone();
                                            let mname_l = mname.clone();
                                            Button::new(("local-load", i))
                                                .primary()
                                                .small()
                                                .disabled(!fits)
                                                .label(if fits { "Load" } else { "Too large" })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.request_load_model(
                                                        mid_l.clone(),
                                                        mname_l.clone(),
                                                        cx,
                                                    );
                                                }))
                                        })
                                        .when(can_manage_addons, |row| {
                                            let mid_a = mid.clone();
                                            row.child(
                                                Button::new(("local-addons", i))
                                                    .ghost()
                                                    .small()
                                                    .label(if addons_expanded { "Hide add-ons" } else { "Add-ons" })
                                                    .tooltip("Download or remove optional image support (--mmproj) and higher-precision memory tables (--ple Engram)")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.toggle_model_addons(mid_a.clone(), cx);
                                                    })),
                                            )
                                        })
                                        .when(removable && !confirming_del, |row| {
                                            let mid_d = mid.clone();
                                            row.child(
                                                Button::new(("local-del", i))
                                                    .ghost()
                                                    .small()
                                                    .disabled(is_loaded)
                                                    .icon(IconName::Trash)
                                                    .tooltip(if is_loaded {
                                                        "Unload the model first to delete it"
                                                    } else {
                                                        "Delete downloaded model from disk"
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.confirm_delete_model = Some(mid_d.clone());
                                                        cx.notify();
                                                    })),
                                            )
                                        })
                                        .when(!removable, |row| {
                                            let reveal_path =
                                                m.entry_path().unwrap_or_else(|| m.dir.clone());
                                            let source_label = m.source.label();
                                            row.child(
                                                Button::new(("local-reveal", i))
                                                    .ghost()
                                                    .small()
                                                    .icon(IconName::FolderOpen)
                                                    .tooltip(format!(
                                                        "Managed by {source_label} — reveal in Finder to remove"
                                                    ))
                                                    .on_click(move |_, _, _| {
                                                        crate::windows::reveal_in_file_manager(&reveal_path);
                                                    }),
                                            )
                                        }),
                                ),
                        )
                        .when(addons_expanded, |card| {
                            let mid_box = mid.clone();
                            let mname_box = mname.clone();
                            let installed_mmproj = companions.mmproj.clone();
                            let installed_engram = companions.engram.clone();
                            let downloads_map = self.downloads.clone();
                            card.child(
                                v_flex()
                                    .p_2()
                                    .gap_2()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line)
                                    .when(addons_loading, |tray| {
                                        tray.child(
                                            div()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child("Checking Hugging Face for optional vision & Engram add-ons…"),
                                        )
                                    })
                                    .when_some(addons_result, |tray, res| match res {
                                        Err(err) => tray.child(
                                            div()
                                                .text_xs()
                                                .text_color(p.bad)
                                                .child(format!("Could not fetch add-ons: {err}")),
                                        ),
                                        Ok(addons) => {
                                            let has_any = !addons.mmprojs.is_empty()
                                                || !addons.engrams.is_empty()
                                                || installed_mmproj.is_some()
                                                || installed_engram.is_some();
                                            let dl_prefix = format!("{mid_box}#");
                                            let any_mmproj_downloading = downloads_map.keys().any(|k| {
                                                k.strip_prefix(&dl_prefix).is_some_and(|rest| {
                                                    addons.mmprojs.iter().any(|f| f.path == rest)
                                                        || is_mmproj_companion_path(rest)
                                                })
                                            });
                                            let any_engram_downloading = downloads_map.keys().any(|k| {
                                                k.strip_prefix(&dl_prefix).is_some_and(|rest| {
                                                    addons.engrams.iter().any(|f| f.path == rest)
                                                        || is_engram_companion_path(rest)
                                                })
                                            });
                                            tray.when(!has_any, |t| {
                                                t.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child("No optional vision projectors or Engram tables found in this repository."),
                                                )
                                            })
                                            .when(installed_mmproj.is_some() || !addons.mmprojs.is_empty(), |t| {
                                                let mid_rm = mid_box.clone();
                                                t.child(
                                                    h_flex()
                                                        .flex_wrap()
                                                        .gap_2()
                                                        .items_center()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                .child("Image support (Vision):"),
                                                        )
                                                        .when_some(installed_mmproj.as_ref(), |row, path| {
                                                            let fname = path
                                                                .file_name()
                                                                .and_then(|n| n.to_str())
                                                                .unwrap_or("mmproj.gguf")
                                                                .to_string();
                                                            row.child(div().text_xs().text_color(p.good).child(fname))
                                                                .child(
                                                                    Button::new(("rm-mmproj", i))
                                                                        .ghost()
                                                                        .small()
                                                                        .disabled(model_active)
                                                                        .tooltip(if model_active {
                                                                            "Unload the model first to remove this add-on"
                                                                        } else {
                                                                            "Remove vision projector from disk"
                                                                        })
                                                                        .label("Remove")
                                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                                            this.remove_companion_addon(mid_rm.clone(), false, cx);
                                                                        })),
                                                                )
                                                        })
                                                        .when(installed_mmproj.is_none(), |row| {
                                                            row.children(addons.mmprojs.iter().take(2).enumerate().map(|(j, file)| {
                                                                let task_id = format!("{mid_box}#{}", file.path);
                                                                let this_busy = downloads_map.contains_key(&task_id);
                                                                let disabled = this_busy || any_mmproj_downloading;
                                                                let fname = file.path.rsplit('/').next().unwrap_or(&file.path);
                                                                let label = if this_busy {
                                                                    format!("Downloading {fname}…")
                                                                } else {
                                                                    format!("{fname} ({})", gib(file.size))
                                                                };
                                                                let mid_dl = mid_box.clone();
                                                                let disp = format!("{mname_box} {fname}");
                                                                let f_clone = file.clone();
                                                                Button::new(gpui_kit::SharedString::from(format!("dl-mmproj-{i}-{j}")))
                                                                    .small()
                                                                    .disabled(disabled)
                                                                    .when(!this_busy && any_mmproj_downloading, |b| {
                                                                        b.tooltip("Another vision projector download is already in progress for this model")
                                                                    })
                                                                    .label(label)
                                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                                        this.start_download_companion(mid_dl.clone(), disp.clone(), f_clone.clone(), cx);
                                                                    }))
                                                            }))
                                                        }),
                                                )
                                            })
                                            .when(installed_engram.is_some() || !addons.engrams.is_empty(), |t| {
                                                let mid_rm = mid_box.clone();
                                                t.child(
                                                    h_flex()
                                                        .flex_wrap()
                                                        .gap_2()
                                                        .items_center()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                .child("Higher-precision memory table (Engram):"),
                                                        )
                                                        .when_some(installed_engram.as_ref(), |row, engram| {
                                                            let desc = format!(
                                                                "{} ({})",
                                                                engram.label.as_deref().unwrap_or("PLE"),
                                                                gib(engram.size)
                                                            );
                                                            row.child(div().text_xs().text_color(p.good).child(desc))
                                                                .child(
                                                                    Button::new(("rm-engram", i))
                                                                        .ghost()
                                                                        .small()
                                                                        .disabled(model_active)
                                                                        .tooltip(if model_active {
                                                                            "Unload the model first to remove this add-on"
                                                                        } else {
                                                                            "Remove Engram table from disk"
                                                                        })
                                                                        .label("Remove")
                                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                                            this.remove_companion_addon(mid_rm.clone(), true, cx);
                                                                        })),
                                                                )
                                                        })
                                                        .when(installed_engram.is_none(), |row| {
                                                            row.children(addons.engrams.iter().enumerate().map(|(j, file)| {
                                                                let task_id = format!("{mid_box}#{}", file.path);
                                                                let this_busy = downloads_map.contains_key(&task_id);
                                                                let disabled = this_busy || any_engram_downloading;
                                                                let qlabel = superviser_core::quant::label(&file.path)
                                                                    .unwrap_or_else(|| file.path.rsplit('/').next().unwrap_or(&file.path).to_string());
                                                                let label = if this_busy {
                                                                    format!("Downloading {qlabel}…")
                                                                } else {
                                                                    format!("{qlabel} ({})", gib(file.size))
                                                                };
                                                                let mid_dl = mid_box.clone();
                                                                let disp = format!("{mname_box} {qlabel} Engram");
                                                                let f_clone = file.clone();
                                                                Button::new(gpui_kit::SharedString::from(format!("dl-engram-{i}-{j}")))
                                                                    .small()
                                                                    .disabled(disabled)
                                                                    .when(!this_busy && any_engram_downloading, |b| {
                                                                        b.tooltip("Another Engram table download is already in progress for this model")
                                                                    })
                                                                    .label(label)
                                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                                        this.start_download_companion(mid_dl.clone(), disp.clone(), f_clone.clone(), cx);
                                                                    }))
                                                            }))
                                                        }),
                                                )
                                            })
                                            .when(model_active && has_any, |t| {
                                                t.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child("Unload the model to remove add-ons, or reload after downloading so llama-server picks them up."),
                                                )
                                            })
                                        }
                                    }),
                            )
                        })
                        .when(confirming_del, |card| {
                            let mid_d = mid.clone();
                            card.child(
                                h_flex()
                                    .p_2()
                                    .gap_2()
                                    .items_center()
                                    .rounded(px(6.0))
                                    .bg(p.bad.opacity(0.12))
                                    .child(
                                        div()
                                            .flex_1()
                                            .text_xs()
                                            .child(format!("Delete {mname} from disk?")),
                                    )
                                    .child(
                                        Button::new(("confirm-del-model", i))
                                            .danger()
                                            .small()
                                            .label("Delete")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.delete_model_async(mid_d.clone(), cx);
                                            })),
                                    )
                                    .child(
                                        Button::new(("cancel-del-model", i))
                                            .small()
                                            .label("Cancel")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_delete_model = None;
                                                cx.notify();
                                            })),
                                    ),
                            )
                        })
                })),
                )
            })
            // Collapsible Engine & storage settings (always accessible at the bottom of My Models)
            .child({
                    let mut summary_parts = Vec::new();
                    if let Some(info) = self.llama_info.as_ref() {
                        summary_parts.push(match info.version.as_deref() {
                            Some(v) => format!("llama.cpp {v}"),
                            None => "llama.cpp".into(),
                        });
                    }
                    if let Some(mins) = idle_unload {
                        let lbl = if mins >= 60 && mins % 60 == 0 {
                            format!("{}h", mins / 60)
                        } else {
                            format!("{mins}m")
                        };
                        summary_parts.push(format!("auto-unload {lbl}"));
                    }
                    if conv_summary.count > 0 {
                        summary_parts.push(format!(
                            "{} resume cache ({})",
                            conv_summary.count,
                            gib(conv_summary.bytes)
                        ));
                    }
                    if self.connect_info.hf_token_set {
                        summary_parts.push("HF token saved".into());
                    }
                    let summary_text = if summary_parts.is_empty() {
                        "Other apps, local runtimes, resume cache, auto-unload & HF token".to_string()
                    } else {
                        summary_parts.join(" · ")
                    };
                    let expanded = self.show_model_storage_settings;

                    v_flex()
                        .pt_1()
                        .gap_2()
                        .child(
                            h_flex()
                                .id("toggle-engine-storage")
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
                                .hover(|s| s.bg(p.chip.opacity(0.6)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_model_storage_settings =
                                        !this.show_model_storage_settings;
                                    cx.notify();
                                }))
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            Icon::new(if expanded {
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
                                                .child("Engine & storage"),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_right()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(summary_text),
                                ),
                        )
                        .when(expanded, |sec| {
                            sec
                                // Other apps discovery settings
                                .child(
                                    v_flex()
                                        .p_3()
                                        .gap_2()
                                        .rounded(px(10.0))
                                        .bg(p.panel)
                                        .border_1()
                                        .border_color(p.line)
                                        .child(
                                            h_flex()
                                                .justify_between()
                                                .items_center()
                                                .child(
                                                    Checkbox::new("use-other-apps")
                                                        .checked(use_other)
                                                        .label("Use models other apps already downloaded (LM Studio, Ollama, oMLX, HF cache)")
                                                        .on_click(cx.listener(|this, checked, _, cx| {
                                                            let prev = {
                                                                let mut s = this.backend.app.settings.lock_or_recover();
                                                                let prev = s.use_other_apps;
                                                                s.use_other_apps = *checked;
                                                                prev
                                                            };
                                                            if let Err(e) = this.backend.app.save_settings() {
                                                                this.backend.app.settings.lock_or_recover().use_other_apps = prev;
                                                                this.set_notice(format!("{e:#}"), true, cx);
                                                                return;
                                                            }
                                                            this.trigger_rescan(cx);
                                                        })),
                                                )
                                                .child(
                                                    Button::new("rescan-models")
                                                        .small()
                                                        .disabled(self.rescanning)
                                                        .label(if self.rescanning { "Scanning…" } else { "Rescan" })
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.trigger_rescan(cx);
                                                        })),
                                                ),
                                        )
                                        .child(div().text_xs().text_color(p.muted).child(format!(
                                            "Found {found_gguf} usable GGUF models and {found_mlx} usable MLX models from other apps."
                                        ))),
                                )
                                // Local runtimes card (llama.cpp + Apple Silicon MLX + weekly auto-update)
                                .child({
                    let installing = self.installing_mlx;
                    let checking = self.checking_updates;
                    let auto_update = self
                        .backend
                        .app
                        .settings
                        .lock_or_recover()
                        .auto_update_runtimes;
                    let llama_tag = match self.llama_info.as_ref() {
                        Some(info) => {
                            let label = match info.version.as_deref() {
                                Some(v) => format!("llama.cpp {v} ({})", info.source),
                                None => format!("llama.cpp ({})", info.source),
                            };
                            Tag::success().small().child(label)
                        }
                        None => Tag::warning().small().child("llama.cpp not found"),
                    };
                    let last_checked_note = if self.update_state.last_checked_secs > 0 {
                        let age_secs = updates::now_unix_secs()
                            .saturating_sub(self.update_state.last_checked_secs);
                        if age_secs < 3600 {
                            "Last checked just now.".to_string()
                        } else if age_secs < 86_400 {
                            format!("Last checked {}h ago.", age_secs / 3600)
                        } else {
                            format!("Last checked {}d ago.", age_secs / 86_400)
                        }
                    } else {
                        "Checks automatically in the background once a week.".to_string()
                    };
                    v_flex()
                        .p_3()
                        .gap_2()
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
                                    h_flex()
                                        .flex_wrap()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .child("Local runtimes"),
                                        )
                                        .child(llama_tag)
                                        .when(mlx::is_supported_platform(), |row| {
                                            row.child(match &mlx_status {
                                                MlxRuntimeStatus::Ready {
                                                    label,
                                                    source,
                                                    version,
                                                    ..
                                                } => {
                                                    let text = match version.as_deref() {
                                                        Some(v) => format!("{label} {v} ({source})"),
                                                        None => format!("{label} ({source})"),
                                                    };
                                                    Tag::success().small().child(text)
                                                }
                                                MlxRuntimeStatus::NotInstalled { .. } => {
                                                    Tag::secondary()
                                                        .small()
                                                        .child("MLX: automatic on first load")
                                                }
                                                MlxRuntimeStatus::UnsupportedPlatform => {
                                                    Tag::secondary()
                                                        .small()
                                                        .child("MLX: Apple Silicon only")
                                                }
                                            })
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .gap_2()
                                        .items_center()
                                        .when(
                                            mlx::is_supported_platform()
                                                && matches!(
                                                    mlx_status,
                                                    MlxRuntimeStatus::NotInstalled { .. }
                                                ),
                                            |row| {
                                                row.child(
                                                    Button::new("install-mlx-runtime")
                                                        .small()
                                                        .disabled(installing)
                                                        .label(if installing {
                                                            "Setting up mlx-lm…"
                                                        } else {
                                                            "Set up MLX now"
                                                        })
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.install_mlx_runtime(cx);
                                                        })),
                                                )
                                            },
                                        )
                                        .child(
                                            Button::new("check-runtime-updates")
                                                .small()
                                                .disabled(checking)
                                                .label(if checking {
                                                    "Checking…"
                                                } else {
                                                    "Check for updates"
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.check_runtime_updates(cx);
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            Checkbox::new("auto-update-runtimes")
                                .checked(auto_update)
                                .label(if mlx::is_supported_platform() {
                                    "Auto-update llama.cpp and MLX runtime in the background once a week"
                                } else {
                                    "Auto-update llama.cpp in the background once a week"
                                })
                                .on_click(cx.listener(|this, checked, _, cx| {
                                    if let Err(e) =
                                        this.backend.app.set_auto_update_runtimes(*checked)
                                    {
                                        this.set_notice(format!("{e:#}"), true, cx);
                                    } else {
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(div().text_xs().text_color(p.muted).child(format!(
                            "Updates install into app storage without interrupting loaded models and take effect on the next model load. {last_checked_note}"
                        )))
                })
                // Saved conversations card
                .child(
                    v_flex()
                        .p_3()
                        .gap_2()
                        .rounded(px(10.0))
                        .bg(p.panel)
                        .border_1()
                        .border_color(p.line)
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    Checkbox::new("save-conversations")
                                        .checked(save_convs)
                                        .disabled(self.save_convs_saving)
                                        .label("Save each model's last conversation to disk for instant resume")
                                        .on_click(cx.listener(|this, checked, _, cx| {
                                            this.set_save_conversations_async(*checked, cx);
                                        })),
                                )
                                .when(conv_summary.count > 0, |row| {
                                    if self.confirm_clear_convs {
                                        row.child(
                                            h_flex()
                                                .gap_1p5()
                                                .child(
                                                    Button::new("confirm-clear-convs")
                                                        .danger()
                                                        .small()
                                                        .label("Confirm clear")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.clear_conversations_async(cx);
                                                        })),
                                                )
                                                .child(
                                                    Button::new("cancel-clear-convs")
                                                        .ghost()
                                                        .small()
                                                        .label("Cancel")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.confirm_clear_convs = false;
                                                            cx.notify();
                                                        })),
                                                ),
                                        )
                                    } else {
                                        row.child(
                                            Button::new("clear-convs")
                                                .small()
                                                .label("Clear saved")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.confirm_clear_convs = true;
                                                    cx.notify();
                                                })),
                                        )
                                    }
                                }),
                        )
                        .child(div().text_xs().text_color(p.muted).child(if conv_summary.count > 0 {
                            format!(
                                "{} saved ({} on disk, limit {}).",
                                conv_summary.count,
                                gib(conv_summary.bytes),
                                gib(conv_summary.limit)
                            )
                        } else {
                            "No saved model conversations on disk yet.".into()
                        })),
                )
                // Idle auto-unload card
                .child(
                    v_flex()
                        .p_3()
                        .gap_2()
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
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .child("Auto-unload idle models"),
                                )
                                .child(
                                    h_flex().gap_1().children(
                                        [
                                            (None, "Never"),
                                            (Some(15u32), "15m"),
                                            (Some(30), "30m"),
                                            (Some(60), "1h"),
                                            (Some(120), "2h"),
                                        ]
                                        .into_iter()
                                        .enumerate()
                                        .map(|(ix, (mins, label))| {
                                            let selected = idle_unload == mins;
                                            let mut btn = Button::new(("idle-unload", ix))
                                                .small()
                                                .label(label);
                                            if selected {
                                                btn = btn.primary();
                                            }
                                            btn.on_click(cx.listener(move |this, _, _, cx| {
                                                if let Err(e) =
                                                    this.backend.app.set_idle_unload_minutes(mins)
                                                {
                                                    this.set_notice(format!("{e:#}"), true, cx);
                                                } else {
                                                    cx.notify();
                                                }
                                            }))
                                        }),
                                    ),
                                ),
                        )
                        .child(
                            div().text_xs().text_color(p.muted).child(match idle_unload {
                                Some(m) => format!(
                                    "Unloads any model with no active requests or running chats after {m} minutes to free memory (conversations are saved first when enabled above)."
                                ),
                                None => "Models stay loaded in memory until you unload them manually or load another model that needs room.".into(),
                            }),
                        )
                        .when(idle_unload.is_some(), |card| {
                            card.child(
                                Checkbox::new("notify-idle-unload")
                                    .checked(notify_idle_unload)
                                    .label("Show a system notification when a model is auto-unloaded")
                                    .on_click(cx.listener(|this, checked, _, cx| {
                                        if let Err(e) =
                                            this.backend.app.set_notify_idle_unload(*checked)
                                        {
                                            this.set_notice(format!("{e:#}"), true, cx);
                                        } else {
                                            cx.notify();
                                        }
                                    })),
                            )
                        }),
                )
                // KV cache precision card
                .child(
                    v_flex()
                        .p_3()
                        .gap_2()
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
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .child("KV cache precision"),
                                )
                                .child(
                                    h_flex().gap_1().children(
                                        [
                                            (KvCachePolicy::Auto, "Auto (Recommended)"),
                                            (KvCachePolicy::AlwaysQ8, "Always 8-bit"),
                                        ]
                                        .into_iter()
                                        .enumerate()
                                        .map(|(ix, (policy, label))| {
                                            let selected = kv_policy == policy;
                                            let mut btn = Button::new(("kv-policy", ix))
                                                .small()
                                                .label(label);
                                            if selected {
                                                btn = btn.primary();
                                            }
                                            btn.on_click(cx.listener(move |this, _, _, cx| {
                                                if let Err(e) =
                                                    this.backend.app.set_kv_cache_policy(policy)
                                                {
                                                    this.set_notice(format!("{e:#}"), true, cx);
                                                } else {
                                                    cx.notify();
                                                }
                                            }))
                                        }),
                                    ),
                                ),
                        )
                        .child(
                            div().text_xs().text_color(p.muted).child(match kv_policy {
                                KvCachePolicy::Auto => "Uses 8-bit KV cache by default and only steps the Value cache to 4-bit (K=8-bit / V=4-bit) when needed for a GGUF model to reach the target context. Applies next time a model loads.",
                                KvCachePolicy::AlwaysQ8 => "Always keeps 8-bit KV cache precision for GGUF models; steps down context length instead of compressing the Value cache. Applies next time a model loads.",
                            }),
                        ),
                )
                // Context window target card
                .child(
                    v_flex()
                        .p_3()
                        .gap_2()
                        .rounded(px(10.0))
                        .bg(p.panel)
                        .border_1()
                        .border_color(p.line)
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .flex_wrap()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .child("Context window target"),
                                )
                                .child(
                                    h_flex().gap_1().flex_wrap().children(
                                        [
                                            ContextTarget::Standard64k,
                                            ContextTarget::Extended128k,
                                            ContextTarget::Extended256k,
                                            ContextTarget::Extended512k,
                                            ContextTarget::MaxNative,
                                        ]
                                        .into_iter()
                                        .enumerate()
                                        .map(|(ix, target)| {
                                            let selected = context_target == target;
                                            let mut btn = Button::new(("ctx-target", ix))
                                                .small()
                                                .label(target.short_label());
                                            if selected {
                                                btn = btn.primary();
                                            }
                                            btn.on_click(cx.listener(move |this, _, _, cx| {
                                                if let Err(e) =
                                                    this.backend.app.set_context_target(target)
                                                {
                                                    this.set_notice(format!("{e:#}"), true, cx);
                                                } else {
                                                    cx.notify();
                                                }
                                            }))
                                        }),
                                    ),
                                ),
                        )
                        .child(
                            div().text_xs().text_color(p.muted).child(
                                "Caps how large a context window models allocate (always bounded by each model's native limit and available memory). Higher targets like 256k–1M pair well with sparse-attention models like Qwen4 35B-A3B and RAM-offloaded KV cache. Applies next time a model loads.",
                            ),
                        ),
                )
                // KV cache placement (RAM offload) card
                .child(
                    v_flex()
                        .p_3()
                        .gap_2()
                        .rounded(px(10.0))
                        .bg(p.panel)
                        .border_1()
                        .border_color(p.line)
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .flex_wrap()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .child("KV cache placement (llama-server)"),
                                )
                                .child(
                                    h_flex().gap_1().children(
                                        [
                                            (KvOffloadPolicy::Auto, "Auto (Recommended)"),
                                            (KvOffloadPolicy::GpuOnly, "GPU only"),
                                            (KvOffloadPolicy::PreferRam, "Offload to RAM"),
                                        ]
                                        .into_iter()
                                        .enumerate()
                                        .map(|(ix, (policy, label))| {
                                            let selected = kv_offload_policy == policy;
                                            let mut btn = Button::new(("kv-offload-policy", ix))
                                                .small()
                                                .label(label);
                                            if selected {
                                                btn = btn.primary();
                                            }
                                            btn.on_click(cx.listener(move |this, _, _, cx| {
                                                if let Err(e) =
                                                    this.backend.app.set_kv_offload_policy(policy)
                                                {
                                                    this.set_notice(format!("{e:#}"), true, cx);
                                                } else {
                                                    cx.notify();
                                                }
                                            }))
                                        }),
                                    ),
                                ),
                        )
                        .child(
                            div().text_xs().text_color(p.muted).child(match kv_offload_policy {
                                KvOffloadPolicy::Auto => "Keeps KV cache on GPU when the target context fits. On discrete-GPU PCs, automatically offloads KV cache to host DDR RAM (--no-kv-offload) when model weights fit VRAM but context needs host RAM (e.g. 24 GB VRAM + 64 GB DDR5 running Qwen4 up to 1M). Never auto-offloads on Apple Silicon unified memory.",
                                KvOffloadPolicy::GpuOnly => "Always keeps KV cache in GPU/VRAM and steps down context length instead of offloading to host RAM. Applies next time a model loads.",
                                KvOffloadPolicy::PreferRam => "Always offloads GGUF KV cache to host system RAM (--no-kv-offload) so more GPU/VRAM stays free for model weights or larger contexts. Not recommended on Apple Silicon unified memory. Applies next time a model loads.",
                            }),
                        ),
                )
                                .child(self.render_hf_token_card(cx))
                        })
                })
    }

    fn render_hf_search_card(
        &self,
        installed: &[installed::InstalledModel],
        loaded: &[superviser_backend::LoadedModel],
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        v_flex()
            .p_3p5()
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
                    .flex_wrap()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Icon::new(IconName::Search)
                                    .size(px(14.0))
                                    .text_color(p.muted),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(if mlx::is_supported_platform() {
                                        "Search Hugging Face (GGUF & MLX)"
                                    } else {
                                        "Search Hugging Face (GGUF)"
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .when(mlx::is_supported_platform(), |row| {
                                let fmt = self.search_format;
                                row.children(
                                    [
                                        ("All", SearchFormat::All, "hf-fmt-all"),
                                        ("GGUF", SearchFormat::Gguf, "hf-fmt-gguf"),
                                        ("MLX", SearchFormat::Mlx, "hf-fmt-mlx"),
                                    ]
                                    .into_iter()
                                    .map(|(lbl, target, id)| {
                                        let btn = Button::new(id).xsmall().label(lbl);
                                        let btn = if fmt == target {
                                            btn.primary()
                                        } else {
                                            btn.ghost()
                                        };
                                        btn.on_click(cx.listener(move |this, _, _, cx| {
                                            this.search_format = target;
                                            if !this.search_input.read(cx).value().trim().is_empty()
                                            {
                                                this.run_hf_search(cx);
                                            } else {
                                                cx.notify();
                                            }
                                        }))
                                    }),
                                )
                            })
                            .child(
                                Button::new("toggle-hf-token-inline")
                                    .ghost()
                                    .xsmall()
                                    .label(if self.connect_info.hf_token_set {
                                        "HF token ✓"
                                    } else {
                                        "HF token"
                                    })
                                    .tooltip("Optional Hugging Face token for gated models")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_hf_token = !this.show_hf_token;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.search_input)))
                    .child(
                        Button::new("hf-search")
                            .primary()
                            .label(if self.searching {
                                "Searching…"
                            } else {
                                "Search"
                            })
                            .disabled(self.searching)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.run_hf_search(cx);
                            })),
                    ),
            )
            .when(self.show_hf_token, |card| {
                card.child(self.render_hf_token_card(cx))
            })
            .when_some(self.search_error.clone(), |box_, err| {
                box_.child(
                    div()
                        .p_2()
                        .rounded(px(6.0))
                        .bg(p.bad.opacity(0.14))
                        .text_color(p.bad)
                        .text_xs()
                        .child(err),
                )
            })
            .children(self.search_results.iter().enumerate().map(|(i, hit)| {
                let repo = hit.id.clone();
                let checking = self.checking_hf.contains(&repo);
                let checked = self.checked_hf.get(&repo).map(|res| match res {
                    Ok((model, _)) => Ok((model.clone(), self.backend.app.fit(model))),
                    Err(err) => Err(err.clone()),
                });
                v_flex()
                    .id(("hf-hit", i))
                    .p_2p5()
                    .gap_2()
                    .rounded(px(8.0))
                    .bg(p.surface_subtle)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(div().text_sm().truncate().child(hit.id.clone()))
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .items_center()
                                            .child(crate::learn::format_badge(
                                                ("hf-hit-fmt", i),
                                                hit.format,
                                                p,
                                            ))
                                            .child(Tag::secondary().small().child(format!(
                                                "{} downloads",
                                                hit.downloads
                                            )))
                                            .child(
                                                Tag::secondary()
                                                    .small()
                                                    .child(format!("{} likes", hit.likes)),
                                            ),
                                    ),
                            )
                            .child(match &checked {
                                Some(Ok((model, Some(_)))) => self.render_model_action(
                                    "hf-dl", i, model, installed, loaded, cx,
                                ),
                                Some(Ok((_, None))) => Tag::secondary()
                                    .small()
                                    .child("Too large")
                                    .into_any_element(),
                                _ => {
                                    let repo_btn = repo.clone();
                                    Button::new(("hf-check", i))
                                        .small()
                                        .disabled(checking)
                                        .label(if checking { "Checking…" } else { "Check fit" })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.check_hf_repo(repo_btn.clone(), cx);
                                        }))
                                        .into_any_element()
                                }
                            }),
                    )
                    .when_some(checked, |row, res| match res {
                        Ok((model, Some(fit))) => row.child(
                            div().text_xs().text_color(p.muted).child(format!(
                                "{} · {} download · {} context (~{}{})",
                                model.quant.label,
                                gib(model.quant.size),
                                format_context(fit.context),
                                gib(fit.required),
                                if fit.kv_in_ram {
                                    format!(" GPU + {} KV in RAM", gib(fit.kv_ram_bytes))
                                } else {
                                    " in memory".into()
                                }
                            )),
                        ),
                        Ok((model, None)) => row.child(
                            div().text_xs().text_color(p.warn).child(format!(
                                "{} ({}) is too large for this machine's memory budget.",
                                model.quant.label,
                                gib(model.quant.size)
                            )),
                        ),
                        Err(err) => row.child(div().text_xs().text_color(p.bad).child(err)),
                    })
            }))
    }

    fn render_suggested_picks_list(
        &self,
        id_prefix: &'static str,
        picks: &[superviser_core::catalog::Pick],
        installed: &[installed::InstalledModel],
        loaded: &[superviser_backend::LoadedModel],
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let hw = &self.backend.app.hardware;
        v_flex()
            .gap_2()
            .children(picks.iter().enumerate().map(|(i, pick)| {
                let role = match pick.role {
                    Role::MostCapable => "Most capable",
                    Role::Fast => "Capable and fast",
                    Role::Light => "Lighter",
                    Role::Basic => "For basic tasks",
                    Role::Mlx => "Apple Silicon MLX",
                };
                let left = hw.total_memory.saturating_sub(pick.offer.fit.required);
                let summary = format!(
                    "{} · Leaves {} for your other apps",
                    if pick.offer.fast {
                        "Quick replies"
                    } else {
                        "Slower replies"
                    },
                    whole_gib(left)
                );
                let suggested = i == 0;

                h_flex()
                    .p_3()
                    .gap_3()
                    .items_center()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(if suggested { p.accent } else { p.line })
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .flex_wrap()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child(role),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(pick.offer.model.name.clone()),
                                    ),
                            )
                            .child(div().text_xs().text_color(p.muted).child(summary))
                            .when(suggested, |body| {
                                body.child(
                                    h_flex().mt_1().child(
                                        Tag::primary().small().child("Good place to start"),
                                    ),
                                )
                            }),
                    )
                    .child(self.info_popover(
                        (id_prefix, i * 2),
                        &pick.offer.model,
                        Some(&pick.offer.fit),
                        cx,
                    ))
                    .child(self.render_model_action(
                        id_prefix,
                        i * 2 + 1,
                        &pick.offer.model,
                        installed,
                        loaded,
                        cx,
                    ))
            }))
    }

    fn render_subscriptions_section(
        &self,
        enabled_providers: &[SubscriptionProvider],
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let any_checking = !self.providers_checking.is_empty();

        v_flex()
            .gap_3()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Third-party & subscription harnesses"),
                            )
                            .child(
                                Button::new("subs-refresh-all")
                                    .small()
                                    .ghost()
                                    .disabled(any_checking)
                                    .label(if any_checking {
                                        "Checking…"
                                    } else {
                                        "Refresh status"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_subscription_providers(cx);
                                    })),
                            ),
                    )
                    .child(
                        div().text_xs().text_color(p.muted).child(
                            "Connect an external harness to use your cloud subscriptions in supervised Chat, then uncheck any models you don't want in your main model picker.",
                        ),
                    ),
            )
            // Clear directional distinction banner (Cloud → Superviser Chat vs Local → Third-party CLI)
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .rounded(px(8.0))
                    .bg(p.chip.opacity(0.6))
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .flex_wrap()
                            .child(Tag::primary().small().child("Cloud models → Superviser Chat"))
                            .child(
                                div().text_xs().text_color(p.muted).child(
                                    "Want to point Pi, OpenCode, Codex CLI, or Claude Code at local models running on this Mac instead?",
                                ),
                            ),
                    )
                    .child(
                        Button::new("subs-goto-server-connect")
                            .ghost()
                            .xsmall()
                            .label("Server → Connect")
                            .on_click(cx.listener(|_this, _, _, cx| {
                                open_server_connect(cx);
                            })),
                    ),
            )
            .child(
                v_flex()
                    .gap_2()
                    .children(SubscriptionProvider::ALL.iter().enumerate().map(|(ix, &provider)| {
                        let enabled = enabled_providers.contains(&provider);
                        self.render_provider_card(provider, ix, enabled, "add-sub", p, cx)
                    })),
            )
    }

    fn render_provider_card(
        &self,
        provider: SubscriptionProvider,
        ix: usize,
        enabled: bool,
        id_prefix: &'static str,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let probe = self
            .provider_probes
            .get(&provider)
            .cloned()
            .unwrap_or_else(|| ProviderProbe::unknown(provider));
        let checking = self.providers_checking.contains(&provider);
        let can_launch = probe.can_launch();
        let cli_installed = probe.cli_path.is_some();
        let signed_in = probe.auth == ProviderAuthState::SignedIn;
        let signed_out = probe.auth == ProviderAuthState::SignedOut;
        let adapter_missing = probe.auth == ProviderAuthState::AdapterMissing;

        let status_tag = if checking {
            Tag::secondary().small().child("Checking…")
        } else {
            match probe.auth {
                ProviderAuthState::SignedIn => Tag::success().small().child("Signed in"),
                ProviderAuthState::SignedOut => Tag::warning().small().child("Sign in required"),
                ProviderAuthState::AdapterMissing => {
                    Tag::warning().small().child("ACP adapter missing")
                }
                ProviderAuthState::NotInstalled => Tag::secondary().small().child("Not installed"),
                ProviderAuthState::Unknown => {
                    if can_launch {
                        Tag::secondary().small().child("Installed")
                    } else {
                        Tag::secondary().small().child("Not checked")
                    }
                }
            }
        };

        let body_text = if !probe.installed() {
            provider.install_hint().to_string()
        } else if adapter_missing {
            provider.adapter_missing_hint().to_string()
        } else if signed_out {
            format!(
                "Sign in via `{}` in Terminal, then click Check again.",
                provider.login_command_display()
            )
        } else {
            provider.description().to_string()
        };

        let meta_line = probe.acp_command.as_ref().map(|cmd| {
            let mut parts = vec![format!("ACP: {}", cmd.display)];
            if let Some(detail) = probe.detail.as_deref().filter(|d| !d.is_empty()) {
                parts.push(detail.to_string());
            }
            parts.join(" · ")
        });

        let discovered_models = self
            .provider_models
            .get(&provider)
            .cloned()
            .unwrap_or_default();
        let hidden_ids = self.backend.app.hidden_subscription_models(provider);
        let total_models = discovered_models.len();
        let visible_models = discovered_models
            .iter()
            .filter(|m| !hidden_ids.iter().any(|h| h == &m.id))
            .count();
        let has_hidden = total_models > 0 && visible_models < total_models;
        let models_expanded = self.expanded_provider_models.contains(&provider);

        v_flex()
            .p_3()
            .gap_2()
            .rounded(px(10.0))
            .bg(p.panel)
            .border_1()
            .border_color(if enabled {
                p.accent.opacity(0.6)
            } else {
                p.line
            })
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child(provider.label()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(provider.account_label()),
                                    )
                                    .child(status_tag)
                                    .when(enabled, |row| {
                                        row.child(Tag::primary().small().child("In Chat"))
                                    }),
                            )
                            .child(div().text_xs().text_color(p.muted).child(body_text))
                            .when_some(meta_line, |col, line| {
                                col.child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(p.muted.opacity(0.85))
                                        .child(line),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1p5()
                            .items_center()
                            .when(signed_out || (can_launch && !signed_in), |row| {
                                row.child(
                                    Button::new((id_prefix, ix * 10 + 1))
                                        .ghost()
                                        .small()
                                        .disabled(checking)
                                        .label(if checking {
                                            "Checking…"
                                        } else {
                                            "Check again"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.refresh_subscription_provider(provider, cx);
                                        })),
                                )
                            })
                            .when(cli_installed, |row| {
                                let login_cmd = provider.login_command_display();
                                row.child(
                                    Button::new((id_prefix, ix * 10 + 2))
                                        .small()
                                        .when(signed_out, |b| b.primary())
                                        .label(if signed_in {
                                            "Switch account…"
                                        } else {
                                            "Log in…"
                                        })
                                        .tooltip(format!(
                                            "Open Terminal and run `{login_cmd}`"
                                        ))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.launch_provider_login(provider, cx);
                                        })),
                                )
                            })
                            .child(if enabled {
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        Button::new((id_prefix, ix * 10 + 3))
                                            .small()
                                            .when(!signed_out && can_launch, |b| b.primary())
                                            .disabled(!can_launch)
                                            .label("Use in Chat")
                                            .on_click(move |_, _, cx| {
                                                open_chat_subscription(provider, cx);
                                            }),
                                    )
                                    .child(
                                        Button::new((id_prefix, ix * 10 + 4))
                                            .ghost()
                                            .small()
                                            .label("Remove")
                                            .tooltip(
                                                "Remove this subscription harness from the Chat picker",
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.toggle_subscription_provider(
                                                    provider, false, cx,
                                                );
                                            })),
                                    )
                                    .into_any_element()
                            } else {
                                Button::new((id_prefix, ix * 10 + 5))
                                    .small()
                                    .when(!signed_out && can_launch, |b| b.primary())
                                    .disabled(!can_launch)
                                    .label("Add to Chat")
                                    .tooltip(if can_launch {
                                        "Add this subscription harness to the Chat model picker"
                                    } else {
                                        "Install the CLI and ACP adapter first"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_subscription_provider(provider, true, cx);
                                    }))
                                    .into_any_element()
                            }),
                    ),
            )
            // Per-model visibility filter for enabled harnesses
            .when(enabled, |card| {
                let summary_label = if total_models == 0 {
                    if checking {
                        "Loading available models…".to_string()
                    } else {
                        "Models in Chat".to_string()
                    }
                } else if has_hidden {
                    format!("Models in Chat · {visible_models} of {total_models} shown")
                } else {
                    format!("Models in Chat · all {total_models} shown")
                };

                card.child(
                    v_flex()
                        .pt_2()
                        .gap_1p5()
                        .border_t_1()
                        .border_color(p.line)
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .id((id_prefix, ix * 10 + 6))
                                        .cursor_pointer()
                                        .gap_1p5()
                                        .items_center()
                                        .rounded(px(4.0))
                                        .px_1()
                                        .py_0p5()
                                        .hover(|s| s.bg(p.hover))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if !this.expanded_provider_models.remove(&provider) {
                                                this.expanded_provider_models.insert(provider);
                                                if this
                                                    .provider_models
                                                    .get(&provider)
                                                    .is_none_or(Vec::is_empty)
                                                {
                                                    this.refresh_subscription_provider(
                                                        provider, cx,
                                                    );
                                                }
                                            }
                                            cx.notify();
                                        }))
                                        .child(
                                            Icon::new(if models_expanded {
                                                IconName::ChevronDown
                                            } else {
                                                IconName::ChevronRight
                                            })
                                            .size(px(12.0))
                                            .text_color(p.muted),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(p.text)
                                                .child(summary_label),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .when(has_hidden, |row| {
                                            row.child(
                                                Button::new((id_prefix, ix * 10 + 7))
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Show all")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        if let Err(e) = this
                                                            .backend
                                                            .app
                                                            .show_all_subscription_models(provider)
                                                        {
                                                            this.set_notice(
                                                                format!("{e:#}"),
                                                                true,
                                                                cx,
                                                            );
                                                        } else {
                                                            cx.notify();
                                                        }
                                                    })),
                                            )
                                        })
                                        .when(models_expanded, |row| {
                                            row.child(
                                                Button::new((id_prefix, ix * 10 + 8))
                                                    .ghost()
                                                    .xsmall()
                                                    .disabled(checking)
                                                    .label(if checking {
                                                        "Checking…"
                                                    } else {
                                                        "Refresh list"
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.refresh_subscription_provider(
                                                            provider, cx,
                                                        );
                                                    })),
                                            )
                                        }),
                                ),
                        )
                        .when(models_expanded, |sec| {
                            if discovered_models.is_empty() {
                                sec.child(
                                    div()
                                        .px_2()
                                        .py_1p5()
                                        .rounded(px(6.0))
                                        .bg(p.surface_subtle)
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(if checking {
                                            format!(
                                                "Checking {} for available models…",
                                                provider.label()
                                            )
                                        } else if signed_out {
                                            format!(
                                                "Sign in to {} first to list and filter its models.",
                                                provider.label()
                                            )
                                        } else {
                                            format!(
                                                "No model list reported by {} yet — click Refresh list or start a {} chat once to populate it.",
                                                provider.label(),
                                                provider.label()
                                            )
                                        }),
                                )
                            } else {
                                sec.child(
                                    v_flex()
                                        .p_2()
                                        .gap_1()
                                        .rounded(px(8.0))
                                        .bg(p.surface_subtle)
                                        .border_1()
                                        .border_color(p.line)
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(p.muted)
                                                .child("Uncheck models you don't want shown in the main Chat model picker:"),
                                        )
                                        .children(discovered_models.iter().enumerate().map(
                                            |(mi, model)| {
                                                let mid = model.id.clone();
                                                let is_shown =
                                                    !hidden_ids.iter().any(|h| h == &model.id);
                                                let label = if model.name.is_empty() {
                                                    model.id.clone()
                                                } else {
                                                    model.name.clone()
                                                };
                                                let show_id = !model.name.is_empty()
                                                    && model.name != model.id;
                                                h_flex()
                                                    .gap_2()
                                                    .items_center()
                                                    .justify_between()
                                                    .py_0p5()
                                                    .child(
                                                        Checkbox::new((
                                                            id_prefix,
                                                            1000 + ix * 100 + mi,
                                                        ))
                                                        .checked(is_shown)
                                                        .label(label)
                                                        .on_click(cx.listener(
                                                            move |this, checked: &bool, _, cx| {
                                                                if let Err(e) = this
                                                                    .backend
                                                                    .app
                                                                    .set_subscription_model_visible(
                                                                        provider,
                                                                        &mid,
                                                                        *checked,
                                                                    )
                                                                {
                                                                    this.set_notice(
                                                                        format!("{e:#}"),
                                                                        true,
                                                                        cx,
                                                                    );
                                                                } else {
                                                                    cx.notify();
                                                                }
                                                            },
                                                        )),
                                                    )
                                                    .when(show_id, |row| {
                                                        row.child(
                                                            div()
                                                                .text_size(px(10.5))
                                                                .font_family("Menlo")
                                                                .text_color(p.muted)
                                                                .truncate()
                                                                .child(model.id.clone()),
                                                        )
                                                    })
                                            },
                                        )),
                                )
                            }
                        }),
                )
            })
            .when(probe.local_server_configured, |card| {
                card.child(
                    div()
                        .pt_1p5()
                        .border_t_1()
                        .border_color(p.line)
                        .text_size(px(11.0))
                        .text_color(p.muted)
                        .child(
                            "Note: This tool's global config also points at your local Superviser server (Server → Connect). Subscription sessions in Chat override local server settings to use your cloud account.",
                        ),
                )
            })
            .into_any_element()
    }

    fn render_hf_token_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let hf_token_set = self.connect_info.hf_token_set;

        v_flex()
            .p_3()
            .gap_2()
            .rounded(px(10.0))
            .bg(p.panel)
            .border_1()
            .border_color(p.line)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Hugging Face token (optional, for gated models)"),
                    )
                    .child(
                        Tag::secondary()
                            .small()
                            .child(if hf_token_set { "Saved in Keychain" } else { "Not set" }),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.hf_token_input)))
                    .child(
                        Button::new("save-hf-token")
                            .primary()
                            .small()
                            .label("Save")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_hf_token(window, cx);
                            })),
                    )
                    .when(hf_token_set, |row| {
                        row.child(
                            Button::new("clear-hf-token")
                                .small()
                                .label("Clear")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_hf_token(cx);
                                })),
                        )
                    }),
            )
    }
}

fn is_mmproj_companion_path(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    file.starts_with("mmproj")
}

fn is_engram_companion_path(path: &str) -> bool {
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let file = lower.rsplit('/').next().unwrap_or(&lower);
    !file.starts_with("mmproj")
        && (lower.split('/').any(|seg| seg == "engram")
            || lower.contains("-engram-")
            || lower.contains("_engram_")
            || file.starts_with("engram")
            || lower.contains("engram"))
}
