//! Settings → Status tab (Server Mode default): server lifecycle controls (Stop/Start/Quit),
//! live telemetry & connection statistics, served models & memory budget, connected clients,
//! per-model usage breakdown, and live/recent API request feed.

use std::f32::consts::{FRAC_PI_2, FRAC_PI_3};
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::component::plot::shape::{Arc as PlotArc, ArcData};
use gpui_kit::{Bounds, PathBuilder, Pixels, canvas, point};
use superviser_backend::StartupModelPolicy;
use superviser_core::autostart;
use superviser_guard::{ClientStats, ModelStats, ProxyStatsSnapshot};

use super::*;

impl SettingsWindow {
    pub(super) fn stop_server_async(&mut self, cx: &mut Context<Self>) {
        if self.server_transitioning {
            return;
        }
        self.server_transitioning = true;
        self.confirm_stop_server = false;
        self.connection_probe = None;
        cx.notify();

        let rx = self.backend.stop_server();
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.server_transitioning = false;
                if res.is_ok() {
                    this.set_notice(
                        "Server stopped and models unloaded. Click Start server when you're ready.",
                        false,
                        cx,
                    );
                } else {
                    this.set_notice("Stopping the server was interrupted.", true, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn start_server_async(&mut self, cx: &mut Context<Self>) {
        if self.server_transitioning {
            return;
        }
        self.server_transitioning = true;
        self.confirm_stop_server = false;
        self.connection_probe = None;
        cx.notify();

        let rx = self.backend.start_server();
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.server_transitioning = false;
                match res {
                    Ok(Ok(())) => {
                        this.refresh_connect_info(cx);
                        this.set_notice("Local guarded server started.", false, cx);
                    }
                    Ok(Err(err)) => {
                        this.set_notice(format!("Could not start server: {err}"), true, cx);
                    }
                    Err(_) => {
                        this.set_notice("Server startup was interrupted.", true, cx);
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn render_status_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let proxy_stats = self.backend.app.proxy_stats();
        let guard_running = proxy_stats.is_some();
        let connect_models = self.backend.app.connect_models();
        let active_reqs_count = proxy_stats
            .as_ref()
            .map_or(0, |s| s.active_requests.len());
        let loaded_models_count = self
            .backend
            .app
            .models()
            .iter()
            .filter(|m| !matches!(m.state, LoadState::Failed { .. }))
            .count();
        let needs_quit_confirm = active_reqs_count > 0 || loaded_models_count > 0;

        let llama_ver = self.connect_info.llama_ver.clone();
        let runtime_summary = {
            let mut parts = Vec::new();
            let llama_part = match self.llama_info.as_ref() {
                Some(info) => match info.version.as_deref() {
                    Some(v) => format!("llama.cpp {v} ({})", info.source),
                    None => format!("llama.cpp ({})", info.source),
                },
                None => llama_ver,
            };
            parts.push(llama_part);
            if mlx::is_supported_platform() {
                let mlx_part = match &self.mlx_status {
                    MlxRuntimeStatus::Ready {
                        label,
                        version,
                        source,
                        ..
                    } => match version {
                        Some(v) => format!("{label} {v} ({source})"),
                        None => format!("{label} ({source})"),
                    },
                    MlxRuntimeStatus::NotInstalled { .. } => {
                        "MLX auto-installs on first MLX load".into()
                    }
                    MlxRuntimeStatus::UnsupportedPlatform => String::new(),
                };
                if !mlx_part.is_empty() {
                    parts.push(mlx_part);
                }
            }
            if let SplashRuntimeStatus::Ready { version, source } = &self.splash_status {
                let splash_part = match version.as_deref() {
                    Some(v) => format!("Splash {v} ({source})"),
                    None => format!("Splash ({source})"),
                };
                parts.push(splash_part);
            }
            if let MoeshiftRuntimeStatus::Ready { version, source } = &self.moeshift_status {
                let moeshift_part = match version.as_deref() {
                    Some(v) => format!("MoEShift {v} ({source})"),
                    None => format!("MoEShift ({source})"),
                };
                parts.push(moeshift_part);
            }
            if let BasaltRuntimeStatus::Ready { version, source } = &self.basalt_status {
                let basalt_part = match version.as_deref() {
                    Some(v) => format!("Basalt {v} ({source})"),
                    None => format!("Basalt ({source})"),
                };
                parts.push(basalt_part);
            }
            let entropy_part = match &self.entropy_status {
                EntropyRuntimeStatus::Embedded { version } => {
                    format!("Entropy v{version} (embedded)")
                }
                EntropyRuntimeStatus::UpdatedSidecar {
                    version, source, ..
                } => format!("Entropy v{version} ({source})"),
            };
            parts.push(entropy_part);
            parts.join(" · ")
        };

        let status_pill = match &proxy_stats {
            Some(stats) => {
                let active_n = stats.active_requests.len();
                let (dot, text) = if active_n > 0 {
                    (
                        p.accent,
                        format!(
                            "Active ({active_n} in flight) · {} · Up {}",
                            stats.listen_addr,
                            format_uptime(stats.uptime_secs)
                        ),
                    )
                } else {
                    (
                        p.good,
                        format!(
                            "Listening on {} · Up {}",
                            stats.listen_addr,
                            format_uptime(stats.uptime_secs)
                        ),
                    )
                };
                h_flex()
                    .flex_shrink_0()
                    .gap_1p5()
                    .items_center()
                    .px_2p5()
                    .py_1()
                    .rounded(px(999.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(if active_n > 0 { p.accent } else { p.line })
                    .child(div().size(px(7.0)).rounded_full().bg(dot))
                    .child(
                        div()
                            .text_xs()
                            .font_family(crate::design::font::MONO)
                            .text_color(p.text)
                            .child(text),
                    )
            }
            None => h_flex()
                .flex_shrink_0()
                .gap_1p5()
                .items_center()
                .px_2p5()
                .py_1()
                .rounded(px(999.0))
                .bg(p.panel)
                .border_1()
                .border_color(p.warn)
                .child(div().size(px(7.0)).rounded_full().bg(p.warn))
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(p.warn)
                        .child("Server stopped"),
                ),
        };

        let subtitle = if guard_running {
            "Monitor served models, memory, and live requests. Closing this window keeps the server running in the menu bar."
        } else {
            "The local API server is stopped and all models are unloaded. Start it again whenever you want to serve requests."
        };

        let lifecycle_controls = if self.confirm_stop_server && guard_running {
            h_flex()
                .flex_shrink_0()
                .gap_1p5()
                .items_center()
                .child(
                    div()
                        .text_xs()
                        .text_color(p.warn)
                        .child(if active_reqs_count > 0 {
                            format!("{active_reqs_count} in flight — stop anyway?")
                        } else {
                            "Stop the local server?".to_string()
                        }),
                )
                .child(
                    Button::new("status-confirm-stop")
                        .danger()
                        .small()
                        .disabled(self.server_transitioning)
                        .label("Stop server")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.stop_server_async(cx);
                        })),
                )
                .child(
                    Button::new("status-cancel-stop")
                        .ghost()
                        .small()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_stop_server = false;
                            cx.notify();
                        })),
                )
        } else if self.confirm_quit_app {
            h_flex()
                .flex_shrink_0()
                .gap_1p5()
                .items_center()
                .child(
                    div()
                        .text_xs()
                        .text_color(p.warn)
                        .child(if active_reqs_count > 0 {
                            format!(
                                "{active_reqs_count} request{} in flight — quit anyway?",
                                if active_reqs_count == 1 { "" } else { "s" }
                            )
                        } else if loaded_models_count > 0 {
                            format!(
                                "{loaded_models_count} model{} loaded — quit app?",
                                if loaded_models_count == 1 { "" } else { "s" }
                            )
                        } else {
                            "Quit Agent Superviser?".to_string()
                        }),
                )
                .child(
                    Button::new("status-confirm-quit")
                        .danger()
                        .small()
                        .label("Quit app")
                        .on_click(|_, _, cx| {
                            cx.quit();
                        }),
                )
                .child(
                    Button::new("status-cancel-quit")
                        .ghost()
                        .small()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_quit_app = false;
                            cx.notify();
                        })),
                )
        } else {
            h_flex()
                .flex_shrink_0()
                .gap_1p5()
                .items_center()
                .child(if guard_running {
                    Button::new("status-stop-server")
                        .danger()
                        .small()
                        .disabled(self.server_transitioning)
                        .label(if self.server_transitioning {
                            "Stopping…"
                        } else {
                            "Stop server"
                        })
                        .tooltip("Unload running models and stop listening for API requests")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if active_reqs_count > 0 || loaded_models_count > 0 {
                                this.confirm_quit_app = false;
                                this.confirm_stop_server = true;
                                cx.notify();
                            } else {
                                this.stop_server_async(cx);
                            }
                        }))
                        .into_any_element()
                } else {
                    Button::new("status-start-server")
                        .primary()
                        .small()
                        .disabled(self.server_transitioning)
                        .label(if self.server_transitioning {
                            "Starting…"
                        } else {
                            "Start server"
                        })
                        .tooltip("Start listening on the local guarded API endpoint")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.start_server_async(cx);
                        }))
                        .into_any_element()
                })
                .child(
                    Button::new("status-quit-app")
                        .ghost()
                        .small()
                        .label("Quit app")
                        .tooltip("Save conversations, shut down server, and quit Agent Superviser (⌘Q)")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if needs_quit_confirm {
                                this.confirm_stop_server = false;
                                this.confirm_quit_app = true;
                                cx.notify();
                            } else {
                                cx.quit();
                            }
                        })),
                )
        };

        v_flex()
            .gap_3()
            // Page header with live server status pill and quick shutdown controls
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_start()
                            .gap_3()
                            .flex_wrap()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w(px(260.0))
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
                                                    .child("Server status"),
                                            )
                                            .child(status_pill),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(subtitle),
                                    ),
                            )
                            .child(lifecycle_controls),
                    ),
            )
            // Live Server Status, Telemetry & Connection Statistics dashboard
            .child(self.render_server_stats_card(
                proxy_stats.as_ref(),
                &connect_models,
                &runtime_summary,
                p,
                cx,
            ))
            // Persistent Local Impact & Usage History ("Wrapped"-style summary)
            .child(self.render_usage_history_card(p, cx))
            // Startup & Mac restart automation (auto-launch + optional startup model loading)
            .child(self.render_server_startup_card(&connect_models, p, cx))
            .child(
                h_flex().pt_1().child(
                    Button::new("status-open-about")
                        .ghost()
                        .xsmall()
                        .label(format!(
                            "Agent Superviser v{}",
                            env!("CARGO_PKG_VERSION")
                        ))
                        .tooltip("About Agent Superviser")
                        .on_click(|_, _, cx| {
                            crate::windows::open_about(cx);
                        }),
                ),
            )
    }

    fn render_usage_history_card(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        use superviser_backend::UsagePeriod;

        let period = self.usage_period;
        let summary = self.backend.app.usage_summary(period);
        let imported = self.backend.app.imported_usage_summary(period);
        let total_toks = summary.total_tokens();

        let token_detail = if total_toks == 0 {
            "No persisted local tokens yet".to_string()
        } else {
            let mut s = format!(
                "{} in · {} out",
                format_compact_tokens(summary.prompt_tokens),
                format_compact_tokens(summary.completion_tokens)
            );
            if let Some(pct) = summary.cache_hit_pct() {
                s.push_str(&format!(" · {pct}% cached"));
            }
            s
        };

        let savings_value = if summary.estimated_cloud_savings_usd >= 0.01 {
            format!("${:.2}", summary.estimated_cloud_savings_usd)
        } else {
            "$0.00".to_string()
        };
        let savings_detail = "Est. at $3/$15 per 1M frontier API tokens".to_string();

        let activity_value = format!(
            "{} day{}",
            summary.active_days,
            if summary.active_days == 1 { "" } else { "s" }
        );
        let activity_detail = {
            let reqs = summary.model_requests.max(summary.total_requests);
            match summary.avg_tok_per_sec {
                Some(tps) => format!("{reqs} req{} · avg {tps:.1} t/s", if reqs == 1 { "" } else { "s" }),
                None => format!("{reqs} local req{}", if reqs == 1 { "" } else { "s" }),
            }
        };

        let guard_detail = if summary.guard_checked == 0 {
            "Tool calls inspected locally".to_string()
        } else {
            format!(
                "{} warn · {} block",
                summary.guard_warned, summary.guard_blocked
            )
        };

        let max_model_toks = summary
            .top_models
            .iter()
            .map(|m| m.total_tokens())
            .max()
            .unwrap_or(0)
            .max(1);

        let share_text = summary.format_shareable_summary(period);

        v_flex()
            .p_3()
            .gap_3()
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
                                    .child("Local usage & impact"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Persisted across restarts — tokens processed locally and guard checks run on this Mac."),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .flex_wrap()
                            .children(UsagePeriod::ALL.iter().copied().enumerate().map(|(idx, opt)| {
                                let active = opt == period;
                                Button::new(("usage-period", idx))
                                    .xsmall()
                                    .when(active, |b| b.primary())
                                    .when(!active, |b| b.ghost())
                                    .label(opt.label())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.usage_period = opt;
                                        cx.notify();
                                    }))
                            }))
                            .child(
                                Button::new("usage-copy-summary")
                                    .ghost()
                                    .xsmall()
                                    .disabled(summary.is_empty())
                                    .icon(IconName::Copy)
                                    .label("Copy summary")
                                    .tooltip("Copy a shareable local usage summary to the clipboard")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            share_text.clone(),
                                        ));
                                        this.set_notice(
                                            "Copied local usage summary to clipboard.",
                                            false,
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_stretch()
                    .flex_wrap()
                    .child(metric_tile(
                        "LOCAL TOKENS",
                        format_compact_tokens(total_toks),
                        token_detail,
                        p.text,
                        p,
                    ))
                    .child(metric_tile(
                        "EST. API SAVED",
                        savings_value,
                        savings_detail,
                        if summary.estimated_cloud_savings_usd >= 0.01 {
                            p.good
                        } else {
                            p.text
                        },
                        p,
                    ))
                    .child(metric_tile(
                        "ACTIVE DAYS",
                        activity_value,
                        activity_detail,
                        p.text,
                        p,
                    ))
                    .child(metric_tile(
                        "GUARD CHECKS",
                        summary.guard_checked.to_string(),
                        guard_detail,
                        if summary.guard_blocked > 0 {
                            p.bad
                        } else if summary.guard_warned > 0 {
                            p.warn
                        } else {
                            p.text
                        },
                        p,
                    )),
            )
            .when(!summary.top_models.is_empty(), |card| {
                card.child(
                    v_flex()
                        .gap_1p5()
                        .pt_1()
                        .border_t_1()
                        .border_color(p.line.opacity(0.6))
                        .child(
                            div()
                                .text_size(px(10.5))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.muted)
                                .child("TOP LOCAL MODELS"),
                        )
                        .children(summary.top_models.iter().take(5).map(|m| {
                            let toks = m.total_tokens();
                            let pct = ((toks as f32 / max_model_toks as f32) * 100.0)
                                .clamp(4.0, 100.0);
                            let meta = match m.avg_tok_per_sec {
                                Some(tps) => format!(
                                    "{} tok · {} req · {tps:.1} t/s",
                                    format_compact_tokens(toks),
                                    m.requests
                                ),
                                None => format!(
                                    "{} tok · {} req",
                                    format_compact_tokens(toks),
                                    m.requests
                                ),
                            };
                            v_flex()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(p.text)
                                                .truncate()
                                                .child(m.model.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_size(px(11.0))
                                                .text_color(p.muted)
                                                .child(meta),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(4.0))
                                        .rounded(px(2.0))
                                        .bg(p.chip)
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .h_full()
                                                .w(gpui_kit::relative(pct / 100.0))
                                                .rounded(px(2.0))
                                                .bg(p.accent),
                                        ),
                                )
                        })),
                )
            })
            .when(!imported.is_empty(), |card| {
                let imp_toks = imported.total_tokens();
                card.child(
                    v_flex()
                        .pt_2()
                        .border_t_1()
                        .border_color(p.line)
                        .gap_1p5()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child("Imported usage (T3 Code)"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(format!(
                                            "{} tok · {} req · ${:.2} across {} day{}",
                                            format_compact_tokens(imp_toks),
                                            imported.total_requests,
                                            imported.total_cost_usd,
                                            imported.active_days,
                                            if imported.active_days == 1 { "" } else { "s" }
                                        )),
                                ),
                        )
                        .when(!imported.top_models.is_empty(), |sec| {
                            sec.child(
                                v_flex()
                                    .gap_1()
                                    .children(imported.top_models.iter().take(4).map(|m| {
                                        h_flex()
                                            .justify_between()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_size(px(11.0))
                                                    .text_color(p.muted)
                                                    .truncate()
                                                    .child(m.model.clone()),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .text_size(px(11.0))
                                                    .text_color(p.muted)
                                                    .child(format!(
                                                        "{} tok · {} req",
                                                        format_compact_tokens(m.total_tokens()),
                                                        m.requests
                                                    )),
                                            )
                                    })),
                            )
                        }),
                )
            })
    }

    fn render_server_stats_card(
        &self,
        stats: Option<&ProxyStatsSnapshot>,
        connect_models: &[(installed::InstalledModel, u64)],
        runtime_summary: &str,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let guard_ready = stats.is_some();
        let guard_totals = self.backend.app.guard_totals();
        let hw = &self.backend.app.hardware;
        let model_hw = self.backend.app.model_hardware();
        let loaded = self.backend.app.models();
        let active_models: Vec<_> = loaded
            .iter()
            .filter(|m| !matches!(m.state, LoadState::Failed { .. }))
            .collect();
        let used_mem: u64 = active_models.iter().map(|m| m.memory).sum();
        let mem_ratio = if model_hw.model_budget > 0 {
            (used_mem as f32 / model_hw.model_budget as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let only_mlx_running = !active_models.is_empty()
            && active_models.iter().all(|m| m.format.is_mlx());

        let total_reqs = stats.map_or(0, |s| s.total_requests);
        let model_reqs = stats.map_or(0, |s| s.model_requests);
        let ok_reqs = stats.map_or(0, |s| s.succeeded_requests);
        let failed_reqs = stats.map_or(0, |s| s.failed_requests);
        let unauth_reqs = stats.map_or(0, |s| s.unauthorized_requests);
        let stream_reqs = stats.map_or(0, |s| s.stream_requests);
        let prompt_toks = stats.map_or(0, |s| s.prompt_tokens);
        let comp_toks = stats.map_or(0, |s| s.completion_tokens);
        let cached_toks = stats.map_or(0, |s| s.cached_tokens);
        let total_toks = prompt_toks.saturating_add(comp_toks);
        let bytes_in = stats.map_or(0, |s| s.bytes_in);
        let bytes_out = stats.map_or(0, |s| s.bytes_out);
        let live_tps = stats.and_then(|s| s.live_tok_per_sec);
        let last_tps = stats.and_then(|s| s.last_tok_per_sec);
        let avg_tps = stats.and_then(|s| s.avg_tok_per_sec);
        let max_tps = stats.and_then(|s| s.max_tok_per_sec);
        let avg_ttft = stats.and_then(|s| s.avg_ttft_ms);
        let avg_latency = stats.and_then(|s| s.avg_latency_ms);
        let active_reqs = stats.map(|s| s.active_requests.as_slice()).unwrap_or(&[]);
        let clients = stats.map(|s| s.clients.as_slice()).unwrap_or(&[]);
        let models = stats.map(|s| s.models.as_slice()).unwrap_or(&[]);
        let recent = stats.map(|s| s.recent_requests.as_slice()).unwrap_or(&[]);

        let has_any_stats = total_reqs > 0 || guard_totals.total > 0;

        let req_detail = {
            let mut bits = vec![format!("{model_reqs} model"), format!("{ok_reqs} ok")];
            if failed_reqs > 0 {
                bits.push(format!("{failed_reqs} err"));
            }
            if unauth_reqs > 0 {
                bits.push(format!("{unauth_reqs} unauth"));
            }
            bits.join(" · ")
        };

        let token_detail = if total_toks == 0 {
            "No token usage yet".to_string()
        } else {
            let mut s = format!(
                "{} in · {} out",
                format_compact_tokens(prompt_toks),
                format_compact_tokens(comp_toks)
            );
            if cached_toks > 0 && prompt_toks > 0 {
                let pct = ((cached_toks as f64 / prompt_toks as f64) * 100.0).round() as u64;
                s.push_str(&format!(" · {pct}% cached"));
            }
            s
        };

        let speed_value = last_tps
            .or(avg_tps)
            .map(|t| format!("{t:.1} t/s"))
            .unwrap_or_else(|| "—".into());
        let speed_detail = {
            let mut bits = Vec::new();
            if let Some(avg) = avg_tps {
                bits.push(format!("avg {avg:.1} t/s"));
            }
            if let Some(ttft) = avg_ttft {
                bits.push(format!("TTFT {}", format_duration_ms(ttft)));
            } else if let Some(lat) = avg_latency {
                bits.push(format!("avg {}", format_duration_ms(lat)));
            }
            if bits.is_empty() {
                "Waiting for completions".into()
            } else {
                bits.join(" · ")
            }
        };

        let blocked_total = guard_totals.blocked.saturating_add(guard_totals.flagged);
        let guard_color = if blocked_total > 0 {
            p.bad
        } else if guard_totals.suspicious > 0 {
            p.warn
        } else {
            p.text
        };
        let guard_detail = if guard_totals.total == 0 {
            "All tool calls inspected".into()
        } else {
            format!(
                "{} pass · {} warn · {} block",
                guard_totals.passed, guard_totals.suspicious, blocked_total
            )
        };

        let primary_install = connect_models
            .first()
            .map(|(m, _)| (m.id.clone(), m.model.name.clone()));

        v_flex()
            .p_3()
            .gap_3()
            .rounded(px(10.0))
            .bg(p.panel)
            .border_1()
            .border_color(p.line)
            // Card header
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Live statistics"),
                            )
                            .when(!active_reqs.is_empty(), |row| {
                                row.child(Tag::primary().small().child(format!(
                                    "{} in flight",
                                    active_reqs.len()
                                )))
                            })
                            .when(unauth_reqs > 0, |row| {
                                row.child(Tag::warning().small().child(format!(
                                    "{unauth_reqs} rejected (401)"
                                )))
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Button::new("status-test-health")
                                    .small()
                                    .disabled(!guard_ready || self.testing_connection)
                                    .label(if self.testing_connection {
                                        "Testing…"
                                    } else {
                                        "Test connection"
                                    })
                                    .tooltip("Send an authenticated GET /v1/models check to the local guard server")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.test_guard_connection(cx);
                                    })),
                            )
                            .child(if self.confirm_reset_stats {
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        Button::new("status-reset-stats-confirm")
                                            .danger()
                                            .small()
                                            .label("Confirm reset")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_reset_stats = false;
                                                this.backend.app.reset_proxy_stats();
                                                this.connection_probe = None;
                                                this.set_notice("Session stats reset.", false, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("status-reset-stats-cancel")
                                            .ghost()
                                            .small()
                                            .label("Cancel")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_reset_stats = false;
                                                cx.notify();
                                            })),
                                    )
                                    .into_any_element()
                            } else {
                                Button::new("status-reset-stats")
                                    .ghost()
                                    .small()
                                    .disabled(!has_any_stats)
                                    .label("Reset stats")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_reset_stats = true;
                                        cx.notify();
                                    }))
                                    .into_any_element()
                            }),
                    ),
            )
            // Inline live connection probe banner
            .when_some(self.connection_probe.as_ref(), |card, probe| {
                let (ok, text) = match probe {
                    Ok(res) => (
                        true,
                        format!(
                            "Connected to {} · HTTP {} · {} ms · {} model{} advertised",
                            res.url,
                            res.status,
                            res.latency_ms,
                            res.model_count,
                            if res.model_count == 1 { "" } else { "s" }
                        ),
                    ),
                    Err(err) => (false, format!("Connection test failed: {err}")),
                };
                let tone = if ok { p.good } else { p.bad };
                card.child(
                    h_flex()
                        .px_2p5()
                        .py_1p5()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .rounded(px(6.0))
                        .bg(tone.opacity(0.12))
                        .border_1()
                        .border_color(tone.opacity(0.45))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(tone)
                                .child(text),
                        )
                        .child(
                            Button::new("dismiss-conn-probe")
                                .ghost()
                                .xsmall()
                                .label("Dismiss")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.connection_probe = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            // Live Speedometer + 2x2 KPI tile cluster
            .child(
                h_flex()
                    .gap_2p5()
                    .items_stretch()
                    .flex_wrap()
                    .child(render_speedometer_card(
                        live_tps,
                        avg_tps,
                        max_tps,
                        active_reqs.len(),
                        p,
                    ))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(300.0))
                            .gap_2()
                            .justify_between()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .gap_2()
                                    .items_stretch()
                                    .child(metric_tile(
                                        "REQUESTS",
                                        total_reqs.to_string(),
                                        req_detail,
                                        if failed_reqs > 0 || unauth_reqs > 0 {
                                            p.warn
                                        } else {
                                            p.text
                                        },
                                        p,
                                    ))
                                    .child(metric_tile(
                                        "TOKENS",
                                        format_compact_tokens(total_toks),
                                        token_detail,
                                        p.text,
                                        p,
                                    )),
                            )
                            .child(
                                h_flex()
                                    .flex_1()
                                    .gap_2()
                                    .items_stretch()
                                    .child(metric_tile(
                                        "LAST & LATENCY",
                                        speed_value,
                                        speed_detail,
                                        if last_tps.is_some() { p.good } else { p.text },
                                        p,
                                    ))
                                    .child(
                                        v_flex()
                                            .id("status-stat-safety")
                                            .flex_1()
                                            .min_w(px(140.0))
                                            .p_2p5()
                                            .gap_1()
                                            .rounded(px(8.0))
                                            .bg(p.bg)
                                            .border_1()
                                            .border_color(p.line)
                                            .cursor_pointer()
                                            .hover(|d| d.bg(p.chip.opacity(0.55)))
                                            .on_click(cx.listener(|_this, _, _, cx| {
                                                open_settings(Some(SettingsTab::Safety), cx);
                                            }))
                                            .child(
                                                h_flex()
                                                    .justify_between()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_size(px(10.0))
                                                            .font_weight(
                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(p.muted)
                                                            .child("SAFETY GUARD"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.0))
                                                            .text_color(p.accent)
                                                            .child("Log →"),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_lg()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .font_family(crate::design::font::MONO)
                                                    .text_color(guard_color)
                                                    .child(format!("{} calls", guard_totals.total)),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(p.muted)
                                                    .truncate()
                                                    .child(guard_detail),
                                            ),
                                    ),
                            ),
                    ),
            )
            // Loaded models & memory allocation strip
            .child(
                v_flex()
                    .pt_2p5()
                    .gap_2()
                    .border_t_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("Served models & memory"),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_family(crate::design::font::MONO)
                                            .text_color(p.muted)
                                            .child(format!(
                                                "{} / {} model budget ({} RAM)",
                                                gib(used_mem),
                                                gib(model_hw.model_budget),
                                                whole_gib(hw.total_memory)
                                            )),
                                    )
                                    .when(active_models.len() > 1, |row| {
                                        row.child(
                                            Button::new("status-unload-all")
                                                .ghost()
                                                .xsmall()
                                                .label("Unload all")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.dispatch_unload(None, cx);
                                                })),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(4.0))
                            .rounded_full()
                            .bg(p.chip)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui_kit::relative(mem_ratio))
                                    .bg(if mem_ratio > 0.9 { p.warn } else { p.accent }),
                            ),
                    )
                    .child(if loaded.is_empty() {
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .px_2p5()
                            .py_2()
                            .rounded(px(6.0))
                            .bg(p.bg)
                            .border_1()
                            .border_color(p.line)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(if !guard_ready {
                                        "Server is stopped. Start the server to serve local requests or load models."
                                    } else if primary_install.is_some() {
                                        "No model loaded right now — incoming requests automatically load the requested model on demand."
                                    } else {
                                        "No compatible models installed yet. Download a model to start serving local requests."
                                    }),
                            )
                            .when(guard_ready, |row| {
                                row.child(match primary_install {
                                    Some((mid, mname)) => {
                                        let label = format!("Load {mname}");
                                        Button::new("status-quick-load")
                                            .primary()
                                            .xsmall()
                                            .label(label)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.request_load_model(
                                                    mid.clone(),
                                                    mname.clone(),
                                                    cx,
                                                );
                                            }))
                                            .into_any_element()
                                    }
                                    None => Button::new("status-goto-models")
                                        .primary()
                                        .xsmall()
                                        .label("Browse models")
                                        .on_click(cx.listener(|_this, _, _, cx| {
                                            open_settings(Some(SettingsTab::Models), cx);
                                        }))
                                        .into_any_element(),
                                })
                            })
                            .into_any_element()
                    } else {
                        v_flex()
                            .gap_1()
                            .children(loaded.iter().enumerate().map(|(ix, m)| {
                                let mid = m.id.clone();
                                let mname = m.name.clone();
                                let is_failed = matches!(m.state, LoadState::Failed { .. });
                                let (active_calls, idle_secs) =
                                    self.backend.app.model_runtime_activity(&m.id);
                                let failed_error: Option<String> = match &m.state {
                                    LoadState::Failed { error } => Some(error.clone()),
                                    _ => None,
                                };
                                let (dot, state_text) = match &m.state {
                                    LoadState::Running { context } => {
                                        let slots = m.parallel.max(1) as usize;
                                        let slot_word = if slots == 1 { "slot" } else { "slots" };
                                        let act = if active_calls > slots {
                                            format!("{active_calls} active ({slots} {slot_word} · queued)")
                                        } else if active_calls > 0 {
                                            format!("{active_calls}/{slots} {slot_word} active")
                                        } else if let Some(idle) = idle_secs {
                                            format!("{slots} {slot_word} · idle {}", format_uptime(idle))
                                        } else {
                                            format!("{slots} {slot_word} · ready")
                                        };
                                        (
                                            if active_calls > slots {
                                                p.warn
                                            } else if active_calls > 0 {
                                                p.accent
                                            } else {
                                                p.good
                                            },
                                            format!(
                                                "{} ctx · {}{} · {act}",
                                                format_context(*context),
                                                gib(m.memory),
                                                if m.kv_in_ram {
                                                    format!(" + {} KV RAM", gib(m.kv_ram_bytes))
                                                } else {
                                                    String::new()
                                                }
                                            ),
                                        )
                                    }
                                    LoadState::Loading { progress, stage } => {
                                        let pct = progress
                                            .map(|f| format!("{:.0}%", f * 100.0))
                                            .unwrap_or_default();
                                        let st = stage.as_deref().unwrap_or("Loading…");
                                        (p.accent, format!("{st} {pct}").trim().to_string())
                                    }
                                    LoadState::Failed { .. } => (p.bad, "Load failed".into()),
                                };
                                v_flex()
                                    .px_2p5()
                                    .py_1p5()
                                    .gap_1p5()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(if is_failed {
                                        p.bad.opacity(0.6)
                                    } else if active_calls > 0 {
                                        p.accent.opacity(0.6)
                                    } else {
                                        p.line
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
                                                    .items_center()
                                                    .flex_wrap()
                                                    .child(
                                                        div()
                                                            .size(px(7.0))
                                                            .flex_shrink_0()
                                                            .rounded_full()
                                                            .bg(dot),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(
                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(p.text)
                                                            .child(m.name.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .px_1p5()
                                                            .py(px(0.5))
                                                            .rounded(px(4.0))
                                                            .bg(p.chip)
                                                            .text_size(px(10.0))
                                                            .font_family(crate::design::font::MONO)
                                                            .text_color(p.muted)
                                                            .child(m.alias.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .px_1p5()
                                                            .py(px(0.5))
                                                            .rounded(px(4.0))
                                                            .bg(p.chip)
                                                            .text_size(px(10.0))
                                                            .text_color(p.muted)
                                                            .child(m.format.label()),
                                                    )
                                                    .when_some(m.speculative.clone(), |row, spec| {
                                                        row.child(
                                                            div()
                                                                .px_1p5()
                                                                .py(px(0.5))
                                                                .rounded(px(4.0))
                                                                .bg(p.good.opacity(0.14))
                                                                .text_size(px(10.0))
                                                                .text_color(p.good)
                                                                .child(spec),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                h_flex()
                                                    .flex_shrink_0()
                                                    .gap_2()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .max_w(px(360.0))
                                                            .truncate()
                                                            .text_size(px(11.0))
                                                            .font_family(crate::design::font::MONO)
                                                            .text_color(if is_failed {
                                                                p.bad
                                                            } else if active_calls > 0 {
                                                                p.accent
                                                            } else {
                                                                p.muted
                                                            })
                                                            .child(state_text),
                                                    )
                                                    .when(is_failed, |row| {
                                                        let retry_id = mid.clone();
                                                        let retry_name = mname.clone();
                                                        row.child(
                                                            Button::new(("status-retry-model", ix))
                                                                .primary()
                                                                .xsmall()
                                                                .label("Retry")
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.request_load_model(
                                                                            retry_id.clone(),
                                                                            retry_name.clone(),
                                                                            cx,
                                                                        );
                                                                    },
                                                                )),
                                                        )
                                                    })
                                                    .child(
                                                        Button::new(("status-unload-model", ix))
                                                            .ghost()
                                                            .xsmall()
                                                            .label(if is_failed {
                                                                "Dismiss"
                                                            } else {
                                                                "Unload"
                                                            })
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.dispatch_unload(
                                                                        Some(mid.clone()),
                                                                        cx,
                                                                    );
                                                                },
                                                            )),
                                                    ),
                                            ),
                                    )
                                    .when_some(failed_error, |card, raw_err| {
                                        let (clean, log_path) = split_notice_log_path(&raw_err);
                                        let tooltip_text = raw_err.clone();
                                        card.child(
                                            v_flex()
                                                .id(("status-model-err", ix))
                                                .w_full()
                                                .min_w_0()
                                                .pt_1()
                                                .gap_0p5()
                                                .border_t_1()
                                                .border_color(p.bad.opacity(0.25))
                                                .tooltip(move |w, cx| {
                                                    Tooltip::new(tooltip_text.clone()).build(w, cx)
                                                })
                                                .child(
                                                    div()
                                                        .w_full()
                                                        .min_w_0()
                                                        .text_size(px(11.0))
                                                        .font_family(crate::design::font::MONO)
                                                        .text_color(p.bad)
                                                        .child(soft_break_long_tokens(&clean)),
                                                )
                                                .when_some(log_path, |col, path| {
                                                    col.child(
                                                        div()
                                                            .w_full()
                                                            .min_w_0()
                                                            .text_size(px(10.5))
                                                            .font_family(crate::design::font::MONO)
                                                            .text_color(p.muted)
                                                            .child(format!(
                                                                "Log: {}",
                                                                soft_break_long_tokens(&path)
                                                            )),
                                                    )
                                                }),
                                        )
                                    })
                            }))
                            .into_any_element()
                    })
                    // Endpoints, runtimes & traffic footer
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .flex_wrap()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .child(if only_mlx_running {
                                        "APIs: /v1/chat/completions · /v1/models (load a GGUF model for Anthropic /v1/messages)"
                                    } else {
                                        "APIs: /v1/chat/completions · /v1/responses · /v1/messages · /v1/models"
                                    })
                                    .child(format!(
                                        "Transfer: {} in / {} out · Streams: {} · Clients: {}",
                                        format_bytes_compact(bytes_in),
                                        format_bytes_compact(bytes_out),
                                        stream_reqs,
                                        clients.len()
                                    )),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .flex_wrap()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .child(format!("Runtimes: {runtime_summary}"))
                                    .when_some(
                                        stats.and_then(|s| s.unix_socket.as_ref()),
                                        |row, sock| {
                                            row.child(
                                                div()
                                                    .px_1p5()
                                                    .py(px(1.0))
                                                    .rounded(px(4.0))
                                                    .bg(p.chip)
                                                    .text_size(px(10.0))
                                                    .font_family(crate::design::font::MONO)
                                                    .text_color(p.muted)
                                                    .child(format!(
                                                        "VM socket: {}",
                                                        sock.file_name()
                                                            .and_then(|n| n.to_str())
                                                            .unwrap_or("guard.sock")
                                                    )),
                                            )
                                        },
                                    ),
                            ),
                    ),
            )
            // Connected clients & Per-model usage breakdown
            .when(!clients.is_empty() || !models.is_empty(), |card| {
                card.child(
                    h_flex()
                        .pt_2p5()
                        .gap_3()
                        .items_start()
                        .flex_wrap()
                        .border_t_1()
                        .border_color(p.line)
                        .when(!clients.is_empty(), |row| {
                            row.child(render_clients_breakdown(clients, p))
                        })
                        .when(!models.is_empty(), |row| {
                            row.child(render_models_breakdown(models, p))
                        }),
                )
            })
            // Live in-flight + Recent API requests feed
            .when(!active_reqs.is_empty() || !recent.is_empty(), |card| {
                let limit = if self.show_all_requests {
                    recent.len()
                } else {
                    6
                };
                let hidden_count = recent.len().saturating_sub(limit);
                card.child(
                    v_flex()
                        .pt_2p5()
                        .gap_1p5()
                        .border_t_1()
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
                                        .text_color(p.text)
                                        .child(format!(
                                            "Recent API requests ({})",
                                            recent.len() + active_reqs.len()
                                        )),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .when(self.show_request_log && recent.len() > 6, |row| {
                                            row.child(
                                                Button::new("status-toggle-all-reqs")
                                                    .ghost()
                                                    .xsmall()
                                                    .label(if self.show_all_requests {
                                                        "Show less".to_string()
                                                    } else {
                                                        format!("Show all ({})", recent.len())
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.show_all_requests =
                                                            !this.show_all_requests;
                                                        cx.notify();
                                                    })),
                                            )
                                        })
                                        .child(
                                            Button::new("status-toggle-req-log")
                                                .ghost()
                                                .xsmall()
                                                .label(if self.show_request_log {
                                                    "Hide"
                                                } else {
                                                    "Show"
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.show_request_log = !this.show_request_log;
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                        .when(self.show_request_log, |sec| {
                            sec.child(
                                v_flex()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line)
                                    .overflow_hidden()
                                    // Pinned active in-flight rows
                                    .children(active_reqs.iter().enumerate().map(|(ix, req)| {
                                        h_flex()
                                            .when(ix > 0, |r| r.border_t_1().border_color(p.line))
                                            .px_2p5()
                                            .py_1p5()
                                            .gap_2()
                                            .items_center()
                                            .justify_between()
                                            .bg(p.accent.opacity(0.08))
                                            .child(
                                                h_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .overflow_hidden()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px_1p5()
                                                            .py(px(0.5))
                                                            .rounded(px(4.0))
                                                            .bg(p.accent.opacity(0.2))
                                                            .text_size(px(10.0))
                                                            .font_weight(
                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                            )
                                                            .font_family(crate::design::font::MONO)
                                                            .text_color(p.accent)
                                                            .child("LIVE"),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .text_xs()
                                                            .font_family(crate::design::font::MONO)
                                                            .text_color(p.text)
                                                            .truncate()
                                                            .child(format!(
                                                                "{} {}",
                                                                req.method, req.endpoint
                                                            )),
                                                    )
                                                    .child(mini_chip(&req.client, p))
                                                    .when_some(req.model.as_deref(), |r, m| {
                                                        r.child(mini_mono_chip(m, p))
                                                    })
                                                    .when_some(req.project.as_deref(), |r, proj| {
                                                        r.child(mini_chip(proj, p))
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .text_size(px(11.0))
                                                    .font_family(crate::design::font::MONO)
                                                    .text_color(p.accent)
                                                    .child(format_duration_ms(req.elapsed_ms)),
                                            )
                                    }))
                                    // Completed recent request rows
                                    .children(recent.iter().take(limit).enumerate().map(
                                        |(ix, req)| {
                                            let has_prev = ix > 0 || !active_reqs.is_empty();
                                            let (status_color, status_label) =
                                                if (200..300).contains(&req.status) {
                                                    (p.good, req.status.to_string())
                                                } else if req.status == 401
                                                    || (400..500).contains(&req.status)
                                                {
                                                    (p.warn, req.status.to_string())
                                                } else {
                                                    (p.bad, req.status.to_string())
                                                };
                                            let mut metrics = Vec::new();
                                            if req.prompt_tokens.is_some()
                                                || req.completion_tokens.is_some()
                                            {
                                                metrics.push(format!(
                                                    "{}→{}",
                                                    format_compact_tokens(
                                                        req.prompt_tokens.unwrap_or(0)
                                                    ),
                                                    format_compact_tokens(
                                                        req.completion_tokens.unwrap_or(0)
                                                    ),
                                                ));
                                            }
                                            if let Some(tps) = req.tok_per_sec {
                                                metrics.push(format!("{tps:.1} t/s"));
                                            }
                                            if let Some(ttft) = req.ttft_ms {
                                                metrics.push(format!(
                                                    "TTFT {} / {}",
                                                    format_duration_ms(ttft),
                                                    format_duration_ms(req.duration_ms)
                                                ));
                                            } else {
                                                metrics.push(format_duration_ms(req.duration_ms));
                                            }
                                            let metrics_text = metrics.join(" · ");
                                            let ts = format_event_time(req.time_unix_secs);

                                            v_flex()
                                                .when(has_prev, |r| {
                                                    r.border_t_1().border_color(p.line)
                                                })
                                                .px_2p5()
                                                .py_1p5()
                                                .gap_0p5()
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .items_center()
                                                        .justify_between()
                                                        .child(
                                                            h_flex()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .overflow_hidden()
                                                                .gap_1p5()
                                                                .items_center()
                                                                .child(
                                                                    div()
                                                                        .w(px(34.0))
                                                                        .flex_shrink_0()
                                                                        .text_size(px(10.5))
                                                                        .font_weight(
                                                                            gpui_kit::FontWeight::SEMIBOLD,
                                                                        )
                                                                        .font_family(crate::design::font::MONO)
                                                                        .text_color(status_color)
                                                                        .child(status_label),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .flex_1()
                                                                        .min_w_0()
                                                                        .text_xs()
                                                                        .font_family(crate::design::font::MONO)
                                                                        .text_color(p.text)
                                                                        .truncate()
                                                                        .child(format!(
                                                                            "{} {}",
                                                                            req.method,
                                                                            req.endpoint
                                                                        )),
                                                                )
                                                                .child(mini_chip(&req.client, p))
                                                                .when_some(
                                                                    req.model.as_deref(),
                                                                    |r, m| {
                                                                        r.child(mini_mono_chip(
                                                                            m, p,
                                                                        ))
                                                                    },
                                                                )
                                                                .when_some(
                                                                    req.project.as_deref(),
                                                                    |r, proj| {
                                                                        r.child(mini_chip(proj, p))
                                                                    },
                                                                )
                                                                .when(req.streaming, |r| {
                                                                    r.child(
                                                                        div()
                                                                            .px_1()
                                                                            .py(px(0.5))
                                                                            .rounded(px(3.0))
                                                                            .bg(p.accent
                                                                                .opacity(0.14))
                                                                            .text_size(px(9.5))
                                                                            .font_family(crate::design::font::MONO)
                                                                            .text_color(p.accent)
                                                                            .child("SSE"),
                                                                    )
                                                                }),
                                                        )
                                                        .child(
                                                            h_flex()
                                                                .flex_shrink_0()
                                                                .gap_2()
                                                                .items_center()
                                                                .child(
                                                                    div()
                                                                        .text_size(px(10.5))
                                                                        .font_family(crate::design::font::MONO)
                                                                        .text_color(p.muted)
                                                                        .child(metrics_text),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_size(px(10.0))
                                                                        .font_family(crate::design::font::MONO)
                                                                        .text_color(
                                                                            p.muted.opacity(0.8),
                                                                        )
                                                                        .child(ts),
                                                                ),
                                                        ),
                                                )
                                                .when_some(req.error.as_deref(), |row, err| {
                                                    row.child(
                                                        div()
                                                            .pl(px(40.0))
                                                            .text_size(px(10.5))
                                                            .text_color(status_color)
                                                            .truncate()
                                                            .child(err.to_string()),
                                                    )
                                                })
                                        },
                                    ))
                                    .when(hidden_count > 0, |list| {
                                        list.child(
                                            div()
                                                .px_2p5()
                                                .py_1()
                                                .border_t_1()
                                                .border_color(p.line)
                                                .text_size(px(10.5))
                                                .text_color(p.muted)
                                                .child(format!(
                                                    "+ {hidden_count} more request{} recorded in this session",
                                                    if hidden_count == 1 { "" } else { "s" }
                                                )),
                                        )
                                    }),
                            )
                        }),
                )
            })
    }

    fn render_server_startup_card(
        &self,
        connect_models: &[(installed::InstalledModel, u64)],
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let autostart_supported = autostart::is_supported();
        let launch_at_login = self.launch_at_login;
        let startup_policy = self.backend.app.server_startup_model();
        let last_model_id = self
            .backend
            .app
            .settings
            .lock_or_recover()
            .last_model
            .clone();
        let last_model_name = last_model_id.as_deref().and_then(|id| {
            connect_models
                .iter()
                .find(|(m, _)| m.id == id)
                .map(|(m, _)| m.model.name.clone())
        });

        let selected_specific_id = match &startup_policy {
            StartupModelPolicy::Specific { model_id } => Some(model_id.clone()),
            _ => None,
        };
        let is_on_demand = matches!(startup_policy, StartupModelPolicy::OnDemand);
        let is_previous = matches!(startup_policy, StartupModelPolicy::Previous);
        let is_specific = matches!(startup_policy, StartupModelPolicy::Specific { .. });

        let is_connect_model =
            |id: &str| connect_models.iter().any(|(m, _)| m.id == id);
        let default_specific_id = selected_specific_id
            .as_deref()
            .filter(|id| is_connect_model(id))
            .map(str::to_string)
            .or_else(|| {
                last_model_id
                    .as_deref()
                    .filter(|id| is_connect_model(id))
                    .map(str::to_string)
            })
            .or_else(|| connect_models.first().map(|(m, _)| m.id.clone()));

        let policy_explanation = match &startup_policy {
            StartupModelPolicy::OnDemand => {
                "Starts the server immediately using no model memory. The first API request automatically loads the requested model.".to_string()
            }
            StartupModelPolicy::Previous => match &last_model_name {
                Some(name) => format!(
                    "Automatically loads whichever model you used last (currently {name})."
                ),
                None => {
                    "Automatically loads whichever model you used last once you have loaded one."
                        .to_string()
                }
            },
            StartupModelPolicy::Specific { model_id } => {
                let name = connect_models
                    .iter()
                    .find(|(m, _)| &m.id == model_id)
                    .map(|(m, _)| m.model.name.as_str());
                match name {
                    Some(n) => format!("Automatically loads {n} whenever Agent Superviser starts in Server Mode."),
                    None => "Pick an installed model below to load automatically on startup.".to_string(),
                }
            }
        };

        v_flex()
            .p_3()
            .gap_3()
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
                            .child("Startup & Mac restart"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Optionally start Agent Superviser in the menu bar when your Mac boots and choose whether to pre-load a model."),
                    ),
            )
            // Auto-launch at login checkbox
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        Checkbox::new("status-launch-at-login")
                            .checked(launch_at_login)
                            .disabled(!autostart_supported || self.launch_at_login_saving)
                            .label("Launch automatically in the menu bar when Mac starts")
                            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                this.set_launch_at_login_async(*checked, cx);
                            })),
                    )
                    .child(
                        div()
                            .pl_5()
                            .text_xs()
                            .text_color(p.muted)
                            .child(if autostart_supported {
                                "Runs quietly in the menu bar (--tray-only) via ~/Library/LaunchAgents so your local API stays ready after a restart."
                            } else {
                                "Automatic launch at login is currently supported on macOS only."
                            }),
                    ),
            )
            // Model to auto-load on startup
            .child(
                v_flex()
                    .pt_2p5()
                    .gap_2()
                    .border_t_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("Model on startup"),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .flex_wrap()
                                    .child({
                                        let btn = Button::new("startup-policy-ondemand")
                                            .xsmall()
                                            .label("None (load on API request)");
                                        let btn = if is_on_demand {
                                            btn.primary()
                                        } else {
                                            btn.ghost()
                                        };
                                        btn.on_click(cx.listener(|this, _, _, cx| {
                                            if let Err(e) = this
                                                .backend
                                                .app
                                                .set_server_startup_model(StartupModelPolicy::OnDemand)
                                            {
                                                this.set_notice(
                                                    format!("Could not save startup setting: {e:#}"),
                                                    true,
                                                    cx,
                                                );
                                            } else {
                                                cx.notify();
                                            }
                                        }))
                                    })
                                    .child({
                                        let btn = Button::new("startup-policy-previous")
                                            .xsmall()
                                            .label("Previous model");
                                        let btn = if is_previous {
                                            btn.primary()
                                        } else {
                                            btn.ghost()
                                        };
                                        btn.on_click(cx.listener(|this, _, _, cx| {
                                            if let Err(e) = this
                                                .backend
                                                .app
                                                .set_server_startup_model(StartupModelPolicy::Previous)
                                            {
                                                this.set_notice(
                                                    format!("Could not save startup setting: {e:#}"),
                                                    true,
                                                    cx,
                                                );
                                            } else {
                                                cx.notify();
                                            }
                                        }))
                                    })
                                    .child({
                                        let default_id = default_specific_id.clone();
                                        let btn = Button::new("startup-policy-specific")
                                            .xsmall()
                                            .disabled(default_id.is_none())
                                            .when(default_id.is_none(), |b| {
                                                b.tooltip(
                                                    "Install a compatible model in Settings → Models first",
                                                )
                                            })
                                            .label("Specific model");
                                        let btn = if is_specific {
                                            btn.primary()
                                        } else {
                                            btn.ghost()
                                        };
                                        btn.on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(model_id) = default_id.clone() {
                                                if let Err(e) = this.backend.app.set_server_startup_model(
                                                    StartupModelPolicy::Specific { model_id },
                                                ) {
                                                    this.set_notice(
                                                        format!("Could not save startup setting: {e:#}"),
                                                        true,
                                                        cx,
                                                    );
                                                } else {
                                                    cx.notify();
                                                }
                                            }
                                        }))
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(policy_explanation),
                    )
                    .when(is_specific, |col| {
                        col.child(if connect_models.is_empty() {
                            div()
                                .px_2p5()
                                .py_2()
                                .rounded(px(6.0))
                                .bg(p.bg)
                                .border_1()
                                .border_color(p.line)
                                .text_xs()
                                .text_color(p.muted)
                                .child("No compatible models installed yet. Download one in the Models tab first.")
                                .into_any_element()
                        } else {
                            v_flex()
                                .gap_1()
                                .children(connect_models.iter().enumerate().map(|(i, (m, ctx))| {
                                    let is_chosen =
                                        selected_specific_id.as_deref() == Some(m.id.as_str());
                                    let mid = m.id.clone();
                                    let meta = format!("{} · {}", m.model.quant.label, format_context(*ctx));
                                    h_flex()
                                        .id(("startup-specific-model", i))
                                        .w_full()
                                        .cursor_pointer()
                                        .px_2p5()
                                        .py_1p5()
                                        .gap_2()
                                        .items_center()
                                        .justify_between()
                                        .rounded(px(7.0))
                                        .bg(if is_chosen { p.accent.opacity(0.12) } else { p.bg })
                                        .border_1()
                                        .border_color(if is_chosen { p.accent } else { p.line })
                                        .hover(|d| d.bg(p.chip.opacity(0.65)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Err(e) = this.backend.app.set_server_startup_model(
                                                StartupModelPolicy::Specific {
                                                    model_id: mid.clone(),
                                                },
                                            ) {
                                                this.set_notice(
                                                    format!("Could not save startup model: {e:#}"),
                                                    true,
                                                    cx,
                                                );
                                            } else {
                                                cx.notify();
                                            }
                                        }))
                                        .child(
                                            h_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .size(px(7.0))
                                                        .flex_shrink_0()
                                                        .rounded_full()
                                                        .bg(if is_chosen {
                                                            p.accent
                                                        } else {
                                                            p.line
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(if is_chosen {
                                                            gpui_kit::FontWeight::SEMIBOLD
                                                        } else {
                                                            gpui_kit::FontWeight::MEDIUM
                                                        })
                                                        .text_color(p.text)
                                                        .truncate()
                                                        .child(m.model.name.clone()),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_size(px(10.5))
                                                .font_family(crate::design::font::MONO)
                                                .text_color(p.muted)
                                                .child(meta),
                                        )
                                }))
                                .into_any_element()
                        })
                    }),
            )
    }
}

