//! Centralized Settings → MCP tab:
//! - Global MCP master switch (**off by default** for privacy, security, and lean context)
//! - View, toggle, and remove user-global MCP servers stored in `~/.config/entropy/config.toml`
//! - Add new Local (`stdio`) or Remote (`Streamable HTTP`) MCP servers inline
//! - One-click import of user-home MCP servers from Claude, Codex, Pi, and OpenCode

use super::*;

impl SettingsWindow {
    pub(super) fn refresh_global_mcp_servers(&mut self, cx: &mut Context<Self>) {
        self.global_mcp_servers = superviser_backend::list_global_mcp_servers();
        self.global_mcp_loaded = true;
        if let Some(ed) = &mut self.editing_project {
            let main_dir = ed.project.main();
            let mut mcp_servers: Vec<String> = opencode::mcp_servers()
                .into_iter()
                .map(|s| s.name)
                .collect();
            let entropy_cfg =
                superviser_backend::agent::load_project_entropy_config(main_dir).config;
            for name in entropy_cfg.mcp.keys() {
                if !mcp_servers.iter().any(|existing| existing == name) {
                    mcp_servers.push(name.clone());
                }
            }
            ed.mcp_servers = mcp_servers;
        }
        cx.notify();
    }

    pub(super) fn add_global_mcp_server_from_form(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = self.mcp_add_name_input.read(cx).value().to_string();
        let is_http = self.mcp_add_is_http;
        let cmd = self.mcp_add_cmd_input.read(cx).value().to_string();
        let args = self.mcp_add_args_input.read(cx).value().to_string();
        let url = self.mcp_add_url_input.read(cx).value().to_string();

        match superviser_backend::upsert_global_mcp_server(
            &self.backend.app,
            &name,
            is_http,
            &cmd,
            &args,
            &url,
            true,
        ) {
            Ok(entry) => {
                // Turning on the master switch automatically when the user explicitly adds a
                // server makes it immediately usable without a hidden extra click.
                if !self.backend.app.mcp_enabled() {
                    let _ = self.backend.app.set_mcp_enabled(true);
                }
                self.mcp_add_name_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.mcp_add_cmd_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.mcp_add_args_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.mcp_add_url_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.refresh_global_mcp_servers(cx);
                self.set_notice(
                    format!("Added MCP server `{}` (MCP enabled globally).", entry.name),
                    false,
                    cx,
                );
            }
            Err(e) => {
                self.set_notice(format!("{e:#}"), true, cx);
            }
        }
    }

    pub(super) fn import_global_mcp_servers_action(&mut self, cx: &mut Context<Self>) {
        let outcome = superviser_backend::import_global_mcp_servers(&self.backend.app);
        self.refresh_global_mcp_servers(cx);
        self.set_notice(outcome.message, outcome.is_error, cx);
    }

