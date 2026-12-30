//! Settings → Models master–detail hub inspired by Unsloth Desktop's compact split layout:
//! - Unified top toolbar (`On this Mac` | `Discover` | `Cloud`) + live filter / Hugging Face search
//! - Compact scannable left rail with monograms, status indicators, and sizes
//! - Spacious right inspector with primary action bar, side-by-side GGUF / MLX / Splash format
//!   comparison (downloaded/running promoted to the top), Add-ons, and Engine & Storage settings.

use super::*;

impl SettingsWindow {
    pub(super) fn render_models_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let is_chat_mode = self.backend.app.mode() == AppMode::Chat;
        let hw = &self.backend.app.hardware;
        let installed = self.backend.app.installed();
        let loaded = self.backend.app.models();
        let enabled_providers = self.backend.app.enabled_subscription_providers();
        let active_view = if !is_chat_mode && self.models_view == ModelsView::Cloud {
            ModelsView::Available
        } else {
            self.models_view
        };

        let (all_groups, picks) = if active_view == ModelsView::Cloud {
            (Vec::new(), Vec::new())
        } else {
            let all_offers = self.backend.app.catalog_offers();
            let all_groups = Catalog::group_offers(&all_offers);
            let mut picks = if active_view == ModelsView::Discover {
                Catalog::picks(&all_offers, hw.total_memory)
            } else {
                Vec::new()
            };
            if !picks.is_empty() {
                let primary_names: HashSet<String> = picks
                    .iter()
                    .filter(|pk| pk.role != Role::Mlx)
                    .map(|pk| pk.offer.model.name.to_ascii_lowercase())
                    .collect();
                picks.retain(|pk| {
                    pk.role != Role::Mlx
                        || !primary_names.contains(&pk.offer.model.name.to_ascii_lowercase())
                });
            }
            (all_groups, picks)
        };

        let query = self.search_input.read(cx).value().trim().to_string();
        let query_lower = query.to_ascii_lowercase();
        let available_count = installed.len()
            + if is_chat_mode {
                enabled_providers.len()
            } else {
                0
            };