/// Chooses a clean round scale ceiling (tokens/sec) for the speedometer dial based on live and
/// session-peak throughput so both large dense models and fast MoE models read clearly.
pub(super) fn speedometer_scale_max(live_tps: Option<f64>, max_tps: Option<f64>) -> f64 {
    let live = live_tps.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
    let peak_max = max_tps.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
    let peak = live.max(peak_max).min(1_000_000.0);
    for step in [50.0, 100.0, 150.0, 200.0, 300.0, 500.0, 1000.0] {
        if peak <= step * 0.92 {
            return step;
        }
    }
    ((peak / 100.0).ceil() * 100.0).max(1000.0)
}

/// Live tokens-per-second speedometer gauge with session Average and Max stats beneath it.
fn render_speedometer_card(
    live_tps: Option<f64>,
    avg_tps: Option<f64>,
    max_tps: Option<f64>,
    in_flight_count: usize,
    p: crate::theme::Palette,
) -> impl IntoElement {
    let live_tps = live_tps.filter(|v| v.is_finite() && *v > 0.0);
    let avg_tps = avg_tps.filter(|v| v.is_finite() && *v >= 0.0);
    let max_tps = max_tps.filter(|v| v.is_finite() && *v > 0.0);
    let is_live = live_tps.is_some();
    let is_prefilling = !is_live && in_flight_count > 0;
    let current = live_tps.unwrap_or(0.0);
    let scale_max = speedometer_scale_max(live_tps, max_tps);
    let ratio = (current / scale_max).clamp(0.0, 1.0) as f32;
    let peak_ratio = max_tps.map(|v| (v / scale_max).clamp(0.0, 1.0) as f32);

    let active_color = if is_live { p.good } else { p.accent };
    let track_color = p.chip;
    let tick_color = p.muted.opacity(0.45);
    let needle_color = if is_live { p.text } else { p.muted.opacity(0.65) };
    let peak_color = p.warn;

    let current_label = if is_live {
        if current >= 100.0 {
            format!("{current:.0}")
        } else {
            format!("{current:.1}")
        }
    } else {
        "0.0".to_string()
    };
    let avg_label = avg_tps
        .map(|v| format!("{v:.1} t/s"))
        .unwrap_or_else(|| "—".into());
    let max_label = max_tps
        .map(|v| format!("{v:.1} t/s"))
        .unwrap_or_else(|| "—".into());
    let scale_max_label = format!("{}", scale_max as u64);

    v_flex()
        .w(px(210.0))
        .flex_shrink_0()
        .p_2p5()
        .gap_2()
        .rounded(px(8.0))
        .bg(p.bg)
        .border_1()
        .border_color(if is_live {
            p.good.opacity(0.55)
        } else if is_prefilling {
            p.accent.opacity(0.55)
        } else {
            p.line
        })
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .child(
                    div()
                        .text_size(px(10.0))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(p.muted)
                        .child("LIVE SPEED"),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(
                            div()
                                .size(px(6.0))
                                .rounded_full()
                                .bg(if is_live {
                                    p.good
                                } else if is_prefilling {
                                    p.accent
                                } else {
                                    p.muted.opacity(0.35)
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(10.0))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(if is_live {
                                    p.good
                                } else if is_prefilling {
                                    p.accent
                                } else {
                                    p.muted
                                })
                                .child(if is_live {
                                    "Live"
                                } else if is_prefilling {
                                    "Prefilling"
                                } else {
                                    "Idle"
                                }),
                        ),
                ),
        )
        // 240-degree speedometer dial
        .child(
            div()
                .relative()
                .w(px(184.0))
                .h(px(130.0))
                .mx_auto()
                .child(
                    canvas(
                        move |bounds: Bounds<Pixels>, _window: &mut Window, _cx: &mut App| bounds,
                        move |_bounds, bounds, window: &mut Window, _cx: &mut App| {
                            let w = bounds.size.width.as_f32();
                            let h = bounds.size.height.as_f32();
                            let dial_size = w.min(h * 1.24).max(80.0);
                            let outer = (dial_size / 2.0 - 4.0).max(28.0);
                            let inner = (outer - 11.0).max(16.0);
                            // Place arc center so the 240° sweep (+/- 120°, bottom tips at cy + 0.5*outer)
                            // stays completely inside the container with room for the readout below.
                            let cx_f = bounds.origin.x.as_f32() + w / 2.0;
                            let cy_f = bounds.origin.y.as_f32() + outer + 4.0;
                            let dial_bounds = Bounds {
                                origin: point(px(cx_f - outer), px(cy_f - outer)),
                                size: gpui_kit::size(px(outer * 2.0), px(outer * 2.0)),
                            };

                            let start = -2.0 * FRAC_PI_3;
                            let sweep = 4.0 * FRAC_PI_3;
                            let arc = PlotArc::new().inner_radius(inner).outer_radius(outer);

                            // Background dial track
                            arc.paint(
                                &ArcData::new(&(), 0, 100.0, start, start + sweep),
                                track_color,
                                &dial_bounds,
                                window,
                            );

                            // Subtle major ticks at 0%, 25%, 50%, 75%, 100%
                            let tick_arc = PlotArc::new()
                                .inner_radius(outer - 3.5)
                                .outer_radius(outer + 1.0);
                            for i in 0..=4 {
                                let a = start + sweep * (i as f32 / 4.0);
                                tick_arc.paint(
                                    &ArcData::new(&(), 10 + i, 1.0, a - 0.016, a + 0.016),
                                    tick_color,
                                    &dial_bounds,
                                    window,
                                );
                            }

                            // Active live speed sweep
                            if ratio > 0.0 {
                                let active_end = start + sweep * ratio.max(0.015);
                                arc.paint(
                                    &ArcData::new(&(), 1, ratio * 100.0, start, active_end),
                                    active_color,
                                    &dial_bounds,
                                    window,
                                );
                            }

                            // Session max peak marker notch on the dial rim
                            if let Some(pr) = peak_ratio {
                                let pa = start + sweep * pr;
                                let peak_arc = PlotArc::new()
                                    .inner_radius(inner - 2.0)
                                    .outer_radius(outer + 2.0);
                                peak_arc.paint(
                                    &ArcData::new(&(), 20, 1.0, pa - 0.025, pa + 0.025),
                                    peak_color,
                                    &dial_bounds,
                                    window,
                                );
                            }

                            // Precision needle pointing to current speed angle
                            let needle_angle = start + sweep * ratio;
                            let theta = needle_angle - FRAC_PI_2;
                            let tip_r = inner - 3.0;
                            let tail_r = 7.0;
                            let half_w = 2.4;
                            let perp = theta + FRAC_PI_2;

                            let mut builder = PathBuilder::fill();
                            builder.move_to(point(
                                px(cx_f + theta.cos() * tip_r),
                                px(cy_f + theta.sin() * tip_r),
                            ));
                            builder.line_to(point(
                                px(cx_f + perp.cos() * half_w - theta.cos() * tail_r),
                                px(cy_f + perp.sin() * half_w - theta.sin() * tail_r),
                            ));
                            builder.line_to(point(
                                px(cx_f - perp.cos() * half_w - theta.cos() * tail_r),
                                px(cy_f - perp.sin() * half_w - theta.sin() * tail_r),
                            ));
                            builder.close();
                            if let Ok(path) = builder.build() {
                                window.paint_path(path, needle_color);
                            }

                            // Center pivot cap
                            let hub = PlotArc::new().inner_radius(0.0).outer_radius(4.5);
                            hub.paint(
                                &ArcData::new(&(), 30, 100.0, 0.0, std::f32::consts::TAU),
                                needle_color,
                                &dial_bounds,
                                window,
                            );
                        },
                    )
                    .absolute()
                    .size_full(),
                )
                // Scale min/max labels and live readout nestled under the pivot
                .child(
                    v_flex()
                        .absolute()
                        .inset_0()
                        .justify_end()
                        .items_center()
                        .pb_0p5()
                        .child(
                            div()
                                .text_lg()
                                .font_weight(gpui_kit::FontWeight::BOLD)
                                .font_family(crate::design::font::MONO)
                                .text_color(if is_live { p.good } else { p.text })
                                .child(current_label),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .px_2()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(9.5))
                                        .font_family(crate::design::font::MONO)
                                        .text_color(p.muted)
                                        .child("0"),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(if is_prefilling { p.accent } else { p.muted })
                                        .child(if is_prefilling {
                                            "prefill / waiting"
                                        } else {
                                            "tok/s"
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(px(9.5))
                                        .font_family(crate::design::font::MONO)
                                        .text_color(p.muted)
                                        .child(scale_max_label),
                                ),
                        ),
                ),
        )
        // Session Average & Max stats directly beneath the speedometer
        .child(
            h_flex()
                .w_full()
                .pt_1p5()
                .gap_2()
                .border_t_1()
                .border_color(p.line)
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .child(
                            div()
                                .text_size(px(9.5))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.muted)
                                .child("AVG"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .font_family(crate::design::font::MONO)
                                .text_color(p.text)
                                .child(avg_label),
                        ),
                )
                .child(div().w(px(1.0)).h(px(24.0)).bg(p.line))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .child(
                            div()
                                .text_size(px(9.5))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.muted)
                                .child("MAX"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .font_family(crate::design::font::MONO)
                                .text_color(if max_tps.is_some() { p.warn } else { p.text })
                                .child(max_label),
                        ),
                ),
        )
}

