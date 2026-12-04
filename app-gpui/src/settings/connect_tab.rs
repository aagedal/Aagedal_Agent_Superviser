//! Settings → Connect tab (live server status & connection statistics, local guarded API
//! credentials, guard scope, and external harness setup).

use std::time::{SystemTime, UNIX_EPOCH};

use superviser_guard::{ClientStats, ModelStats, ProxyStatsSnapshot};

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
            .unwrap_or_else(|| "(guard not running)".into());
        let api_key = self.connect_info.api_key.clone();
        let api_key_ready = !api_key.is_empty() && !api_key.starts_with('(');
        let display_key = if self.reveal_key {
            api_key.clone()
        } else {
            "•".repeat(api_key.len().clamp(12, 32))
        };
        let llama_ver = self.connect_info.llama_ver.clone();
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
                    MlxRuntimeStatus::Ready { label, version, source, .. } => match version {
                        Some(v) => format!("{label} {v} ({source})"),
                        None => format!("{label} ({source})"),
                    },
                    MlxRuntimeStatus::NotInstalled { .. } => "MLX auto-installs on first MLX load".into(),
                    MlxRuntimeStatus::UnsupportedPlatform => String::new(),
                };
                if !mlx_part.is_empty() {
                    parts.push(mlx_part);
                }
            }
            parts.join(" · ")
        };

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
                    let enabled = installed && supported && !needs_model;
                    let label = if !installed {
                        format!("{} (not found)", harness.short_label())
                    } else {
                        harness.label().to_string()
                    };
                    let mut btn = Button::new(("launch-harness", ix))
                        .xsmall()
                        .label(label)
                        .disabled(!enabled);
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
                let copied = self.copied_field == Some(id);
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
                                            .disabled(!has_connect_model || setting_up.is_some());
                                            if !configured && has_connect_model && setting_up.is_none() {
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
                                            .label(if copied { "Copied" } else { "Copy env" })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.copy_text(id, snippet_copy_row.clone(), cx);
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
                                            .label(if copied { "Copied" } else { "Copy config" })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.copy_text(id, snippet_copy_drawer.clone(), cx);
                                            })),
                                        ),
                                )
                                .child(
                                    div()
                                        .p_2()
                                        .rounded(px(6.0))
                                        .bg(p.bg)
                                        .border_1()
                                        .border_color(p.line)
                                        .text_xs()
                                        .font_family("Menlo")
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
                            .font_family("Menlo")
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
                        .text_color(p.warn)
                        .child("Guard server not running"),
                ),
        };

        v_flex()
            .gap_3()
            // Page header with live server status pill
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
                                    .child("Monitor live local server activity, inspect connected clients, and point external coding CLIs or Chat UIs at Agent Superviser's guarded localhost API."),
                            ),
                    )
                    .child(header_status),
            )
            // Live Server Status, Telemetry & Connection Statistics dashboard
            .child(self.render_server_stats_card(proxy_stats.as_ref(), &connect_models, p, cx))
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
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child("Local guarded API"),
                                    )
                                    .when_some(
                                        proxy_stats.as_ref().and_then(|s| s.unix_socket.as_ref()),
                                        |row, sock| {
                                            row.child(
                                                div()
                                                    .px_1p5()
                                                    .py(px(1.0))
                                                    .rounded(px(4.0))
                                                    .bg(p.chip)
                                                    .text_size(px(10.0))
                                                    .font_family("Menlo")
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
                            )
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
                                    .font_family("Menlo")
                                    .truncate()
                                    .child(base_url),
                            )
                            .child(
                                Button::new("copy-url")
                                    .small()
                                    .disabled(!guard_ready)
                                    .label(if self.copied_field == Some("url") {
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
                                            .font_family("Menlo")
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
                                    .label(if self.copied_field == Some("model") {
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
                                    .font_family("Menlo")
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
                                    .label(if self.copied_field == Some("key") {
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
                                                this.confirm_regen_key = false;
                                                this.connection_probe = None;
                                                match this.backend.app.regenerate_api_key() {
                                                    Ok(new_key) => {
                                                        this.connect_info.api_key = new_key;
                                                        this.set_notice(
                                                            "Generated a new local API key. OpenCode updates automatically; re-run Auto-setup for Pi, Codex CLI, or Claude Code if configured.",
                                                            false,
                                                            cx,
                                                        );
                                                    }
                                                    Err(e) => {
                                                        this.set_notice(format!("{e:#}"), true, cx);
                                                    }
                                                }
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
                                    .label("Regenerate")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_regen_key = true;
                                        cx.notify();
                                    }))
                                    .into_any_element()
                            }),
                    )
                    .child(
                        div()
                            .pt_1()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .child(format!("Runtimes: {runtime_summary}")),
                    ),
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
                            ),
                    )
                    .children(guide_rows),
            )
            // Clear directional distinction banner (Local models → External CLI vs Cloud subscription → Superviser Chat)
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
                            .child(Tag::secondary().small().child("Local models → External CLI"))
                            .child(
                                div().text_xs().text_color(p.muted).child(
                                    "Looking to bring a Claude, Codex, Antigravity, or OpenCode Go subscription into Agent Superviser Chat instead?",
                                ),
                            ),
                    )
                    .child(
                        Button::new("connect-goto-subscriptions")
                            .ghost()
                            .xsmall()
                            .label("Models → Subscriptions")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_subscriptions_tab(cx);
                            })),
                    ),
            )
    }

    fn render_server_stats_card(
        &self,
        stats: Option<&ProxyStatsSnapshot>,
        connect_models: &[(installed::InstalledModel, u64)],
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
        let last_tps = stats.and_then(|s| s.last_tok_per_sec);
        let avg_tps = stats.and_then(|s| s.avg_tok_per_sec);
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

        let primary_install = connect_models.first().map(|(m, _)| (m.id.clone(), m.model.name.clone()));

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
                                    .child("Server status & connection statistics"),
                            )
                            .when(!active_reqs.is_empty(), |row| {
                                row.child(
                                    Tag::primary().small().child(format!(
                                        "{} in flight",
                                        active_reqs.len()
                                    )),
                                )
                            })
                            .when(unauth_reqs > 0, |row| {
                                row.child(
                                    Tag::warning().small().child(format!(
                                        "{unauth_reqs} rejected (401)"
                                    )),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Button::new("connect-test-health")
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
                            .child(
                                Button::new("connect-reset-stats")
                                    .ghost()
                                    .small()
                                    .disabled(!has_any_stats)
                                    .label("Reset stats")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.backend.app.reset_proxy_stats();
                                        this.connection_probe = None;
                                        cx.notify();
                                    })),
                            ),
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
            // 4-column KPI tile strip
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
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
                    ))
                    .child(metric_tile(
                        "SPEED & LATENCY",
                        speed_value,
                        speed_detail,
                        if last_tps.is_some() { p.good } else { p.text },
                        p,
                    ))
                    .child(
                        v_flex()
                            .id("connect-stat-safety")
                            .flex_1()
                            .min_w(px(145.0))
                            .p_2p5()
                            .gap_1()
                            .rounded(px(8.0))
                            .bg(p.bg)
                            .border_1()
                            .border_color(p.line)
                            .cursor_pointer()
                            .hover(|d| d.bg(p.chip.opacity(0.55)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_tab(SettingsTab::Safety, cx);
                            }))
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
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
                                    .font_family("Menlo")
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
                                div()
                                    .text_xs()
                                    .font_family("Menlo")
                                    .text_color(p.muted)
                                    .child(format!(
                                        "{} / {} model budget ({} RAM)",
                                        gib(used_mem),
                                        gib(model_hw.model_budget),
                                        whole_gib(hw.total_memory)
                                    )),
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
                    .child(if active_models.is_empty() {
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
                                    .child(if primary_install.is_some() {
                                        "No model loaded right now — incoming requests automatically load the requested model on demand."
                                    } else {
                                        "No compatible models installed yet. Download a model to start serving local requests."
                                    }),
                            )
                            .child(match primary_install {
                                Some((mid, mname)) => {
                                    let label = format!("Load {mname}");
                                    Button::new("connect-quick-load")
                                        .primary()
                                        .xsmall()
                                        .label(label)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.request_load_model(mid.clone(), mname.clone(), cx);
                                        }))
                                        .into_any_element()
                                }
                                None => Button::new("connect-goto-models")
                                    .primary()
                                    .xsmall()
                                    .label("Browse models")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_tab(SettingsTab::Models, cx);
                                    }))
                                    .into_any_element(),
                            })
                            .into_any_element()
                    } else {
                        v_flex()
                            .gap_1()
                            .children(active_models.iter().enumerate().map(|(ix, m)| {
                                let mid = m.id.clone();
                                let (active_calls, idle_secs) =
                                    self.backend.app.model_runtime_activity(&m.id);
                                let (dot, state_text) = match &m.state {
                                    LoadState::Running { context } => {
                                        let act = if active_calls > 0 {
                                            format!("{active_calls} active")
                                        } else if let Some(idle) = idle_secs {
                                            format!("idle {}", format_uptime(idle))
                                        } else {
                                            "ready".into()
                                        };
                                        (
                                            if active_calls > 0 { p.accent } else { p.good },
                                            format!("{}k ctx · {} · {act}", context / 1024, gib(m.memory)),
                                        )
                                    }
                                    LoadState::Loading { progress, stage } => {
                                        let pct = progress
                                            .map(|f| format!("{:.0}%", f * 100.0))
                                            .unwrap_or_default();
                                        let st = stage.as_deref().unwrap_or("Loading…");
                                        (p.accent, format!("{st} {pct}").trim().to_string())
                                    }
                                    LoadState::Failed { error } => (p.bad, error.clone()),
                                };
                                h_flex()
                                    .px_2p5()
                                    .py_1p5()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(if active_calls > 0 { p.accent.opacity(0.6) } else { p.line })
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_2()
                                            .items_center()
                                            .flex_wrap()
                                            .child(div().size(px(7.0)).flex_shrink_0().rounded_full().bg(dot))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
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
                                                    .font_family("Menlo")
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
                                                    .text_size(px(11.0))
                                                    .font_family("Menlo")
                                                    .text_color(if active_calls > 0 { p.accent } else { p.muted })
                                                    .child(state_text),
                                            )
                                            .child(
                                                Button::new(("connect-unload-model", ix))
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Unload")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.dispatch_unload(Some(mid.clone()), cx);
                                                    })),
                                            ),
                                    )
                            }))
                            .into_any_element()
                    })
                    // Endpoints & traffic footer line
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
                let limit = if self.show_all_requests { recent.len() } else { 6 };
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
                                                Button::new("connect-toggle-all-reqs")
                                                    .ghost()
                                                    .xsmall()
                                                    .label(if self.show_all_requests {
                                                        "Show less".to_string()
                                                    } else {
                                                        format!("Show all ({})", recent.len())
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.show_all_requests = !this.show_all_requests;
                                                        cx.notify();
                                                    })),
                                            )
                                        })
                                        .child(
                                            Button::new("connect-toggle-req-log")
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
                                                    .gap_1p5()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .px_1p5()
                                                            .py(px(0.5))
                                                            .rounded(px(4.0))
                                                            .bg(p.accent.opacity(0.2))
                                                            .text_size(px(10.0))
                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                            .font_family("Menlo")
                                                            .text_color(p.accent)
                                                            .child("LIVE"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_family("Menlo")
                                                            .text_color(p.text)
                                                            .truncate()
                                                            .child(format!("{} {}", req.method, req.endpoint)),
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
                                                    .font_family("Menlo")
                                                    .text_color(p.accent)
                                                    .child(format_duration_ms(req.elapsed_ms)),
                                            )
                                    }))
                                    // Completed recent request rows
                                    .children(recent.iter().take(limit).enumerate().map(|(ix, req)| {
                                        let has_prev = ix > 0 || !active_reqs.is_empty();
                                        let (status_color, status_label) = if (200..300).contains(&req.status) {
                                            (p.good, req.status.to_string())
                                        } else if req.status == 401 || (400..500).contains(&req.status) {
                                            (p.warn, req.status.to_string())
                                        } else {
                                            (p.bad, req.status.to_string())
                                        };
                                        let mut metrics = Vec::new();
                                        if req.prompt_tokens.is_some() || req.completion_tokens.is_some() {
                                            metrics.push(format!(
                                                "{}→{}",
                                                format_compact_tokens(req.prompt_tokens.unwrap_or(0)),
                                                format_compact_tokens(req.completion_tokens.unwrap_or(0)),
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
                                            .when(has_prev, |r| r.border_t_1().border_color(p.line))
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
                                                            .gap_1p5()
                                                            .items_center()
                                                            .child(
                                                                div()
                                                                    .w(px(34.0))
                                                                    .flex_shrink_0()
                                                                    .text_size(px(10.5))
                                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                                    .font_family("Menlo")
                                                                    .text_color(status_color)
                                                                    .child(status_label),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .font_family("Menlo")
                                                                    .text_color(p.text)
                                                                    .truncate()
                                                                    .child(format!("{} {}", req.method, req.endpoint)),
                                                            )
                                                            .child(mini_chip(&req.client, p))
                                                            .when_some(req.model.as_deref(), |r, m| {
                                                                r.child(mini_mono_chip(m, p))
                                                            })
                                                            .when_some(req.project.as_deref(), |r, proj| {
                                                                r.child(mini_chip(proj, p))
                                                            })
                                                            .when(req.streaming, |r| {
                                                                r.child(
                                                                    div()
                                                                        .px_1()
                                                                        .py(px(0.5))
                                                                        .rounded(px(3.0))
                                                                        .bg(p.accent.opacity(0.14))
                                                                        .text_size(px(9.5))
                                                                        .font_family("Menlo")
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
                                                                    .font_family("Menlo")
                                                                    .text_color(p.muted)
                                                                    .child(metrics_text),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(10.0))
                                                                    .font_family("Menlo")
                                                                    .text_color(p.muted.opacity(0.8))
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
                                    }))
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
                .font_family("Menlo")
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
        .px_1p5()
        .py(px(0.5))
        .rounded(px(4.0))
        .bg(p.chip)
        .text_size(px(10.0))
        .font_family("Menlo")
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
                                        .font_family("Menlo")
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
                        let pct = ((m.cached_tokens as f64 / m.prompt_tokens as f64) * 100.0).round() as u64;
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
                                        .font_family("Menlo")
                                        .text_color(p.text)
                                        .truncate()
                                        .child(m.model.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_family("Menlo")
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(sub),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(11.0))
                                .font_family("Menlo")
                                .text_color(if m.avg_tok_per_sec.is_some() { p.good } else { p.muted })
                                .child(speed),
                        )
                })),
        )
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

fn format_uptime(secs: u64) -> String {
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

fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.2}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 100_000 {
        format!("{}k", (tokens + 500) / 1_000)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn format_bytes_compact(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.2} GB", bytes as f64 / (1u64 << 30) as f64)
    } else if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / (1u64 << 20) as f64)
    } else if bytes >= 1 << 10 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        format!("{}m {}s", ms / 60_000, (ms % 60_000) / 1_000)
    }
}

fn format_relative_unix(epoch_secs: f64) -> String {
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
    }

    #[test]
    fn matches_harness_guides_to_detected_client_names() {
        assert!(harness_client_match("pi", "Pi"));
        assert!(harness_client_match("opencode", "OpenCode"));
        assert!(harness_client_match("codex", "Codex CLI"));
        assert!(harness_client_match("claude-code", "Claude Code"));
        assert!(!harness_client_match("openai", "curl"));
    }
}