        v_flex()
            .size_full()
            .min_h_0()
            .bg(p.bg)
            .child(self.render_models_toolbar(
                active_view,
                is_chat_mode,
                available_count,
                enabled_providers.len(),
                p,
                cx,
            ))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(match active_view {
                        ModelsView::Available => self
                            .render_available_split(
                                &installed,
                                &loaded,
                                &all_groups,
                                &enabled_providers,
                                is_chat_mode,
                                &query_lower,
                                is_dark,
                                p,
                                cx,
                            )
                            .into_any_element(),
                        ModelsView::Discover => self
                            .render_discover_split(
                                &picks,
                                &all_groups,
                                &installed,
                                &loaded,
                                &query,
                                &query_lower,
                                p,
                                cx,
                            )
                            .into_any_element(),
                        ModelsView::Cloud => self
                            .render_cloud_split(&enabled_providers, is_dark, p, cx)
                            .into_any_element(),
                    }),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_models_toolbar(
        &self,
        active_view: ModelsView,
        is_chat_mode: bool,
        available_count: usize,
        cloud_count: usize,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected_idx = match active_view {
            ModelsView::Available => 0,
            ModelsView::Discover => 1,
            ModelsView::Cloud => 2,
        };
        let available_label = if available_count > 0 {
            format!("Available ({available_count})")
        } else {
            "Available".into()
        };
        let cloud_label = if cloud_count > 0 {
            format!("Cloud ({cloud_count})")
        } else {
            "Cloud".into()
        };
        let show_search = active_view != ModelsView::Cloud;
        let query_empty = self.search_input.read(cx).value().trim().is_empty();

        h_flex()
            .flex_shrink_0()
            .w_full()
            .px_4()
            .py_2()
            .gap_3()
            .items_center()
            .bg(p.bg)
            .border_b_1()
            .border_color(p.line.opacity(0.8))
            .child(
                TabBar::new("models-view-switcher")
                    .segmented()
                    .selected_index(selected_idx)
                    .on_click(cx.listener(|this, ix, _, cx| {
                        let next = match *ix {
                            0 => ModelsView::Available,
                            1 => ModelsView::Discover,
                            _ => ModelsView::Cloud,
                        };
                        this.models_view = next;
                        this.models_show_engine = false;
                        this.models_list_scroll
                            .set_offset(gpui_kit::point(px(0.0), px(0.0)));
                        this.models_detail_scroll
                            .set_offset(gpui_kit::point(px(0.0), px(0.0)));
                        if next == ModelsView::Cloud {
                            this.refresh_subscription_providers(cx);
                        }
                        cx.notify();
                    }))
                    .child(Tab::new().label(available_label))
                    .child(Tab::new().label("Discover"))
                    .when(is_chat_mode, |tabs| {
                        tabs.child(Tab::new().label(cloud_label))
                    }),
            )
            .child(div().flex_1().min_w(px(12.0)))
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_2()
                    .items_center()
                    .when(show_search, |row| {
                        let input_width = if active_view == ModelsView::Discover {
                            px(280.0)
                        } else {
                            px(240.0)
                        };
                        row.child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    div()
                                        .w(input_width)
                                        .min_w(px(140.0))
                                        .child(Input::new(&self.search_input).small()),
                                )
                                .when(active_view == ModelsView::Discover, |search_row| {
                                    search_row.child(
                                        Button::new("models-hf-search-btn")
                                            .small()
                                            .disabled(self.searching || query_empty)
                                            .icon(IconName::Search)
                                            .label(if self.searching {
                                                "Searching…"
                                            } else {
                                                "Hugging Face"
                                            })
                                            .tooltip("Search Hugging Face Hub (or press Enter)")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.models_show_engine = false;
                                                this.run_hf_search(cx);
                                            })),
                                    )
                                }),
                        )
                    })
                    .child(
                        Button::new("models-toggle-engine")
                            .small()
                            .when(self.models_show_engine, |b| b.primary())
                            .when(!self.models_show_engine, |b| b.ghost())
                            .icon(IconName::Settings)
                            .label("Engine & Roles")
                            .tooltip("Agent role defaults (Code / Review / Plan), runtimes, saved conversations, auto-unload, and KV cache")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.models_show_engine = !this.models_show_engine;
                                this.models_detail_scroll
                                    .set_offset(gpui_kit::point(px(0.0), px(0.0)));
                                cx.notify();
                            })),
                    ),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_available_split(
        &self,
        installed: &[installed::InstalledModel],
        loaded: &[superviser_backend::LoadedModel],
        all_groups: &[ModelGroup],
        enabled_providers: &[SubscriptionProvider],
        is_chat_mode: bool,
        query_lower: &str,
        is_dark: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let filtered_local: Vec<&installed::InstalledModel> = installed
            .iter()
            .filter(|m| {
                query_lower.is_empty()
                    || m.model.name.to_ascii_lowercase().contains(query_lower)
                    || m.model.repo.to_ascii_lowercase().contains(query_lower)
                    || m.model.format.label().to_ascii_lowercase().contains(query_lower)
                    || m.source.label().to_ascii_lowercase().contains(query_lower)
            })
            .collect();

        let (active_models, idle_models): (Vec<_>, Vec<_>) =
            filtered_local.into_iter().partition(|m| {
                loaded.iter().any(|l| {
                    l.id == m.id
                        && matches!(l.state, LoadState::Running { .. } | LoadState::Loading { .. })
                })
            });

        let filtered_cloud: Vec<SubscriptionProvider> = if is_chat_mode {
            enabled_providers
                .iter()
                .copied()
                .filter(|&pr| {
                    if query_lower.is_empty() {
                        return true;
                    }
                    let model_match = self.provider_models.get(&pr).is_some_and(|list| {
                        list.iter().any(|m| {
                            m.name.to_ascii_lowercase().contains(query_lower)
                                || m.id.to_ascii_lowercase().contains(query_lower)
                        })
                    });
                    pr.label().to_ascii_lowercase().contains(query_lower)
                        || pr.account_label().to_ascii_lowercase().contains(query_lower)
                        || "cloud".contains(query_lower)
                        || model_match
                })
                .collect()
        } else {
            Vec::new()
        };

        let resolved_selection: Option<AvailableSelection> = self
            .models_selected_available
            .as_ref()
            .and_then(|sel| match sel {
                AvailableSelection::Local(id) if installed.iter().any(|m| m.id == *id) => {
                    Some(AvailableSelection::Local(id.clone()))
                }
                AvailableSelection::Cloud(pr)
                    if is_chat_mode && enabled_providers.contains(pr) =>
                {
                    Some(AvailableSelection::Cloud(*pr))
                }
                _ => None,
            })
            .or_else(|| {
                active_models
                    .first()
                    .map(|m| AvailableSelection::Local(m.id.clone()))
            })
            .or_else(|| {
                idle_models
                    .first()
                    .map(|m| AvailableSelection::Local(m.id.clone()))
            })
            .or_else(|| filtered_cloud.first().copied().map(AvailableSelection::Cloud))
            .or_else(|| {
                installed
                    .first()
                    .map(|m| AvailableSelection::Local(m.id.clone()))
            })
            .or_else(|| {
                if is_chat_mode {
                    enabled_providers
                        .first()
                        .copied()
                        .map(AvailableSelection::Cloud)
                } else {
                    None
                }
            });

        let total_shown = active_models.len() + idle_models.len() + filtered_cloud.len();
        let has_any_configured =
            !installed.is_empty() || (is_chat_mode && !enabled_providers.is_empty());

        let left_rail = v_flex()
            .w(px(280.0))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .bg(p.bg)
            .border_r_1()
            .border_color(p.line.opacity(0.8))
            .child(
                h_flex()
                    .flex_shrink_0()
                    .px_3()
                    .py_2()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.muted)
                            .child(format!("AVAILABLE ({total_shown})")),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                Button::new("local-rail-rescan")
                                    .ghost()
                                    .xsmall()
                                    .disabled(self.rescanning)
                                    .label(if self.rescanning { "Scanning…" } else { "Rescan" })
                                    .tooltip("Rescan local models from Agent Superviser, HF cache, LM Studio, Ollama, and oMLX")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.trigger_rescan(cx);
                                    })),
                            )
                            .child(
                                Button::new("local-rail-add")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .tooltip("Browse Discover to add local models")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.models_view = ModelsView::Discover;
                                        this.models_show_engine = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .relative()
                    .child(
                        div()
                            .id("models-local-list")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.models_list_scroll)
                            .child(
                                v_flex()
                                    .w_full()
                                    .px_2()
                                    .pb_3()
                                    .gap_0p5()
                                    .when(!active_models.is_empty(), |col| {
                                        col.child(section_eyebrow("ACTIVE", p))
                                            .children(active_models.iter().enumerate().map(
                                                |(i, m)| {
                                                    let is_sel = !self.models_show_engine
                                                        && matches!(
                                                            &resolved_selection,
                                                            Some(AvailableSelection::Local(id)) if id == &m.id
                                                        );
                                                    self.render_local_rail_row(
                                                        "local-act-row",
                                                        i,
                                                        m,
                                                        loaded,
                                                        is_sel,
                                                        p,
                                                        cx,
                                                    )
                                                },
                                            ))
                                    })
                                    .when(!idle_models.is_empty(), |col| {
                                        col.when(
                                            !active_models.is_empty() || !filtered_cloud.is_empty(),
                                            |c| c.child(section_eyebrow("ON THIS MAC", p)),
                                        )
                                        .children(idle_models.iter().enumerate().map(|(i, m)| {
                                            let is_sel = !self.models_show_engine
                                                && matches!(
                                                    &resolved_selection,
                                                    Some(AvailableSelection::Local(id)) if id == &m.id
                                                );
                                            self.render_local_rail_row(
                                                "local-row",
                                                i,
                                                m,
                                                loaded,
                                                is_sel,
                                                p,
                                                cx,
                                            )
                                        }))
                                    })
                                    .when(!filtered_cloud.is_empty(), |col| {
                                        col.child(
                                            h_flex()
                                                .px_2()
                                                .pt_2p5()
                                                .pb_1()
                                                .justify_between()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_size(px(10.0))
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .text_color(p.muted.opacity(0.85))
                                                        .child("CLOUD SUBSCRIPTIONS"),
                                                )
                                                .child(
                                                    Button::new("avail-manage-cloud")
                                                        .ghost()
                                                        .xsmall()
                                                        .label("Manage")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.models_view = ModelsView::Cloud;
                                                            this.models_show_engine = false;
                                                            this.refresh_subscription_providers(cx);
                                                            cx.notify();
                                                        })),
                                                ),
                                        )
                                        .children(
                                            filtered_cloud.iter().enumerate().map(|(i, &pr)| {
                                                let is_sel = !self.models_show_engine
                                                    && matches!(
                                                        &resolved_selection,
                                                        Some(AvailableSelection::Cloud(sel_pr)) if *sel_pr == pr
                                                    );
                                                self.render_cloud_rail_row(
                                                    "avail-cloud-row",
                                                    i,
                                                    pr,
                                                    true,
                                                    is_sel,
                                                    true,
                                                    is_dark,
                                                    p,
                                                    cx,
                                                )
                                            }),
                                        )
                                    })
                                    .when(total_shown == 0, |col| {
                                        col.child(
                                            v_flex()
                                                .px_3()
                                                .py_6()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .text_center()
                                                        .child(if !has_any_configured {
                                                            "No local or cloud models configured yet."
                                                        } else {
                                                            "No available models match your filter."
                                                        }),
                                                )
                                                .when(!has_any_configured, |box_| {
                                                    box_.child(
                                                        Button::new("local-empty-discover")
                                                            .primary()
                                                            .small()
                                                            .label("Browse Discover")
                                                            .on_click(cx.listener(|this, _, _, cx| {
                                                                this.models_view = ModelsView::Discover;
                                                                this.models_show_engine = false;
                                                                cx.notify();
                                                            })),
                                                    )
                                                }),
                                        )
                                    }),
                            ),
                    )
                    .vertical_scrollbar(&self.models_list_scroll),
            );

        let right_pane = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .relative()
            .child(
                div()
                    .id("models-local-detail")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.models_detail_scroll)
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(px(820.0))
                            .mx_auto()
                            .p_5()
                            .gap_4()
                            .child(if self.models_show_engine {
                                self.render_engine_settings_panel(p, cx).into_any_element()
                            } else {
                                match resolved_selection {
                                    Some(AvailableSelection::Local(id)) => {
                                        if let Some(model) =
                                            installed.iter().find(|m| m.id == id)
                                        {
                                            self.render_local_model_detail(
                                                model,
                                                installed,
                                                loaded,
                                                all_groups,
                                                p,
                                                cx,
                                            )
                                            .into_any_element()
                                        } else {
                                            self.render_empty_local_detail(p, cx).into_any_element()
                                        }
                                    }
                                    Some(AvailableSelection::Cloud(provider)) => self
                                        .render_cloud_provider_detail(
                                            provider,
                                            enabled_providers.contains(&provider),
                                            "avail-sub",
                                            is_dark,
                                            p,
                                            cx,
                                        )
                                        .into_any_element(),
                                    None => self.render_empty_local_detail(p, cx).into_any_element(),
                                }
                            }),
                    ),
            )
            .vertical_scrollbar(&self.models_detail_scroll);

        h_flex()
            .size_full()
            .min_h_0()
            .child(left_rail)
            .child(right_pane)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_local_rail_row(
        &self,
        id_prefix: &'static str,
        idx: usize,
        m: &installed::InstalledModel,
        loaded: &[superviser_backend::LoadedModel],
        selected: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let mid = m.id.clone();
        let loaded_entry = loaded.iter().find(|l| l.id == m.id);
        let (status_dot, right_meta, right_color) = match loaded_entry.map(|l| &l.state) {
            Some(LoadState::Running { context }) => {
                (Some(p.good), format_context(*context), p.good)
            }
            Some(LoadState::Loading { progress, .. }) => {
                let pct = progress
                    .map(|f| format!("{:.0}%", f * 100.0))
                    .unwrap_or_else(|| "…".into());
                (Some(p.accent), pct, p.accent)
            }
            Some(LoadState::Failed { .. }) => (Some(p.bad), "Failed".into(), p.bad),
            None => (None, gib(m.model.total_download_size()), p.muted),
        };
        let subline = if m.source == Source::App {
            format!("{} · {}", m.model.format.label(), m.model.quant.label)
        } else {
            format!("{} · {}", m.model.format.label(), m.source.label())
        };

        h_flex()
            .id((id_prefix, idx))
            .w_full()
            .px_2p5()
            .py_2()
            .gap_2()
            .items_center()
            .rounded(crate::design::radius::MD)
            .cursor_pointer()
            .bg(if selected {
                p.selected
            } else {
                hsla(0.0, 0.0, 0.0, 0.0)
            })
            .hover(|s| s.bg(if selected { p.selected } else { p.hover }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.models_selected_available = Some(AvailableSelection::Local(mid.clone()));
                this.models_show_engine = false;
                this.confirm_delete_model = None;
                this.confirm_remove_addon = None;
                this.models_detail_scroll
                    .set_offset(gpui_kit::point(px(0.0), px(0.0)));
                cx.notify();
            }))
            .child(render_model_avatar(&m.model.name, m.model.format, status_dot, p))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.5))
                                    .font_weight(if selected {
                                        gpui_kit::FontWeight::SEMIBOLD
                                    } else {
                                        gpui_kit::FontWeight::MEDIUM
                                    })
                                    .text_color(p.text)
                                    .truncate()
                                    .child(m.model.name.clone()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(11.0))
                                    .text_color(right_color)
                                    .child(right_meta),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .truncate()
                            .child(subline),
                    ),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_local_model_detail(
        &self,
        m: &installed::InstalledModel,
        installed: &[installed::InstalledModel],
        loaded: &[superviser_backend::LoadedModel],
        all_groups: &[ModelGroup],
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mid = m.id.clone();
        let mname = m.model.name.clone();
        let loaded_entry = loaded.iter().find(|l| l.id == m.id);
        let is_loaded = loaded_entry.is_some_and(|l| {
            matches!(l.state, LoadState::Loading { .. } | LoadState::Running { .. })
        });
        let fit = self.backend.app.fit_for_model_id(&m.id, &m.model);
        let fits = fit.is_some();
        let run_cfg = self.backend.app.model_run_config(&m.id);
        let removable = m.source == Source::App;
        let can_manage_addons =
            removable && !m.model.format.is_mlx() && !m.model.repo.is_empty();
        let companions = self
            .installed_companions
            .get(&m.id)
            .cloned()
            .unwrap_or_default();
        let addons_loading = self.loading_addons.contains(&m.id);
        let addons_result = self.fetched_addons.get(&m.id).cloned();
        let confirming_del = self.confirm_delete_model.as_deref() == Some(m.id.as_str());
        let reveal_path = m.entry_path().unwrap_or_else(|| m.dir.clone());

        let status_dot = match loaded_entry.map(|l| &l.state) {
            Some(LoadState::Running { .. }) => Some(p.good),
            Some(LoadState::Loading { .. }) => Some(p.accent),
            Some(LoadState::Failed { .. }) => Some(p.bad),
            None => None,
        };
        let running_context = match loaded_entry.map(|l| &l.state) {
            Some(LoadState::Running { context }) => Some(*context),
            _ => None,
        };
        let reload_context = running_context.and_then(|cur| {
            let next = fit.as_ref()?.context;
            (next != cur).then_some(next)
        });
        let model_hw = self.backend.app.model_hardware();
        let reserve_gb = self.backend.app.effective_reserved_ram_gb();
        let failed_error: Option<String> = match loaded_entry.map(|l| &l.state) {
            Some(LoadState::Failed { error }) => Some(error.clone()),
            _ => None,
        };
        let (status_text, status_color) = match loaded_entry.map(|l| &l.state) {
            Some(LoadState::Running { context }) => (
                format!(
                    "Running · {} context{}",
                    format_context(*context),
                    if loaded_entry.is_some_and(|l| l.kv_in_ram) {
                        " · KV in RAM"
                    } else {
                        ""
                    }
                ),
                p.good,
            ),
            Some(LoadState::Loading { progress, stage }) => {
                let text = match (stage, progress) {
                    (Some(st), Some(f)) => format!("{st} ({:.0}%)", f * 100.0),
                    (Some(st), None) => st.clone(),
                    (None, Some(f)) => format!("Loading… {:.0}%", f * 100.0),
                    (None, None) => "Loading…".into(),
                };
                (text, p.accent)
            }
            Some(LoadState::Failed { .. }) => ("Failed to load".into(), p.bad),
            None if fits => ("On this Mac · Ready to load".into(), p.muted),
            None => (
                format!(
                    "Exceeds {} AI budget ({} GB reserved for other apps)",
                    gib(model_hw.model_budget),
                    reserve_gb
                ),
                p.warn,
            ),
        };

        let catalog_group = all_groups.iter().find(|g| {
            g.name.eq_ignore_ascii_case(&m.model.name)
                || (!m.model.repo.is_empty()
                    && g.variants
                        .iter()
                        .any(|v| v.model.repo.eq_ignore_ascii_case(&m.model.repo)))
                || installed::normalized_model_name(&g.name)
                    == installed::normalized_model_name(&m.model.name)
        });
        let other_formats: Vec<ModelFormat> = catalog_group
            .map(|g| {
                g.variants
                    .iter()
                    .map(|v| v.model.format)
                    .filter(|&f| f != m.model.format)
                    .collect()
            })
            .unwrap_or_default();
        let moeshift_reuse_target: Option<CatalogModel> = if moeshift::is_supported_platform() {
            all_groups
                .iter()
                .flat_map(|g| g.variants.iter().map(|v| &v.model))
                .find(|v| {
                    v.format.is_moeshift()
                        && find_installed_variant(v, installed).is_none()
                        && installed::find_reusable_local_gguf(v, std::slice::from_ref(m))
                            .is_some()
                })
                .cloned()
        } else {
            None
        };

        v_flex()
            .gap_4()
            // Hero header
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(render_model_avatar_lg(&m.model.name, m.model.format, status_dot, p))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .truncate()
                                    .child(m.model.name.clone()),
                            )
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .items_center()
                                    .child(crate::learn::format_badge(
                                        "detail-local-fmt",
                                        m.model.format,
                                        p,
                                    ))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(if m.model.repo.is_empty() {
                                                m.source.label().to_string()
                                            } else {
                                                format!("{} · {}", m.model.repo, m.source.label())
                                            }),
                                    ),
                            ),
                    ),
            )
            // Compact metadata strip
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1p5()
                    .items_center()
                    .child(Tag::secondary().small().child(m.model.quant.label.clone()))
                    .child(
                        Tag::secondary()
                            .small()
                            .child(format!("{} on disk", gib(m.model.total_download_size()))),
                    )
                    .when_some(fit.as_ref(), |row, f| {
                        let has_discrete_gpu = self.backend.app.model_hardware().has_discrete_gpu();
                        let mem_label = if f.ram_offload_bytes > 0 {
                            format!("~{} VRAM + {} RAM", gib(f.required), gib(f.ram_offload_bytes))
                        } else if f.ssd_offload_bytes > 0 {
                            format!("~{} RAM + {} SSD", gib(f.required), gib(f.ssd_offload_bytes))
                        } else if has_discrete_gpu {
                            format!("~{} VRAM", gib(f.required))
                        } else {
                            format!("~{} RAM", gib(f.required))
                        };
                        row.child(
                            Tag::secondary()
                                .small()
                                .child(format!("{} context", format_context(f.context))),
                        )
                        .child(Tag::secondary().small().child(mem_label))
                        .when(f.ram_offload_bytes > 0, |r| {
                            r.child(Tag::warning().small().child("Hybrid VRAM+RAM · slower"))
                        })
                        .when(f.ssd_offload_bytes > 0, |r| {
                            r.child(Tag::warning().small().child("SSD expert streaming"))
                        })
                    })
                    .when_some(
                        self.backend
                            .app
                            .model_perf_stats(&m.id)
                            .and_then(|s| s.compact_picker_summary()),
                        |row, perf| row.child(Tag::secondary().small().child(perf)),
                    )
                    .when(m.model.format.is_splash(), |row| {
                        row.child(Tag::secondary().small().child("DFlash 2"))
                    })
                    .when(companions.mmproj.is_some() || m.model.basalt_has_vision, |row| {
                        row.child(Tag::success().small().child("Vision"))
                    })
                    .when_some(companions.engram.as_ref(), |row, engram| {
                        let lbl = engram
                            .label
                            .as_deref()
                            .map(|l| format!("{l} Engram"))
                            .unwrap_or_else(|| "Upgraded Engram".into());
                        row.child(Tag::success().small().child(lbl))
                    }),
            )
            // Reduced-speed explanation when hybrid VRAM + host RAM expert offloading is active
            .when_some(
                fit.as_ref().filter(|f| f.ram_offload_bytes > 0),
                |col, f| {
                    col.child(
                        v_flex()
                            .px_3()
                            .py_2()
                            .gap_0p5()
                            .rounded(px(8.0))
                            .bg(p.warn.opacity(0.10))
                            .border_1()
                            .border_color(p.warn.opacity(0.4))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.warn)
                                    .child("Hybrid VRAM + RAM offloading — reduced speed"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .child(format!(
                                        "Attention, KV cache, and hot layers stay in GPU VRAM (~{}), while ~{} of overflow MoE experts run from system RAM. Because host RAM has ~10× lower bandwidth than VRAM, both token decode (tok/s) and prompt prefill will be noticeably slower than an all-VRAM model.",
                                        gib(f.required),
                                        gib(f.ram_offload_bytes)
                                    )),
                            ),
                    )
                },
            )
            // Unsloth-inspired primary action bar
            .child(
                h_flex()
                    .px_3()
                    .py_2p5()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(if failed_error.is_some() {
                        p.bad.opacity(0.45)
                    } else if is_loaded {
                        p.good.opacity(0.45)
                    } else {
                        p.line
                    })
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .when_some(status_dot, |row, dot| {
                                row.child(
                                    div()
                                        .w(px(7.0))
                                        .h(px(7.0))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(dot),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(status_color)
                                    .truncate()
                                    .child(status_text),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Button::new("detail-local-reveal")
                                    .ghost()
                                    .small()
                                    .icon(IconName::FolderOpen)
                                    .tooltip("Reveal model files in Finder")
                                    .on_click(move |_, _, _| {
                                        crate::windows::reveal_in_file_manager(&reveal_path);
                                    }),
                            )
                            .when(removable && !confirming_del, |row| {
                                let mid_d = mid.clone();
                                row.child(
                                    Button::new("detail-local-del")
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
                            .when_some(reload_context, |row, next_ctx| {
                                let mid_r = mid.clone();
                                let next_lbl = format_context(next_ctx);
                                row.child(
                                    Button::new("detail-local-reload-ctx")
                                        .primary()
                                        .small()
                                        .label(format!("Reload ({next_lbl})"))
                                        .tooltip(format!(
                                            "Reload this model at {next_lbl} context to match your current memory reserve"
                                        ))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.dispatch_load(
                                                mid_r.clone(),
                                                vec![mid_r.clone()],
                                                cx,
                                            );
                                        })),
                                )
                            })
                            .child(if is_loaded {
                                let mid_u = mid.clone();
                                Button::new("detail-local-unload")
                                    .small()
                                    .label("Unload")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.dispatch_unload(Some(mid_u.clone()), cx);
                                    }))
                            } else {
                                let mid_l = mid.clone();
                                let mname_l = mname.clone();
                                Button::new("detail-local-load")
                                    .primary()
                                    .small()
                                    .disabled(!fits)
                                    .label(if fits { "Load" } else { "Too large" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.request_load_model(mid_l.clone(), mname_l.clone(), cx);
                                    }))
                            }),
                    ),
            )
            // Wrapped failed load error callout with Copy and Open logs
            .when_some(failed_error, |col, err| {
                let (primary_text, log_path) = split_notice_log_path(&err);
                let has_log = log_path.is_some();
                let log_path_for_btn = log_path.clone();
                let copy_key = format!("model-load-err-{mid}");
                let copied = self.copied_field.as_deref() == Some(copy_key.as_str());
                let err_copy = err.clone();
                col.child(
                    v_flex()
                        .p_3()
                        .gap_2()
                        .rounded(px(8.0))
                        .bg(p.bad.opacity(0.10))
                        .border_1()
                        .border_color(p.bad.opacity(0.4))
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.bad)
                                        .child("Model load failed"),
                                )
                                .child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .gap_1()
                                        .items_center()
                                        .when(has_log, |row| {
                                            row.child(
                                                Button::new("detail-err-open-logs")
                                                    .ghost()
                                                    .xsmall()
                                                    .icon(IconName::FileText)
                                                    .label("View logs")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.open_logs_tab_for(
                                                                log_path_for_btn.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                        })
                                        .child(
                                            Button::new("detail-err-copy")
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::Copy)
                                                .label(if copied { "Copied" } else { "Copy" })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.copy_text(
                                                        copy_key.clone(),
                                                        err_copy.clone(),
                                                        cx,
                                                    );
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .text_xs()
                                .text_color(p.text)
                                .child(soft_break_long_tokens(&primary_text)),
                        )
                        .when_some(log_path, |card, path| {
                            card.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .px_2()
                                    .py_1p5()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line)
                                    .text_size(px(11.0))
                                    .font_family(crate::design::font::MONO)
                                    .text_color(p.muted)
                                    .child(format!("Log: {}", soft_break_long_tokens(&path))),
                            )
                        }),
                )
            })
            // Inline guidance when model exceeds current Reserve for other apps budget
            .when(!fits, |col| {
                let ms_reuse = moeshift_reuse_target.clone();
                let mid_ms = mid.clone();
                col.child(
                    h_flex()
                        .px_3()
                        .py_2()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .rounded(px(8.0))
                        .bg(p.warn.opacity(0.12))
                        .border_1()
                        .border_color(p.warn.opacity(0.4))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(p.text)
                                .child(if ms_reuse.is_some() {
                                    format!(
                                        "Exceeds {} AI budget in full RAM. Run it in low RAM with MoEShift SSD streaming (reuses this GGUF), or lower \"Reserve for other apps\" (currently {reserve_gb} GB).",
                                        gib(model_hw.model_budget)
                                    )
                                } else {
                                    format!(
                                        "Lower \"Reserve for other apps\" (currently {reserve_gb} GB) or switch to a smaller model that fits within {}.",
                                        gib(model_hw.model_budget)
                                    )
                                }),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_1p5()
                                .items_center()
                                .when_some(ms_reuse, |row, ms_target| {
                                    let mid_ms = mid_ms.clone();
                                    row.child(
                                        Button::new("detail-local-use-moeshift-fit")
                                            .primary()
                                            .small()
                                            .label("Use with MoEShift")
                                            .tooltip("Reuse this downloaded GGUF with MoEShift SSD streaming (no download)")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.enable_moeshift_from_local(
                                                    ms_target.clone(),
                                                    mid_ms.clone(),
                                                    true,
                                                    cx,
                                                );
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("detail-local-browse-smaller")
                                        .small()
                                        .label("Browse smaller models")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.models_view = ModelsView::Discover;
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
            })
            // Inline delete confirmation
            .when(confirming_del, |col| {
                let mid_d = mid.clone();
                col.child(
                    h_flex()
                        .px_3()
                        .py_2()
                        .gap_2()
                        .items_center()
                        .rounded(px(8.0))
                        .bg(p.bad.opacity(0.12))
                        .border_1()
                        .border_color(p.bad.opacity(0.4))
                        .child(
                            div()
                                .flex_1()
                                .text_xs()
                                .child(format!("Delete {mname} from disk? This cannot be undone.")),
                        )
                        .child(
                            Button::new("detail-confirm-del")
                                .danger()
                                .small()
                                .disabled(self.deleting_models.contains(&mid))
                                .label(if self.deleting_models.contains(&mid) {
                                    "Deleting…"
                                } else {
                                    "Delete"
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.delete_model_async(mid_d.clone(), cx);
                                })),
                        )
                        .child(
                            Button::new("detail-cancel-del")
                                .ghost()
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm_delete_model = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            // Other formats available in Discover
            .when(!other_formats.is_empty(), |col| {
                let group_name_key = catalog_group
                    .map(|g| g.name.to_ascii_lowercase())
                    .unwrap_or_else(|| m.model.name.to_ascii_lowercase());
                let other_str: String = other_formats
                    .iter()
                    .map(|f| f.label())
                    .collect::<Vec<_>>()
                    .join(" & ");
                let ms_reuse = moeshift_reuse_target.clone();
                let mid_ms = mid.clone();
                col.child(
                    h_flex()
                        .px_3()
                        .py_2()
                        .gap_3()
                        .items_center()
                        .justify_between()
                        .rounded(px(8.0))
                        .bg(p.surface_subtle)
                        .border_1()
                        .border_color(p.line)
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child(format!(
                                    "Also available in {other_str} format for this Mac."
                                )),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_1p5()
                                .items_center()
                                .when_some(ms_reuse, |row, ms_target| {
                                    let mid_ms = mid_ms.clone();
                                    row.child(
                                        Button::new("detail-use-moeshift")
                                            .small()
                                            .label("Use with MoEShift")
                                            .tooltip("Reuse this downloaded GGUF with MoEShift SSD streaming (no model download)")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.enable_moeshift_from_local(
                                                    ms_target.clone(),
                                                    mid_ms.clone(),
                                                    true,
                                                    cx,
                                                );
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("detail-compare-formats")
                                        .ghost()
                                        .xsmall()
                                        .label("Compare formats →")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.models_view = ModelsView::Discover;
                                            this.models_selected_discover =
                                                Some(DiscoverSelection::Catalog(group_name_key.clone()));
                                            this.models_show_engine = false;
                                            this.models_detail_scroll
                                                .set_offset(gpui_kit::point(px(0.0), px(0.0)));
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
            })
            // Add-ons section (Vision mmproj + Engram PLE)
            .when(can_manage_addons, |col| {
                let mid_fetch = mid.clone();
                let mid_box = mid.clone();
                let mname_box = mname.clone();
                let downloads_map = &self.downloads;
                let any_mmproj_downloading = downloads_map.keys().any(|k| {
                    k.strip_prefix(&format!("{mid_box}#"))
                        .is_some_and(is_mmproj_companion_path)
                });
                let any_engram_downloading = downloads_map.keys().any(|k| {
                    k.strip_prefix(&format!("{mid_box}#"))
                        .is_some_and(is_engram_companion_path)
                });
                let installed_mmproj = companions.mmproj.clone();
                let installed_engram = companions.engram.clone();

                col.child(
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
                                    v_flex()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .child("Add-ons"),
                                        )
                                        .child(div().text_size(px(11.0)).text_color(p.muted).child(
                                            if m.model.format.is_gguf() {
                                                "Optional image vision projector (--mmproj) and higher-precision Engram table (--ple)."
                                            } else if m.model.format.is_moeshift() {
                                                "Optional image vision projector (--mmproj) for this MoEShift model."
                                            } else {
                                                "Optional image vision projector (--mmproj) for this Splash model."
                                            },
                                        )),
                                )
                                .child(
                                    Button::new("detail-check-addons")
                                        .small()
                                        .disabled(addons_loading)
                                        .label(if addons_loading {
                                            "Checking…"
                                        } else if addons_result.is_some() {
                                            "Refresh"
                                        } else {
                                            "Check available"
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.fetch_model_addons(mid_fetch.clone(), cx);
                                        })),
                                ),
                        )
                        .when_some(installed_mmproj.as_ref(), |sec, path| {
                            let mid_rm = mid_box.clone();
                            let addon_key = format!("{mid_box}:mmproj");
                            let confirming = self.confirm_remove_addon.as_deref()
                                == Some(addon_key.as_str());
                            let fname = path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("mmproj.gguf")
                                .to_string();
                            sec.child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .px_2p5()
                                    .py_1p5()
                                    .rounded(px(6.0))
                                    .bg(p.surface_subtle)
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_2()
                                            .items_center()
                                            .child(Tag::success().small().child("Vision"))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(p.text)
                                                    .child(fname),
                                            ),
                                    )
                                    .child(if confirming {
                                        h_flex()
                                            .flex_shrink_0()
                                            .gap_1()
                                            .items_center()
                                            .child(
                                                Button::new("detail-rm-mmproj-yes")
                                                    .danger()
                                                    .xsmall()
                                                    .disabled(is_loaded)
                                                    .label("Confirm remove")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.confirm_remove_addon = None;
                                                        this.remove_companion_addon(
                                                            mid_rm.clone(),
                                                            false,
                                                            cx,
                                                        );
                                                    })),
                                            )
                                            .child(
                                                Button::new("detail-rm-mmproj-no")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Cancel")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.confirm_remove_addon = None;
                                                        cx.notify();
                                                    })),
                                            )
                                            .into_any_element()
                                    } else {
                                        div()
                                            .flex_shrink_0()
                                            .child(
                                                Button::new("detail-rm-mmproj")
                                                    .ghost()
                                                    .xsmall()
                                                    .disabled(is_loaded)
                                                    .label("Remove")
                                                    .tooltip(if is_loaded {
                                                        "Unload the model first to remove"
                                                    } else {
                                                        "Remove downloaded vision projector from disk"
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.confirm_remove_addon =
                                                            Some(addon_key.clone());
                                                        cx.notify();
                                                    })),
                                            )
                                            .into_any_element()
                                    }),
                            )
                        })
                        .when_some(installed_engram.as_ref(), |sec, engram| {
                            let mid_rm = mid_box.clone();
                            let addon_key = format!("{mid_box}:engram");
                            let confirming = self.confirm_remove_addon.as_deref()
                                == Some(addon_key.as_str());
                            let desc = format!(
                                "{} ({})",
                                engram.label.as_deref().unwrap_or("PLE"),
                                gib(engram.size)
                            );
                            sec.child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .px_2p5()
                                    .py_1p5()
                                    .rounded(px(6.0))
                                    .bg(p.surface_subtle)
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_2()
                                            .items_center()
                                            .child(Tag::success().small().child("Engram"))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(p.text)
                                                    .child(desc),
                                            ),
                                    )
                                    .child(if confirming {
                                        h_flex()
                                            .flex_shrink_0()
                                            .gap_1()
                                            .items_center()
                                            .child(
                                                Button::new("detail-rm-engram-yes")
                                                    .danger()
                                                    .xsmall()
                                                    .disabled(is_loaded)
                                                    .label("Confirm remove")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.confirm_remove_addon = None;
                                                        this.remove_companion_addon(
                                                            mid_rm.clone(),
                                                            true,
                                                            cx,
                                                        );
                                                    })),
                                            )
                                            .child(
                                                Button::new("detail-rm-engram-no")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Cancel")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.confirm_remove_addon = None;
                                                        cx.notify();
                                                    })),
                                            )
                                            .into_any_element()
                                    } else {
                                        div()
                                            .flex_shrink_0()
                                            .child(
                                                Button::new("detail-rm-engram")
                                                    .ghost()
                                                    .xsmall()
                                                    .disabled(is_loaded)
                                                    .label("Remove")
                                                    .tooltip(if is_loaded {
                                                        "Unload the model first to remove"
                                                    } else {
                                                        "Remove downloaded Engram table from disk"
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.confirm_remove_addon =
                                                            Some(addon_key.clone());
                                                        cx.notify();
                                                    })),
                                            )
                                            .into_any_element()
                                    }),
                            )
                        })
                        .when_some(addons_result, |sec, res| match res {
                            Err(err) => sec.child(
                                div()
                                    .text_xs()
                                    .text_color(p.bad)
                                    .child(format!("Could not check add-ons: {err}")),
                            ),
                            Ok(addons) => {
                                let show_mmproj =
                                    installed_mmproj.is_none() && !addons.mmprojs.is_empty();
                                let show_engram =
                                    installed_engram.is_none() && !addons.engrams.is_empty();
                                let none_found = addons.mmprojs.is_empty()
                                    && addons.engrams.is_empty()
                                    && installed_mmproj.is_none()
                                    && installed_engram.is_none();
                                sec.when(none_found, |s| {
                                    s.child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("No optional vision projectors or Engram tables found in this repository."),
                                    )
                                })
                                .when(show_mmproj, |s| {
                                    s.child(
                                        h_flex()
                                            .flex_wrap()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("Vision projector:"),
                                            )
                                            .children(addons.mmprojs.iter().take(2).enumerate().map(
                                                |(j, file)| {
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
                                                    Button::new(("detail-dl-mmproj", j))
                                                        .small()
                                                        .disabled(disabled)
                                                        .label(label)
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.start_download_companion(
                                                                mid_dl.clone(),
                                                                disp.clone(),
                                                                f_clone.clone(),
                                                                cx,
                                                            );
                                                        }))
                                                },
                                            )),
                                    )
                                })
                                .when(show_engram, |s| {
                                    s.child(
                                        h_flex()
                                            .flex_wrap()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("Engram upgrade:"),
                                            )
                                            .children(addons.engrams.iter().enumerate().map(|(j, file)| {
                                                let task_id = format!("{mid_box}#{}", file.path);
                                                let this_busy = downloads_map.contains_key(&task_id);
                                                let disabled = this_busy || any_engram_downloading;
                                                let qlabel = superviser_core::quant::label(&file.path)
                                                    .unwrap_or_else(|| {
                                                        file.path
                                                            .rsplit('/')
                                                            .next()
                                                            .unwrap_or(&file.path)
                                                            .to_string()
                                                    });
                                                let label = if this_busy {
                                                    format!("Downloading {qlabel}…")
                                                } else {
                                                    format!("{qlabel} ({})", gib(file.size))
                                                };
                                                let mid_dl = mid_box.clone();
                                                let disp = format!("{mname_box} {qlabel} Engram");
                                                let f_clone = file.clone();
                                                Button::new(("detail-dl-engram", j))
                                                    .small()
                                                    .disabled(disabled)
                                                    .label(label)
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.start_download_companion(
                                                            mid_dl.clone(),
                                                            disp.clone(),
                                                            f_clone.clone(),
                                                            cx,
                                                        );
                                                    }))
                                            })),
                                    )
                                })
                            }
                        }),
                )
            })
            // Pre-load default run settings + shareable JSON preset
            .child({
                let mid_cfg = m.id.clone();
                let cfg_cur = run_cfg.clone();
                let cfg_copy = run_cfg.clone();
                let mid_copy = m.id.clone();
                let mid_paste = m.id.clone();
                let mid_reset = m.id.clone();
                let is_custom = !run_cfg.is_empty();

                let pill = |id: SharedString, label: &'static str, active: bool| {
                    div()
                        .id(id)
                        .cursor_pointer()
                        .px_2()
                        .py_0p5()
                        .rounded(crate::design::radius::XS)
                        .text_size(px(11.0))
                        .font_weight(if active {
                            gpui_kit::FontWeight::SEMIBOLD
                        } else {
                            gpui_kit::FontWeight::NORMAL
                        })
                        .bg(if active { p.accent } else { p.surface_subtle })
                        .text_color(if active { p.accent_text } else { p.text })
                        .border_1()
                        .border_color(if active { p.accent } else { p.line })
                        .child(label)
                };

                let ctx_opts: &[(Option<superviser_core::catalog::ContextTarget>, &str)] = &[
                    (None, "Global"),
                    (Some(superviser_core::catalog::ContextTarget::Standard64k), "64k"),
                    (Some(superviser_core::catalog::ContextTarget::Extended128k), "128k"),
                    (Some(superviser_core::catalog::ContextTarget::Extended256k), "256k"),
                    (Some(superviser_core::catalog::ContextTarget::Extended512k), "512k"),
                    (Some(superviser_core::catalog::ContextTarget::MaxNative), "Auto Max"),
                ];
                let temp_opts: &[(Option<f32>, &str)] = &[
                    (None, "Default"),
                    (Some(0.0), "0.0"),
                    (Some(0.2), "0.2"),
                    (Some(0.6), "0.6"),
                    (Some(0.8), "0.8"),
                    (Some(1.0), "1.0"),
                ];
                let top_p_opts: &[(Option<f32>, &str)] = &[
                    (None, "Default"),
                    (Some(0.9), "0.90"),
                    (Some(0.95), "0.95"),
                    (Some(1.0), "1.00"),
                ];
                let reasoning_opts: &[(Option<superviser_backend::ReasoningLevel>, &str)] = &[
                    (None, "Default"),
                    (Some(superviser_backend::ReasoningLevel::Off), "Off"),
                    (Some(superviser_backend::ReasoningLevel::Low), "Low"),
                    (Some(superviser_backend::ReasoningLevel::Medium), "Medium"),
                    (Some(superviser_backend::ReasoningLevel::High), "High"),
                    (Some(superviser_backend::ReasoningLevel::Max), "Max"),
                ];

                v_flex()
                    .p_3()
                    .gap_2p5()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(if is_custom {
                        p.accent.opacity(0.45)
                    } else {
                        p.line
                    })
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child("Default run settings"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(p.muted)
                                            .child("Edit context, sampling, and reasoning before loading — or copy/paste a JSON preset."),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        Button::new("model-cfg-copy-json")
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Copy)
                                            .label("Copy JSON")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let json = cfg_copy.to_shareable_json(&mid_copy);
                                                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(json));
                                                this.set_notice(
                                                    "Copied shareable model run preset JSON to clipboard.",
                                                    false,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new("model-cfg-paste-json")
                                            .ghost()
                                            .xsmall()
                                            .label("Paste JSON")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let Some(raw) = cx.read_from_clipboard().and_then(|c| c.text()) else {
                                                    this.set_notice("Clipboard is empty.", true, cx);
                                                    return;
                                                };
                                                match superviser_backend::ModelRunConfig::from_shareable_json(&raw) {
                                                    Ok(parsed) => {
                                                        match this.backend.app.set_model_run_config(&mid_paste, parsed) {
                                                            Ok(()) => this.set_notice(
                                                                "Applied run preset from clipboard.",
                                                                false,
                                                                cx,
                                                            ),
                                                            Err(e) => this.set_notice(
                                                                format!("Could not save preset: {e:#}"),
                                                                true,
                                                                cx,
                                                            ),
                                                        }
                                                    }
                                                    Err(e) => this.set_notice(format!("{e:#}"), true, cx),
                                                }
                                            })),
                                    )
                                    .when(is_custom, |row| {
                                        row.child(
                                            Button::new("model-cfg-reset")
                                                .ghost()
                                                .xsmall()
                                                .label("Reset")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let _ = this.backend.app.set_model_run_config(
                                                        &mid_reset,
                                                        superviser_backend::ModelRunConfig::default(),
                                                    );
                                                    this.set_notice(
                                                        "Reset model run settings to defaults.",
                                                        false,
                                                        cx,
                                                    );
                                                })),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .flex_wrap()
                            .child(
                                div()
                                    .w(px(88.0))
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Context cap"),
                            )
                            .children(ctx_opts.iter().enumerate().map(|(i, &(val, label))| {
                                let active = cfg_cur.context_target == val;
                                let mid_c = mid_cfg.clone();
                                let mut next = cfg_cur.clone();
                                next.context_target = val;
                                pill(SharedString::from(format!("mcfg-ctx-{i}")), label, active)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let _ = this.backend.app.set_model_run_config(&mid_c, next.clone());
                                        cx.notify();
                                    }))
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .flex_wrap()
                            .child(
                                div()
                                    .w(px(88.0))
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Temperature"),
                            )
                            .children(temp_opts.iter().enumerate().map(|(i, &(val, label))| {
                                let active = match (cfg_cur.temperature, val) {
                                    (None, None) => true,
                                    (Some(a), Some(b)) => (a - b).abs() < 0.01,
                                    _ => false,
                                };
                                let mid_c = mid_cfg.clone();
                                let mut next = cfg_cur.clone();
                                next.temperature = val;
                                pill(SharedString::from(format!("mcfg-temp-{i}")), label, active)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let _ = this.backend.app.set_model_run_config(&mid_c, next.clone());
                                        cx.notify();
                                    }))
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .flex_wrap()
                            .child(
                                div()
                                    .w(px(88.0))
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Top-P"),
                            )
                            .children(top_p_opts.iter().enumerate().map(|(i, &(val, label))| {
                                let active = match (cfg_cur.top_p, val) {
                                    (None, None) => true,
                                    (Some(a), Some(b)) => (a - b).abs() < 0.01,
                                    _ => false,
                                };
                                let mid_c = mid_cfg.clone();
                                let mut next = cfg_cur.clone();
                                next.top_p = val;
                                pill(SharedString::from(format!("mcfg-topp-{i}")), label, active)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let _ = this.backend.app.set_model_run_config(&mid_c, next.clone());
                                        cx.notify();
                                    }))
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .flex_wrap()
                            .child(
                                div()
                                    .w(px(88.0))
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Reasoning"),
                            )
                            .children(reasoning_opts.iter().enumerate().map(|(i, &(val, label))| {
                                let active = cfg_cur.reasoning == val;
                                let mid_c = mid_cfg.clone();
                                let mut next = cfg_cur.clone();
                                next.reasoning = val;
                                pill(SharedString::from(format!("mcfg-reas-{i}")), label, active)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let _ = this.backend.app.set_model_run_config(&mid_c, next.clone());
                                        cx.notify();
                                    }))
                            })),
                    )
                    .when(m.model.arch.eq_ignore_ascii_case("dory2"), |col| {
                        let loop_opts: &[(Option<u8>, &str)] = &[
                            (None, "Default"),
                            (Some(1), "1 loop"),
                            (Some(2), "2 loops"),
                            (Some(3), "3 loops"),
                            (Some(4), "4 loops"),
                        ];
                        let kv_mode_opts: &[(bool, &str)] = &[
                            (false, "Default (per-loop)"),
                            (true, "Last-loop (less RAM)"),
                        ];
                        col.child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .flex_wrap()
                                .child(
                                    div()
                                        .w(px(88.0))
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("Dory loops"),
                                )
                                .children(loop_opts.iter().enumerate().map(|(i, &(val, label))| {
                                    let active = cfg_cur.dory2_num_loops == val;
                                    let mid_c = mid_cfg.clone();
                                    let mut next = cfg_cur.clone();
                                    next.dory2_num_loops = val;
                                    pill(SharedString::from(format!("mcfg-dory-loops-{i}")), label, active)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let _ = this.backend.app.set_model_run_config(&mid_c, next.clone());
                                            cx.notify();
                                        }))
                                })),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .flex_wrap()
                                .child(
                                    div()
                                        .w(px(88.0))
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("Loop KV cache"),
                                )
                                .children(kv_mode_opts.iter().enumerate().map(|(i, &(val, label))| {
                                    let active = cfg_cur.dory2_last_loop_kv == val;
                                    let mid_c = mid_cfg.clone();
                                    let mut next = cfg_cur.clone();
                                    next.dory2_last_loop_kv = val;
                                    pill(SharedString::from(format!("mcfg-dory-kv-{i}")), label, active)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let _ = this.backend.app.set_model_run_config(&mid_c, next.clone());
                                            cx.notify();
                                        }))
                                })),
                        )
                    })
            })
            // Compact technical specs
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Model details"),
                    )
                    .child(spec_row("Runtime", runtime_name_for_format(m.model.format), p))
                    .when(!m.model.arch.is_empty(), |box_| {
                        box_.child(spec_row("Architecture", &m.model.arch, p))
                    })
                    .child(spec_row("API alias", &m.alias, p))
                    .when_some(m.model.context_length, |box_, ctx| {
                        box_.child(spec_row("Native context", &format_context(ctx), p))
                    })
                    .child(spec_row("Location", &m.dir.display().to_string(), p)),
            )
    }

    fn render_empty_local_detail(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        v_flex()
            .py_12()
            .gap_3()
            .items_center()
            .child(
                div()
                    .text_base()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child("No local models installed yet"),
            )
            .child(
                div()
                    .max_w(px(380.0))
                    .text_xs()
                    .text_color(p.muted)
                    .text_center()
                    .child("Pick a curated model tailored to this Mac's memory in Discover, or rescan if you already have models in LM Studio, Ollama, or Hugging Face cache."),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("empty-detail-discover")
                            .primary()
                            .small()
                            .label("Explore Discover")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.models_view = ModelsView::Discover;
                                this.models_show_engine = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("empty-detail-rescan")
                            .small()
                            .disabled(self.rescanning)
                            .label(if self.rescanning { "Scanning…" } else { "Rescan disk" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_rescan(cx);
                            })),
                    ),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_discover_split(
        &self,
        picks: &[superviser_core::catalog::Pick],
        all_groups: &[ModelGroup],
        installed: &[installed::InstalledModel],
        loaded: &[superviser_backend::LoadedModel],
        query: &str,
        query_lower: &str,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let hw = &self.backend.app.hardware;
        let pick_role_by_name: HashMap<String, Role> = picks
            .iter()
            .map(|pk| (pk.offer.model.name.to_ascii_lowercase(), pk.role))
            .collect();

        let matches_query = |g: &ModelGroup| {
            query_lower.is_empty()
                || g.name.to_ascii_lowercase().contains(query_lower)
                || g.description.to_ascii_lowercase().contains(query_lower)
                || g.variants.iter().any(|v| {
                    v.model.repo.to_ascii_lowercase().contains(query_lower)
                        || v.model.format.label().to_ascii_lowercase().contains(query_lower)
                })
        };

        // Preserve Pick order for Recommended, and deduplicate from Catalog below!
        let recommended_groups: Vec<(&ModelGroup, Role)> = picks
            .iter()
            .filter_map(|pk| {
                let key = pk.offer.model.name.to_ascii_lowercase();
                all_groups
                    .iter()
                    .find(|g| g.name.to_ascii_lowercase() == key && matches_query(g))
                    .map(|g| (g, pk.role))
            })
            .collect();
        let rec_keys: HashSet<String> = recommended_groups
            .iter()
            .map(|(g, _)| g.name.to_ascii_lowercase())
            .collect();
        let other_groups: Vec<&ModelGroup> = all_groups
            .iter()
            .filter(|g| !rec_keys.contains(&g.name.to_ascii_lowercase()) && matches_query(g))
            .collect();

        let eligible_unique_names: HashSet<String> = self
            .backend
            .app
            .catalog
            .models
            .iter()
            .filter(|m| match m.format {
                ModelFormat::Gguf => true,
                ModelFormat::Mlx => mlx::is_supported_platform(),
                ModelFormat::Splash => hw.splash_supported,
                ModelFormat::Moeshift => moeshift::is_supported_platform(),
                ModelFormat::Basalt => hw.basalt_supported,
            })
            .map(|m| m.name.to_ascii_lowercase())
            .collect();
        let hidden_count = eligible_unique_names.len().saturating_sub(all_groups.len());

        // Resolve active selection in Discover (defaults to top recommended model).
        let effective_selection = match &self.models_selected_discover {
            Some(DiscoverSelection::HuggingFace(repo))
                if self.search_results.iter().any(|h| h.id == *repo) =>
            {
                Some(DiscoverSelection::HuggingFace(repo.clone()))
            }
            Some(DiscoverSelection::Catalog(key))
                if all_groups
                    .iter()
                    .any(|g| g.name.to_ascii_lowercase() == *key) =>
            {
                Some(DiscoverSelection::Catalog(key.clone()))
            }
            _ => recommended_groups
                .first()
                .map(|(g, _)| DiscoverSelection::Catalog(g.name.to_ascii_lowercase()))
                .or_else(|| {
                    other_groups
                        .first()
                        .map(|g| DiscoverSelection::Catalog(g.name.to_ascii_lowercase()))
                })
                .or_else(|| {
                    self.search_results
                        .first()
                        .map(|h| DiscoverSelection::HuggingFace(h.id.clone()))
                }),
        };

        let left_rail = v_flex()
            .w(px(280.0))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .bg(p.bg)
            .border_r_1()
            .border_color(p.line.opacity(0.8))
            // Optional compact HF format filter strip when HF results exist or user is searching
            .when(
                (mlx::is_supported_platform() || hw.basalt_supported)
                    && (!query.is_empty() || !self.search_results.is_empty()),
                |rail| {
                    let fmt = self.search_format;
                    let mut filter_choices: Vec<(&'static str, SearchFormat, &'static str)> = vec![
                        ("All", SearchFormat::All, "disc-hf-all"),
                        ("GGUF", SearchFormat::Gguf, "disc-hf-gguf"),
                    ];
                    if mlx::is_supported_platform() {
                        filter_choices.push(("MLX", SearchFormat::Mlx, "disc-hf-mlx"));
                    }
                    if hw.basalt_supported {
                        filter_choices.push(("Basalt", SearchFormat::Basalt, "disc-hf-basalt"));
                    }
                    rail.child(
                        h_flex()
                            .flex_shrink_0()
                            .px_3()
                            .py_1p5()
                            .gap_1()
                            .items_center()
                            .justify_between()
                            .border_b_1()
                            .border_color(p.line.opacity(0.6))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.muted)
                                    .child("HF filter:"),
                            )
                            .child(
                                h_flex().gap_1().children(
                                    filter_choices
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
                                ),
                            ),
                    )
                },
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .relative()
                    .child(
                        div()
                            .id("models-discover-list")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.models_list_scroll)
                            .child(
                                v_flex()
                                    .w_full()
                                    .px_2()
                                    .py_2()
                                    .gap_0p5()
                                    // Hugging Face live search results at top when present
                                    .when(
                                        !self.search_results.is_empty()
                                            || self.search_error.is_some()
                                            || (!self.searching && self.last_hf_query.is_some()),
                                        |col| {
                                            col.child(
                                                h_flex()
                                                    .px_2()
                                                    .pt_1()
                                                    .pb_0p5()
                                                    .justify_between()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .font_weight(
                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(p.muted)
                                                            .child(format!(
                                                                "HUGGING FACE ({})",
                                                                self.search_results.len()
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new("disc-clear-hf")
                                                            .ghost()
                                                            .xsmall()
                                                            .label("Clear")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.search_results.clear();
                                                                    this.search_error = None;
                                                                    this.last_hf_query = None;
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    ),
                                            )
                                            .when_some(self.search_error.clone(), |c, err| {
                                                c.child(
                                                    div()
                                                        .mx_1()
                                                        .p_2()
                                                        .rounded(px(6.0))
                                                        .bg(p.bad.opacity(0.14))
                                                        .text_size(px(11.0))
                                                        .text_color(p.bad)
                                                        .child(err),
                                                )
                                            })
                                            .when(
                                                self.search_results.is_empty()
                                                    && self.search_error.is_none()
                                                    && !self.searching,
                                                |c| {
                                                    let q = self
                                                        .last_hf_query
                                                        .as_deref()
                                                        .unwrap_or("");
                                                    c.child(
                                                        div()
                                                            .mx_1()
                                                            .p_2()
                                                            .rounded(px(6.0))
                                                            .bg(p.surface_subtle)
                                                            .text_size(px(11.0))
                                                            .text_color(p.muted)
                                                            .child(format!(
                                                                "No Hugging Face models found for '{q}'."
                                                            )),
                                                    )
                                                },
                                            )
                                            .children(self.search_results.iter().enumerate().map(
                                                |(i, hit)| {
                                                    let is_sel = !self.models_show_engine
                                                        && effective_selection.as_ref()
                                                            == Some(
                                                                &DiscoverSelection::HuggingFace(
                                                                    hit.id.clone(),
                                                                ),
                                                            );
                                                    self.render_hf_rail_row(i, hit, is_sel, p, cx)
                                                },
                                            ))
                                        },
                                    )
                                    // Recommended picks
                                    .when(!recommended_groups.is_empty(), |col| {
                                        col.child(section_eyebrow("RECOMMENDED", p)).children(
                                            recommended_groups.iter().enumerate().map(
                                                |(i, (group, role))| {
                                                    let key = group.name.to_ascii_lowercase();
                                                    let is_sel = !self.models_show_engine
                                                        && effective_selection.as_ref()
                                                            == Some(&DiscoverSelection::Catalog(
                                                                key,
                                                            ));
                                                    self.render_discover_rail_row(
                                                        "disc-rec-row",
                                                        i,
                                                        group,
                                                        Some(*role),
                                                        installed,
                                                        loaded,
                                                        is_sel,
                                                        p,
                                                        cx,
                                                    )
                                                },
                                            ),
                                        )
                                    })
                                    // Remaining fitting catalog models (deduplicated)
                                    .when(!other_groups.is_empty(), |col| {
                                        col.child(section_eyebrow("CATALOG", p)).children(
                                            other_groups.iter().enumerate().map(|(i, group)| {
                                                let key = group.name.to_ascii_lowercase();
                                                let is_sel = !self.models_show_engine
                                                    && effective_selection.as_ref()
                                                        == Some(&DiscoverSelection::Catalog(key));
                                                self.render_discover_rail_row(
                                                    "disc-cat-row",
                                                    i,
                                                    group,
                                                    None,
                                                    installed,
                                                    loaded,
                                                    is_sel,
                                                    p,
                                                    cx,
                                                )
                                            }),
                                        )
                                    })
                                    .when(
                                        recommended_groups.is_empty()
                                            && other_groups.is_empty()
                                            && self.search_results.is_empty()
                                            && !query.is_empty(),
                                        |col| {
                                            let already_searched_hf =
                                                self.last_hf_query.as_deref() == Some(query)
                                                    && !self.searching
                                                    && self.search_error.is_none();
                                            col.child(
                                                v_flex()
                                                    .px_3()
                                                    .py_5()
                                                    .gap_2()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(p.muted)
                                                            .text_center()
                                                            .child(if already_searched_hf {
                                                                format!(
                                                                    "No curated or Hugging Face models found for '{query}'."
                                                                )
                                                            } else {
                                                                format!(
                                                                    "No curated models match \"{query}\"."
                                                                )
                                                            }),
                                                    )
                                                    .when(!already_searched_hf, |box_| {
                                                        box_.child(
                                                            Button::new("disc-search-hf-fallback")
                                                                .primary()
                                                                .small()
                                                                .disabled(self.searching)
                                                                .label("Search Hugging Face")
                                                                .on_click(cx.listener(
                                                                    |this, _, _, cx| {
                                                                        this.run_hf_search(cx);
                                                                    },
                                                                )),
                                                        )
                                                    }),
                                            )
                                        },
                                    )
                                    .when(hidden_count > 0 && query.is_empty(), |col| {
                                        col.child(
                                            div()
                                                .id("disc-hidden-models-hint")
                                                .cursor_pointer()
                                                .px_2p5()
                                                .pt_2()
                                                .pb_1()
                                                .rounded(crate::design::radius::SM)
                                                .hover(|s| s.bg(p.hover))
                                                .text_size(px(10.5))
                                                .text_color(p.muted.opacity(0.85))
                                                .tooltip(|w, cx| Tooltip::new("Click to adjust memory reserve").build(w, cx))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.show_memory_reserve_popover = true;
                                                    this.refresh_live_free_memory(cx);
                                                    cx.notify();
                                                }))
                                                .child(format!(
                                                    "{hidden_count} larger catalog {} hidden for {} · Adjust memory →",
                                                    if hidden_count == 1 { "model" } else { "models" },
                                                    whole_gib(hw.total_memory)
                                                )),
                                        )
                                    }),
                            ),
                    )
                    .vertical_scrollbar(&self.models_list_scroll),
            );

        let right_pane = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .relative()
            .child(
                div()
                    .id("models-discover-detail")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.models_detail_scroll)
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(px(820.0))
                            .mx_auto()
                            .p_5()
                            .gap_4()
                            .child(if self.models_show_engine {
                                self.render_engine_settings_panel(p, cx).into_any_element()
                            } else {
                                v_flex()
                                    .gap_4()
                                    .when(
                                        self.connect_info.hf_auth_checked
                                            && self.connect_info.hf_token_source.is_none(),
                                        |col| col.child(self.render_hf_faster_downloads_banner(p, cx)),
                                    )
                                    .child(match &effective_selection {
                                        Some(DiscoverSelection::Catalog(key)) => {
                                            if let Some(group) = all_groups
                                                .iter()
                                                .find(|g| g.name.to_ascii_lowercase() == *key)
                                            {
                                                let role = pick_role_by_name.get(key).copied();
                                                self.render_catalog_group_detail(
                                                    group,
                                                    role,
                                                    installed,
                                                    loaded,
                                                    p,
                                                    cx,
                                                )
                                                .into_any_element()
                                            } else {
                                                div().into_any_element()
                                            }
                                        }
                                        Some(DiscoverSelection::HuggingFace(repo)) => {
                                            if let Some(hit) =
                                                self.search_results.iter().find(|h| h.id == *repo)
                                            {
                                                self.render_hf_hit_detail(hit, installed, loaded, p, cx)
                                                    .into_any_element()
                                            } else {
                                                div().into_any_element()
                                            }
                                        }
                                        None => div()
                                            .py_10()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .text_center()
                                            .child("Select a model on the left to inspect its formats and download options.")
                                            .into_any_element(),
                                    })
                                    .into_any_element()
                            }),
                    ),
            )
            .vertical_scrollbar(&self.models_detail_scroll);

        h_flex()
            .size_full()
            .min_h_0()
            .child(left_rail)
            .child(right_pane)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_discover_rail_row(
        &self,
        id_prefix: &'static str,
        idx: usize,
        group: &ModelGroup,
        role: Option<Role>,
        installed: &[installed::InstalledModel],
        loaded: &[superviser_backend::LoadedModel],
        selected: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let mut ordered: Vec<&superviser_core::catalog::Offer> = group.variants.iter().collect();
        ordered.sort_by_key(|v| variant_display_rank(&v.model, installed, loaded, &self.downloads));
        let top = ordered[0];
        let local_top = find_installed_variant(&top.model, installed);
        let top_loaded = local_top.and_then(|l| loaded.iter().find(|m| m.id == l.id));

        let status_dot = match top_loaded.map(|l| &l.state) {
            Some(LoadState::Running { .. }) => Some(p.good),
            Some(LoadState::Loading { .. }) => Some(p.accent),
            _ if local_top.is_some() => Some(p.good.opacity(0.6)),
            _ => None,
        };

        let right_pill = match role {
            Some(Role::MostCapable) => Some(("Best", p.accent)),
            Some(Role::Fast) => Some(("Fast", p.accent)),
            Some(Role::Light) => Some(("Light", p.muted)),
            Some(Role::Basic) => Some(("Basic", p.muted)),
            _ => None,
        };
        let formats_str: String = ordered
            .iter()
            .map(|v| v.model.format.label())
            .collect::<Vec<_>>()
            .join(" · ");
        let size_str = gib(top.model.total_download_size());
        let key = group.name.to_ascii_lowercase();

        h_flex()
            .id((id_prefix, idx))
            .w_full()
            .px_2p5()
            .py_2()
            .gap_2()
            .items_center()
            .rounded(crate::design::radius::MD)
            .cursor_pointer()
            .bg(if selected {
                p.selected
            } else {
                hsla(0.0, 0.0, 0.0, 0.0)
            })
            .hover(|s| s.bg(if selected { p.selected } else { p.hover }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.models_selected_discover = Some(DiscoverSelection::Catalog(key.clone()));
                this.models_show_engine = false;
                this.models_detail_scroll
                    .set_offset(gpui_kit::point(px(0.0), px(0.0)));
                cx.notify();
            }))
            .child(render_model_avatar(&group.name, top.model.format, status_dot, p))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.5))
                                    .font_weight(if selected {
                                        gpui_kit::FontWeight::SEMIBOLD
                                    } else {
                                        gpui_kit::FontWeight::MEDIUM
                                    })
                                    .text_color(p.text)
                                    .truncate()
                                    .child(group.name.clone()),
                            )
                            .when_some(right_pill, |row, (lbl, color)| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(10.0))
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(color)
                                        .child(lbl),
                                )
                            })
                            .when(right_pill.is_none(), |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(10.5))
                                        .text_color(p.muted)
                                        .child(size_str.clone()),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(formats_str),
                            )
                            .when(right_pill.is_some(), |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(10.5))
                                        .text_color(p.muted.opacity(0.85))
                                        .child(size_str),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }

    fn render_hf_rail_row(
        &self,
        idx: usize,
        hit: &SearchHit,
        selected: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let repo = hit.id.clone();
        let short_name = hit.id.rsplit('/').next().unwrap_or(&hit.id).to_string();
        let owner = hit.id.split('/').next().unwrap_or("").to_string();

        h_flex()
            .id(("disc-hf-row", idx))
            .w_full()
            .px_2p5()
            .py_2()
            .gap_2()
            .items_center()
            .rounded(crate::design::radius::MD)
            .cursor_pointer()
            .bg(if selected {
                p.selected
            } else {
                hsla(0.0, 0.0, 0.0, 0.0)
            })
            .hover(|s| s.bg(if selected { p.selected } else { p.hover }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.models_selected_discover = Some(DiscoverSelection::HuggingFace(repo.clone()));
                this.models_show_engine = false;
                this.models_detail_scroll
                    .set_offset(gpui_kit::point(px(0.0), px(0.0)));
                if !this.checked_hf.contains_key(&repo) && !this.checking_hf.contains(&repo) {
                    this.check_hf_repo(repo.clone(), cx);
                }
                cx.notify();
            }))
            .child(render_model_avatar(&short_name, hit.format, None, p))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(if selected {
                                gpui_kit::FontWeight::SEMIBOLD
                            } else {
                                gpui_kit::FontWeight::MEDIUM
                            })
                            .text_color(p.text)
                            .truncate()
                            .child(short_name),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .truncate()
                            .child(format!("{owner} · {}", hit.format.label())),
                    ),
            )
            .into_any_element()
    }

    fn render_catalog_group_detail(
        &self,
        group: &ModelGroup,
        role: Option<Role>,
        installed: &[installed::InstalledModel],
        loaded: &[superviser_backend::LoadedModel],
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let hw = &self.backend.app.hardware;
        let group_key = group.name.to_ascii_lowercase();
        let mut ordered_variants: Vec<&superviser_core::catalog::Offer> =
            group.variants.iter().collect();
        ordered_variants.sort_by_key(|v| {
            variant_display_rank(&v.model, installed, loaded, &self.downloads)
        });
        let top_variant = ordered_variants[0];
        let selected_fmt = self
            .selected_group_variants
            .get(&group_key)
            .copied()
            .unwrap_or(top_variant.model.format);
        let active = ordered_variants
            .iter()
            .copied()
            .find(|v| v.model.format == selected_fmt)
            .unwrap_or(top_variant);

        let local_active = find_installed_variant(&active.model, installed);
        let active_reuse = local_active
            .is_none()
            .then(|| installed::find_reusable_local_gguf(&active.model, installed))
            .flatten();
        let active_loaded = local_active.and_then(|l| loaded.iter().find(|m| m.id == l.id));
        let status_dot = match active_loaded.map(|l| &l.state) {
            Some(LoadState::Running { .. }) => Some(p.good),
            Some(LoadState::Loading { .. }) => Some(p.accent),
            _ if local_active.is_some() => Some(p.good.opacity(0.65)),
            _ => None,
        };
        let left_mem = hw.total_memory.saturating_sub(active.fit.required);
        let role_badge = match role {
            Some(Role::MostCapable) => Some("Best fit for this Mac"),
            Some(Role::Fast) => Some("Capable & fast"),
            Some(Role::Light) => Some("Lighter footprint"),
            Some(Role::Basic) => Some("Basic tasks"),
            _ => None,
        };

        v_flex()
            .gap_4()
            // Hero header
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(render_model_avatar_lg(
                        &group.name,
                        active.model.format,
                        status_dot,
                        p,
                    ))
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
                                            .text_lg()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child(group.name.clone()),
                                    )
                                    .when_some(role_badge, |row, lbl| {
                                        row.child(Tag::primary().small().child(lbl))
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(group.description.clone()),
                            ),
                    ),
            )
            // Compact stats pills
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1p5()
                    .items_center()
                    .child(
                        Tag::secondary()
                            .small()
                            .child(format!("{} context", format_context(active.fit.context))),
                    )
                    .child(
                        Tag::secondary()
                            .small()
                            .child(format!("~{} RAM", gib(active.fit.required))),
                    )
                    .child(
                        Tag::secondary()
                            .small()
                            .child(format!("Leaves {} free", whole_gib(left_mem))),
                    )
                    .when_some(group.active_params, |row, ap| {
                        let ap_str = if (ap.fract()).abs() < 0.05 {
                            format!("{ap:.0}B active")
                        } else {
                            format!("{ap:.1}B active")
                        };
                        row.child(Tag::secondary().small().child(ap_str))
                    })
                    .child(Tag::secondary().small().child(if active.fast {
                        "Quick replies"
                    } else {
                        "Dense · slower replies"
                    })),
            )
            // Unsloth-inspired primary action bar for the currently selected format
            .child(
                h_flex()
                    .px_3()
                    .py_2p5()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.accent.opacity(0.45))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .flex_wrap()
                            .child(crate::learn::format_badge(
                                "disc-bar-fmt",
                                active.model.format,
                                p,
                            ))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(local_active.map_or_else(
                                        || active.model.quant.label.clone(),
                                        |local| local.model.quant.label.clone(),
                                    )),
                            )
                            .child(div().text_xs().text_color(p.muted).child(if let Some(local) = local_active {
                                format!("· On this Mac · {}", gib(local.model.total_download_size()))
                            } else if let Some(reuse) = &active_reuse {
                                if active.model.format.is_moeshift() {
                                    if active.model.moeshift_experts_bytes > 0 && reuse.is_exact() {
                                        format!(
                                            "· Reuses {} GGUF · +{} SSD experts",
                                            reuse.source().model.quant.label,
                                            gib(active.model.moeshift_experts_bytes)
                                        )
                                    } else {
                                        format!(
                                            "· Reuses {} GGUF · prepares SSD experts on first load",
                                            reuse.source().model.quant.label
                                        )
                                    }
                                } else if active.model.format.is_splash() && reuse.is_exact() {
                                    format!(
                                        "· Reuses GGUF · {} draft download",
                                        gib(active.model.splash_draft_bytes())
                                    )
                                } else {
                                    format!("· {} download", gib(active.model.total_download_size()))
                                }
                            } else if active.model.format.is_moeshift()
                                && active.model.moeshift_experts_bytes > 0
                            {
                                format!(
                                    "· {} download (+{} SSD experts)",
                                    gib(active.model.total_download_size()),
                                    gib(active.model.moeshift_experts_bytes)
                                )
                            } else {
                                format!("· {} download", gib(active.model.total_download_size()))
                            })),
                    )
                    .child(self.render_model_action(
                        "disc-primary-act",
                        0,
                        &active.model,
                        installed,
                        loaded,
                        cx,
                    )),
            )
            // Side-by-side / stacked Format Comparison
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.muted)
                                    .child(if ordered_variants.len() > 1 {
                                        "CHOOSE FORMAT"
                                    } else {
                                        "FORMAT"
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .child("Runtime is selected automatically from your format choice"),
                            ),
                    )
                    .children(ordered_variants.iter().enumerate().map(|(vi, variant)| {
                        let fmt = variant.model.format;
                        let is_selected = fmt == active.model.format;
                        let local_v = find_installed_variant(&variant.model, installed);
                        let is_downloaded = local_v.is_some();
                        let is_running = local_v.is_some_and(|l| {
                            loaded.iter().any(|m| {
                                m.id == l.id && matches!(m.state, LoadState::Running { .. })
                            })
                        });
                        let (tagline, pros_cons) = format_tradeoff_copy(fmt);
                        let reusable = (!is_downloaded)
                            .then(|| installed::find_reusable_local_gguf(&variant.model, installed))
                            .flatten();
                        let size_chip = if let Some(reuse) = reusable {
                            if fmt.is_splash() && reuse.is_exact() {
                                format!(
                                    "+{} draft (reuses GGUF)",
                                    gib(variant.model.splash_draft_bytes())
                                )
                            } else if fmt.is_moeshift() {
                                if reuse.is_exact() && variant.model.moeshift_experts_bytes > 0 {
                                    format!(
                                        "+{} SSD experts (reuses GGUF)",
                                        gib(variant.model.moeshift_experts_bytes)
                                    )
                                } else {
                                    format!(
                                        "+SSD experts (reuses {} GGUF)",
                                        reuse.source().model.quant.label
                                    )
                                }
                            } else {
                                gib(variant.model.total_download_size())
                            }
                        } else if fmt.is_moeshift() && variant.model.moeshift_experts_bytes > 0 {
                            format!(
                                "{} (+{} SSD experts)",
                                gib(variant.model.total_download_size()),
                                gib(variant.model.moeshift_experts_bytes)
                            )
                        } else {
                            gib(variant.model.total_download_size())
                        };
                        let mem_spec = if variant.fit.ram_offload_bytes > 0 {
                            format!(
                                "~{} VRAM + {} RAM",
                                gib(variant.fit.required),
                                gib(variant.fit.ram_offload_bytes)
                            )
                        } else if variant.fit.ssd_offload_bytes > 0 {
                            format!(
                                "~{} RAM + {} SSD streamed",
                                gib(variant.fit.required),
                                gib(variant.fit.ssd_offload_bytes)
                            )
                        } else if hw.has_discrete_gpu() {
                            format!("~{} VRAM", gib(variant.fit.required))
                        } else {
                            format!("~{} RAM", gib(variant.fit.required))
                        };
                        let spec_line = format!(
                            "{} · {} · {} ctx · {}",
                            variant.model.quant.label,
                            mem_spec,
                            format_context(variant.fit.context),
                            runtime_name_for_format(fmt)
                        );
                        let select_key = group_key.clone();

                        v_flex()
                            .id(("disc-variant-row", vi))
                            .p_3()
                            .gap_1p5()
                            .rounded(px(9.0))
                            .bg(if is_selected {
                                p.accent.opacity(0.08)
                            } else {
                                p.panel
                            })
                            .border_1()
                            .border_color(if is_selected {
                                p.accent.opacity(0.6)
                            } else {
                                p.line
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected_group_variants.insert(select_key.clone(), fmt);
                                cx.notify();
                            }))
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .flex_wrap()
                                            .child(crate::learn::format_badge(
                                                ("disc-var-fmt", vi),
                                                fmt,
                                                p,
                                            ))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.text)
                                                    .child(tagline),
                                            )
                                            .when(is_running, |r| {
                                                r.child(Tag::success().small().child("Running"))
                                            })
                                            .when(is_downloaded && !is_running, |r| {
                                                r.child(Tag::success().small().child("Downloaded"))
                                            })
                                            .when(variant.fit.ram_offload_bytes > 0, |r| {
                                                r.child(Tag::warning().small().child("RAM offload · slower"))
                                            })
                                            .when(variant.fit.ssd_offload_bytes > 0, |r| {
                                                r.child(Tag::warning().small().child("SSD streaming"))
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(p.muted)
                                            .child(size_chip),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(p.muted)
                                    .child(pros_cons),
                            )
                            .when(variant.fit.ram_offload_bytes > 0, |card| {
                                card.child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(p.warn)
                                        .child(format!(
                                            "Runs with ~{} overflow MoE experts in host RAM — noticeably slower decode (tok/s) and prompt prefill than all-VRAM.",
                                            gib(variant.fit.ram_offload_bytes)
                                        )),
                                )
                            })
                            .when(variant.fit.ssd_offload_bytes > 0, |card| {
                                card.child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(p.warn)
                                        .child(format!(
                                            "Splash 1.9.3+ streams ~{} of overflow MoE experts from SSD while keeping hot experts in unified memory (~{}).",
                                            gib(variant.fit.ssd_offload_bytes),
                                            gib(variant.fit.required)
                                        )),
                                )
                            })
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.muted.opacity(0.8))
                                    .child(spec_line),
                            )
                    })),
            )
    }

    fn render_hf_hit_detail(
        &self,
        hit: &SearchHit,
        installed: &[installed::InstalledModel],
        loaded: &[superviser_backend::LoadedModel],
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let repo = hit.id.clone();
        let short_name = hit.id.rsplit('/').next().unwrap_or(&hit.id).to_string();
        let checking = self.checking_hf.contains(&repo);
        let checked = self.checked_hf.get(&repo).map(|res| match res {
            Ok((model, _)) => Ok((model.clone(), self.backend.app.fit(model))),
            Err(err) => Err(err.clone()),
        });

        v_flex()
            .gap_4()
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(render_model_avatar_lg(&short_name, hit.format, None, p))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .truncate()
                                    .child(short_name),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .flex_wrap()
                                    .child(crate::learn::format_badge("hf-detail-fmt", hit.format, p))
                                    .child(div().text_xs().text_color(p.muted).child(hit.id.clone())),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        Tag::secondary()
                            .small()
                            .child(format!("{} downloads", hit.downloads)),
                    )
                    .child(Tag::secondary().small().child(format!("{} likes", hit.likes))),
            )
            .child(
                h_flex()
                    .px_3()
                    .py_2p5()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(p.muted)
                            .child(match &checked {
                                Some(Ok((model, Some(fit)))) => format!(
                                    "{} · {} download · {} context (~{}{})",
                                    model.quant.label,
                                    gib(model.total_download_size()),
                                    format_context(fit.context),
                                    gib(fit.required),
                                    if fit.ram_offload_bytes > 0 {
                                        format!(
                                            " VRAM + {} RAM (slower)",
                                            gib(fit.ram_offload_bytes)
                                        )
                                    } else if fit.kv_in_ram {
                                        format!(" GPU + {} KV in RAM", gib(fit.kv_ram_bytes))
                                    } else {
                                        " RAM".into()
                                    }
                                ),
                                Some(Ok((model, None))) => format!(
                                    "{} ({}) is too large for this machine's memory budget.",
                                    model.quant.label,
                                    gib(model.total_download_size())
                                ),
                                Some(Err(err)) => err.clone(),
                                None => "Inspect GGUF/MLX metadata to verify 4-bit quality and memory fit before downloading.".into(),
                            }),
                    )
                    .child(match &checked {
                        Some(Ok((model, Some(_)))) => {
                            self.render_model_action("hf-detail-dl", 0, model, installed, loaded, cx)
                        }
                        Some(Ok((_, None))) => {
                            Tag::warning().small().child("Too large").into_any_element()
                        }
                        _ => {
                            let repo_btn = repo.clone();
                            Button::new("hf-detail-check")
                                .primary()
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
    }

    fn render_agent_roles_card(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        use superviser_backend::{AgentRole, AgentRoleEngine, AgentRoleTarget, ReasoningLevel};

        let roles_cfg = self.backend.app.agent_roles();
        let installed = self.backend.app.installed();
        let enabled_providers = self.backend.app.enabled_subscription_providers();

        v_flex()
            .p_3p5()
            .gap_2p5()
            .rounded(px(10.0))
            .bg(p.panel)
            .border_1()
            .border_color(p.line)
            .child(
                v_flex()
                    .gap_0p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child("Default agents by role (Advanced)"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Choose different default harnesses or models when spawning Code, Review, or Plan threads (e.g. a local model for coding and a cloud model for code review). Leave on Inherit to use the current chat's model."),
                    ),
            )
            .children(AgentRole::ALL.iter().enumerate().map(|(ri, &role)| {
                let current = roles_cfg.get(role).clone();
                let is_inherit = matches!(current.engine, AgentRoleEngine::Inherit);
                let is_local = matches!(current.engine, AgentRoleEngine::Local { .. });
                let cur_local_id = match &current.engine {
                    AgentRoleEngine::Local { model_id } => model_id.clone(),
                    _ => None,
                };
                let cur_sub = match &current.engine {
                    AgentRoleEngine::Subscription { provider, family_id } => {
                        Some((*provider, family_id.clone()))
                    }
                    _ => None,
                };
                let cur_reasoning = current.reasoning;

                let sub_families = cur_sub.as_ref().map(|(pr, _)| {
                    let raw: Vec<superviser_backend::RawCloudModel> = self
                        .provider_models
                        .get(pr)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|m| superviser_backend::RawCloudModel {
                            id: m.id,
                            name: m.name,
                            description: m.description,
                        })
                        .collect();
                    let rcfg = self.backend.app.engines.cached_reasoning_config(
                        superviser_backend::AcpBackend::from_subscription_provider(*pr),
                        None,
                    );
                    superviser_backend::group_cloud_models(*pr, &raw, rcfg.as_ref())
                });

                v_flex()
                    .p_2p5()
                    .gap_1p5()
                    .rounded(px(8.0))
                    .bg(p.surface_subtle)
                    .border_1()
                    .border_color(p.line.opacity(0.7))
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(role.label()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .child(role.description()),
                            ),
                    )
                    // Harness row: Inherit | Local | enabled Cloud providers
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_1()
                            .items_center()
                            .child(
                                Button::new(("role-eng-inherit", ri))
                                    .xsmall()
                                    .when(is_inherit, |b| b.primary())
                                    .when(!is_inherit, |b| b.ghost())
                                    .label("Inherit")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(e) = this.backend.app.set_agent_role(
                                            role,
                                            AgentRoleTarget::default(),
                                        ) {
                                            this.set_notice(format!("{e:#}"), true, cx);
                                        } else {
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                Button::new(("role-eng-local", ri))
                                    .xsmall()
                                    .when(is_local, |b| b.primary())
                                    .when(!is_local, |b| b.ghost())
                                    .label("Local (This Mac)")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(e) = this.backend.app.set_agent_role(
                                            role,
                                            AgentRoleTarget {
                                                engine: AgentRoleEngine::Local { model_id: None },
                                                reasoning: cur_reasoning,
                                            },
                                        ) {
                                            this.set_notice(format!("{e:#}"), true, cx);
                                        } else {
                                            cx.notify();
                                        }
                                    })),
                            )
                            .children(enabled_providers.iter().enumerate().map(|(pi, &pr)| {
                                let active = cur_sub.as_ref().is_some_and(|(p0, _)| *p0 == pr);
                                Button::new(("role-eng-sub", ri * 10 + pi))
                                    .xsmall()
                                    .when(active, |b| b.primary())
                                    .when(!active, |b| b.ghost())
                                    .label(pr.label())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(e) = this.backend.app.set_agent_role(
                                            role,
                                            AgentRoleTarget {
                                                engine: AgentRoleEngine::Subscription {
                                                    provider: pr,
                                                    family_id: None,
                                                },
                                                reasoning: cur_reasoning,
                                            },
                                        ) {
                                            this.set_notice(format!("{e:#}"), true, cx);
                                        } else {
                                            cx.notify();
                                        }
                                    }))
                            })),
                    )
                    // Optional local model pick when Local is selected
                    .when(is_local && !installed.is_empty(), |col| {
                        col.child(
                            h_flex()
                                .flex_wrap()
                                .gap_1()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(p.muted)
                                        .child("Model:"),
                                )
                                .child(
                                    Button::new(("role-loc-auto", ri))
                                        .xsmall()
                                        .when(cur_local_id.is_none(), |b| b.primary())
                                        .when(cur_local_id.is_some(), |b| b.ghost())
                                        .label("Active / Auto")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Err(e) = this.backend.app.set_agent_role(
                                                role,
                                                AgentRoleTarget {
                                                    engine: AgentRoleEngine::Local { model_id: None },
                                                    reasoning: cur_reasoning,
                                                },
                                            ) {
                                                this.set_notice(format!("{e:#}"), true, cx);
                                            } else {
                                                cx.notify();
                                            }
                                        })),
                                )
                                .children(installed.iter().enumerate().map(|(mi, m)| {
                                    let active = cur_local_id.as_deref() == Some(m.id.as_str());
                                    let mid = m.id.clone();
                                    Button::new(("role-loc-m", ri * 10_000 + mi))
                                        .xsmall()
                                        .when(active, |b| b.primary())
                                        .when(!active, |b| b.ghost())
                                        .label(m.model.name.clone())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Err(e) = this.backend.app.set_agent_role(
                                                role,
                                                AgentRoleTarget {
                                                    engine: AgentRoleEngine::Local {
                                                        model_id: Some(mid.clone()),
                                                    },
                                                    reasoning: cur_reasoning,
                                                },
                                            ) {
                                                this.set_notice(format!("{e:#}"), true, cx);
                                            } else {
                                                cx.notify();
                                            }
                                        }))
                                })),
                        )
                    })
                    // Optional cloud model family pick when Subscription is selected
                    .when_some(cur_sub.zip(sub_families), |col, ((pr, cur_fam), families)| {
                        col.when(!families.is_empty(), |col| {
                            col.child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(p.muted)
                                            .child("Model (Latest):"),
                                    )
                                    .child(
                                        Button::new(("role-sub-auto", ri))
                                            .xsmall()
                                            .when(cur_fam.is_none(), |b| b.primary())
                                            .when(cur_fam.is_some(), |b| b.ghost())
                                            .label("Provider default")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Err(e) = this.backend.app.set_agent_role(
                                                    role,
                                                    AgentRoleTarget {
                                                        engine: AgentRoleEngine::Subscription {
                                                            provider: pr,
                                                            family_id: None,
                                                        },
                                                        reasoning: cur_reasoning,
                                                    },
                                                ) {
                                                    this.set_notice(format!("{e:#}"), true, cx);
                                                } else {
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .children(families.into_iter().enumerate().map(
                                        |(fi, fam)| {
                                            let active = cur_fam.as_deref() == Some(fam.family_id.as_str());
                                            let fid = fam.family_id.clone();
                                            Button::new(("role-sub-f", ri * 10_000 + fi))
                                                .xsmall()
                                                .when(active, |b| b.primary())
                                                .when(!active, |b| b.ghost())
                                                .label(fam.label)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Err(e) = this.backend.app.set_agent_role(
                                                        role,
                                                        AgentRoleTarget {
                                                            engine: AgentRoleEngine::Subscription {
                                                                provider: pr,
                                                                family_id: Some(fid.clone()),
                                                            },
                                                            reasoning: cur_reasoning,
                                                        },
                                                    ) {
                                                        this.set_notice(format!("{e:#}"), true, cx);
                                                    } else {
                                                        cx.notify();
                                                    }
                                                }))
                                        },
                                    )),
                            )
                        })
                    })
                    // Reasoning depth override when not Inherit
                    .when(!is_inherit, |col| {
                        let eng_for_r = current.engine.clone();
                        col.child(
                            h_flex()
                                .flex_wrap()
                                .gap_1()
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(p.muted)
                                        .child("Reasoning:"),
                                )
                                .children(
                                    ReasoningLevel::ALL
                                        .iter()
                                        .copied()
                                        .enumerate()
                                        .map(|(li, lvl)| {
                                        let active = cur_reasoning == lvl;
                                        let eng_c = eng_for_r.clone();
                                        Button::new(("role-reason", ri * 10 + li))
                                            .xsmall()
                                            .when(active, |b| b.primary())
                                            .when(!active, |b| b.ghost())
                                            .label(lvl.compact_label())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Err(e) = this.backend.app.set_agent_role(
                                                    role,
                                                    AgentRoleTarget {
                                                        engine: eng_c.clone(),
                                                        reasoning: lvl,
                                                    },
                                                ) {
                                                    this.set_notice(format!("{e:#}"), true, cx);
                                                } else {
                                                    cx.notify();
                                                }
                                            }))
                                    }),
                                ),
                        )
                    })
            }))
    }

    fn render_engine_settings_panel(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let discovery = self.backend.app.discovery.lock_or_recover();
        let found_gguf = discovery
            .models
            .iter()
            .filter(|m| !m.model.format.is_mlx() && !m.model.format.is_basalt())
            .count();
        let found_mlx = discovery
            .models
            .iter()
            .filter(|m| m.model.format.is_mlx())
            .count();
        let found_basalt = discovery
            .models
            .iter()
            .filter(|m| m.model.format.is_basalt())
            .count();
        drop(discovery);

        let mlx_status = self.mlx_status.clone();
        let (use_other, save_convs, notify_idle_unload, auto_update) = {
            let s = self.backend.app.settings.lock_or_recover();
            (
                s.use_other_apps,
                s.save_conversations,
                s.notify_idle_unload,
                s.auto_update_runtimes,
            )
        };
        let idle_unload = self.backend.app.idle_unload_minutes();
        let kv_policy = self.backend.app.kv_cache_policy();
        let kv_offload_policy = self.backend.app.kv_offload_policy();
        let thermal_mode = self.backend.app.thermal_mode();
        let thermal_status = self.backend.app.thermal_status();
        let context_target = self.backend.app.context_target();
        let conv_summary = &self.conv_summary;
        let installing = self.installing_mlx;
        let checking = self.checking_updates;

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
            let age_secs =
                updates::now_unix_secs().saturating_sub(self.update_state.last_checked_secs);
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
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Engine, roles & storage settings"),
                            )
                            .child(div().text_xs().text_color(p.muted).child(
                                "Default agents by role (Code / Review / Plan), local runtimes, memory & context policy, and conversation caching.",
                            )),
                    )
                    .child(
                        Button::new("engine-settings-close")
                            .ghost()
                            .small()
                            .label("Done")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.models_show_engine = false;
                                cx.notify();
                            })),
                    ),
            )
            // Appearance & Theme preset card
            .child({
                let cur_theme = crate::theme::current_theme_config();
                let is_dark = cx.theme().mode == ThemeMode::Dark;
                let has_custom_hex = cur_theme.accent_dark.is_some() || cur_theme.accent_light.is_some();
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
                            .flex_wrap()
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child("Appearance & accent theme"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Pick a WCAG-AA accent palette or copy/paste a custom JSON theme."),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        Button::new("theme-copy-json")
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Copy)
                                            .label("Copy JSON")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let json = crate::theme::current_theme_config().to_shareable_json();
                                                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(json));
                                                this.set_notice("Copied theme JSON to clipboard.", false, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("theme-paste-json")
                                            .ghost()
                                            .xsmall()
                                            .label("Paste JSON")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let Some(raw) = cx.read_from_clipboard().and_then(|c| c.text()) else {
                                                    this.set_notice("Clipboard is empty.", true, cx);
                                                    return;
                                                };
                                                match crate::theme::ThemeConfig::from_shareable_json(&raw) {
                                                    Ok(cfg) => {
                                                        if let Err(e) = crate::theme::set_theme_config(cfg, cx) {
                                                            this.set_notice(format!("Could not save theme: {e:#}"), true, cx);
                                                        } else {
                                                            this.set_notice("Applied theme JSON.", false, cx);
                                                        }
                                                    }
                                                    Err(e) => this.set_notice(format!("{e:#}"), true, cx),
                                                }
                                            })),
                                    )
                                    .when(has_custom_hex || cur_theme.preset != crate::theme::ThemePreset::Forest, |row| {
                                        row.child(
                                            Button::new("theme-reset")
                                                .ghost()
                                                .xsmall()
                                                .label("Reset")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let _ = crate::theme::set_theme_config(
                                                        crate::theme::ThemeConfig::default(),
                                                        cx,
                                                    );
                                                    this.set_notice("Reset theme to Forest.", false, cx);
                                                })),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .flex_wrap()
                            .children(crate::theme::ThemePreset::ALL.iter().enumerate().map(|(i, &preset)| {
                                let selected = cur_theme.preset == preset && !has_custom_hex;
                                let colors = preset.colors();
                                let swatch_rgb = if is_dark { colors.0 } else { colors.4 };
                                h_flex()
                                    .id(("theme-preset-btn", i))
                                    .cursor_pointer()
                                    .px_2p5()
                                    .py_1()
                                    .gap_1p5()
                                    .items_center()
                                    .rounded(crate::design::radius::SM)
                                    .bg(if selected { p.selected } else { p.surface_subtle })
                                    .border_1()
                                    .border_color(if selected { p.accent } else { p.line })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = crate::theme::current_theme_config();
                                        next.preset = preset;
                                        next.accent_dark = None;
                                        next.accent_light = None;
                                        if let Err(e) = crate::theme::set_theme_config(next, cx) {
                                            this.set_notice(format!("Could not save theme: {e:#}"), true, cx);
                                        } else {
                                            cx.notify();
                                        }
                                    }))
                                    .child(
                                        div()
                                            .size(px(10.0))
                                            .rounded_full()
                                            .bg(gpui_kit::rgb(swatch_rgb)),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(if selected {
                                                gpui_kit::FontWeight::SEMIBOLD
                                            } else {
                                                gpui_kit::FontWeight::NORMAL
                                            })
                                            .text_color(p.text)
                                            .child(preset.label()),
                                    )
                            })),
                    )
                    // Code font & sidebar row density controls
                    .child(
                        h_flex()
                            .w_full()
                            .pt_1p5()
                            .border_t_1()
                            .border_color(p.line.opacity(0.6))
                            .items_center()
                            .justify_between()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .flex_wrap()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Code font"),
                                    )
                                    .children(crate::theme::MonoFont::ALL.iter().enumerate().map(|(fi, &font)| {
                                        let active = cur_theme.mono_font == font;
                                        Button::new(("theme-mono-font", fi))
                                            .xsmall()
                                            .when(active, |b| b.primary())
                                            .when(!active, |b| b.ghost())
                                            .label(font.label())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let mut next = crate::theme::current_theme_config();
                                                next.mono_font = font;
                                                if let Err(e) = crate::theme::set_theme_config(next, cx) {
                                                    this.set_notice(format!("Could not save font: {e:#}"), true, cx);
                                                } else {
                                                    cx.notify();
                                                }
                                            }))
                                    })),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Sidebar"),
                                    )
                                    .children(
                                        [
                                            crate::theme::SidebarDensity::Compact,
                                            crate::theme::SidebarDensity::Comfortable,
                                        ]
                                        .into_iter()
                                        .enumerate()
                                        .map(|(di, density)| {
                                            let active = cur_theme.sidebar_density == density;
                                            Button::new(("theme-sidebar-density", di))
                                                .xsmall()
                                                .when(active, |b| b.primary())
                                                .when(!active, |b| b.ghost())
                                                .label(density.label())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let mut next = crate::theme::current_theme_config();
                                                    next.sidebar_density = density;
                                                    if let Err(e) = crate::theme::set_theme_config(next, cx) {
                                                        this.set_notice(format!("Could not save sidebar density: {e:#}"), true, cx);
                                                    } else {
                                                        cx.notify();
                                                    }
                                                }))
                                        }),
                                    ),
                            ),
                    )
            })
            .child(self.render_agent_roles_card(p, cx))
            // Local runtimes card (Splash stays hidden until installed)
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
                                h_flex()
                                    .flex_wrap()
                                    .gap_1p5()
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
                                    })
                                    .when_some(
                                        match &self.splash_status {
                                            SplashRuntimeStatus::Ready { version, source } => {
                                                Some((version.clone(), source.clone()))
                                            }
                                            _ => None,
                                        },
                                        |row, (version, source)| {
                                            let text = match version.as_deref() {
                                                Some(v) => format!("Splash {v} ({source})"),
                                                None => format!("Splash ({source})"),
                                            };
                                            row.child(Tag::success().small().child(text))
                                        },
                                    )
                                    .when_some(
                                        match &self.basalt_status {
                                            BasaltRuntimeStatus::Ready { version, source } => {
                                                Some((version.clone(), source.clone()))
                                            }
                                            _ => None,
                                        },
                                        |row, (version, source)| {
                                            let text = match version.as_deref() {
                                                Some(v) => format!("Basalt {v} ({source})"),
                                                None => format!("Basalt ({source})"),
                                            };
                                            row.child(Tag::success().small().child(text))
                                        },
                                    )
                                    .child(match &self.entropy_status {
                                        EntropyRuntimeStatus::Embedded { version } => {
                                            Tag::secondary()
                                                .small()
                                                .child(format!("Entropy v{version} (embedded)"))
                                        }
                                        EntropyRuntimeStatus::UpdatedSidecar {
                                            version,
                                            embedded_version,
                                            source,
                                            ..
                                        } => Tag::success().small().child(format!(
                                            "Entropy v{version} ({source} · embedded v{embedded_version})"
                                        )),
                                    }),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_1p5()
                                    .items_center()
                                    .when(self.entropy_status.is_managed_sidecar(), |row| {
                                        row.child(
                                            Button::new("remove-entropy-sidecar")
                                                .ghost()
                                                .small()
                                                .label("Use embedded Entropy")
                                                .tooltip("Remove the updated Entropy sidecar and revert to the embedded harness")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let app = this.backend.app.clone();
                                                    let (tx, rx) = tokio::sync::oneshot::channel();
                                                    this.backend.tokio.spawn(async move {
                                                        let res = tokio::task::spawn_blocking(move || {
                                                            app.remove_entropy_sidecar()
                                                                .map_err(|e| format!("{e:#}"))
                                                        })
                                                        .await
                                                        .unwrap_or_else(|e| Err(format!("{e}")));
                                                        let _ = tx.send(res);
                                                    });
                                                    cx.spawn(async move |this, cx| {
                                                        if let Ok(res) = rx.await {
                                                            let _ = this.update(cx, |this, cx| {
                                                                match res {
                                                                    Ok(true) => {
                                                                        this.refresh_local_storage_info(cx);
                                                                        this.set_notice(
                                                                            format!(
                                                                                "Reverted to embedded Entropy v{}.",
                                                                                entropy_runtime::EMBEDDED_VERSION
                                                                            ),
                                                                            false,
                                                                            cx,
                                                                        );
                                                                    }
                                                                    Ok(false) => {
                                                                        this.refresh_local_storage_info(cx);
                                                                    }
                                                                    Err(e) => {
                                                                        this.set_notice(e, true, cx);
                                                                    }
                                                                }
                                                            });
                                                        }
                                                    })
                                                    .detach();
                                                })),
                                        )
                                    })
                                    .when(
                                        matches!(
                                            &self.splash_status,
                                            SplashRuntimeStatus::Ready { source, .. }
                                                if source == "managed"
                                        ),
                                        |row| {
                                            row.child(
                                                Button::new("remove-splash-runtime")
                                                    .ghost()
                                                    .small()
                                                    .label("Remove Splash")
                                                    .tooltip("Remove the on-demand Splash runtime from app storage")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        let app = this.backend.app.clone();
                                                        let (tx, rx) = tokio::sync::oneshot::channel();
                                                        this.backend.tokio.spawn(async move {
                                                            let res = tokio::task::spawn_blocking(move || {
                                                                app.remove_splash_runtime()
                                                                    .map_err(|e| format!("{e:#}"))
                                                            })
                                                            .await
                                                            .unwrap_or_else(|e| Err(format!("{e}")));
                                                            let _ = tx.send(res);
                                                        });
                                                        cx.spawn(async move |this, cx| {
                                                            if let Ok(res) = rx.await {
                                                                let _ = this.update(cx, |this, cx| {
                                                                    match res {
                                                                        Ok(true) => {
                                                                            this.refresh_local_storage_info(cx);
                                                                            this.set_notice(
                                                                                "Removed Splash runtime from app storage.",
                                                                                false,
                                                                                cx,
                                                                            );
                                                                        }
                                                                        Ok(false) => {
                                                                            this.refresh_local_storage_info(cx);
                                                                        }
                                                                        Err(e) => {
                                                                            this.set_notice(e, true, cx);
                                                                        }
                                                                    }
                                                                });
                                                            }
                                                        })
                                                        .detach();
                                                    })),
                                            )
                                        },
                                    )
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
                                                        "Set up MLX"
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
                            .label(
                                if mlx::is_supported_platform()
                                    || self.backend.app.hardware.basalt_supported
                                {
                                    "Auto-update local runtimes & Entropy harness in the background once a week"
                                } else {
                                    "Auto-update llama.cpp & Entropy harness in the background once a week"
                                },
                            )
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
                        "Updates install into app storage without interrupting loaded models. {last_checked_note}"
                    ))),
            )
            // Other apps discovery card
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
                    .child(div().text_xs().text_color(p.muted).child(if found_basalt > 0 {
                        format!(
                            "Found {found_gguf} usable GGUF models, {found_mlx} usable MLX models, and {found_basalt} usable Basalt models from other apps."
                        )
                    } else {
                        format!(
                            "Found {found_gguf} usable GGUF models and {found_mlx} usable MLX models from other apps."
                        )
                    })),
            )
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
                            .gap_2()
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
                            .flex_wrap()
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
                    .child(div().text_xs().text_color(p.muted).child(match idle_unload {
                        Some(m) => {
                            let after = if m >= 60 && m % 60 == 0 {
                                let h = m / 60;
                                format!("{h} hour{}", if h == 1 { "" } else { "s" })
                            } else {
                                format!("{m} minute{}", if m == 1 { "" } else { "s" })
                            };
                            format!(
                                "Unloads any idle model after {after} to free memory (saving its conversation first when enabled)."
                            )
                        }
                        None => "Models stay loaded until unloaded manually or another model needs room.".into(),
                    }))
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
            // Reserve for other apps card
            .child({
                let hw = &self.backend.app.hardware;
                let model_hw = self.backend.app.model_hardware();
                let eff_hw = self.backend.app.effective_hardware();
                let judge_bytes = eff_hw
                    .model_budget
                    .saturating_sub(model_hw.model_budget);
                let reserve_gb = self.backend.app.effective_reserved_ram_gb();
                let custom_reserve = self.backend.app.reserved_ram_gb().is_some();
                let options = hw.reserve_options();
                let has_discrete = hw.has_discrete_gpu();
                let installed = self.backend.app.installed();
                let running_first = self.backend.app.models().into_iter().find_map(|m| {
                    matches!(m.state, LoadState::Running { .. })
                        .then(|| installed.iter().find(|i| i.id == m.id))
                        .flatten()
                });
                let focus_model = running_first.or_else(|| installed.first());
                let estimated_contexts: Vec<(String, ContextEstimate)> = installed
                    .iter()
                    .take(4)
                    .map(|inst| {
                        (
                            inst.model.name.clone(),
                            self.backend.app.estimate_context(&inst.model),
                        )
                    })
                    .collect();
                let active_summary = options
                    .iter()
                    .min_by_key(|o| o.reserve_gb.abs_diff(reserve_gb))
                    .map(|o| o.summary)
                    .unwrap_or(
                        "Controls how much memory stays free for other apps and maximizes context automatically.",
                    );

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
                                    .child("Reserve for other apps"),
                            )
                            .child(
                                h_flex().gap_1().flex_wrap().children(
                                    options.into_iter().enumerate().map(|(ix, opt)| {
                                        let selected = if opt.is_system_min {
                                            !custom_reserve || reserve_gb <= opt.reserve_gb
                                        } else {
                                            reserve_gb == opt.reserve_gb
                                        };
                                        let target_val =
                                            (!opt.is_system_min).then_some(opt.reserve_gb);
                                        let ctx_suffix = focus_model
                                            .map(|inst| {
                                                let est = self
                                                    .backend
                                                    .app
                                                    .estimate_context_for_reserve(
                                                        &inst.model,
                                                        target_val,
                                                    );
                                                match (
                                                    est.effective_tokens,
                                                    est.model_max_tokens,
                                                    est.limiter,
                                                ) {
                                                    (Some(eff), Some(max), ContextLimiter::Memory) => {
                                                        format!(
                                                            " · {}: {} of {} (KV fits ~{})",
                                                            inst.model.name,
                                                            format_context(eff),
                                                            format_context(max),
                                                            format_context_approx(
                                                                est.memory_max_tokens
                                                            )
                                                        )
                                                    }
                                                    (
                                                        Some(eff),
                                                        _,
                                                        ContextLimiter::ModelCapability,
                                                    ) => format!(
                                                        " · {}: {} (full model max)",
                                                        inst.model.name,
                                                        format_context(eff)
                                                    ),
                                                    (Some(eff), _, _) => format!(
                                                        " · {}: ~{} tokens",
                                                        inst.model.name,
                                                        format_context(eff)
                                                    ),
                                                    (None, _, _) => format!(
                                                        " · {}: won't fit",
                                                        inst.model.name
                                                    ),
                                                }
                                            })
                                            .unwrap_or_default();
                                        let tip = if has_discrete {
                                            format!(
                                                "{} ({} host RAM for KV offload & cache{ctx_suffix})",
                                                opt.summary,
                                                gib(opt.ram_budget)
                                            )
                                        } else {
                                            format!(
                                                "{} ({} AI budget{ctx_suffix})",
                                                opt.summary,
                                                gib(opt.ai_budget.saturating_sub(judge_bytes))
                                            )
                                        };
                                        let mut btn = Button::new(("engine-mem-reserve", ix))
                                            .small()
                                            .label(format!("{} · {} GB", opt.label, opt.reserve_gb))
                                            .tooltip(tip);
                                        if selected {
                                            btn = btn.primary();
                                        }
                                        btn.on_click(cx.listener(move |this, _, _, cx| {
                                            if let Err(e) =
                                                this.backend.app.set_reserved_ram_gb(target_val)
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
                    .child(div().text_xs().text_color(p.muted).child(if has_discrete {
                        format!(
                            "{active_summary} Controls host RAM available for KV-cache offload & prompt cache ({} free for AI).",
                            gib(model_hw.ram_budget)
                        )
                    } else {
                        format!(
                            "{active_summary} Affects Discover model fit and automatically maximizes each model's context within the remaining {} AI budget.",
                            gib(model_hw.model_budget)
                        )
                    }))
                    .when(!estimated_contexts.is_empty(), |card| {
                        card.child(
                            h_flex()
                                .gap_1p5()
                                .flex_wrap()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("Estimated context:"),
                                )
                                .children(estimated_contexts.into_iter().map(|(name, est)| {
                                    let (lbl, color) = match (
                                        est.effective_tokens,
                                        est.model_max_tokens,
                                        est.limiter,
                                    ) {
                                        (Some(ctx), Some(max), ContextLimiter::Memory) => (
                                            format!(
                                                "{name} · {} / {} (KV ~{})",
                                                format_context(ctx),
                                                format_context(max),
                                                format_context_approx(est.memory_max_tokens)
                                            ),
                                            p.warn,
                                        ),
                                        (Some(ctx), Some(max), ContextLimiter::ModelCapability) => (
                                            format!(
                                                "{name} · {} / {} (max)",
                                                format_context(ctx),
                                                format_context(max)
                                            ),
                                            p.good,
                                        ),
                                        (Some(ctx), Some(max), ContextLimiter::UserCap) => (
                                            format!(
                                                "{name} · {} / {} (capped)",
                                                format_context(ctx),
                                                format_context(max)
                                            ),
                                            p.accent,
                                        ),
                                        (Some(ctx), _, _) => {
                                            (format!("{name} · ~{}", format_context(ctx)), p.text)
                                        }
                                        (None, _, _) if est.memory_max_tokens > 0 => (
                                            format!(
                                                "{name} · Won't fit (~{} KV left)",
                                                format_context_approx(est.memory_max_tokens)
                                            ),
                                            p.warn,
                                        ),
                                        (None, _, _) => (format!("{name} · Won't fit"), p.warn),
                                    };
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded(crate::design::radius::SM)
                                        .bg(p.bg)
                                        .border_1()
                                        .border_color(p.line)
                                        .text_size(px(11.0))
                                        .font_family(crate::design::font::MONO)
                                        .text_color(color)
                                        .child(lbl)
                                })),
                        )
                    })
            })
            // Context window limit card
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
                                    .child("Context window limit"),
                            )
                            .child(
                                h_flex().gap_1().flex_wrap().children(
                                    [
                                        ContextTarget::MaxNative,
                                        ContextTarget::Standard64k,
                                        ContextTarget::Extended128k,
                                        ContextTarget::Extended256k,
                                        ContextTarget::Extended512k,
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
                                            } else if !this.backend.app.loaded_models().is_empty() {
                                                this.set_notice(
                                                    "Context limit saved. Reload running models to apply the new context size.",
                                                    false,
                                                    cx,
                                                );
                                            } else {
                                                cx.notify();
                                            }
                                        }))
                                    }),
                                ),
                            ),
                    )
                    .child(div().text_xs().text_color(p.muted).child(
                        "Auto (Max) automatically uses the largest context that fits your AI memory budget up to each model's native limit. Choose a lower cap only if you want faster startup or room for multiple models.",
                    )),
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
                            .flex_wrap()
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
                                            } else if !this.backend.app.loaded_models().is_empty() {
                                                this.set_notice(
                                                    "KV cache precision saved. Reload running models to apply.",
                                                    false,
                                                    cx,
                                                );
                                            } else {
                                                cx.notify();
                                            }
                                        }))
                                    }),
                                ),
                            ),
                    )
                    .child(div().text_xs().text_color(p.muted).child(match kv_policy {
                        KvCachePolicy::Auto => "Uses 8-bit KV cache by default and steps Value cache to 4-bit only when needed for a GGUF model to reach target context.",
                        KvCachePolicy::AlwaysQ8 => "Always keeps 8-bit KV cache precision for GGUF models; steps down context length instead.",
                    })),
            )
            // KV cache placement card (only on discrete-GPU machines with separate VRAM & host RAM;
            // Apple Silicon Macs use unified memory where GPU/CPU share one memory pool).
            .when(self.backend.app.hardware.has_discrete_gpu(), |col| {
                col.child(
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
                                                } else if !this.backend.app.loaded_models().is_empty() {
                                                    this.set_notice(
                                                        "KV cache placement saved. Reload running models to apply.",
                                                        false,
                                                        cx,
                                                    );
                                                } else {
                                                    cx.notify();
                                                }
                                            }))
                                        }),
                                    ),
                                ),
                        )
                        .child(div().text_xs().text_color(p.muted).child(match kv_offload_policy {
                            KvOffloadPolicy::Auto => "Keeps KV on GPU VRAM when it fits; automatically offloads to host DDR RAM when needed.",
                            KvOffloadPolicy::GpuOnly => "Always keeps KV cache in GPU VRAM and steps down context length instead.",
                            KvOffloadPolicy::PreferRam => "Always offloads GGUF KV cache to host DDR RAM (--no-kv-offload), freeing GPU VRAM for weights.",
                        })),
                )
            })
            .child(
                v_flex()
                    .p_4()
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
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child("Thermal mode & speed limit"),
                                    )
                                    .when_some(thermal_status.detail.clone(), |row, detail| {
                                        let is_warm = !matches!(
                                            thermal_status.level,
                                            superviser_backend::ThermalLevel::Nominal
                                        );
                                        row.child(if is_warm {
                                            Tag::warning().small().child(detail)
                                        } else {
                                            Tag::secondary().small().child(detail)
                                        })
                                    }),
                            )
                            .child(
                                h_flex().gap_1().flex_wrap().children(
                                    superviser_backend::ThermalMode::ALL
                                        .iter()
                                        .copied()
                                        .enumerate()
                                        .map(|(ix, mode)| {
                                            let selected = thermal_mode == mode;
                                            let mut btn = Button::new(("thermal-mode-opt", ix))
                                                .small()
                                                .label(mode.label());
                                            if selected {
                                                btn = btn.primary();
                                            }
                                            btn.on_click(cx.listener(move |this, _, _, cx| {
                                                let prev = this.backend.app.thermal_mode();
                                                if let Err(e) =
                                                    this.backend.app.set_thermal_mode(mode)
                                                {
                                                    this.set_notice(format!("{e:#}"), true, cx);
                                                } else {
                                                    let app_sync = this.backend.app.clone();
                                                    this.backend.tokio.spawn(async move {
                                                        app_sync.sync_splash_gpu_share(mode).await;
                                                    });
                                                    let has_running_llama = this
                                                        .backend
                                                        .app
                                                        .loaded_models()
                                                        .iter()
                                                        .any(|(m, _)| m.model.format.is_gguf());
                                                    if prev.uses_cool_runtime_flags()
                                                        != mode.uses_cool_runtime_flags()
                                                        && has_running_llama
                                                    {
                                                        this.set_notice(
                                                            "Thermal mode saved. Cooling pauses and Splash Energy Mode apply immediately; reload running llama.cpp models to update runtime flags.",
                                                            false,
                                                            cx,
                                                        );
                                                    } else {
                                                        cx.notify();
                                                    }
                                                }
                                            }))
                                        }),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(thermal_mode.description()),
                    ),
            )
            .child(self.render_hf_token_card(cx))
    }

    fn render_cloud_split(
        &self,
        enabled_providers: &[SubscriptionProvider],
        is_dark: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let any_checking = !self.providers_checking.is_empty();
        let selected_provider = self
            .models_selected_cloud
            .or_else(|| enabled_providers.first().copied())
            .unwrap_or(SubscriptionProvider::Claude);

        let left_rail = v_flex()
            .w(px(280.0))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .bg(p.bg)
            .border_r_1()
            .border_color(p.line.opacity(0.8))
            .child(
                h_flex()
                    .flex_shrink_0()
                    .px_3()
                    .py_2()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.muted)
                            .child("SUBSCRIPTIONS"),
                    )
                    .child(
                        Button::new("subs-refresh-all")
                            .ghost()
                            .xsmall()
                            .disabled(any_checking)
                            .label(if any_checking { "Checking…" } else { "Refresh" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_subscription_providers(cx);
                            })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .relative()
                    .child(
                        div()
                            .id("models-cloud-list")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.models_list_scroll)
                            .child(
                                v_flex()
                                    .w_full()
                                    .px_2()
                                    .pb_3()
                                    .gap_1()
                                    .children(
                                        SubscriptionProvider::ALL.iter().enumerate().map(
                                            |(i, &provider)| {
                                                let enabled =
                                                    enabled_providers.contains(&provider);
                                                let is_sel = !self.models_show_engine
                                                    && selected_provider == provider;
                                                self.render_cloud_rail_row(
                                                    "cloud-rail-row",
                                                    i,
                                                    provider,
                                                    enabled,
                                                    is_sel,
                                                    false,
                                                    is_dark,
                                                    p,
                                                    cx,
                                                )
                                            },
                                        ),
                                    ),
                            ),
                    )
                    .vertical_scrollbar(&self.models_list_scroll),
            )
            .child(
                v_flex()
                    .flex_shrink_0()
                    .px_3()
                    .py_2p5()
                    .gap_1()
                    .border_t_1()
                    .border_color(p.line.opacity(0.8))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .child("Want external CLIs to use local models on this Mac instead?"),
                    )
                    .child(
                        Button::new("subs-goto-server-connect")
                            .ghost()
                            .xsmall()
                            .label("Open Server → Connect")
                            .on_click(cx.listener(|_this, _, _, cx| {
                                open_server_connect(cx);
                            })),
                    ),
            );

        let right_pane = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .relative()
            .child(
                div()
                    .id("models-cloud-detail")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.models_detail_scroll)
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(px(820.0))
                            .mx_auto()
                            .p_5()
                            .gap_4()
                            .child(if self.models_show_engine {
                                self.render_engine_settings_panel(p, cx).into_any_element()
                            } else {
                                self.render_cloud_provider_detail(
                                    selected_provider,
                                    enabled_providers.contains(&selected_provider),
                                    "cloud-sub",
                                    is_dark,
                                    p,
                                    cx,
                                )
                                .into_any_element()
                            }),
                    ),
            )
            .vertical_scrollbar(&self.models_detail_scroll);

        h_flex()
            .size_full()
            .min_h_0()
            .child(left_rail)
            .child(right_pane)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_cloud_rail_row(
        &self,
        id_prefix: &'static str,
        idx: usize,
        provider: SubscriptionProvider,
        enabled: bool,
        selected: bool,
        in_available_view: bool,
        is_dark: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let probe = self
            .provider_probes
            .get(&provider)
            .cloned()
            .unwrap_or_else(|| ProviderProbe::unknown(provider));
        let checking = self.providers_checking.contains(&provider);
        let status_dot = if checking {
            Some(p.muted)
        } else {
            match probe.auth {
                ProviderAuthState::SignedIn => Some(p.good),
                ProviderAuthState::SignedOut | ProviderAuthState::AdapterMissing => Some(p.warn),
                ProviderAuthState::NotInstalled | ProviderAuthState::Unknown => None,
            }
        };

        let discovered = self
            .provider_models
            .get(&provider)
            .map(Vec::len)
            .unwrap_or(0);
        let hidden_ids = self.backend.app.hidden_subscription_models(provider);
        let visible_count = self
            .provider_models
            .get(&provider)
            .map(|list| {
                list.iter()
                    .filter(|m| !hidden_ids.iter().any(|h| h == &m.id))
                    .count()
            })
            .unwrap_or(0);

        let right_meta: Option<(String, Hsla)> = if in_available_view {
            if discovered > 0 {
                Some((
                    format!(
                        "{visible_count} model{}",
                        if visible_count == 1 { "" } else { "s" }
                    ),
                    p.muted,
                ))
            } else {
                Some(("Latest".into(), p.good))
            }
        } else if enabled {
            Some(("In Chat".into(), p.good))
        } else if checking {
            Some(("…".into(), p.muted))
        } else {
            match probe.auth {
                ProviderAuthState::SignedIn => Some(("Ready".into(), p.muted)),
                ProviderAuthState::SignedOut => Some(("Sign in".into(), p.warn)),
                ProviderAuthState::AdapterMissing => Some(("Setup".into(), p.warn)),
                ProviderAuthState::NotInstalled => Some(("Install".into(), p.muted.opacity(0.7))),
                ProviderAuthState::Unknown => None,
            }
        };

        let subline = if in_available_view {
            let pinned = self.backend.app.subscription_model(provider);
            let default_name = pinned
                .as_deref()
                .map(|id| {
                    self.provider_models
                        .get(&provider)
                        .and_then(|list| list.iter().find(|m| m.id == id))
                        .map(|m| if m.name.is_empty() { m.id.clone() } else { m.name.clone() })
                        .unwrap_or_else(|| id.to_string())
                })
                .unwrap_or_else(|| "Latest (default)".into());
            format!("Cloud · {default_name}")
        } else {
            provider.account_label().to_string()
        };

        h_flex()
            .id((id_prefix, idx))
            .w_full()
            .px_2p5()
            .py_2()
            .gap_2p5()
            .items_center()
            .rounded(crate::design::radius::MD)
            .cursor_pointer()
            .bg(if selected {
                p.selected
            } else {
                hsla(0.0, 0.0, 0.0, 0.0)
            })
            .hover(|s| s.bg(if selected { p.selected } else { p.hover }))
            .on_click(cx.listener(move |this, _, _, cx| {
                if in_available_view {
                    this.models_selected_available = Some(AvailableSelection::Cloud(provider));
                } else {
                    this.models_selected_cloud = Some(provider);
                }
                this.models_show_engine = false;
                this.models_detail_scroll
                    .set_offset(gpui_kit::point(px(0.0), px(0.0)));
                if this
                    .provider_models
                    .get(&provider)
                    .is_none_or(Vec::is_empty)
                {
                    this.refresh_subscription_provider(provider, cx);
                }
                cx.notify();
            }))
            .child(render_provider_avatar(provider, status_dot, is_dark, p))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(12.5))
                                    .font_weight(if selected {
                                        gpui_kit::FontWeight::SEMIBOLD
                                    } else {
                                        gpui_kit::FontWeight::MEDIUM
                                    })
                                    .text_color(p.text)
                                    .truncate()
                                    .child(provider.label()),
                            )
                            .when_some(right_meta, |row, (text, color)| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(10.5))
                                        .font_weight(if enabled && !in_available_view {
                                            gpui_kit::FontWeight::SEMIBOLD
                                        } else {
                                            gpui_kit::FontWeight::NORMAL
                                        })
                                        .text_color(color)
                                        .child(text),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .truncate()
                            .child(subline),
                    ),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_cloud_provider_detail(
        &self,
        provider: SubscriptionProvider,
        enabled: bool,
        id_prefix: &'static str,
        is_dark: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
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

        let status_dot = if checking {
            Some(p.muted)
        } else {
            match probe.auth {
                ProviderAuthState::SignedIn => Some(p.good),
                ProviderAuthState::SignedOut | ProviderAuthState::AdapterMissing => Some(p.warn),
                _ => None,
            }
        };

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

        let action_status = if !probe.installed() {
            provider.install_hint().to_string()
        } else if adapter_missing {
            provider.adapter_missing_hint().to_string()
        } else if signed_out {
            format!(
                "Sign in via `{}` in Terminal, then click Refresh.",
                provider.login_command_display()
            )
        } else if enabled {
            format!("Active in Chat · {}", provider.supervision_badge())
        } else {
            format!("Ready to connect · {}", provider.supervision_badge())
        };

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
        let pinned_model_id = self.backend.app.subscription_model(provider);
        let pinned_model_label = pinned_model_id.as_deref().map(|id| {
            discovered_models
                .iter()
                .find(|m| m.id == id)
                .map(|m| if m.name.is_empty() { m.id.clone() } else { m.name.clone() })
                .unwrap_or_else(|| id.to_string())
        });

        let (_, accent_fg) = provider_brand_colors(provider, is_dark);

        v_flex()
            .gap_4()
            // Hero header
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(render_provider_avatar_lg(provider, status_dot, is_dark, p))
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
                                            .text_lg()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child(provider.label()),
                                    )
                                    .child(status_tag)
                                    .when(enabled, |row| {
                                        row.child(Tag::primary().small().child("In Chat"))
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(format!(
                                        "{} · {}",
                                        provider.account_label(),
                                        provider.description()
                                    )),
                            ),
                    ),
            )
            // Primary Action Bar
            .child(
                h_flex()
                    .p_3()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(if enabled {
                        accent_fg.opacity(0.45)
                    } else {
                        p.line
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(p.muted)
                            .child(action_status),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Button::new((id_prefix, 1usize))
                                    .ghost()
                                    .small()
                                    .disabled(checking)
                                    .label(if checking { "Checking…" } else { "Refresh" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.refresh_subscription_provider(provider, cx);
                                    })),
                            )
                            .when(cli_installed, |row| {
                                let login_cmd = provider.login_command_display();
                                row.child(
                                    Button::new((id_prefix, 2usize))
                                        .small()
                                        .when(signed_out, |b| b.primary())
                                        .label(if signed_in {
                                            "Switch account…"
                                        } else {
                                            "Log in…"
                                        })
                                        .tooltip(format!("Open Terminal and run `{login_cmd}`"))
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
                                        Button::new((id_prefix, 3usize))
                                            .small()
                                            .when(!signed_out && can_launch, |b| b.primary())
                                            .disabled(!can_launch)
                                            .label("Use in Chat")
                                            .on_click(move |_, _, cx| {
                                                open_chat_subscription(provider, cx);
                                            }),
                                    )
                                    .child(
                                        Button::new((id_prefix, 4usize))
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
                                Button::new((id_prefix, 5usize))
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
            // Default model (Latest recommended)
            .child(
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
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child("Default model"),
                                    )
                                    .child(if let Some(ref name) = pinned_model_label {
                                        Tag::secondary().small().child(name.clone())
                                    } else {
                                        Tag::success().small().child("Latest (recommended)")
                                    }),
                            )
                            .child(
                                div().text_xs().text_color(p.muted).child(
                                    if pinned_model_label.is_some() {
                                        "Pinned to a specific model. Switch back to Latest to automatically follow your provider's newest recommended release."
                                    } else {
                                        "Automatically uses your provider's latest recommended model instead of pinning a specific version number."
                                    },
                                ),
                            ),
                    )
                    .when(pinned_model_label.is_some(), |row| {
                        row.child(
                            Button::new((id_prefix, 6usize))
                                .small()
                                .label("Use latest")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Err(e) =
                                        this.backend.app.set_subscription_model(provider, None)
                                    {
                                        this.set_notice(format!("{e:#}"), true, cx);
                                    } else {
                                        this.set_notice(
                                            format!(
                                                "{} now uses its latest default model.",
                                                provider.label()
                                            ),
                                            false,
                                            cx,
                                        );
                                    }
                                })),
                        )
                    }),
            )
            // Live discovered models for Chat picker
            .child(
                v_flex()
                    .p_3p5()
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
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child(if total_models == 0 {
                                                "Available models in Chat".to_string()
                                            } else if has_hidden {
                                                format!(
                                                    "Available models in Chat ({visible_models} of {total_models} shown)"
                                                )
                                            } else {
                                                format!(
                                                    "Available models in Chat ({total_models})"
                                                )
                                            }),
                                    )
                                    .child(
                                        div().text_size(px(11.0)).text_color(p.muted).child(
                                            "Uncheck models you don't want in the Chat picker, or pin a specific default.",
                                        ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .when(has_hidden, |row| {
                                        row.child(
                                            Button::new((id_prefix, 7usize))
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
                                    .child(
                                        Button::new((id_prefix, 8usize))
                                            .ghost()
                                            .xsmall()
                                            .disabled(checking)
                                            .label(if checking {
                                                "Checking…"
                                            } else {
                                                "Refresh list"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.refresh_subscription_provider(provider, cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(if discovered_models.is_empty() {
                        div()
                            .p_2p5()
                            .rounded(px(8.0))
                            .bg(p.surface_subtle)
                            .text_xs()
                            .text_color(p.muted)
                            .child(if checking {
                                format!(
                                    "Checking {} for live subscription models…",
                                    provider.label()
                                )
                            } else if signed_out {
                                format!(
                                    "Sign in to {} first to list and filter individual models.",
                                    provider.label()
                                )
                            } else {
                                format!(
                                    "Start a {} chat once (or click Refresh list) to populate live models from your subscription. Until then, Latest (provider default) is used automatically.",
                                    provider.label()
                                )
                            })
                            .into_any_element()
                    } else {
                        let raw_for_group: Vec<superviser_backend::RawCloudModel> = discovered_models
                            .iter()
                            .map(|m| superviser_backend::RawCloudModel {
                                id: m.id.clone(),
                                name: m.name.clone(),
                                description: m.description.clone(),
                            })
                            .collect();
                        let acp_rcfg = self.backend.app.engines.cached_reasoning_config(
                            superviser_backend::AcpBackend::from_subscription_provider(provider),
                            None,
                        );
                        let families = superviser_backend::group_cloud_models(
                            provider,
                            &raw_for_group,
                            acp_rcfg.as_ref(),
                        );
                        let cur_sel = self.backend.app.subscription_model_selection(provider);
                        v_flex()
                            .gap_1p5()
                            .children(families.into_iter().enumerate().map(|(mi, fam)| {
                                let raw_ids = fam.all_raw_ids();
                                let raw_ids_toggle = raw_ids.clone();
                                let is_shown = raw_ids
                                    .iter()
                                    .any(|rid| !hidden_ids.iter().any(|h| h == rid));
                                let is_selected_fam = cur_sel
                                    .as_ref()
                                    .map(|s| s.family_id == fam.family_id)
                                    .unwrap_or_else(|| {
                                        pinned_model_id
                                            .as_deref()
                                            .is_some_and(|pid| fam.contains_raw_id(pid))
                                    });
                                let pinned_ver = cur_sel
                                    .as_ref()
                                    .filter(|s| s.family_id == fam.family_id)
                                    .and_then(|s| s.pinned_version.clone());
                                let latest_ver = fam.latest_version().cloned();
                                let latest_lbl = latest_ver
                                    .as_ref()
                                    .map(|v| v.version_label.clone())
                                    .unwrap_or_else(|| "Latest".into());
                                let latest_raw_id = latest_ver
                                    .as_ref()
                                    .map(|v| v.default_raw_id.clone())
                                    .unwrap_or_else(|| fam.family_id.clone());
                                let hint = latest_ver
                                    .as_ref()
                                    .and_then(|v| v.description.clone())
                                    .filter(|d| !d.trim().is_empty())
                                    .or_else(|| {
                                        infer_cloud_model_hint(provider, &latest_raw_id, &fam.label)
                                            .map(str::to_string)
                                    });
                                let fid_latest = fam.family_id.clone();
                                let fid_pins = fam.family_id.clone();
                                let versions = fam.versions.clone();
                                let has_multi = versions.len() > 1;
                                let def_reason_lbl = fam.default_reasoning.label();

                                v_flex()
                                    .px_2p5()
                                    .py_2()
                                    .gap_1p5()
                                    .rounded(px(7.0))
                                    .bg(p.surface_subtle)
                                    .border_1()
                                    .border_color(if is_selected_fam {
                                        accent_fg.opacity(0.4)
                                    } else {
                                        p.line.opacity(0.5)
                                    })
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                h_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .gap_2()
                                                    .items_start()
                                                    .child(
                                                        Checkbox::new((id_prefix, 1000 + mi))
                                                            .checked(is_shown)
                                                            .on_click(cx.listener(
                                                                move |this, checked: &bool, _, cx| {
                                                                    if let Err(e) = this
                                                                        .backend
                                                                        .app
                                                                        .set_subscription_models_visible(
                                                                            provider,
                                                                            &raw_ids_toggle,
                                                                            *checked,
                                                                        )
                                                                    {
                                                                        this.set_notice(
                                                                            format!("{e:#}"),
                                                                            true,
                                                                            cx,
                                                                        );
                                                                        return;
                                                                    }
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        v_flex()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .gap_0p5()
                                                            .child(
                                                                h_flex()
                                                                    .gap_1p5()
                                                                    .items_center()
                                                                    .flex_wrap()
                                                                    .child(
                                                                        div()
                                                                            .text_xs()
                                                                            .font_weight(
                                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                                            )
                                                                            .text_color(if is_shown {
                                                                                p.text
                                                                            } else {
                                                                                p.muted
                                                                            })
                                                                            .child(fam.label.clone()),
                                                                    )
                                                                    .when(latest_lbl != "Default", |r| {
                                                                        r.child(
                                                                            Tag::secondary()
                                                                                .small()
                                                                                .child(format!("Latest {latest_lbl}")),
                                                                        )
                                                                    })
                                                                    .when(!fam.supported_reasoning.is_empty(), |r| {
                                                                        r.child(
                                                                            div()
                                                                                .text_size(px(10.0))
                                                                                .text_color(p.muted)
                                                                                .child(format!("Default thinking: {def_reason_lbl}")),
                                                                        )
                                                                    }),
                                                            )
                                                            .when_some(hint, |col, h| {
                                                                col.child(
                                                                    div()
                                                                        .text_size(px(11.0))
                                                                        .text_color(p.muted)
                                                                        .child(h),
                                                                )
                                                            }),
                                                    ),
                                            )
                                            .child(if is_selected_fam && pinned_ver.is_none() {
                                                Tag::primary()
                                                    .small()
                                                    .child("Default · Latest")
                                                    .into_any_element()
                                            } else {
                                                let latest_raw = latest_raw_id.clone();
                                                Button::new((id_prefix, 2000 + mi))
                                                    .ghost()
                                                    .xsmall()
                                                    .disabled(!is_shown)
                                                    .label("Use latest")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        let sel = superviser_backend::CloudModelSelection::latest(
                                                            fid_latest.clone(),
                                                        );
                                                        if let Err(e) = this
                                                            .backend
                                                            .app
                                                            .set_subscription_model_selection(
                                                                provider,
                                                                Some(sel),
                                                                Some(latest_raw.clone()),
                                                            )
                                                        {
                                                            this.set_notice(format!("{e:#}"), true, cx);
                                                        } else {
                                                            cx.notify();
                                                        }
                                                    }))
                                                    .into_any_element()
                                            }),
                                    )
                                    .when(has_multi && is_shown, |card| {
                                        card.child(
                                            h_flex()
                                                .pl_6()
                                                .gap_1()
                                                .flex_wrap()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_size(px(10.0))
                                                        .text_color(p.muted)
                                                        .child("Lock version:"),
                                                )
                                                .children(versions.into_iter().enumerate().map(|(vi, ver)| {
                                                    let is_this_pin = is_selected_fam
                                                        && pinned_ver.as_deref() == Some(ver.version_key.as_str());
                                                    let fid_p = fid_pins.clone();
                                                    let vk = ver.version_key.clone();
                                                    let raw = ver.default_raw_id.clone();
                                                    Button::new((id_prefix, 4000 + mi * 100 + vi))
                                                        .xsmall()
                                                        .when(is_this_pin, |b| b.primary())
                                                        .when(!is_this_pin, |b| b.ghost())
                                                        .label(ver.version_label.clone())
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            let sel = superviser_backend::CloudModelSelection::pinned(
                                                                fid_p.clone(),
                                                                vk.clone(),
                                                                Some(raw.clone()),
                                                            );
                                                            if let Err(e) = this
                                                                .backend
                                                                .app
                                                                .set_subscription_model_selection(
                                                                    provider,
                                                                    Some(sel),
                                                                    Some(raw.clone()),
                                                                )
                                                            {
                                                                this.set_notice(format!("{e:#}"), true, cx);
                                                            } else {
                                                                cx.notify();
                                                            }
                                                        }))
                                                })),
                                        )
                                    })
                            }))
                            .into_any_element()
                    }),
            )
            // Technical details
            .child(
                v_flex()
                    .p_3()
                    .gap_1p5()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child("Connection details"),
                    )
                    .when_some(probe.acp_command.as_ref(), |card, cmd| {
                        card.child(spec_row("ACP command", &cmd.display, p))
                    })
                    .when_some(
                        probe.detail.as_deref().filter(|d| !d.is_empty()),
                        |card, detail| card.child(spec_row("Account status", detail, p)),
                    )
                    .child(spec_row("Supervision", provider.supervision_badge(), p))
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
                    }),
            )
    }

    fn render_hf_faster_downloads_banner(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        h_flex()
            .px_3()
            .py_2()
            .gap_3()
            .items_center()
            .justify_between()
            .rounded(px(9.0))
            .bg(p.surface_subtle)
            .border_1()
            .border_color(p.line)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(p.muted)
                    .child("Tip: Model downloads can be faster if you log in to Hugging Face CLI (higher rate limits and access to gated models)."),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_1p5()
                    .items_center()
                    .child(
                        Button::new("disc-hf-cli-login")
                            .small()
                            .label("Log in to Hugging Face CLI")
                            .tooltip("Opens Terminal to sign in with Hugging Face CLI (`hf auth login`)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.launch_hf_cli_login(cx);
                            })),
                    )
                    .child(
                        Button::new("disc-hf-cli-recheck")
                            .ghost()
                            .xsmall()
                            .label("Check again")
                            .tooltip("Recheck whether Hugging Face CLI sign-in is active")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_hf_auth_status(cx);
                            })),
                    ),
            )
    }

    fn render_hf_token_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let hf_source = self.connect_info.hf_token_source;
        let hf_keychain_set = self.connect_info.hf_keychain_token_set;
        let token_blank = self.hf_token_input.read(cx).value().trim().is_empty();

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
                            .child("Hugging Face (faster downloads & gated models)"),
                    )
                    .child(match hf_source {
                        Some(src) => Tag::success().small().child(src.label()),
                        None => Tag::secondary().small().child("Not signed in"),
                    }),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child("Model downloads can be faster if you log in to Hugging Face CLI (higher rate limits and access to gated models). Agent Superviser automatically uses your CLI login, or you can paste an access token below to save in Keychain."),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(
                        Button::new("engine-hf-cli-login")
                            .small()
                            .when(hf_source.is_none(), |b| b.primary())
                            .label(if hf_source == Some(secrets::HfTokenSource::Cli) {
                                "Re-authenticate Hugging Face CLI"
                            } else {
                                "Log in to Hugging Face CLI"
                            })
                            .tooltip("Opens Terminal to sign in with Hugging Face CLI (`hf auth login`)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.launch_hf_cli_login(cx);
                            })),
                    )
                    .child(
                        Button::new("engine-hf-cli-recheck")
                            .ghost()
                            .small()
                            .label("Check again")
                            .tooltip("Recheck Hugging Face CLI and Keychain sign-in status")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_hf_auth_status(cx);
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.hf_token_input)))
                    .child(
                        Button::new("save-hf-token")
                            .when(hf_source.is_some(), |b| b.primary())
                            .small()
                            .disabled(token_blank)
                            .label("Save")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_hf_token(window, cx);
                            })),
                    )
                    .when(hf_keychain_set, |row| {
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

fn section_eyebrow(label: &'static str, p: crate::theme::Palette) -> impl IntoElement {
    div()
        .px_2p5()
        .pt_2()
        .pb_1()
        .text_size(px(10.5))
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .text_color(p.muted.opacity(0.85))
        .child(label)
}

fn spec_row(label: &'static str, value: &str, p: crate::theme::Palette) -> impl IntoElement {
    h_flex()
        .justify_between()
        .items_center()
        .gap_3()
        .child(
            div()
                .flex_shrink_0()
                .text_xs()
                .text_color(p.muted)
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(p.text)
                .text_right()
                .truncate()
                .child(value.to_string()),
        )
}

fn provider_monogram(provider: SubscriptionProvider) -> &'static str {
    match provider {
        SubscriptionProvider::Claude => "Cl",
        SubscriptionProvider::Codex => "Cx",
        SubscriptionProvider::Antigravity => "Ag",
        SubscriptionProvider::OpenCodeGo => "Oc",
    }
}

/// Signature brand-inspired colors for each subscription provider without bundling trademarked logos.
fn provider_brand_colors(provider: SubscriptionProvider, is_dark: bool) -> (Hsla, Hsla) {
    let (h, s, fg_l) = match provider {
        // Warm Anthropic terracotta / coral
        SubscriptionProvider::Claude => (16.0 / 360.0, 0.76, if is_dark { 0.66 } else { 0.44 }),
        // Crisp OpenAI / Codex emerald-teal
        SubscriptionProvider::Codex => (158.0 / 360.0, 0.66, if is_dark { 0.56 } else { 0.34 }),
        // Google / Gemini sapphire blue
        SubscriptionProvider::Antigravity => (218.0 / 360.0, 0.84, if is_dark { 0.68 } else { 0.46 }),
        // OpenCode Go violet-indigo
        SubscriptionProvider::OpenCodeGo => (264.0 / 360.0, 0.68, if is_dark { 0.72 } else { 0.48 }),
    };
    let fg = hsla(h, s, fg_l, 1.0);
    let bg = hsla(h, s, fg_l, if is_dark { 0.18 } else { 0.13 });
    (bg, fg)
}

fn render_provider_avatar(
    provider: SubscriptionProvider,
    status_dot: Option<Hsla>,
    is_dark: bool,
    p: crate::theme::Palette,
) -> impl IntoElement {
    let (bg, fg) = provider_brand_colors(provider, is_dark);
    div()
        .relative()
        .w(px(28.0))
        .h(px(28.0))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(7.0))
        .bg(bg)
        .border_1()
        .border_color(fg.opacity(0.38))
        .text_size(px(11.0))
        .font_weight(gpui_kit::FontWeight::BOLD)
        .text_color(fg)
        .child(provider_monogram(provider))
        .when_some(status_dot, |box_, dot| {
            box_.child(
                div()
                    .absolute()
                    .right(px(-2.0))
                    .bottom(px(-2.0))
                    .w(px(7.5))
                    .h(px(7.5))
                    .rounded_full()
                    .bg(dot)
                    .border_1()
                    .border_color(p.bg),
            )
        })
}