fn metric_tile(
    title: &'static str,
    value: String,
    detail: String,
    value_color: gpui_kit::Hsla,
    p: crate::theme::Palette,
) -> impl IntoElement {
    v_flex()
        .flex_1()
        .min_w(px(145.0))
        .p_2p5()
        .gap_1()
        .rounded(px(8.0))
        .bg(p.bg)
        .border_1()
        .border_color(p.line)
        .child(
            div()
                .text_size(px(10.0))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(p.muted)
                .child(title),
        )
        .child(
            div()
                .text_lg()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .font_family(crate::design::font::MONO)
                .text_color(value_color)
                .child(value),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(p.muted)
                .truncate()
                .child(detail),
        )
}

fn mini_chip(label: &str, p: crate::theme::Palette) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .px_1p5()
        .py(px(0.5))
        .rounded(px(4.0))
        .bg(p.chip)
        .text_size(px(10.0))
        .text_color(p.muted)
        .child(label.to_string())
}

fn mini_mono_chip(label: &str, p: crate::theme::Palette) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .max_w(px(160.0))
        .truncate()
        .px_1p5()
        .py(px(0.5))
        .rounded(px(4.0))
        .bg(p.chip)
        .text_size(px(10.0))
        .font_family(crate::design::font::MONO)
        .text_color(p.text)
        .child(label.to_string())
}

