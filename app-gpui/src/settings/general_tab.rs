//! General: the app-wide preferences most people look for first (light or dark, accent
//! color, image handling, notifications, starting at login), with rarer appearance
//! options folded away.

use gpui_kit::AnyElement;
use gpui_kit::component::switch::Switch;
use superviser_core::autostart;

use super::kit;
use super::*;
use crate::theme::{ColorScheme, ThemeConfig, ThemePreset};

impl SettingsWindow {
    fn download_connections_row(&self, p: crate::theme::Palette, cx: &mut Context<Self>) -> AnyElement {
        let current = self.backend.app.download_connections();
        let options = [1usize, 2, 4, 8].map(|n| (n, SharedString::from(n.to_string()), None));
        kit::row(
            "Parallel connections",
            Some(
                "Model files over 256 MB download in several pieces at once, which is usually faster. Use 1 if downloads fail on your network. Applies to new and resumed downloads."
                    .into(),
            ),
            kit::segmented(
                "general-download-connections",
                options,
                current,
                {
                    let view = cx.entity().downgrade();
                    move |n, _, cx| {
                        let _ = view.update(cx, |this, cx| {
                            if let Err(e) = this.backend.app.set_download_connections(n) {
                                this.set_notice(format!("{e:#}"), true, cx);
                            } else {
                                cx.notify();
                            }
                        });
                    }
                },
                p,
            ),
            p,
        )
    }

    fn link_registration_row(&self, p: crate::theme::Palette, cx: &mut Context<Self>) -> AnyElement {
        use crate::link_registration::{self, Status};
        let status = link_registration::cached_status();
        let registered = status == Status::Registered;
        let description = match &status {
            Status::Registered => "Prompt links from browsers and other apps open a draft here.".to_string(),
            Status::Elsewhere(other) => format!("Links currently open in {other}. Register to open them here instead."),
            Status::NotRegistered => {
                "Lets prompt links from browsers and other apps open a draft here. Nothing changes on your system until you click Register.".to_string()
            }
        };
        kit::row(
            "Open superviser:// links",
            Some(description.into()),
            Button::new("general-link-registration")
                .small()
                .label(if registered { "Unregister" } else { "Register" })
                .on_click(cx.listener(move |this, _, _, cx| {
                    match link_registration::set_registered(!registered) {
                        Ok(()) => this.set_notice(
                            if registered { "superviser:// links are no longer handled by this app." } else { "superviser:// links now open here." },
                            false,
                            cx,
                        ),
                        Err(e) => this.set_notice(format!("{e:#}"), true, cx),
                    }
                    cx.notify();
                })),
            p,
        )
    }