fn render_provider_avatar_lg(
    provider: SubscriptionProvider,
    status_dot: Option<Hsla>,
    is_dark: bool,
    p: crate::theme::Palette,
) -> impl IntoElement {
    let (bg, fg) = provider_brand_colors(provider, is_dark);
    div()
        .relative()
        .w(px(42.0))
        .h(px(42.0))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(10.0))
        .bg(bg)
        .border_1()
        .border_color(fg.opacity(0.42))
        .text_base()
        .font_weight(gpui_kit::FontWeight::BOLD)
        .text_color(fg)
        .child(provider_monogram(provider))
        .when_some(status_dot, |box_, dot| {
            box_.child(
                div()
                    .absolute()
                    .right(px(-2.0))
                    .bottom(px(-2.0))
                    .w(px(9.5))
                    .h(px(9.5))
                    .rounded_full()
                    .bg(dot)
                    .border_1()
                    .border_color(p.bg),
            )
        })
}

fn infer_cloud_model_hint(
    provider: SubscriptionProvider,
    id: &str,
    name: &str,
) -> Option<&'static str> {
    let hay = format!("{} {}", id.to_ascii_lowercase(), name.to_ascii_lowercase());
    if hay.contains("opus") {
        Some("Opus class · Deepest reasoning & complex refactors")
    } else if hay.contains("sonnet") {
        Some("Sonnet class · Balanced everyday coding & speed")
    } else if hay.contains("haiku") {
        Some("Haiku class · Fastest, lightweight edits & quick replies")
    } else if hay.contains("flash-lite") || hay.contains("flash_lite") || hay.contains("lite") {
        Some("Lite class · Ultra-fast responses for lightweight tasks")
    } else if hay.contains("flash") {
        Some("Flash class · Fast, responsive everyday coding")
    } else if hay.contains("mini") || hay.contains("nano") || hay.contains("spark") {
        Some("Fast class · Lower latency & lighter quota usage")
    } else if hay.contains("pro") || hay.contains("ultra") || hay.contains("neon") || hay.contains("max") {
        Some("Frontier class · Deepest reasoning & multi-file engineering")
    } else if hay.contains("codex") {
        Some("Codex class · Agentic software engineering")
    } else if hay.contains("default") || hay.contains("latest") || hay.contains("auto") {
        Some("Tracks your provider's latest recommended release")
    } else {
        match provider {
            SubscriptionProvider::OpenCodeGo => Some("OpenCode Go subscription model"),
            _ => None,
        }
    }
}