fn render_clients_breakdown(
    clients: &[ClientStats],
    p: crate::theme::Palette,
) -> impl IntoElement {
    v_flex()
        .flex_1()
        .min_w(px(260.0))
        .gap_1p5()
        .child(
            div()
                .text_xs()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(format!("Connected clients ({})", clients.len())),
        )
        .child(
            v_flex()
                .rounded(px(6.0))
                .bg(p.bg)
                .border_1()
                .border_color(p.line)
                .overflow_hidden()
                .children(clients.iter().take(8).enumerate().map(|(ix, c)| {
                    let tokens = c.prompt_tokens.saturating_add(c.completion_tokens);
                    let mut sub = format!(
                        "{} req{}",
                        c.requests,
                        if c.requests == 1 { "" } else { "s" }
                    );
                    if tokens > 0 {
                        sub.push_str(&format!(
                            " · {}→{} tok",
                            format_compact_tokens(c.prompt_tokens),
                            format_compact_tokens(c.completion_tokens)
                        ));
                    }
                    if c.errors > 0 {
                        sub.push_str(&format!(" · {} err", c.errors));
                    }
                    h_flex()
                        .when(ix > 0, |r| r.border_t_1().border_color(p.line))
                        .px_2p5()
                        .py_1p5()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(1.0))
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.text)
                                                .truncate()
                                                .child(c.name.clone()),
                                        )
                                        .when_some(c.last_model.as_deref(), |r, m| {
                                            r.child(mini_mono_chip(m, p))
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_family(crate::design::font::MONO)
                                        .text_color(if c.errors > 0 { p.warn } else { p.muted })
                                        .truncate()
                                        .child(sub),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(10.5))
                                .text_color(p.muted)
                                .child(format_relative_unix(c.last_seen_unix_secs)),
                        )
                })),
        )
}

