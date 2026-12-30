//! Settings → Safety tab (decision judge, folded external-harness privacy options,
//! filterable guard call feed).

use gpui_kit::AnyElement;
use gpui_kit::component::switch::Switch;

use super::kit;
use super::*;

impl SettingsWindow {
    pub(super) fn render_safety_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let mode = self.backend.app.mode();
        let events: Vec<_> = self
            .backend
            .app
            .events
            .lock_or_recover()
            .iter()
            .cloned()
            .collect();
        let (
            judge_on,
            judge_fail_closed,
            disable_harness_telemetry,
            egress_proxy_enabled,
            egress_strict_allowlist,
            egress_allow_package_registries,
            alert_on_harness_binary_drift,
        ) = {
            let s = self.backend.app.settings.lock_or_recover();
            (
                s.judge,
                s.judge_fail_closed,
                s.disable_harness_telemetry,
                s.egress_proxy_enabled,
                s.egress_strict_allowlist,
                s.egress_allow_package_registries,
                s.alert_on_harness_binary_drift,
            )
        };
        let egress_proxy_url = self.backend.app.egress_proxy_url();
        let judge_model = self.backend.app.catalog.judge.clone();
        let judge_installed = self.backend.app.judge_installed().is_some();
        let judge_fits = self.backend.app.judge_fits();
        let judge_downloading = self.downloads.contains_key(JUDGE_DOWNLOAD);
        let judge_status = self.backend.app.judge_status.lock_or_recover().clone();
        let judge_mem = judge_model
            .as_ref()
            .map_or(0, |j| j.judge_required());
        let judge_failed_error = match &judge_status {
            JudgeStatus::Failed { error } => Some(error.clone()),
            _ => None,
        };
        let (judge_status_label, judge_status_color) = match &judge_status {
            JudgeStatus::Idle => (
                if judge_on {
                    "Idle (starts when a chat model loads)".to_string()
                } else {
                    "Off".to_string()
                },
                p.muted,
            ),
            JudgeStatus::Loading => ("Loading d3-mini…".into(), p.accent),
            JudgeStatus::Running => ("Running".into(), p.good),
            JudgeStatus::Failed { .. } => ("Failed".into(), p.bad),
        };