fn model_monogram(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|c: char| c.is_whitespace() || c == '-' || c == '_')
        .filter(|w| !w.is_empty())
        .collect();
    if words.len() >= 2 {
        let a = words[0].chars().next().unwrap_or('M');
        let b = words[1].chars().next().unwrap_or(' ');
        format!("{}{}", a.to_ascii_uppercase(), b.to_ascii_uppercase())
    } else if let Some(first) = words.first() {
        first
            .chars()
            .take(2)
            .collect::<String>()
            .to_ascii_uppercase()
    } else {
        "AI".into()
    }
}

fn format_tint(format: ModelFormat, p: crate::theme::Palette) -> (Hsla, Hsla) {
    match format {
        ModelFormat::Gguf => (p.chip, p.muted),
        ModelFormat::Mlx => (p.accent.opacity(0.16), p.accent),
        ModelFormat::Splash => (p.warn.opacity(0.18), p.warn),
        ModelFormat::Moeshift => (p.good.opacity(0.16), p.good),
        ModelFormat::Basalt => (p.good.opacity(0.16), p.good),
    }
}

fn render_model_avatar(
    name: &str,
    format: ModelFormat,
    status_dot: Option<Hsla>,
    p: crate::theme::Palette,
) -> impl IntoElement {
    let (bg, fg) = format_tint(format, p);
    div()
        .relative()
        .w(px(26.0))
        .h(px(26.0))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .bg(bg)
        .border_1()
        .border_color(fg.opacity(0.28))
        .text_size(px(10.0))
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .text_color(fg)
        .child(model_monogram(name))
        .when_some(status_dot, |box_, dot| {
            box_.child(
                div()
                    .absolute()
                    .right(px(-2.0))
                    .bottom(px(-2.0))
                    .w(px(7.0))
                    .h(px(7.0))
                    .rounded_full()
                    .bg(dot)
                    .border_1()
                    .border_color(p.bg),
            )
        })
}

