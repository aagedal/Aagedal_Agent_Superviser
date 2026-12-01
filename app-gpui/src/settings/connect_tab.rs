//! Settings → Connect tab (local guarded API credentials and external harness setup).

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

        let raw_base_url = self.backend.app.connect_base_url(selected_pid);
        let guard_ready = raw_base_url.is_some();
        let base_url = raw_base_url.unwrap_or_else(|| "(guard not running)".into());
        let api_key = self.connect_info.api_key.clone();
        let api_key_ready = !api_key.is_empty() && !api_key.starts_with('(');
        let display_key = if self.reveal_key {
            api_key.clone()
        } else {
            "•".repeat(api_key.len().clamp(12, 32))
        };
        let llama_ver = self.connect_info.llama_ver.clone();
        let guides = self.backend.app.connect_guides_for(selected_pid);
        let has_running_model = self.backend.app.latest_model().is_some();
        let connect_models = self.backend.app.connect_models();
        let connect_model_count = connect_models.len();
        let has_connect_model = connect_model_count > 0;
        let model_alias = connect_models
            .into_iter()
            .next()
            .map(|(m, _)| m.alias)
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

        v_flex()
            .gap_3()
            .child(
                v_flex()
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
                            .child("Point external coding CLIs or Chat UIs at Agent Superviser's guarded localhost API so they run your local GGUF/MLX models on this Mac."),
                    ),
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
            // Compact OpenAI/Anthropic-compatible endpoint card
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
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Local guarded API"),
                            )
                            .child(div().text_xs().text_color(p.muted).child(llama_ver)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().w(px(72.0)).text_xs().text_color(p.muted).child("Base URL"))
                            .child(
                                div()
                                    .flex_1()
                                    .px_2()
                                    .py_1()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line)
                                    .text_xs()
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
                                div()
                                    .flex_1()
                                    .px_2()
                                    .py_1()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line)
                                    .text_xs()
                                    .child(model_alias),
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
                                    .px_2()
                                    .py_1()
                                    .rounded(px(6.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line)
                                    .text_xs()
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
                    ),
            )
    }
}