fn render_models_breakdown(
    models: &[ModelStats],
    p: crate::theme::Palette,
) -> impl IntoElement {
    v_flex()
        .flex_1()
        .min_w(px(260.0))
        .gap_1p5()
        .child(
            div()
                .text_xs()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(format!("Models served ({})", models.len())),
        )
        .child(
            v_flex()
                .rounded(px(6.0))
                .bg(p.bg)
                .border_1()
                .border_color(p.line)
                .overflow_hidden()
                .children(models.iter().take(8).enumerate().map(|(ix, m)| {
                    let mut sub = format!(
                        "{} req{} · {}→{} tok",
                        m.requests,
                        if m.requests == 1 { "" } else { "s" },
                        format_compact_tokens(m.prompt_tokens),
                        format_compact_tokens(m.completion_tokens)
                    );
                    if m.cached_tokens > 0 && m.prompt_tokens > 0 {
                        let pct =
                            ((m.cached_tokens as f64 / m.prompt_tokens as f64) * 100.0).round()
                                as u64;
                        sub.push_str(&format!(" · {pct}% cached"));
                    }
                    let speed = m
                        .avg_tok_per_sec
                        .or(m.last_tok_per_sec)
                        .map(|t| format!("{t:.1} t/s"))
                        .unwrap_or_else(|| "—".into());
                    h_flex()
                        .when(ix > 0, |r| r.border_t_1().border_color(p.line))
                        .px_2p5()
                        .py_1p5()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .font_family(crate::design::font::MONO)
                                        .text_color(p.text)
                                        .truncate()
                                        .child(m.model.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_family(crate::design::font::MONO)
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(sub),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(11.0))
                                .font_family(crate::design::font::MONO)
                                .text_color(if m.avg_tok_per_sec.is_some() {
                                    p.good
                                } else {
                                    p.muted
                                })
                                .child(speed),
                        )
                })),
        )
}