fn render_model_avatar_lg(
    name: &str,
    format: ModelFormat,
    status_dot: Option<Hsla>,
    p: crate::theme::Palette,
) -> impl IntoElement {
    let (bg, fg) = format_tint(format, p);
    div()
        .relative()
        .w(px(40.0))
        .h(px(40.0))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(10.0))
        .bg(bg)
        .border_1()
        .border_color(fg.opacity(0.32))
        .text_sm()
        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
        .text_color(fg)
        .child(model_monogram(name))
        .when_some(status_dot, |box_, dot| {
            box_.child(
                div()
                    .absolute()
                    .right(px(-2.0))
                    .bottom(px(-2.0))
                    .w(px(9.0))
                    .h(px(9.0))
                    .rounded_full()
                    .bg(dot)
                    .border_1()
                    .border_color(p.bg),
            )
        })
}

fn runtime_name_for_format(format: ModelFormat) -> &'static str {
    match format {
        ModelFormat::Gguf => "llama.cpp (bundled)",
        ModelFormat::Mlx => "mlx-lm (Apple Silicon)",
        ModelFormat::Splash => "Splash (on-demand · M3+)",
        ModelFormat::Moeshift => "MoEShift (SSD streaming)",
        ModelFormat::Basalt => "Basalt (on-demand · Blackwell)",
    }
}

