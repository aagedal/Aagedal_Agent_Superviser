//! Centralized Settings → MCP tab:
//! - Global MCP master switch (**off by default** for privacy, security, and lean context)
//! - View, toggle, and remove user-global MCP servers stored in `~/.config/entropy/config.toml`
//! - Add new Local (`stdio`) or Remote (`Streamable HTTP`) MCP servers inline
//! - One-click import of user-home MCP servers from Claude, Codex, Pi, and OpenCode

use gpui_kit::AnyElement;
use gpui_kit::component::switch::Switch;

use super::kit;
use super::*;
use crate::theme::Palette;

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

        let master_row = kit::row(
            "Use MCP servers",
            Some(
                if mcp_enabled {
                    format!(
                        "On · {active_count} of {} {} active. Projects can still turn single servers off in Projects → Capabilities or the chat + menu.",
                        servers.len(),
                        if servers.len() == 1 { "server" } else { "servers" }
                    )
                } else {
                    "Off by default, so no extra processes run and no prompt space is used until you turn it on.".to_string()
                }
                .into(),
            ),
            Switch::new("global-mcp-master-switch")
                .checked(mcp_enabled)
                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                    if let Err(e) = this.backend.app.set_mcp_enabled(*checked) {
                        this.set_notice(format!("Could not update MCP setting: {e:#}"), true, cx);
                    }
                    cx.notify();
                })),
            p,
        );

        let mut server_rows = vec![];
        if servers.is_empty() {
            server_rows.push(kit::empty_row(
                "No servers yet. Add one below, or import the ones your other coding agents already use.",
                p,
            ));
        }
        for (i, srv) in servers.iter().enumerate() {
            server_rows.push(self.render_mcp_server_row(i, srv, mcp_enabled, p, cx));
        }

        v_flex()
            .w_full()
            .gap_6()
            .child(kit::page_header_with_actions(
                "MCP tools",
                "Connect Model Context Protocol servers to give the agent extra tools, shared by every project.",
                Button::new("mcp-import-harnesses")
                    .small()
                    .ghost()
                    .icon(IconName::Download)
                    .label("Import from other agents")
                    .tooltip("Copy MCP servers from your Claude, Codex, Pi, and OpenCode settings")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.import_global_mcp_servers_action(cx);
                    })),
                p,
            ))
            .child(kit::section("Status", [master_row], p))
            .child(kit::section_with_trailing(
                "Servers",
                div()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .font_family(crate::design::font::MONO)
                    .text_color(p.muted)
                    .child("~/.config/entropy/config.toml"),
                server_rows,
                p,
            ))
            .child(kit::section(
                "Add a server",
                [kit::row_body(self.render_mcp_add_form(is_http, p, cx))],
                p,
            ))
    }

    fn render_mcp_server_row(
        &self,
        i: usize,
        srv: &superviser_backend::GlobalMcpServerEntry,
        mcp_enabled: bool,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name_toggle = srv.name.clone();
        let name_remove = srv.name.clone();
        let name_confirm = srv.name.clone();
        let confirming_remove = self.confirm_remove_mcp.as_deref() == Some(srv.name.as_str());
        let effective_on = mcp_enabled && srv.enabled;

        let controls = h_flex()
            .gap_2()
            .items_center()
            .when(!confirming_remove, |row| {
                row.child(
                    Switch::new(("global-mcp-row-en", i))
                        .checked(srv.enabled)
                        .tooltip(if mcp_enabled {
                            "Use this server"
                        } else {
                            "Use this server once MCP is on"
                        })
                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                            if let Err(e) = superviser_backend::set_global_mcp_server_enabled(
                                &this.backend.app,
                                &name_toggle,
                                *checked,
                            ) {
                                this.set_notice(format!("{e:#}"), true, cx);
                            } else {
                                this.refresh_global_mcp_servers(cx);
                            }
                        })),
                )
                .child(
                    Button::new(("global-mcp-row-del", i))
                        .xsmall()
                        .ghost()
                        .icon(IconName::Trash)
                        .tooltip("Remove server")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.confirm_remove_mcp = Some(name_confirm.clone());
                            cx.notify();
                        })),
                )
            })
            .when(confirming_remove, |row| {
                row.child(
                    Button::new(("global-mcp-row-del-yes", i))
                        .xsmall()
                        .danger()
                        .label("Remove")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.confirm_remove_mcp = None;
                            match superviser_backend::remove_global_mcp_server(
                                &this.backend.app,
                                &name_remove,
                            ) {
                                Ok(_) => {
                                    this.refresh_global_mcp_servers(cx);
                                    this.set_notice(
                                        format!("Removed MCP server `{name_remove}`."),
                                        false,
                                        cx,
                                    );
                                }
                                Err(e) => this.set_notice(format!("{e:#}"), true, cx),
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
            });

        h_flex()
            .w_full()
            .px_4()
            .py_3()
            .gap_x_4()
            .gap_y_2()
            .flex_wrap()
            .items_center()
            .justify_between()
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(220.0))
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().size(px(7.0)).flex_shrink_0().rounded_full().bg(
                                if effective_on {
                                    p.good
                                } else {
                                    p.muted.opacity(0.45)
                                },
                            ))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(p.text)
                                    .child(srv.name.clone()),
                            )
                            .child(Tag::secondary().xsmall().child(if srv.is_http {
                                "HTTP"
                            } else {
                                "stdio"
                            })),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_family(crate::design::font::MONO)
                            .text_color(p.muted)
                            .child(srv.target_display.clone()),
                    ),
            )
            .child(controls)
            .into_any_element()
    }

    fn render_mcp_add_form(
        &self,
        is_http: bool,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let field = |label: &'static str, input: Input| {
            v_flex()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(p.muted)
                        .child(label),
                )
                .child(input)
        };
        let view = cx.entity().downgrade();

        v_flex()
            .gap_3()
            .child(h_flex().child(kit::segmented(
                "mcp-transport",
                [
                    (false, "Local command".into(), Some(IconName::SquareTerminal)),
                    (true, "Remote URL".into(), Some(IconName::Globe)),
                ],
                is_http,
                move |http, _, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.mcp_add_is_http = http;
                        cx.notify();
                    });
                },
                p,
            )))
            .child(field("Name", Input::new(&self.mcp_add_name_input).small()))
            .when(!is_http, |form| {
                form.child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            div()
                                .w(px(180.0))
                                .flex_shrink_0()
                                .child(field("Command", Input::new(&self.mcp_add_cmd_input).small())),
                        )
                        .child(div().flex_1().min_w(px(220.0)).child(field(
                            "Arguments (optional)",
                            Input::new(&self.mcp_add_args_input).small(),
                        ))),
                )
            })
            .when(is_http, |form| {
                form.child(field(
                    "Streamable HTTP URL",
                    Input::new(&self.mcp_add_url_input).small(),
                ))
            })
            .child(
                h_flex()
                    .gap_x_4()
                    .gap_y_2()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(220.0))
                            .text_xs()
                            .text_color(p.muted)
                            .child(if is_http {
                                "Needs Internet access on the project. Sign in with `/mcp auth <name>` in chat if the server asks."
                            } else {
                                "Runs on your computer for host-sandboxed projects. Skipped in Linux VM projects."
                            }),
                    )
                    .child(
                        Button::new("mcp-add-save-btn")
                            .small()
                            .primary()
                            .label("Add server")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_global_mcp_server_from_form(window, cx);
                            })),
                    ),
            )
    }
}