pub(super) fn format_uptime(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        let m = secs / 60;
        let s = secs % 60;
        if s == 0 {
            format!("{m}m")
        } else {
            format!("{m}m {s}s")
        }
    } else if secs < 86_400 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        format!("{h}h {m}m")
    } else {
        let d = secs / 86_400;
        let h = (secs % 86_400) / 3600;
        format!("{d}d {h}h")
    }
}

pub(super) fn format_compact_tokens(tokens: u64) -> String {
    crate::format::format_tokens_compact(tokens)
}

pub(super) fn format_bytes_compact(bytes: u64) -> String {
    crate::format::format_bytes_compact(bytes)
}

pub(super) fn format_duration_ms(ms: u64) -> String {
    crate::format::format_duration_ms_spaced(ms)
}

pub(super) fn format_relative_unix(epoch_secs: f64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    let diff = (now - epoch_secs).max(0.0) as u64;
    if diff < 5 {
        "just now".into()
    } else if diff < 60 {
        format!("{diff}s ago")
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86_400 {
        format!("{}h ago", diff / 3600)
    } else {
        format!("{}d ago", diff / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_uptime_durations_tokens_and_bytes() {
        assert_eq!(format_uptime(0), "0s");
        assert_eq!(format_uptime(45), "45s");
        assert_eq!(format_uptime(120), "2m");
        assert_eq!(format_uptime(125), "2m 5s");
        assert_eq!(format_uptime(3665), "1h 1m");
        assert_eq!(format_uptime(90_000), "1d 1h");

        assert_eq!(format_compact_tokens(0), "0");
        assert_eq!(format_compact_tokens(950), "950");
        assert_eq!(format_compact_tokens(1_250), "1.2k");
        assert_eq!(format_compact_tokens(125_400), "125k");
        assert_eq!(format_compact_tokens(2_500_000), "2.50M");

        assert_eq!(format_bytes_compact(512), "512 B");
        assert_eq!(format_bytes_compact(2048), "2.0 KB");
        assert_eq!(format_bytes_compact(3 * 1024 * 1024), "3.0 MB");

        assert_eq!(format_duration_ms(42), "42 ms");
        assert_eq!(format_duration_ms(1_550), "1.6s");
        assert_eq!(format_duration_ms(65_000), "1m 5s");

        assert_eq!(speedometer_scale_max(None, None), 50.0);
        assert_eq!(speedometer_scale_max(Some(35.0), Some(40.0)), 50.0);
        assert_eq!(speedometer_scale_max(Some(48.0), Some(48.0)), 100.0);
        assert_eq!(speedometer_scale_max(Some(120.0), Some(180.0)), 200.0);
        assert_eq!(speedometer_scale_max(None, Some(290.0)), 500.0);
        assert_eq!(speedometer_scale_max(Some(f64::NAN), Some(f64::INFINITY)), 50.0);
        assert_eq!(speedometer_scale_max(Some(-10.0), Some(f64::NEG_INFINITY)), 50.0);
    }
}
