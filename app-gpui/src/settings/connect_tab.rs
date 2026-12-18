//! Settings → Connect tab: local guarded API credentials, guard scope, and external harness setup.

use super::status_tab::{format_relative_unix, format_uptime};
use super::*;

impl SettingsWindow {
    pub(super) fn render_connect_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let projects = self.backend.app.settings.lock_or_recover().projects.clone();
        let selected_project = self
            .connect_project
            .as_deref()
            .and_then(|id| projects.iter().find(|proj| proj.id == id))
            .cloned();
        let selected_pid = selected_project.as_ref().map(|proj| proj.id.as_str());

        let proxy_stats = self.backend.app.proxy_stats();
        let raw_base_url = self.backend.app.connect_base_url(selected_pid);
        let guard_ready = raw_base_url.is_some();
        let base_url = raw_base_url
            .clone()
            .unwrap_or_else(|| "(server stopped — start it on the Status tab)".into());
        let api_key = self.connect_info.api_key.clone();
        let api_key_ready = !api_key.is_empty() && !api_key.starts_with('(');
        let display_key = if self.reveal_key {
            api_key.clone()
        } else {
            "•".repeat(api_key.len().clamp(12, 32))
        };
        let has_running_model = self.backend.app.latest_model().is_some();
        let connect_models = self.backend.app.connect_models();
        let connect_model_count = connect_models.len();
        let has_connect_model = connect_model_count > 0;
        let (guide_alias, guide_name, guide_ctx) = match connect_models.first() {
            Some((m, ctx)) => (m.alias.as_str(), m.model.name.as_str(), *ctx),
            None => ("", "", superviser_core::catalog::MIN_CONTEXT),
        };
        let guides = connect::guides(&connect::ConnectParams {
            base_url: raw_base_url.as_deref().unwrap_or(""),
            api_key: if api_key_ready { api_key.as_str() } else { "" },
            model_alias: guide_alias,
            model_name: guide_name,
            context_window: guide_ctx,
            project_name: selected_project.as_ref().map(|proj| proj.name.as_str()),
        });
        let model_alias = connect_models
            .first()
            .map(|(m, _)| m.alias.clone())
            .unwrap_or_else(|| "(install a model first)".into());
        let has_model = has_running_model;

        let base_url_copy = base_url.clone();
        let api_key_copy = api_key.clone();
        let model_alias_copy = model_alias.clone();

        let scope_summary = match &selected_project {
            Some(proj) => {
                let mut parts = Vec::new();
                if !proj.tools_off.is_empty() {
                    parts.push(format!("tools off: {}", proj.tools_off.join(", ")));
                }
                if !proj.blocked_programs.is_empty() {
                    parts.push(format!("blocked: {}", proj.blocked_programs.join(", ")));
                }
                if !proj.allowed_hosts.is_empty() {
                    parts.push(format!("allowed hosts: {}", proj.allowed_hosts.join(", ")));
                }
                if parts.is_empty() {
                    format!(
                        "Requests to /projects/{}/v1 are tagged with “{}” in the guard log and inherit any rules you add to it.",
                        proj.id, proj.name
                    )
                } else {
                    format!("Enforces “{}” rules: {}.", proj.name, parts.join(" · "))
                }
            }
            None => "Global endpoint: runs the guard scanner and self-protection without project-specific tool or program blocks.".into(),
        };

        let is_installed = |id: &str| -> bool {
            let target = match id {
                "pi" => Some(sandbox::ExternalHarness::Pi),
                "opencode" => Some(sandbox::ExternalHarness::OpenCode),
                "codex" => Some(sandbox::ExternalHarness::Codex),
                "claude-code" => Some(sandbox::ExternalHarness::ClaudeCode),
                _ => None,
            };
            target.is_some_and(|h| {
                self.connect_info
                    .harnesses
                    .iter()
                    .any(|&(eh, inst)| eh == h && inst)
            })
        };