fn find_installed_variant<'a>(
    model: &CatalogModel,
    installed: &'a [installed::InstalledModel],
) -> Option<&'a installed::InstalledModel> {
    let catalog_id = installed::model_id(model);
    installed.iter().find(|m| {
        m.id == catalog_id
            || (m.model.format == model.format
                && (m.model.repo.eq_ignore_ascii_case(&model.repo)
                    || (model.format.is_moeshift()
                        && !model.arch.is_empty()
                        && m.model.arch.eq_ignore_ascii_case(&model.arch)
                        && installed::normalized_model_name(&m.model.name)
                            == installed::normalized_model_name(&model.name))))
    })
}

fn variant_state_rank(
    installed: bool,
    loaded_state: Option<&LoadState>,
    downloading: bool,
) -> u8 {
    if installed {
        match loaded_state {
            Some(LoadState::Running { .. }) => 0,
            Some(LoadState::Loading { .. }) => 1,
            _ => 2,
        }
    } else if downloading {
        3
    } else {
        4
    }
}

fn variant_display_rank(
    model: &CatalogModel,
    installed: &[installed::InstalledModel],
    loaded: &[superviser_backend::LoadedModel],
    downloads: &HashMap<String, (DownloadEvent, Instant, u64)>,
) -> (u8, u8) {
    let local = find_installed_variant(model, installed);
    let loaded_state = local
        .and_then(|l| loaded.iter().find(|m| m.id == l.id))
        .map(|m| &m.state);
    let downloading = downloads.contains_key(&installed::model_id(model));
    (
        variant_state_rank(local.is_some(), loaded_state, downloading),
        model.format.sort_order(),
    )
}