    pub(super) fn render_general_tab(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let is_chat_mode = self.backend.app.mode() == AppMode::Chat;
        let (include_image_paths, image_resize_policy, pr_on, pr_unfocused, pr_other_thread) = {
            let s = self.backend.app.settings.lock_or_recover();
            (
                s.include_image_paths,
                s.image_resize_policy,
                s.pr_system_notifications,
                s.pr_notify_when_unfocused,
                s.pr_notify_in_other_thread,
            )
        };

        v_flex()
            .gap_6()
            .child(kit::page_header(
                "General",
                "How the app looks, what it tells you about, and how it starts.",
                p,
            ))
            .child(kit::section("Appearance", self.appearance_rows(is_dark, p, cx), p))
            .child(self.render_more_appearance(p, cx))
            .when(is_chat_mode, |col| {
                col.child(kit::section(
                    "Images in chat",
                    [
                        kit::row(
                            "Share image file paths",
                            Some(
                                "Lets the agent read details like size and camera data from images you drop in. Off sends only the picture."
                                    .into(),
                            ),
                            Switch::new("general-include-image-paths")
                                .checked(include_image_paths)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    if let Err(e) =
                                        this.backend.app.set_include_image_paths(*checked)
                                    {
                                        this.set_notice(format!("{e:#}"), true, cx);
                                    } else {
                                        cx.notify();
                                    }
                                })),
                            p,
                        ),
                        kit::row(
                            "Shrink large images",
                            Some(
                                "Scales big screenshots down before they reach the model (Auto: 2048 px, Smaller: 1024 px). Saves memory and time."
                                    .into(),
                            ),
                            kit::segmented(
                                "general-image-resize",
                                superviser_backend::ImageResizePolicy::ALL.iter().map(|&policy| {
                                    (policy, short_resize_label(policy).into(), None)
                                }),
                                image_resize_policy,
                                {
                                    let view = cx.entity().downgrade();
                                    move |policy, _, cx| {
                                        let _ = view.update(cx, |this, cx| {
                                            if let Err(e) =
                                                this.backend.app.set_image_resize_policy(policy)
                                            {
                                                this.set_notice(format!("{e:#}"), true, cx);
                                            } else {
                                                cx.notify();
                                            }
                                        });
                                    }
                                },
                                p,
                            ),
                            p,
                        ),
                    ],
                    p,
                ))
                .child(kit::section(
                    "Notifications",
                    std::iter::once(self.turn_notification_row(p, cx))
                        .chain(self.pr_notification_rows(pr_on, pr_unfocused, pr_other_thread, p, cx))
                        .chain(self.notification_permission_row(pr_on, p, cx)),
                    p,
                ))
                .child(kit::section(
                    "Subscription limits",
                    [self.limit_reset_row(p, cx), self.agents_see_usage_row(p, cx)],
                    p,
                ))
            })
            .when(is_chat_mode, |col| col.child(self.render_storage_section(p, cx)))
            .child(kit::section("Downloads", [self.download_connections_row(p, cx)], p))
            .when(is_chat_mode && crate::link_registration::supported(), |col| {
                col.child(kit::section("Prompt links", [self.link_registration_row(p, cx)], p))
            })
            .when(autostart::is_supported(), |col| {
                col.child(kit::section(
                    "Startup",
                    [kit::row(
                        "Open at login",
                        Some(
                            "Starts quietly in the menu bar when you log in, so models and the local API are ready."
                                .into(),
                        ),
                        Switch::new("general-launch-at-login")
                            .checked(self.launch_at_login)
                            .disabled(self.launch_at_login_saving)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.set_launch_at_login_async(*checked, cx);
                            })),
                        p,
                    )],
                    p,
                ))
            })
            .child(kit::section(
                "Help",
                [kit::row(
                    "Setup guide",
                    Some("Walks you through picking a model and a project folder.".into()),
                    Button::new("general-open-setup")
                        .small()
                        .icon(IconName::Sparkles)
                        .label("Open setup guide")
                        .on_click(|_, _, cx| open_setup(cx)),
                    p,
                )],
                p,
            ))
    }

    fn appearance_rows(
        &self,
        is_dark: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let cur = crate::theme::current_theme_config();
        let has_custom_hex = cur.accent_dark.is_some() || cur.accent_light.is_some();
        let view = cx.entity().downgrade();

        let swatches =
            h_flex()
                .gap_1p5()
                .flex_wrap()
                .children(ThemePreset::ALL.iter().enumerate().map(|(i, &preset)| {
                    let selected = cur.preset == preset && !has_custom_hex;
                    let colors = preset.colors();
                    let swatch = gpui_kit::rgb(if is_dark { colors.0 } else { colors.4 });
                    let label = preset.label();
                    div()
                        .id(("general-accent", i))
                        .size(px(22.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .cursor_pointer()
                        .border_2()
                        .border_color(if selected {
                            p.text.opacity(0.85)
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .tooltip(move |w, cx| Tooltip::new(label).build(w, cx))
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
                        .child(div().size(px(14.0)).rounded_full().bg(swatch))
                }));

        vec![
            kit::row(
                "Theme",
                Some("Light, dark, or match your system.".into()),
                kit::segmented(
                    "general-color-scheme",
                    ColorScheme::ALL
                        .iter()
                        .map(|&s| (s, s.label().into(), Some(s.icon()))),
                    cur.color_scheme,
                    move |scheme, _, cx| {
                        let mut next = crate::theme::current_theme_config();
                        next.color_scheme = scheme;
                        let res = crate::theme::set_theme_config(next, cx);
                        let _ = view.update(cx, |this, cx| match res {
                            Err(e) => {
                                this.set_notice(format!("Could not save theme: {e:#}"), true, cx)
                            }
                            Ok(()) => cx.notify(),
                        });
                    },
                    p,
                ),
                p,
            ),
            kit::row(
                "Accent color",
                Some(if has_custom_hex {
                    "Using a custom color from pasted theme JSON.".into()
                } else {
                    format!(
                        "{}. Used for buttons, highlights and selection.",
                        cur.preset.label()
                    )
                    .into()
                }),
                swatches,
                p,
            ),
        ]
    }

    /// Code font, sidebar density and theme sharing: useful, but not needed to get going.
    fn render_more_appearance(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let cur = crate::theme::current_theme_config();
        let is_default = ThemeConfig {
            color_scheme: cur.color_scheme,
            ..ThemeConfig::default()
        } == cur;
        let summary = format!(
            "Code font: {} · Chat list: {}",
            cur.mono_font.label(),
            cur.sidebar_density.label()
        );
        let font_view = cx.entity().downgrade();
        let density_view = cx.entity().downgrade();

        let rows = vec![
            kit::row(
                "Code font",
                Some("Used in code blocks, diffs and the terminal.".into()),
                kit::segmented(
                    "general-mono-font",
                    crate::theme::MonoFont::ALL
                        .iter()
                        .map(|&f| (f, f.label().into(), None)),
                    cur.mono_font,
                    move |font, _, cx| {
                        let mut next = crate::theme::current_theme_config();
                        next.mono_font = font;
                        let res = crate::theme::set_theme_config(next, cx);
                        let _ = font_view.update(cx, |this, cx| match res {
                            Err(e) => {
                                this.set_notice(format!("Could not save font: {e:#}"), true, cx)
                            }
                            Ok(()) => cx.notify(),
                        });
                    },
                    p,
                ),
                p,
            ),
            kit::row(
                "Chat list rows",
                Some("Comfortable shows the project and status under each chat.".into()),
                kit::segmented(
                    "general-sidebar-density",
                    [
                        crate::theme::SidebarDensity::Compact,
                        crate::theme::SidebarDensity::Comfortable,
                    ]
                    .into_iter()
                    .map(|d| (d, d.label().into(), None)),
                    cur.sidebar_density,
                    move |density, _, cx| {
                        let mut next = crate::theme::current_theme_config();
                        next.sidebar_density = density;
                        let res = crate::theme::set_theme_config(next, cx);
                        let _ = density_view.update(cx, |this, cx| match res {
                            Err(e) => this.set_notice(
                                format!("Could not save sidebar density: {e:#}"),
                                true,
                                cx,
                            ),
                            Ok(()) => cx.notify(),
                        });
                    },
                    p,
                ),
                p,
            ),
            kit::row(
                "Share a theme",
                Some("Copy your colors as JSON, or paste one someone shared.".into()),
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("theme-copy-json")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Copy)
                            .label("Copy")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let json = crate::theme::current_theme_config().to_shareable_json();
                                cx.write_to_clipboard(ClipboardItem::new_string(json));
                                this.set_notice("Copied theme JSON to clipboard.", false, cx);
                            })),
                    )
                    .child(
                        Button::new("theme-paste-json")
                            .ghost()
                            .xsmall()
                            .label("Paste")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let Some(raw) = cx.read_from_clipboard().and_then(|c| c.text())
                                else {
                                    this.set_notice("Clipboard is empty.", true, cx);
                                    return;
                                };
                                match ThemeConfig::from_shareable_json(&raw) {
                                    Ok(mut cfg) => {
                                        // A shared theme carries colors, not your light/dark choice.
                                        cfg.color_scheme =
                                            crate::theme::current_theme_config().color_scheme;
                                        if let Err(e) = crate::theme::set_theme_config(cfg, cx) {
                                            this.set_notice(
                                                format!("Could not save theme: {e:#}"),
                                                true,
                                                cx,
                                            );
                                        } else {
                                            this.set_notice("Applied theme JSON.", false, cx);
                                        }
                                    }
                                    Err(e) => this.set_notice(format!("{e:#}"), true, cx),
                                }
                            })),
                    ),
                p,
            ),
            kit::row(
                "Restore defaults",
                Some("Forest accent, system code font and comfortable rows.".into()),
                Button::new("theme-reset")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Undo2)
                    .label("Restore")
                    .disabled(is_default)
                    .on_click(cx.listener(|this, _, _, cx| {
                        let next = ThemeConfig {
                            color_scheme: crate::theme::current_theme_config().color_scheme,
                            ..ThemeConfig::default()
                        };
                        if let Err(e) = crate::theme::set_theme_config(next, cx) {
                            this.set_notice(format!("Could not save theme: {e:#}"), true, cx);
                        } else {
                            this.set_notice("Restored the default appearance.", false, cx);
                        }
                    })),
                p,
            ),
        ];

        kit::folded_section(
            "general-more-appearance",
            "More appearance options",
            summary,
            self.general_more_appearance_open,
            cx.listener(|this, _, _, cx| {
                this.general_more_appearance_open = !this.general_more_appearance_open;
                cx.notify();
            }),
            rows,
            p,
        )
    }

    /// Desktop notifications for chat turns (approvals, questions, failures, finished turns).
    fn turn_notification_row(&self, p: crate::theme::Palette, cx: &mut Context<Self>) -> AnyElement {
        use superviser_backend::notify::TurnNotifications;
        let current = self.backend.app.turn_notifications();
        let what = match current {
            TurnNotifications::Off => {
                "Off. Turn on to hear about approvals, questions and failures while you're away."
            }
            TurnNotifications::NeedsYou => {
                "Approvals, questions and failures. Finished turns stay quiet."
            }
            TurnNotifications::AlsoFinished => "Approvals, questions, failures and finished turns.",
        };
        let description = if current == TurnNotifications::Off {
            what.to_string()
        } else {
            format!(
                "{what} Never for the chat you're looking at. Approvals show the command, also on the lock screen."
            )
        };
        kit::row(
            "Turn notifications",
            Some(description.into()),
            kit::segmented(
                "general-turn-notifications",
                TurnNotifications::ALL
                    .iter()
                    .map(|&level| (level, short_turn_notification_label(level).into(), None)),
                current,
                {
                    let view = cx.entity().downgrade();
                    move |level, _, cx| {
                        let _ = view.update(cx, |this, cx| {
                            if let Err(e) = this.backend.app.set_turn_notifications(level) {
                                this.set_notice(format!("{e:#}"), true, cx);
                            } else {
                                if level != TurnNotifications::Off {
                                    crate::native_notify::request_permission();
                                }
                                cx.notify();
                            }
                        });
                    }
                },
                p,
            ),
            p,
        )
    }

    /// What a Claude / Codex / Antigravity / OpenCode Go thread does when it hits a 5-hour or
    /// weekly usage limit.
    fn limit_reset_row(&self, p: crate::theme::Palette, cx: &mut Context<Self>) -> AnyElement {
        use superviser_backend::LimitResetAction;
        let current = self.backend.app.limit_reset_action();
        let description = match current {
            LimitResetAction::AutoResume => {
                "When a subscription hits its 5-hour or weekly limit, the thread waits with a countdown and continues by itself once the limit resets."
            }
            LimitResetAction::SnoozeAndResume => {
                "When a subscription hits its 5-hour or weekly limit, the thread is snoozed until the limit resets, then continues by itself."
            }
            LimitResetAction::Wait => {
                "When a subscription hits its 5-hour or weekly limit, the thread shows a countdown and waits for you to resume it."
            }
        };
        kit::row(
            "When a usage limit is reached",
            Some(description.into()),
            kit::segmented(
                "general-limit-reset-action",
                LimitResetAction::ALL
                    .iter()
                    .map(|&action| (action, action.short_label().into(), None)),
                current,
                {
                    let view = cx.entity().downgrade();
                    move |action, _, cx| {
                        let _ = view.update(cx, |this, cx| {
                            if let Err(e) = this.backend.app.set_limit_reset_action(action) {
                                this.set_notice(format!("{e:#}"), true, cx);
                            } else {
                                cx.notify();
                            }
                        });
                    }
                },
                p,
            ),
            p,
        )
    }

    /// Lets agents read the subscription usage windows through the `usage_limits` thread tool.
    fn agents_see_usage_row(&self, p: crate::theme::Palette, cx: &mut Context<Self>) -> AnyElement {
        kit::row(
            "Agents see usage limits",
            Some(
                "Agents can read how much of each subscription's 5-hour and weekly allowance is used and when it resets, so they can pick an account with room left. Read-only; nothing is blocked."
                    .into(),
            ),
            Switch::new("general-agents-see-usage-limits")
                .checked(self.backend.app.agents_see_usage_limits())
                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                    if let Err(e) = this.backend.app.set_agents_see_usage_limits(*checked) {
                        this.set_notice(format!("{e:#}"), true, cx);
                    } else {
                        cx.notify();
                    }
                })),
            p,
        )
    }

    /// When macOS has notifications turned off for the app while some are switched on here.
    fn notification_permission_row(
        &self,
        pr_on: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        use superviser_backend::notify::TurnNotifications;
        let any_on = pr_on || self.backend.app.turn_notifications() != TurnNotifications::Off;
        if !any_on || !crate::native_notify::permission_denied() {
            return None;
        }
        Some(kit::row(
            "Notifications are turned off",
            Some(
                "macOS has notifications turned off for Agent Superviser, so none of these will show. Allow them in System Settings → Notifications."
                    .into(),
            ),
            Button::new("open-notification-settings")
                .xsmall()
                .label("Open System Settings")
                .on_click(cx.listener(|_, _, _, cx| {
                    crate::native_notify::open_system_settings(cx);
                })),
            p,
        ))
    }

    fn pr_notification_rows(
        &self,
        pr_on: bool,
        pr_unfocused: bool,
        pr_other_thread: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = vec![kit::row(
            "Pull request alerts",
            Some(
                "A system notification when CI fails, a watched PR is ready, or it merges. Never while you're looking at that PR's chat."
                    .into(),
            ),
            h_flex()
                .gap_2()
                .when(pr_on, |row| {
                    row.child(
                        Button::new("pr-notif-test-btn")
                            .xsmall()
                            .ghost()
                            .label("Send test")
                            .on_click(cx.listener(|this, _, _, cx| {
                                superviser_backend::notify::send_system_notification(
                                    "PR Watch notifications enabled",
                                    Some("Agent Superviser"),
                                    "You will be alerted on failing CI checks, ready PRs, and merges.",
                                    false,
                                );
                                this.set_notice("Sent test system notification.", false, cx);
                            })),
                    )
                })
                .child(
                    Switch::new("pr-sys-notif-enabled")
                        .checked(pr_on)
                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                            if let Err(e) = this.backend.app.set_pr_notification_settings(
                                *checked,
                                pr_unfocused,
                                pr_other_thread,
                            ) {
                                this.set_notice(format!("{e:#}"), true, cx);
                            } else {
                                if *checked {
                                    crate::native_notify::request_permission();
                                }
                                cx.notify();
                            }
                        })),
                ),
            p,
        )];
        if pr_on {
            rows.push(kit::row(
                "When the app is in the background",
                None,
                Switch::new("pr-sys-notif-unfocused")
                    .small()
                    .checked(pr_unfocused)
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        if let Err(e) = this.backend.app.set_pr_notification_settings(
                            pr_on,
                            *checked,
                            pr_other_thread,
                        ) {
                            this.set_notice(format!("{e:#}"), true, cx);
                        } else {
                            cx.notify();
                        }
                    })),
                p,
            ));
            rows.push(kit::row(
                "While you're in another chat or project",
                None,
                Switch::new("pr-sys-notif-other-thread")
                    .small()
                    .checked(pr_other_thread)
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                        if let Err(e) = this.backend.app.set_pr_notification_settings(
                            pr_on,
                            pr_unfocused,
                            *checked,
                        ) {
                            this.set_notice(format!("{e:#}"), true, cx);
                        } else {
                            cx.notify();
                        }
                    })),
                p,
            ));
        }
        rows
    }
}

/// Short labels for the segmented control; the row's description spells each one out.
fn short_turn_notification_label(level: superviser_backend::notify::TurnNotifications) -> &'static str {
    use superviser_backend::notify::TurnNotifications;
    match level {
        TurnNotifications::Off => "Off",
        TurnNotifications::NeedsYou => "When needed",
        TurnNotifications::AlsoFinished => "Also finished",
    }
}

/// Shorter labels for the segmented control; the sizes are in the row's description.
fn short_resize_label(policy: superviser_backend::ImageResizePolicy) -> &'static str {
    match policy {
        superviser_backend::ImageResizePolicy::Compact1024 => "Smaller",
        superviser_backend::ImageResizePolicy::Auto => "Auto",
        superviser_backend::ImageResizePolicy::Original => "Off",
    }
}