        v_flex()
            .gap_3()
            .child(
                div()
                    .text_lg()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .child("Safety"),
            )
            .child(div().text_sm().text_color(p.muted).child(
                "The guard checks every tool call the model makes before the agent runs it. Risky calls are blocked right away; borderline (WARN) calls can also get a second opinion from a small local judge model. The defaults are safe: you don't need to change anything here.",
            ))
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
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child("Decision judge (d3-mini)"),
                                    )
                                    .child(crate::learn::inline_explainer_popover(
                                        "safety-judge-exp",
                                        "How it works",
                                        &crate::learn::DECISION_JUDGE_CONCEPT,
                                        None,
                                        px(11.0),
                                        gpui_kit::FontWeight::NORMAL,
                                        p.muted,
                                        p.muted.opacity(0.55),
                                        p,
                                    )),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(judge_status_color)
                                    .child(judge_status_label),
                            ),
                    )
                    .when_some(judge_failed_error, |card, err| {
                        let (primary_text, log_path) = split_notice_log_path(&err);
                        let has_log = log_path.is_some();
                        let log_path_for_btn = log_path.clone();
                        let err_copy = err.clone();
                        let copied = self.copied_field.as_deref() == Some("judge-err");
                        card.child(
                            v_flex()
                                .p_2p5()
                                .gap_1p5()
                                .rounded(px(6.0))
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
                                                .child("Decision judge failed to start"),
                                        )
                                        .child(
                                            h_flex()
                                                .flex_shrink_0()
                                                .gap_1()
                                                .items_center()
                                                .when(has_log, |row| {
                                                    row.child(
                                                        Button::new("judge-err-open-logs")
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
                                                    Button::new("judge-err-copy")
                                                        .ghost()
                                                        .xsmall()
                                                        .icon(IconName::Copy)
                                                        .label(if copied { "Copied" } else { "Copy" })
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.copy_text(
                                                                    "judge-err",
                                                                    err_copy.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        )),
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
                                .when_some(log_path, |banner, path| {
                                    banner.child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .px_2()
                                            .py_1()
                                            .rounded(px(5.0))
                                            .bg(p.bg)
                                            .border_1()
                                            .border_color(p.line)
                                            .text_size(px(11.0))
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
                    .child(div().text_xs().text_color(p.muted).child(if judge_fits {
                        format!(
                            "Uses about {} of memory beside your chat model when running.",
                            gib(judge_mem)
                        )
                    } else {
                        "This Mac does not have enough memory to run the judge beside a chat model."
                            .into()
                    }))
                    .when(judge_fits && !judge_installed, |card| {
                        let dl_size = judge_model
                            .as_ref()
                            .map_or(0, |m| m.quant.size);
                        card.child(
                            h_flex().gap_2().child(
                                Button::new("dl-judge")
                                    .primary()
                                    .small()
                                    .disabled(judge_downloading)
                                    .label(if judge_downloading {
                                        "Downloading safety check model…"
                                    } else {
                                        "Download safety check model"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Err(e) = this.backend.start_download_judge() {
                                            this.set_notice(e, true, cx);
                                        } else {
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(div().text_xs().text_color(p.muted).child(gib(dl_size))),
                        )
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Checkbox::new("judge-enabled")
                                    .checked(judge_on)
                                    .disabled(!judge_fits || !judge_installed || self.judge_saving)
                                    .label("Check WARN calls with the decision judge")
                                    .on_click(cx.listener(move |this, checked, _, cx| {
                                        let enable = *checked;
                                        this.judge_saving = true;
                                        cx.notify();
                                        let (tx, rx) = tokio::sync::oneshot::channel();
                                        let app = this.backend.app.clone();
                                        this.backend.tokio.spawn(async move {
                                            let res = app
                                                .update_judge(Some(enable), None)
                                                .await
                                                .map_err(|e| format!("{e:#}"));
                                            let _ = tx.send(res);
                                        });
                                        cx.spawn(async move |this, cx| {
                                            let res = rx.await;
                                            let _ = this.update(cx, |this, cx| {
                                                this.judge_saving = false;
                                                if let Ok(Err(e)) = res {
                                                    this.set_notice(e, true, cx);
                                                } else {
                                                    cx.notify();
                                                }
                                            });
                                        })
                                        .detach();
                                    })),
                            )
                            .when(self.judge_saving, |row| {
                                row.child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("Saving…"),
                                )
                            }),
                    )
                    .child(
                        Checkbox::new("judge-fail-closed")
                            .checked(judge_fail_closed)
                            .disabled(!judge_on || self.judge_saving)
                            .label("Block the call if the judge doesn't answer within 30 seconds")
                            .on_click(cx.listener(move |this, checked, _, cx| {
                                let fc = *checked;
                                this.judge_saving = true;
                                cx.notify();
                                let (tx, rx) = tokio::sync::oneshot::channel();
                                let app = this.backend.app.clone();
                                this.backend.tokio.spawn(async move {
                                    let res = app
                                        .update_judge(None, Some(fc))
                                        .await
                                        .map_err(|e| format!("{e:#}"));
                                    let _ = tx.send(res);
                                });
                                cx.spawn(async move |this, cx| {
                                    let res = rx.await;
                                    let _ = this.update(cx, |this, cx| {
                                        this.judge_saving = false;
                                        if let Ok(Err(e)) = res {
                                            this.set_notice(e, true, cx);
                                        } else {
                                            cx.notify();
                                        }
                                    });
                                })
                                .detach();
                            })),
                    ),
            )
            .child(self.render_harness_privacy_section(
                disable_harness_telemetry,
                egress_proxy_enabled,
                egress_strict_allowlist,
                egress_allow_package_registries,
                alert_on_harness_binary_drift,
                egress_proxy_url,
                p,
                cx,
            ))
            .child({
                let total_count = events.len();
                let blocked_count = events
                    .iter()
                    .filter(|e| matches!(e.verdict, Verdict::Blocked | Verdict::Flagged))
                    .count();
                let warn_count = events
                    .iter()
                    .filter(|e| matches!(e.verdict, Verdict::Suspicious))
                    .count();
                let pass_count = events
                    .iter()
                    .filter(|e| matches!(e.verdict, Verdict::Passed))
                    .count();
                let query = self
                    .safety_search_input
                    .read(cx)
                    .value()
                    .trim()
                    .to_ascii_lowercase();
                let filtered: Vec<_> = events
                    .iter()
                    .filter(|ev| self.safety_verdict_filter.matches(ev.verdict))
                    .filter(|ev| {
                        query.is_empty()
                            || ev.tool.to_ascii_lowercase().contains(&query)
                            || ev.summary.to_ascii_lowercase().contains(&query)
                            || ev
                                .reason
                                .as_deref()
                                .is_some_and(|r| r.to_ascii_lowercase().contains(&query))
                            || ev
                                .project
                                .as_deref()
                                .is_some_and(|pr| pr.to_ascii_lowercase().contains(&query))
                            || ev.model.to_ascii_lowercase().contains(&query)
                    })
                    .cloned()
                    .collect();
                let filter_pill = |id: &'static str,
                                   label: String,
                                   target: SafetyFilter,
                                   active: bool,
                                   cx: &mut Context<Self>| {
                    Button::new(id)
                        .xsmall()
                        .when(active, |b| b.primary())
                        .when(!active, |b| b.ghost())
                        .label(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.safety_verdict_filter = target;
                            cx.notify();
                        }))
                };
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
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(format!("Recent tool calls ({total_count})")),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .when(total_count > 0, |row| {
                                        if self.confirm_clear_guard_feed {
                                            row.child(
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .child(
                                                        Button::new("confirm-clear-guard-feed")
                                                            .danger()
                                                            .xsmall()
                                                            .label("Confirm clear")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.confirm_clear_guard_feed =
                                                                        false;
                                                                    this.expanded_guard_call = None;
                                                                    this.backend.app.clear_events();
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new("cancel-clear-guard-feed")
                                                            .ghost()
                                                            .xsmall()
                                                            .label("Cancel")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.confirm_clear_guard_feed =
                                                                        false;
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    ),
                                            )
                                        } else {
                                            row.child(
                                                Button::new("clear-guard-feed")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Clear feed")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.confirm_clear_guard_feed = true;
                                                        cx.notify();
                                                    })),
                                            )
                                        }
                                    })
                                    .child(
                                        Button::new("open-logs-folder")
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::FileText)
                                            .label("Logs")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.set_tab(SettingsTab::Logs, window, cx);
                                            })),
                                    ),
                            ),
                    )
                    .when(total_count > 0, |sec| {
                        sec.child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .flex_wrap()
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .child(filter_pill(
                                            "safety-filter-all",
                                            format!("All ({total_count})"),
                                            SafetyFilter::All,
                                            self.safety_verdict_filter == SafetyFilter::All,
                                            cx,
                                        ))
                                        .child(filter_pill(
                                            "safety-filter-blocked",
                                            format!("Blocked ({blocked_count})"),
                                            SafetyFilter::Blocked,
                                            self.safety_verdict_filter == SafetyFilter::Blocked,
                                            cx,
                                        ))
                                        .child(filter_pill(
                                            "safety-filter-warn",
                                            format!("Warn ({warn_count})"),
                                            SafetyFilter::Warn,
                                            self.safety_verdict_filter == SafetyFilter::Warn,
                                            cx,
                                        ))
                                        .child(filter_pill(
                                            "safety-filter-pass",
                                            format!("Pass ({pass_count})"),
                                            SafetyFilter::Passed,
                                            self.safety_verdict_filter == SafetyFilter::Passed,
                                            cx,
                                        )),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(180.0))
                                        .child(Input::new(&self.safety_search_input).small()),
                                ),
                        )
                    })
                    .when(filtered.is_empty(), |box_| {
                        if total_count == 0 {
                            box_.child(
                                div().text_sm().text_color(p.muted).child(match mode {
                                    AppMode::Chat => {
                                        "No tool calls recorded yet. Calls made by the chat agent appear here live."
                                    }
                                    AppMode::Server => {
                                        "No tool calls recorded yet. Calls made by external harnesses through the local API appear here live."
                                    }
                                }),
                            )
                        } else {
                            box_.child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(p.muted)
                                            .child("No tool calls match the current filter."),
                                    )
                                    .child(
                                        Button::new("safety-reset-filter")
                                            .ghost()
                                            .xsmall()
                                            .label("Reset filter")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.safety_verdict_filter = SafetyFilter::All;
                                                this.safety_search_input.update(cx, |s, cx| {
                                                    s.set_value("", window, cx);
                                                });
                                                cx.notify();
                                            })),
                                    ),
                            )
                        }
                    })
                    .children(filtered.iter().take(100).enumerate().map(|(i, ev)| {
                        let (label, color) = match ev.verdict {
                            Verdict::Passed => ("PASS", p.good),
                            Verdict::Suspicious => ("WARN", p.warn),
                            Verdict::Flagged => ("FLAG", p.warn),
                            Verdict::Blocked => ("BLOCK", p.bad),
                        };
                        let key = (ev.journal_id, ev.time.to_bits());
                        let is_open = self.expanded_guard_call == Some(key);
                        let ts = format_event_time(ev.time);
                        let judge_note = ev.judge.as_ref().map(|j| format!("Judge: {j}"));
                        v_flex()
                            .id(("call-row", i))
                            .cursor_pointer()
                            .py_2()
                            .px_1()
                            .gap_1()
                            .rounded(px(6.0))
                            .border_b_1()
                            .border_color(p.line)
                            .hover(|s| s.bg(p.chip.opacity(0.45)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.expanded_guard_call == Some(key) {
                                    this.expanded_guard_call = None;
                                } else {
                                    this.expanded_guard_call = Some(key);
                                }
                                cx.notify();
                            }))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_start()
                                    .child(
                                        Icon::new(if is_open {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .size(px(12.0))
                                        .flex_shrink_0()
                                        .mt(px(2.0))
                                        .text_color(p.muted),
                                    )
                                    .child(
                                        div()
                                            .w(px(48.0))
                                            .flex_shrink_0()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(color)
                                            .child(label),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .child(format!(
                                                        "{}: {}",
                                                        ev.tool,
                                                        soft_break_long_tokens(&ev.summary)
                                                    )),
                                            )
                                            .when_some(ev.reason.clone(), |col, reason| {
                                                col.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child(soft_break_long_tokens(&reason)),
                                                )
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_shrink_0()
                                            .gap_1p5()
                                            .items_center()
                                            .when_some(ev.project.clone(), |r, proj| {
                                                r.child(
                                                    div()
                                                        .px_1p5()
                                                        .py(px(1.0))
                                                        .rounded(px(4.0))
                                                        .bg(p.chip)
                                                        .text_size(px(10.0))
                                                        .text_color(p.muted)
                                                        .child(proj),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .font_family(crate::design::font::MONO)
                                                    .text_color(p.muted)
                                                    .child(ts),
                                            ),
                                    ),
                            )
                            .when(is_open, |card| {
                                card.child(
                                    v_flex()
                                        .ml(px(56.0))
                                        .mt_1()
                                        .p_2()
                                        .gap_1()
                                        .rounded(px(6.0))
                                        .bg(p.panel)
                                        .border_1()
                                        .border_color(p.line)
                                        .text_xs()
                                        .text_color(p.muted)
                                        .when(!ev.model.is_empty(), |c| {
                                            c.child(format!("Model: {}", ev.model))
                                        })
                                        .when(!ev.signals.is_empty(), |c| {
                                            c.child(format!("Signals: {}", ev.signals.join(", ")))
                                        })
                                        .when_some(judge_note, |c, note| c.child(note))
                                        .when_some(ev.journal_id, |c, jid| {
                                            c.child(format!(
                                                "Journal entry #{jid} (guard/calls.jsonl)"
                                            ))
                                        }),
                                )
                            })
                    }))
                    .when(filtered.len() > 100, |col| {
                        col.child(
                            div()
                                .pt_2()
                                .text_xs()
                                .text_color(p.muted)
                                .child(format!(
                                    "Showing the 100 most recent of {} matching tool calls.",
                                    filtered.len()
                                )),
                        )
                    })
            })
    }

    /// External-harness privacy options, folded by default: the defaults suit nearly
    /// everyone and the built-in agent doesn't use them.
    #[allow(clippy::too_many_arguments)]
    fn render_harness_privacy_section(
        &self,
        telemetry_off: bool,
        proxy_on: bool,
        strict: bool,
        registries: bool,
        drift_alert: bool,
        proxy_url: Option<String>,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // Every switch saves all five values; each closure swaps in its own.
        let save = move |this: &mut Self,
                         values: (bool, bool, bool, bool, bool),
                         cx: &mut Context<Self>| {
            let (t, e, s, r, d) = values;
            if let Err(err) = this.backend.app.set_harness_privacy_settings(t, e, s, r, d) {
                this.set_notice(format!("{err:#}"), true, cx);
            } else {
                cx.notify();
            }
        };
        let summary = match (telemetry_off, proxy_on, strict) {
            (true, true, true) => "Telemetry off · traffic filtered to known sites".to_string(),
            (true, true, false) => "Telemetry off · traffic filtered".to_string(),
            (true, false, _) => "Telemetry off · traffic not filtered".to_string(),
            (false, true, _) => "Telemetry allowed · traffic filtered".to_string(),
            (false, false, _) => "Telemetry allowed · traffic not filtered".to_string(),
        };
        let proxy_status = match (&proxy_url, proxy_on) {
            (Some(url), _) => format!(" Running at {url}."),
            (None, true) => " Starts with the guard.".to_string(),
            (None, false) => String::new(),
        };

        let rows: Vec<AnyElement> = vec![
            kit::row_body(div().text_xs().text_color(p.muted).child(
                "For external harnesses like Pi, OpenCode or Codex CLI running in your projects. Linux VM projects run them in a read-only container; macOS Sandbox projects limit what they can read in your home folder.",
            )),
            kit::row(
                "Turn off their telemetry and auto-updates",
                Some("Stops external harnesses from sending usage data, crash reports, or updating themselves.".into()),
                Switch::new("harness-disable-telemetry")
                    .checked(telemetry_off)
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        save(this, (*checked, proxy_on, strict, registries, drift_alert), cx);
                    })),
                p,
            ),
            kit::row(
                "Filter their network traffic",
                Some(
                    format!(
                        "Routes them through a local proxy that sees which sites they connect to, never what they send.{proxy_status}"
                    )
                    .into(),
                ),
                Switch::new("harness-egress-proxy")
                    .checked(proxy_on)
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        save(this, (telemetry_off, *checked, strict, registries, drift_alert), cx);
                    })),
                p,
            ),
            kit::row(
                "Only allow known sites",
                Some("Blocks everything except model providers, package registries, and each project's allowed hosts.".into()),
                Switch::new("harness-egress-strict")
                    .checked(strict)
                    .disabled(!proxy_on)
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        save(this, (telemetry_off, proxy_on, *checked, registries, drift_alert), cx);
                    })),
                p,
            ),
            kit::row(
                "Allow package registries",
                Some("GitHub, crates.io, npm, PyPI and the Go proxy.".into()),
                Switch::new("harness-egress-registries")
                    .checked(registries)
                    .disabled(!proxy_on || !strict)
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        save(this, (telemetry_off, proxy_on, strict, *checked, drift_alert), cx);
                    })),
                p,
            ),
            kit::row(
                "Warn when a harness program changes",
                Some("Adds an entry to the tool call log below if an external harness's program file changes between runs.".into()),
                Switch::new("harness-binary-drift")
                    .checked(drift_alert)
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        save(this, (telemetry_off, proxy_on, strict, registries, *checked), cx);
                    })),
                p,
            ),
        ];

        kit::folded_section(
            "safety-advanced",
            "Advanced: external harnesses",
            summary,
            self.safety_advanced_open,
            cx.listener(|this, _, _, cx| {
                this.safety_advanced_open = !this.safety_advanced_open;
                cx.notify();
            }),
            rows,
            p,
        )
    }
}