fn format_tradeoff_copy(format: ModelFormat) -> (&'static str, &'static str) {
    match format {
        ModelFormat::Gguf => (
            "Default · Best compatibility & accuracy",
            "Runs on bundled llama.cpp with Unsloth dynamic quant accuracy, disk conversation resume, optional vision/Engram add-ons, and compatibility with LM Studio & Ollama. Slower on newer Apple Silicon.",
        ),
        ModelFormat::Mlx => (
            "Faster · Apple Silicon native",
            "Faster than GGUF on Apple Silicon unified memory while keeping most accuracy. Apple Silicon only; runs text-only via mlx-lm (no image attachments or disk conversation resume).",
        ),
        ModelFormat::Splash => (
            "Fastest · M3+ Metal & DFlash 2 (on-demand)",
            "Fastest decode and multi-agent concurrency on M3+ Macs (macOS 26.4+) using model-specific Metal kernels, DFlash 2 speculative decoding, 4-bit KV (nvfp4 / q4_gs32_zpf16), and live Energy Mode (--gpu-share). Trades some quant/add-on flexibility for peak speed; downloads Splash on demand on first use.",
        ),
        ModelFormat::Moeshift => (
            "Low RAM · SSD expert streaming (16 GB+ Macs)",
            "Streams routed MoE experts read-only from SSD on demand via MoEShift (Metal), keeping active RAM compact (~5.5 GB for Qwen4 35B-A3B, ~8.5 GB for NemoChonk Nano 95B-A7B). Runs on any Apple Silicon Mac; uses extra SSD space for the one-time expert extraction.",
        ),
        ModelFormat::Basalt => (
            "NVIDIA Blackwell · Native NVFP4 & VRAM+RAM MoE offload",
            "Custom CUDA 13 kernels for RTX 50-series (sm_120) and DGX/RTX Spark (sm_121) with bundled drafters, dynamic vision, and hybrid VRAM + host RAM MoE offloading. Downloads Basalt on demand on first use.",
        ),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn promotes_running_and_downloaded_variants_above_uninstalled_ones() {
        let catalog = Catalog::bundled();
        let gguf = catalog
            .models
            .iter()
            .find(|m| m.name == "Qwen4 35B-A3B" && m.format == ModelFormat::Gguf)
            .unwrap()
            .clone();
        let mlx = catalog
            .models
            .iter()
            .find(|m| m.name == "Qwen4 35B-A3B" && m.format == ModelFormat::Mlx)
            .unwrap()
            .clone();
        let splash = catalog
            .models
            .iter()
            .find(|m| m.name == "Qwen4 35B-A3B" && m.format == ModelFormat::Splash)
            .unwrap()
            .clone();
        let moeshift = catalog
            .models
            .iter()
            .find(|m| m.name == "Qwen4 35B-A3B" && m.format == ModelFormat::Moeshift)
            .unwrap()
            .clone();

        let downloads = HashMap::new();
        let empty_loaded: Vec<superviser_backend::LoadedModel> = Vec::new();

        let mut variants = [&gguf, &mlx, &splash, &moeshift];
        variants.sort_by_key(|m| variant_display_rank(m, &[], &empty_loaded, &downloads));
        assert_eq!(
            variants.iter().map(|m| m.format).collect::<Vec<_>>(),
            vec![ModelFormat::Gguf, ModelFormat::Mlx, ModelFormat::Splash, ModelFormat::Moeshift]
        );

        let installed_splash = vec![installed::InstalledModel {
            id: installed::model_id(&splash),
            alias: installed::alias_for(&splash.repo, splash.format),
            model: splash.clone(),
            installed_at: String::new(),
            source: Source::App,
            dir: std::path::PathBuf::new(),
        }];
        variants.sort_by_key(|m| {
            variant_display_rank(m, &installed_splash, &empty_loaded, &downloads)
        });
        assert_eq!(
            variants.iter().map(|m| m.format).collect::<Vec<_>>(),
            vec![ModelFormat::Splash, ModelFormat::Gguf, ModelFormat::Mlx, ModelFormat::Moeshift]
        );

        let running = LoadState::Running { context: 65_536 };
        let loading = LoadState::Loading { progress: Some(0.5), stage: None };
        let mut by_state = vec![
            (ModelFormat::Gguf, variant_state_rank(false, None, false)),
            (ModelFormat::Mlx, variant_state_rank(true, Some(&running), false)),
            (ModelFormat::Splash, variant_state_rank(true, None, false)),
        ];
        by_state.sort_by_key(|(fmt, rank)| (*rank, fmt.sort_order()));
        assert_eq!(
            by_state.into_iter().map(|(fmt, _)| fmt).collect::<Vec<_>>(),
            vec![ModelFormat::Mlx, ModelFormat::Splash, ModelFormat::Gguf]
        );
        assert!(variant_state_rank(true, Some(&running), false) < variant_state_rank(true, Some(&loading), false));
        assert!(variant_state_rank(true, Some(&loading), false) < variant_state_rank(true, None, false));
        assert!(variant_state_rank(true, None, false) < variant_state_rank(false, None, true));
        assert!(variant_state_rank(false, None, true) < variant_state_rank(false, None, false));
    }

    #[test]
    fn builds_compact_model_monograms() {
        assert_eq!(model_monogram("Qwen4 35B-A3B"), "Q3");
        assert_eq!(model_monogram("Gemma 4 12B"), "G4");
        assert_eq!(model_monogram("Inkling 2 Mini"), "I2");
        assert_eq!(model_monogram("Flint"), "FL");
    }

    #[test]
    fn every_cloud_provider_has_brand_monogram_and_model_hints() {
        for &provider in SubscriptionProvider::ALL {
            assert_eq!(provider_monogram(provider).len(), 2);
        }
        assert!(
            infer_cloud_model_hint(SubscriptionProvider::Claude, "claude-opus", "Claude Opus")
                .unwrap()
                .contains("Opus")
        );
        assert!(
            infer_cloud_model_hint(SubscriptionProvider::Antigravity, "gemini-flash", "Flash")
                .unwrap()
                .contains("Flash")
        );
    }
}