    pub(super) fn render_mcp_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx.theme().mode == ThemeMode::Dark);
        let mcp_enabled = self.backend.app.mcp_enabled();
        let servers = &self.global_mcp_servers;
        let is_http = self.mcp_add_is_http;
        let active_count = servers.iter().filter(|s| s.enabled).count();

        v_flex()
            .w_full()
            .gap_4()
            // Header + Master Switch Card
            .child(
                v_flex()
                    .p_4()
                    .gap_3()
                    .rounded(px(12.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_base()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.text)
                                                    .child("MCP Servers"),
                                            )
                                            .child(
                                                div()
                                                    .px_2()
                                                    .py(px(2.0))
                                                    .rounded_full()
                                                    .bg(if mcp_enabled {
                                                        p.good.opacity(0.16)
                                                    } else {
                                                        p.surface_subtle
                                                    })
                                                    .border_1()
                                                    .border_color(if mcp_enabled {
                                                        p.good.opacity(0.45)
                                                    } else {
                                                        p.line
                                                    })
                                                    .text_size(px(10.5))
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(if mcp_enabled {
                                                        p.good
                                                    } else {
                                                        p.muted
                                                    })
                                                    .child(if mcp_enabled {
                                                        format!(
                                                            "Enabled · {active_count}/{} active",
                                                            servers.len()
                                                        )
                                                    } else {
                                                        "Off by default".to_string()
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(
                                                "Manage external Model Context Protocol servers centrally in `~/.config/entropy/config.toml`. Kept off by default so no extra processes run or consume prompt tokens until you opt in.",
                                            ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(
                                        Button::new("mcp-import-harnesses")
                                            .small()
                                            .ghost()
                                            .label("Import from other harnesses")
                                            .tooltip(
                                                "Scan user-home Claude, Codex, Pi, and OpenCode configs for MCP servers",
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.import_global_mcp_servers_action(cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .pt_2()
                            .border_t_1()
                            .border_color(p.line.opacity(0.75))
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                Checkbox::new("global-mcp-master-switch")
                                    .checked(mcp_enabled)
                                    .label("Enable MCP servers globally")
                                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                        if let Err(e) = this.backend.app.set_mcp_enabled(*checked) {
                                            this.set_notice(
                                                format!("Could not update MCP setting: {e:#}"),
                                                true,
                                                cx,
                                            );
                                        } else {
                                            this.set_notice(
                                                if *checked {
                                                    "MCP servers enabled globally."
                                                } else {
                                                    "MCP servers disabled globally."
                                                },
                                                false,
                                                cx,
                                            );
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(
                                        "Projects can still turn individual servers off in Projects → Capabilities or the Chat + menu.",
                                    ),
                            ),
                    ),
            )
            // Configured Servers Card
            .child(
                v_flex()
                    .p_4()
                    .gap_3()
                    .rounded(px(12.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("Configured Global Servers"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("~/.config/entropy/config.toml"),
                            ),
                    )
                    .when(servers.is_empty(), |card| {
                        card.child(
                            div()
                                .p_3()
                                .rounded(px(8.0))
                                .bg(p.surface_subtle)
                                .border_1()
                                .border_color(p.line.opacity(0.7))
                                .text_xs()
                                .text_color(p.muted)
                                .child(
                                    "No global MCP servers configured yet. Add one below or click “Import from other harnesses”.",
                                ),
                        )
                    })
                    .when(!servers.is_empty(), |card| {
                        card.children(servers.iter().enumerate().map(|(i, srv)| {
                            let name_toggle = srv.name.clone();
                            let name_remove = srv.name.clone();
                            let name_confirm = srv.name.clone();
                            let confirming_remove =
                                self.confirm_remove_mcp.as_deref() == Some(srv.name.as_str());
                            let srv_enabled = srv.enabled;
                            let effective_on = mcp_enabled && srv_enabled;
                            h_flex()
                                .px_3()
                                .py_2()
                                .gap_3()
                                .items_center()
                                .justify_between()
                                .rounded(px(8.0))
                                .bg(p.surface_subtle)
                                .border_1()
                                .border_color(p.line.opacity(0.8))
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_2p5()
                                        .items_center()
                                        .child(
                                            Checkbox::new(("global-mcp-row-en", i))
                                                .checked(srv_enabled)
                                                .on_click(cx.listener(
                                                    move |this, checked: &bool, _, cx| {
                                                        if let Err(e) = superviser_backend::set_global_mcp_server_enabled(
                                                            &this.backend.app,
                                                            &name_toggle,
                                                            *checked,
                                                        ) {
                                                            this.set_notice(
                                                                format!("{e:#}"),
                                                                true,
                                                                cx,
                                                            );
                                                        } else {
                                                            this.refresh_global_mcp_servers(cx);
                                                        }
                                                    },
                                                )),
                                        )
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap(px(2.0))
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .items_center()
                                                        .child(
                                                            div()
                                                                .size(px(7.0))
                                                                .rounded_full()
                                                                .flex_shrink_0()
                                                                .bg(if effective_on {
                                                                    p.good
                                                                } else {
                                                                    p.muted.opacity(0.45)
                                                                }),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                )
                                                                .text_color(p.text)
                                                                .child(srv.name.clone()),
                                                        )
                                                        .child(
                                                            div()
                                                                .px_1p5()
                                                                .py(px(1.0))
                                                                .rounded(px(4.0))
                                                                .bg(p.panel)
                                                                .border_1()
                                                                .border_color(p.line)
                                                                .text_size(px(10.0))
                                                                .text_color(p.muted)
                                                                .child(if srv.is_http {
                                                                    "HTTP"
                                                                } else {
                                                                    "stdio"
                                                                }),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.0))
                                                        .text_color(p.muted)
                                                        .truncate()
                                                        .child(srv.target_display.clone()),
                                                ),
                                        ),
                                )
                                .when(!confirming_remove, |row| {
                                    row.child(
                                        Button::new(("global-mcp-row-del", i))
                                            .xsmall()
                                            .ghost()
                                            .label("Remove")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.confirm_remove_mcp =
                                                    Some(name_confirm.clone());
                                                cx.notify();
                                            })),
                                    )
                                })
                                .when(confirming_remove, |row| {
                                    row.child(
                                    Button::new(("global-mcp-row-del-yes", i))
                                        .xsmall()
                                        .danger()
                                        .label("Confirm remove")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.confirm_remove_mcp = None;
                                            match superviser_backend::remove_global_mcp_server(
                                                &this.backend.app,
                                                &name_remove,
                                            ) {
                                                Ok(_) => {
                                                    this.refresh_global_mcp_servers(cx);
                                                    this.set_notice(
                                                        format!(
                                                            "Removed MCP server `{name_remove}`."
                                                        ),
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
                                        Button::new(("global-mcp-row-del-no", i))
                                            .xsmall()
                                            .ghost()
                                            .label("Cancel")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_remove_mcp = None;
                                                cx.notify();
                                            })),
                                    )
                                })
                        }))
                    }),
            )
            // Add New MCP Server Card
            .child(
                v_flex()
                    .p_4()
                    .gap_3()
                    .rounded(px(12.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("Add MCP Server"),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .p(px(2.0))
                                    .rounded(px(7.0))
                                    .bg(p.surface_subtle)
                                    .border_1()
                                    .border_color(p.line)
                                    .child(
                                        div()
                                            .id("mcp-transport-stdio")
                                            .cursor_pointer()
                                            .px_2p5()
                                            .py(px(3.0))
                                            .rounded(px(5.0))
                                            .bg(if !is_http {
                                                p.accent.opacity(0.16)
                                            } else {
                                                hsla(0.0, 0.0, 0.0, 0.0)
                                            })
                                            .text_xs()
                                            .font_weight(if !is_http {
                                                gpui_kit::FontWeight::SEMIBOLD
                                            } else {
                                                gpui_kit::FontWeight::NORMAL
                                            })
                                            .text_color(if !is_http { p.accent } else { p.muted })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.mcp_add_is_http = false;
                                                cx.notify();
                                            }))
                                            .child("Local (stdio)"),
                                    )
                                    .child(
                                        div()
                                            .id("mcp-transport-http")
                                            .cursor_pointer()
                                            .px_2p5()
                                            .py(px(3.0))
                                            .rounded(px(5.0))
                                            .bg(if is_http {
                                                p.accent.opacity(0.16)
                                            } else {
                                                hsla(0.0, 0.0, 0.0, 0.0)
                                            })
                                            .text_xs()
                                            .font_weight(if is_http {
                                                gpui_kit::FontWeight::SEMIBOLD
                                            } else {
                                                gpui_kit::FontWeight::NORMAL
                                            })
                                            .text_color(if is_http { p.accent } else { p.muted })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.mcp_add_is_http = true;
                                                cx.notify();
                                            }))
                                            .child("Remote (HTTP)"),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(p.muted)
                                    .child("Server name"),
                            )
                            .child(Input::new(&self.mcp_add_name_input).small()),
                    )
                    .when(!is_http, |form| {
                        form.child(
                            h_flex()
                                .gap_2()
                                .child(
                                    v_flex()
                                        .w(px(180.0))
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(p.muted)
                                                .child("Command"),
                                        )
                                        .child(Input::new(&self.mcp_add_cmd_input).small()),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(p.muted)
                                                .child("Arguments (optional)"),
                                        )
                                        .child(Input::new(&self.mcp_add_args_input).small()),
                                ),
                        )
                    })
                    .when(is_http, |form| {
                        form.child(
                            v_flex()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.muted)
                                        .child("Streamable HTTP URL"),
                                )
                                .child(Input::new(&self.mcp_add_url_input).small()),
                        )
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(if is_http {
                                        "Remote HTTP servers require Internet access on the active project. OAuth login runs via `/mcp auth <name>`."
                                    } else {
                                        "Local stdio servers run on host-sandboxed projects (skipped inside Linux VM projects)."
                                    }),
                            )
                            .child(
                                Button::new("mcp-add-save-btn")
                                    .small()
                                    .primary()
                                    .label("Add MCP Server")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.add_global_mcp_server_from_form(window, cx);
                                    })),
                            ),
                    ),
            )
    }
}