        let launch_section = selected_project.as_ref().map(|proj| {
            let pid = proj.id.clone();
            let proj_name = proj.name.clone();
            let is_vm = proj.isolation == Isolation::LinuxVm;
            let iso_label = if is_vm { "Linux VM" } else { "macOS sandbox" };
            let harness_buttons: Vec<_> = self
                .connect_info
                .harnesses
                .iter()
                .enumerate()
                .map(|(ix, &(harness, installed))| {
                    let pid = pid.clone();
                    let supported = !is_vm
                        || matches!(
                            harness,
                            sandbox::ExternalHarness::Shell | sandbox::ExternalHarness::OpenCode
                        );
                    let needs_model = harness.requires_model() && !has_model;
                    let enabled = installed && supported && !needs_model && guard_ready;
                    let label = if !installed {
                        format!("{} (not found)", harness.short_label())
                    } else {
                        harness.label().to_string()
                    };
                    let tip = if !supported {
                        Some("Linux VM supports Sandboxed Shell and OpenCode")
                    } else if !installed {
                        Some("Install this CLI first to launch it here")
                    } else if !guard_ready {
                        Some("Start the local server on the Status tab first")
                    } else if needs_model {
                        Some("Load a model first to launch this harness")
                    } else {
                        None
                    };
                    let mut btn = Button::new(("launch-harness", ix))
                        .xsmall()
                        .label(label)
                        .disabled(!enabled)
                        .when_some(tip, |b, t| b.tooltip(t));
                    if harness == sandbox::ExternalHarness::Shell && enabled {
                        btn = btn.primary();
                    }
                    btn.on_click(cx.listener(move |this, _, _, cx| {
                        this.launch_project_harness(pid.clone(), harness, cx);
                    }))
                })
                .collect();

            v_flex()
                .pt_2()
                .gap_1p5()
                .border_t_1()
                .border_color(p.line)
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child(format!("Launch in “{proj_name}” sandbox (isolated config)")),
                        )
                        .child(Tag::secondary().small().child(iso_label)),
                )
                .child(h_flex().flex_wrap().gap_1p5().children(harness_buttons))
                .when(!has_model, |col| {
                    col.child(
                        div().text_xs().text_color(p.muted).child(
                            "Load a model to launch Pi, Codex, Claude Code, or OpenCode. Sandboxed Shell can open anytime.",
                        ),
                    )
                })
        });

        let setting_up = self.setting_up_harness;
        let seen_clients = proxy_stats
            .as_ref()
            .map(|s| s.clients.as_slice())
            .unwrap_or(&[]);
        let guide_rows: Vec<_> = guides
            .into_iter()
            .enumerate()
            .map(|(ix, g)| {
                let id = g.id;
                let expanded = self.expanded_guide == Some(id);
                let snippet_copy_row = g.snippet.clone();
                let snippet_copy_drawer = g.snippet.clone();
                let env_copy_key = format!("env-{id}");
                let guide_copy_key = format!("guide-{id}");
                let copied_env = self.copied_field.as_deref() == Some(env_copy_key.as_str());
                let copied_guide = self.copied_field.as_deref() == Some(guide_copy_key.as_str());
                let auto = g.auto_setup;
                let configured = auto.is_some_and(|h| self.connect_info.configured_harnesses.contains(&h));
                let installed = is_installed(id);
                let is_busy = auto.is_some() && setting_up == auto;
                let live_client = seen_clients
                    .iter()
                    .find(|c| harness_client_match(id, &c.name));
                let live_badge = live_client.map(|c| {
                    format!(
                        "{} req{} · {}",
                        c.requests,
                        if c.requests == 1 { "" } else { "s" },
                        format_relative_unix(c.last_seen_unix_secs),
                    )
                });

                v_flex()
                    .when(ix > 0, |row| row.border_t_1().border_color(p.line))
                    .child(
                        h_flex()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .id(("guide-toggle", ix))
                                    .flex_1()
                                    .min_w_0()
                                    .cursor_pointer()
                                    .gap_2()
                                    .items_center()
                                    .rounded(px(6.0))
                                    .py(px(2.0))
                                    .hover(|d| d.bg(p.chip.opacity(0.6)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.expanded_guide = if this.expanded_guide == Some(id) {
                                            None
                                        } else {
                                            Some(id)
                                        };
                                        cx.notify();
                                    }))
                                    .child(
                                        Icon::new(if expanded {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .size(px(13.0))
                                        .flex_shrink_0()
                                        .text_color(p.muted),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap(px(1.0))
                                            .child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .flex_wrap()
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                            .text_color(p.text)
                                                            .child(g.name),
                                                    )
                                                    .when(configured, |r| {
                                                        r.child(
                                                            div()
                                                                .px_1p5()
                                                                .py(px(0.5))
                                                                .rounded(px(4.0))
                                                                .bg(p.good.opacity(0.16))
                                                                .text_size(px(10.0))
                                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                .text_color(p.good)
                                                                .child("Configured"),
                                                        )
                                                    })
                                                    .when(!configured && installed, |r| {
                                                        r.child(
                                                            div()
                                                                .px_1p5()
                                                                .py(px(0.5))
                                                                .rounded(px(4.0))
                                                                .bg(p.chip)
                                                                .text_size(px(10.0))
                                                                .text_color(p.muted)
                                                                .child("Installed"),
                                                        )
                                                    })
                                                    .when_some(live_badge, |r, badge| {
                                                        r.child(
                                                            div()
                                                                .px_1p5()
                                                                .py(px(0.5))
                                                                .rounded(px(4.0))
                                                                .bg(p.accent.opacity(0.14))
                                                                .text_size(px(10.0))
                                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                .text_color(p.accent)
                                                                .child(badge),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .truncate()
                                                    .child(g.subtitle),
                                            ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_1p5()
                                    .items_center()
                                    .map(|actions| match auto {
                                        Some(harness) => {
                                            let label = if is_busy {
                                                "Setting up…"
                                            } else if configured {
                                                "Update config"
                                            } else {
                                                "Auto set up"
                                            };
                                            let tip = if !has_connect_model {
                                                "Download or install a compatible model first so Agent Superviser knows which model to configure"
                                            } else if !guard_ready {
                                                "Start the local server on the Status tab before running Auto set up"
                                            } else if configured {
                                                "Update this harness's config file with your installed models and guarded endpoint (.bak backup saved first)"
                                            } else {
                                                "Automatically configure this harness for the local guarded API (.bak backup saved first)"
                                            };
                                            let mut btn = Button::new(gpui_kit::SharedString::from(format!(
                                                "auto-setup-{id}"
                                            )))
                                            .small()
                                            .label(label)
                                            .tooltip(tip)
                                            .disabled(!has_connect_model || !guard_ready || setting_up.is_some());
                                            if !configured && has_connect_model && guard_ready && setting_up.is_none() {
                                                btn = btn.primary();
                                            }
                                            actions.child(btn.on_click(cx.listener(
                                                move |this, _, _, cx| {
                                                    this.auto_setup_harness(harness, cx);
                                                },
                                            )))
                                        }
                                        None => actions.child(
                                            Button::new(gpui_kit::SharedString::from(format!(
                                                "copy-env-{id}"
                                            )))
                                            .small()
                                            .disabled(!guard_ready || !api_key_ready)
                                            .label(if copied_env { "Copied" } else { "Copy env" })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.copy_text(
                                                    env_copy_key.clone(),
                                                    snippet_copy_row.clone(),
                                                    cx,
                                                );
                                            })),
                                        ),
                                    })
                                    .child(
                                        Button::new(gpui_kit::SharedString::from(format!(
                                            "toggle-guide-{id}"
                                        )))
                                        .ghost()
                                        .small()
                                        .label(if expanded { "Hide" } else { "Instructions" })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.expanded_guide = if this.expanded_guide == Some(id) {
                                                None
                                            } else {
                                                Some(id)
                                            };
                                            cx.notify();
                                        })),
                                    ),
                            ),
                    )
                    .when(expanded, |row| {
                        row.child(
                            v_flex()
                                .px_3()
                                .py_2p5()
                                .gap_2()
                                .bg(p.bg.opacity(0.65))
                                .border_t_1()
                                .border_color(p.line)
                                .child(
                                    h_flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child(format!("File: {}", g.file_path)),
                                        )
                                        .child(
                                            Button::new(gpui_kit::SharedString::from(format!(
                                                "copy-guide-{id}"
                                            )))
                                            .xsmall()
                                            .disabled(!guard_ready || !api_key_ready)
                                            .label(if copied_guide {
                                                "Copied"
                                            } else {
                                                "Copy config"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.copy_text(
                                                    guide_copy_key.clone(),
                                                    snippet_copy_drawer.clone(),
                                                    cx,
                                                );
                                            })),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(gpui_kit::SharedString::from(format!(
                                            "guide-snippet-{id}"
                                        )))
                                        .w_full()
                                        .min_w_0()
                                        .overflow_x_scroll()
                                        .p_2()
                                        .rounded(px(6.0))
                                        .bg(p.bg)
                                        .border_1()
                                        .border_color(p.line)
                                        .text_xs()
                                        .font_family(crate::design::font::MONO)
                                        .child(g.snippet),
                                )
                                .child(div().text_xs().text_color(p.muted).child(g.notes)),
                        )
                    })
            })
            .collect();

        let header_status = match &proxy_stats {
            Some(stats) => {
                let active_n = stats.active_requests.len();
                let (dot, text) = if active_n > 0 {
                    (
                        p.accent,
                        format!(
                            "Active ({active_n}) · {} · Up {}",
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
                    .id("connect-status-pill")
                    .cursor_pointer()
                    .flex_shrink_0()
                    .gap_1p5()
                    .items_center()
                    .px_2p5()
                    .py_1()
                    .rounded(px(999.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(if active_n > 0 { p.accent } else { p.line })
                    .hover(|s| s.bg(p.chip))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_tab(SettingsTab::Status, window, cx);
                    }))
                    .child(div().size(px(7.0)).rounded_full().bg(dot))
                    .child(
                        div()
                            .text_xs()
                            .font_family(crate::design::font::MONO)
                            .text_color(p.text)
                            .child(text),
                    )
                    .child(div().text_xs().text_color(p.accent).child("Status →"))
            }
            None => h_flex()
                .id("connect-status-pill-stopped")
                .cursor_pointer()
                .flex_shrink_0()
                .gap_1p5()
                .items_center()
                .px_2p5()
                .py_1()
                .rounded(px(999.0))
                .bg(p.panel)
                .border_1()
                .border_color(p.warn)
                .hover(|s| s.bg(p.chip))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.set_tab(SettingsTab::Status, window, cx);
                }))
                .child(div().size(px(7.0)).rounded_full().bg(p.warn))
                .child(
                    div()
                        .text_xs()
                        .text_color(p.warn)
                        .child("Server stopped"),
                )
                .child(div().text_xs().text_color(p.accent).child("Start →")),
        };

        v_flex()
            .gap_3()
            // Page header with clickable status shortcut
            .child(
                h_flex()
                    .justify_between()
                    .items_start()
                    .gap_3()
                    .flex_wrap()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(280.0))
                            .gap_1()
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .items_baseline()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .text_lg()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child("Connect a third-party"),
                                    )
                                    .child(crate::learn::concept_popover(
                                        "connect-title-harness",
                                        "harness",
                                        &crate::learn::HARNESS_CONCEPT,
                                        px(18.0),
                                        gpui_kit::FontWeight::SEMIBOLD,
                                        p,
                                    ))
                                    .child(
                                        div()
                                            .text_lg()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child("to this local server"),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Point external coding CLIs or Chat UIs at Agent Superviser's guarded localhost API."),
                            ),
                    )
                    .child(header_status),
            )
            // Compact OpenAI/Anthropic-compatible endpoint credentials card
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
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Local guarded API"),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(if has_connect_model {
                                                format!(
                                                    "{connect_model_count} model{} advertised on /v1/models",
                                                    if connect_model_count == 1 { "" } else { "s" }
                                                )
                                            } else {
                                                "No compatible models installed".into()
                                            }),
                                    )
                                    .when(!has_connect_model, |row| {
                                        row.child(
                                            Button::new("connect-browse-models")
                                                .primary()
                                                .xsmall()
                                                .label("Browse models")
                                                .on_click(|_, _, cx| {
                                                    open_settings(Some(SettingsTab::Models), cx);
                                                }),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().w(px(72.0)).text_xs().text_color(p.muted).child("Base URL"))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .px_2()
                                    .py_1()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line)
                                    .text_xs()
                                    .font_family(crate::design::font::MONO)
                                    .truncate()
                                    .child(base_url),
                            )
                            .child(
                                Button::new("copy-url")
                                    .small()
                                    .disabled(!guard_ready)
                                    .label(if self.copied_field.as_deref() == Some("url") {
                                        "Copied"
                                    } else {
                                        "Copy"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_text("url", base_url_copy.clone(), cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().w(px(72.0)).text_xs().text_color(p.muted).child("Model"))
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .px_2()
                                    .py_1()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line)
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .font_family(crate::design::font::MONO)
                                            .truncate()
                                            .child(model_alias),
                                    )
                                    .when(has_connect_model, |row| {
                                        row.child(
                                            div()
                                                .text_size(px(10.0))
                                                .text_color(if has_running_model {
                                                    p.good
                                                } else {
                                                    p.muted
                                                })
                                                .child(if has_running_model {
                                                    "loaded"
                                                } else {
                                                    "loads on demand"
                                                }),
                                        )
                                    }),
                            )
                            .child(
                                Button::new("copy-model")
                                    .small()
                                    .disabled(!has_connect_model)
                                    .label(if self.copied_field.as_deref() == Some("model") {
                                        "Copied"
                                    } else {
                                        "Copy"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_text("model", model_alias_copy.clone(), cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().w(px(72.0)).text_xs().text_color(p.muted).child("API key"))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .px_2()
                                    .py_1()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line)
                                    .text_xs()
                                    .font_family(crate::design::font::MONO)
                                    .truncate()
                                    .child(display_key),
                            )
                            .child(
                                Button::new("toggle-key")
                                    .small()
                                    .disabled(!api_key_ready)
                                    .label(if self.reveal_key { "Hide" } else { "Show" })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.reveal_key = !this.reveal_key;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("copy-key")
                                    .small()
                                    .disabled(!api_key_ready)
                                    .label(if self.copied_field.as_deref() == Some("key") {
                                        "Copied"
                                    } else {
                                        "Copy"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_text("key", api_key_copy.clone(), cx);
                                    })),
                            )
                            .child(if self.confirm_regen_key {
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Button::new("confirm-regen-key")
                                            .danger()
                                            .small()
                                            .label("Confirm")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.regenerate_api_key_async(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("cancel-regen-key")
                                            .ghost()
                                            .small()
                                            .label("Cancel")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_regen_key = false;
                                                cx.notify();
                                            })),
                                    )
                                    .into_any_element()
                            } else {
                                Button::new("regen-key")
                                    .small()
                                    .disabled(!api_key_ready)
                                    .label("Regenerate")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_regen_key = true;
                                        cx.notify();
                                    }))
                                    .into_any_element()
                            }),
                    )
                    .when(self.confirm_regen_key, |card| {
                        card.child(
                            div()
                                .pl(px(80.0))
                                .text_xs()
                                .text_color(p.warn)
                                .child("Existing harness configs will need re-setup."),
                        )
                    }),
            )
            // Compact Guard scope + sandboxed launcher card (only shown when projects exist)
            .when(!projects.is_empty(), |col| {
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
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .child("Guard scope"),
                                )
                                .child(
                                    h_flex()
                                        .flex_wrap()
                                        .gap_1()
                                        .child({
                                            let mut btn = Button::new("connect-scope-global")
                                                .xsmall()
                                                .label("Global (/v1)");
                                            if selected_project.is_none() {
                                                btn = btn.primary();
                                            }
                                            btn.on_click(cx.listener(|this, _, _, cx| {
                                                this.connect_project = None;
                                                this.connection_probe = None;
                                                cx.notify();
                                            }))
                                        })
                                        .children(projects.iter().enumerate().map(|(ix, proj)| {
                                            let pid = proj.id.clone();
                                            let is_selected =
                                                selected_pid == Some(proj.id.as_str());
                                            let mut btn = Button::new(("connect-scope-proj", ix))
                                                .xsmall()
                                                .label(proj.name.clone());
                                            if is_selected {
                                                btn = btn.primary();
                                            }
                                            btn.on_click(cx.listener(move |this, _, _, cx| {
                                                this.connect_project = Some(pid.clone());
                                                this.connection_probe = None;
                                                cx.notify();
                                            }))
                                        })),
                                ),
                        )
                        .child(div().text_xs().text_color(p.muted).child(scope_summary))
                        .when_some(launch_section, |card, section| card.child(section)),
                )
            })
            // Compact minimal list of harnesses with one-click Auto set up & expandable instructions
            .child(
                v_flex()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .px_3()
                            .py_2()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .border_b_1()
                            .border_color(p.line)
                            .child(
                                h_flex()
                                    .items_baseline()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child("Point a third-party"),
                                    )
                                    .child(crate::learn::concept_popover(
                                        "connect-pick-harness",
                                        "harness",
                                        &crate::learn::HARNESS_CONCEPT,
                                        px(14.0),
                                        gpui_kit::FontWeight::SEMIBOLD,
                                        p,
                                    ))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child("at local models"),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(if has_connect_model {
                                                format!(
                                                    "{connect_model_count} available model{} · loads on demand",
                                                    if connect_model_count == 1 { "" } else { "s" }
                                                )
                                            } else {
                                                "Install a model to enable Auto set up".into()
                                            }),
                                    )
                                    .when(!has_connect_model, |row| {
                                        row.child(
                                            Button::new("connect-harnesses-browse-models")
                                                .ghost()
                                                .xsmall()
                                                .label("Browse models")
                                                .on_click(|_, _, cx| {
                                                    open_settings(Some(SettingsTab::Models), cx);
                                                }),
                                        )
                                    }),
                            ),
                    )
                    .children(guide_rows),
            )
    }
}

fn harness_client_match(guide_id: &str, client_name: &str) -> bool {
    match guide_id {
        "pi" => client_name.eq_ignore_ascii_case("Pi"),
        "opencode" => client_name.eq_ignore_ascii_case("OpenCode"),
        "codex" => client_name.eq_ignore_ascii_case("Codex CLI"),
        "claude-code" => client_name.eq_ignore_ascii_case("Claude Code"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_harness_guides_to_detected_client_names() {
        assert!(harness_client_match("pi", "Pi"));
        assert!(harness_client_match("opencode", "OpenCode"));
        assert!(harness_client_match("codex", "Codex CLI"));
        assert!(harness_client_match("claude-code", "Claude Code"));
        assert!(!harness_client_match("openai", "curl"));
    }
}
