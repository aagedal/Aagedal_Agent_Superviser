//! Settings → About tab showing app identity, version, automatic app updates,
//! live local runtime diagnostics, open-source credits, and quick actions.

use std::sync::OnceLock;

use gpui_kit::{Image, ImageFormat, ObjectFit, StyledImage, img};
use superviser_core::app_update::{self, AppUpdateStatus, StagedAppUpdate};

use super::*;

const REPO_URL: &str = env!("CARGO_PKG_REPOSITORY");

/// The GitHub release page for `version`, or `None` for builds without a release of their own
/// (unversioned `0.0.0` and pre-release/dev versions, whose pages don't exist).
fn release_url(repo: &str, version: &str) -> Option<String> {
    let version = version.trim().trim_start_matches('v');
    let released = !version.is_empty()
        && version != "0.0.0"
        && !version.contains('-')
        && version.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    released.then(|| format!("{}/releases/tag/v{version}", repo.trim_end_matches('/')))
}

fn app_icon_image() -> Arc<Image> {
    static ICON: OnceLock<Arc<Image>> = OnceLock::new();
    ICON.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../../icons/128x128.png").to_vec(),
        ))
    })
    .clone()
}

#[derive(Clone)]
pub(super) struct AboutRuntimeProbe {
    pub llama: String,
    pub mlx: Option<String>,
    pub splash: Option<String>,
    pub moeshift: Option<String>,
    pub basalt: Option<String>,
    pub whisper_ane: Option<String>,
    pub entropy: String,
    pub kiwix: String,
    pub can_self_replace: bool,
}

impl Default for AboutRuntimeProbe {
    fn default() -> Self {
        Self {
            llama: "Checking…".into(),
            mlx: mlx::is_supported_platform().then(|| "Checking…".into()),
            splash: None,
            moeshift: None,
            basalt: None,
            whisper_ane: None,
            entropy: format!(
                "v{} (embedded)",
                superviser_core::entropy_runtime::EMBEDDED_VERSION
            ),
            kiwix: "Checking…".into(),
            can_self_replace: false,
        }
    }
}

fn short_release_notes_preview(notes: &str) -> Vec<String> {
    notes
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(8)
        .map(str::to_string)
        .collect()
}

fn short_published_date(published_at: Option<&str>) -> Option<String> {
    let raw = published_at?.trim();
    let date = raw.split('T').next().unwrap_or(raw);
    (!date.is_empty()).then(|| date.to_string())
}

impl SettingsWindow {
    pub(super) fn refresh_about_probe(&mut self, cx: &mut Context<Self>) {
        self.about_probe_gen = self.about_probe_gen.wrapping_add(1);
        let req_gen = self.about_probe_gen;
        self.about_probing = true;
        cx.notify();

        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let probe = tokio::task::spawn_blocking(move || {
                let llama = match app.llama_runtime_info() {
                    Some(info) => match info.version {
                        Some(v) => format!("{v} ({})", info.source),
                        None => info.source.to_string(),
                    },
                    None => "Not found".into(),
                };
                let mlx = if mlx::is_supported_platform() {
                    Some(match app.mlx_runtime_status() {
                        MlxRuntimeStatus::Ready {
                            label,
                            version,
                            source,
                            ..
                        } => match version {
                            Some(v) => format!("{label} {v} ({source})"),
                            None => format!("{label} ({source})"),
                        },
                        MlxRuntimeStatus::NotInstalled { .. } => "Automatic on first load".into(),
                        MlxRuntimeStatus::UnsupportedPlatform => "Unavailable".into(),
                    })
                } else {
                    None
                };
                let splash = match app.splash_runtime_status() {
                    SplashRuntimeStatus::Ready { version, source } => Some(match version {
                        Some(v) => format!("{v} ({source})"),
                        None => source,
                    }),
                    _ => None,
                };
                let moeshift = match app.moeshift_runtime_status() {
                    MoeshiftRuntimeStatus::Ready { version, source } => Some(match version {
                        Some(v) => format!("{v} ({source})"),
                        None => source,
                    }),
                    _ => None,
                };
                let basalt = match app.basalt_runtime_status() {
                    BasaltRuntimeStatus::Ready { version, source } => Some(match version {
                        Some(v) => format!("{v} ({source})"),
                        None => source,
                    }),
                    _ => None,
                };
                let entropy = match app.entropy_runtime_status() {
                    EntropyRuntimeStatus::Embedded { version } => format!("v{version} (embedded)"),
                    EntropyRuntimeStatus::UpdatedSidecar {
                        version,
                        embedded_version,
                        source,
                        ..
                    } => format!("v{version} ({source} · embedded v{embedded_version})"),
                };
                let whisper_ane = superviser_speech::resolve_whisper_server().map(|info| {
                    match info.version {
                        Some(v) => format!("{v} ({})", info.source),
                        None => info.source,
                    }
                });
                let kiwix = match superviser_core::knowledge::resolve_kiwix_serve() {
                    Some(info) => match info.version {
                        Some(v) => format!("{v} ({})", info.source),
                        None => info.source.to_string(),
                    },
                    None => "Not found".into(),
                };
                let can_self_replace = app_update::can_self_replace_bundle();
                AboutRuntimeProbe {
                    llama,
                    mlx,
                    splash,
                    moeshift,
                    basalt,
                    whisper_ane,
                    entropy,
                    kiwix,
                    can_self_replace,
                }
            })
            .await;
            if let Ok(p) = probe {
                let _ = tx.send(p);
            }
        });

        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.about_probe_gen != req_gen {
                    return;
                }
                this.about_probing = false;
                this.about_probed = true;
                if let Ok(probe) = res {
                    this.about_runtimes = probe;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn check_app_update_now(&mut self, cx: &mut Context<Self>) {
        let app = self.backend.app.clone();
        self.backend.tokio.spawn(async move {
            let _ = app.check_app_update(true).await;
            app.download_app_update_in_background().await;
        });
        cx.notify();
    }

    pub(super) fn start_app_update_download(&mut self, cx: &mut Context<Self>) {
        let app = self.backend.app.clone();
        self.backend.tokio.spawn(async move {
            if let Err(e) = app.download_and_stage_app_update().await {
                tracing::warn!("app update download/stage failed: {e:#}");
            }
        });
        cx.notify();
    }

    pub(super) fn apply_staged_app_update(&mut self, staged: StagedAppUpdate, cx: &mut Context<Self>) {
        match staged {
            StagedAppUpdate::MacosAppBundle { .. } => {
                if self.about_applying_update {
                    return;
                }
                self.about_applying_update = true;
                cx.notify();
                match app_update::launch_staged_update_and_relaunch(&staged) {
                    Ok(()) => {
                        cx.quit();
                    }
                    Err(e) => {
                        self.about_applying_update = false;
                        self.set_notice(format!("Could not install update: {e:#}"), true, cx);
                    }
                }
            }
            StagedAppUpdate::InstallerFile { path, .. } => {
                open_folder_in_file_manager(&path);
            }
        }
    }

    /// "Version x.y.z": opens its GitHub release page, with a button that copies the version.
    fn render_about_version(&self, p: crate::theme::Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let version = env!("CARGO_PKG_VERSION");
        let label = format!("Version {version}");
        let copied = self.about_version_copied;
        h_flex()
            .items_center()
            .gap_0p5()
            .map(|row| match release_url(REPO_URL, version) {
                Some(url) => row.child(
                    div()
                        .id("about-version-release")
                        .text_xs()
                        .font_family(crate::design::font::MONO)
                        .text_color(p.muted)
                        .cursor_pointer()
                        .hover(|d| d.text_color(p.accent).underline())
                        .tooltip(|w, cx| Tooltip::new("View release on GitHub").build(w, cx))
                        .on_click(move |_, _, _| {
                            if let Err(e) = files::open_url(&url) {
                                tracing::warn!("opening the release page failed: {e:#}");
                            }
                        })
                        .child(label),
                ),
                None => row.child(
                    div()
                        .text_xs()
                        .font_family(crate::design::font::MONO)
                        .text_color(p.muted)
                        .child(label),
                ),
            })
            .child(
                Button::new("about-copy-version")
                    .ghost()
                    .xsmall()
                    .icon(if copied { IconName::Check } else { IconName::Copy })
                    .tooltip("Copy version")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(version.to_string()));
                        this.about_version_copied = true;
                        cx.notify();
                        cx.spawn(async move |weak, cx| {
                            cx.background_executor()
                                .timer(std::time::Duration::from_secs(2))
                                .await;
                            let _ = weak.update(cx, |this, cx| {
                                this.about_version_copied = false;
                                cx.notify();
                            });
                        })
                        .detach();
                    })),
            )
    }

    fn about_system_info_text(&self) -> String {
        let hw = &self.backend.app.hardware;
        let model_hw = self.backend.app.model_hardware();
        let mut lines = vec![
            format!("Agent Superviser v{}", env!("CARGO_PKG_VERSION")),
            format!(
                "Platform: {} / {}",
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
            if let Some(vram) = hw.vram_total {
                format!(
                    "Memory: {} VRAM ({} GPU budget) · {} RAM ({} host budget)",
                    whole_gib(vram),
                    gib(model_hw.model_budget),
                    whole_gib(hw.total_memory),
                    gib(model_hw.ram_budget)
                )
            } else {
                format!(
                    "Memory: {} total ({} model budget)",
                    whole_gib(hw.total_memory),
                    gib(model_hw.model_budget)
                )
            },
            format!("llama.cpp: {}", self.about_runtimes.llama),
        ];
        if let Some(mlx) = &self.about_runtimes.mlx {
            lines.push(format!("MLX: {mlx}"));
        }
        if let Some(splash) = &self.about_runtimes.splash {
            lines.push(format!("Splash: {splash}"));
        }
        if let Some(moeshift) = &self.about_runtimes.moeshift {
            lines.push(format!("MoEShift: {moeshift}"));
        }
        if let Some(basalt) = &self.about_runtimes.basalt {
            lines.push(format!("Basalt: {basalt}"));
        }
        if let Some(whisper_ane) = &self.about_runtimes.whisper_ane {
            lines.push(format!("whisper.cpp (ANE): {whisper_ane}"));
        }
        lines.push(format!("Entropy: {}", self.about_runtimes.entropy));
        lines.push(format!("kiwix-serve: {}", self.about_runtimes.kiwix));
        lines.join("\n")
    }

    fn render_about_updates_card(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let update_state = self.backend.app.app_update_state();
        let update_status = self.backend.app.app_update_status();
        let available = update_state.available_for_current().cloned();
        let (auto_check, include_prereleases) = {
            let s = self.backend.app.settings.lock_or_recover();
            (s.auto_check_app_updates, s.app_update_include_prereleases)
        };
        let is_busy = matches!(
            update_status,
            AppUpdateStatus::Checking
                | AppUpdateStatus::Downloading { .. }
                | AppUpdateStatus::Verifying { .. }
        );
        let status_tag = match &update_status {
            AppUpdateStatus::Checking => Tag::secondary().xsmall().child("Checking…"),
            AppUpdateStatus::Downloading { .. } => Tag::primary().xsmall().child("Downloading"),
            AppUpdateStatus::Verifying { .. } => Tag::primary().xsmall().child("Verifying"),
            AppUpdateStatus::ReadyToInstall(_) => {
                Tag::success().xsmall().child("Ready to install")
            }
            AppUpdateStatus::Error(_) => Tag::danger().xsmall().child("Error"),
            AppUpdateStatus::Idle => {
                if let Some(rel) = &available {
                    Tag::primary()
                        .xsmall()
                        .child(format!("v{} available", rel.version))
                } else if update_state.last_checked_secs > 0 {
                    Tag::success().xsmall().child("Up to date")
                } else {
                    Tag::secondary().xsmall().child("Not checked yet")
                }
            }
        };

        let last_checked_text = if update_state.last_checked_secs > 0 {
            format!(
                "Last checked {}",
                format_event_time(update_state.last_checked_secs as f64)
            )
        } else {
            "Checks daily for signed GitHub releases.".into()
        };

        let error_text = match &update_status {
            AppUpdateStatus::Error(err) => Some(err.clone()),
            AppUpdateStatus::Idle => update_state.last_error.clone(),
            _ => None,
        };

        let can_self_replace = self.about_runtimes.can_self_replace;

        v_flex()
            .w_full()
            .p_4()
            .gap_3()
            .rounded(px(10.0))
            .bg(p.panel)
            .border_1()
            .border_color(if available.is_some() {
                p.accent.opacity(0.45)
            } else {
                p.line
            })
            // Header row
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child("Updates"),
                                    )
                                    .child(status_tag),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .child(last_checked_text),
                            ),
                    )
                    .child(
                        Button::new("about-check-updates")
                            .small()
                            .disabled(is_busy)
                            .icon(IconName::RefreshCw)
                            .label(if matches!(update_status, AppUpdateStatus::Checking) {
                                "Checking…"
                            } else {
                                "Check for updates"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.check_app_update_now(cx);
                            })),
                    ),
            )
            // Error callout if check or download failed
            .when_some(error_text, |card, err| {
                card.child(
                    div()
                        .w_full()
                        .px_2p5()
                        .py_2()
                        .rounded(px(6.0))
                        .bg(p.bad.opacity(0.10))
                        .border_1()
                        .border_color(p.bad.opacity(0.35))
                        .text_xs()
                        .text_color(p.bad)
                        .child(err),
                )
            })
            // Available update details + action controls
            .when_some(available, |card, rel| {
                let notes_preview = short_release_notes_preview(&rel.notes);
                let html_url = rel.html_url.clone();
                let html_url_fallback = rel.html_url.clone();
                let has_installer = rel.has_verified_installer();
                let mut meta_parts = vec![format!("Version {}", rel.version)];
                if let Some(date) = short_published_date(rel.published_at.as_deref()) {
                    meta_parts.push(date);
                }
                if let Some(size) = rel.asset_size {
                    meta_parts.push(crate::format::format_bytes_compact(size));
                }

                card.child(
                    v_flex()
                        .w_full()
                        .p_3()
                        .gap_2p5()
                        .rounded(px(8.0))
                        .bg(p.bg)
                        .border_1()
                        .border_color(p.line)
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.text)
                                                .child(meta_parts.join(" · ")),
                                        )
                                        .when(rel.prerelease, |row| {
                                            row.child(Tag::secondary().xsmall().child("Pre-release"))
                                        }),
                                )
                                .child(
                                    Button::new("about-release-notes")
                                        .ghost()
                                        .xsmall()
                                        .label("Release notes ↗")
                                        .on_click(move |_, _, _| {
                                            if let Err(e) = files::open_url(&html_url) {
                                                tracing::warn!("opening release URL failed: {e:#}");
                                            }
                                        }),
                                ),
                        )
                        .when(!notes_preview.is_empty(), |box_el| {
                            box_el.child(
                                v_flex()
                                    .w_full()
                                    .gap_0p5()
                                    .children(notes_preview.into_iter().map(|line| {
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(p.muted)
                                            .child(line)
                                    })),
                            )
                        })
                        .child(match &update_status {
                            AppUpdateStatus::Downloading { done, total, .. } => {
                                let frac = if *total > 0 {
                                    (*done as f32 / *total as f32).clamp(0.0, 1.0)
                                } else {
                                    0.0
                                };
                                let label = if *total > 0 {
                                    format!(
                                        "Downloading… {:.0}% ({} / {})",
                                        frac * 100.0,
                                        crate::format::format_bytes_compact(*done),
                                        crate::format::format_bytes_compact(*total),
                                    )
                                } else {
                                    format!(
                                        "Downloading… {}",
                                        crate::format::format_bytes_compact(*done),
                                    )
                                };
                                v_flex()
                                    .w_full()
                                    .gap_2()
                                    .child(
                                        div()
                                            .w_full()
                                            .h(px(5.0))
                                            .rounded_full()
                                            .bg(p.line)
                                            .overflow_hidden()
                                            .child(
                                                div()
                                                    .h_full()
                                                    .w(gpui_kit::relative(frac))
                                                    .rounded_full()
                                                    .bg(p.accent),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .justify_between()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child(label),
                                            )
                                            .child(
                                                Button::new("about-cancel-update")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Cancel")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.backend.app.cancel_app_update();
                                                        cx.notify();
                                                    })),
                                            ),
                                    )
                                    .into_any_element()
                            }
                            AppUpdateStatus::Verifying { .. } => h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("Verifying SHA-256 checksum & code signature…"),
                                )
                                .into_any_element(),
                            AppUpdateStatus::ReadyToInstall(staged) => {
                                let staged_for_click = staged.clone();
                                let in_place = staged.can_relaunch_in_place();
                                h_flex()
                                    .w_full()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.good)
                                            .child(if in_place {
                                                format!(
                                                    "v{} is downloaded and verified.",
                                                    staged.version()
                                                )
                                            } else {
                                                format!(
                                                    "v{} installer verified and downloaded.",
                                                    staged.version()
                                                )
                                            }),
                                    )
                                    .child(
                                        Button::new("about-apply-update")
                                            .primary()
                                            .small()
                                            .disabled(in_place && self.about_applying_update)
                                            .icon(if in_place {
                                                IconName::RefreshCw
                                            } else {
                                                IconName::FolderOpen
                                            })
                                            .label(if in_place {
                                                if self.about_applying_update {
                                                    "Restarting…"
                                                } else {
                                                    "Restart to update"
                                                }
                                            } else {
                                                "Open Installer"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.apply_staged_app_update(
                                                    staged_for_click.clone(),
                                                    cx,
                                                );
                                            })),
                                    )
                                    .into_any_element()
                            }
                            _ => h_flex()
                                .w_full()
                                .justify_end()
                                .items_center()
                                .gap_2()
                                .child(if has_installer {
                                    Button::new("about-download-update")
                                        .primary()
                                        .small()
                                        .disabled(is_busy)
                                        .icon(IconName::Download)
                                        .label(if can_self_replace {
                                            "Download & Install"
                                        } else {
                                            "Download Installer"
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.start_app_update_download(cx);
                                        }))
                                        .into_any_element()
                                } else {
                                    Button::new("about-open-release")
                                        .primary()
                                        .small()
                                        .label("Open release page ↗")
                                        .on_click(move |_, _, _| {
                                            if let Err(e) = files::open_url(&html_url_fallback) {
                                                tracing::warn!("opening release URL failed: {e:#}");
                                            }
                                        })
                                        .into_any_element()
                                })
                                .into_any_element(),
                        }),
                )
            })
            // Preferences footer
            .child(
                h_flex()
                    .w_full()
                    .pt_2()
                    .border_t_1()
                    .border_color(p.line.opacity(0.6))
                    .gap_4()
                    .flex_wrap()
                    .items_center()
                    .child(
                        Checkbox::new("about-auto-check-updates")
                            .label("Check for and download updates automatically")
                            .checked(auto_check)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                if let Err(e) =
                                    this.backend.app.set_auto_check_app_updates(*checked)
                                {
                                    this.set_notice(format!("{e:#}"), true, cx);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Checkbox::new("about-include-prereleases")
                            .label("Include pre-releases")
                            .checked(include_prereleases)
                            .disabled(is_busy)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                if let Err(e) = this
                                    .backend
                                    .app
                                    .set_app_update_include_prereleases(*checked)
                                {
                                    this.set_notice(format!("{e:#}"), true, cx);
                                } else {
                                    this.check_app_update_now(cx);
                                }
                                cx.notify();
                            })),
                    ),
            )
    }

    pub(super) fn render_about_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let hw = &self.backend.app.hardware;
        let model_hw = self.backend.app.model_hardware();
        let arch_label = if cfg!(target_os = "macos") && cfg!(target_arch = "aarch64") {
            "Apple Silicon"
        } else {
            std::env::consts::ARCH
        };
        let hw_summary = if let Some(vram) = hw.vram_total {
            format!(
                "{arch_label} · {} VRAM + {} RAM",
                whole_gib(vram),
                whole_gib(hw.total_memory),
            )
        } else {
            format!(
                "{arch_label} · {} RAM ({} budget)",
                whole_gib(hw.total_memory),
                gib(model_hw.model_budget)
            )
        };
        let copied = self.copied_field.as_deref() == Some("about-info");

        let info_row = |label: &'static str, value: String| {
            h_flex()
                .w_full()
                .justify_between()
                .items_center()
                .gap_3()
                .child(div().flex_shrink_0().text_xs().text_color(p.muted).child(label))
                .child(
                    div()
                        .min_w_0()
                        .text_xs()
                        .font_family(crate::design::font::MONO)
                        .text_color(p.text)
                        .truncate()
                        .child(value),
                )
        };

        v_flex()
            .w_full()
            .max_w(px(560.0))
            .mx_auto()
            .py_4()
            .gap_5()
            .items_center()
            // Identity hero
            .child(
                v_flex()
                    .w_full()
                    .items_center()
                    .gap_2p5()
                    .child(
                        div()
                            .size(px(68.0))
                            .rounded(px(16.0))
                            .overflow_hidden()
                            .shadow(crate::design::shadow::frame_lifted(is_dark))
                            .child(
                                img(app_icon_image())
                                    .size(px(68.0))
                                    .object_fit(ObjectFit::Contain),
                            ),
                    )
                    .child(
                        v_flex()
                            .items_center()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Agent Superviser"),
                            )
                            .child(self.render_about_version(p, cx)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .text_center()
                            .child("Local AI coding agent & guarded OpenAI/Anthropic API server."),
                    ),
            )
            // Automatic app updates card
            .child(self.render_about_updates_card(p, cx))
            // Diagnostics card
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_2()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .pb_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.muted)
                                    .child("System & runtimes"),
                            )
                            .child(
                                Button::new("about-refresh-probe")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::RefreshCw)
                                    .tooltip("Re-check local runtimes")
                                    .disabled(self.about_probing)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_about_probe(cx);
                                    })),
                            ),
                    )
                    .child(info_row("Hardware", hw_summary))
                    .child(info_row("llama.cpp", self.about_runtimes.llama.clone()))
                    .when_some(self.about_runtimes.mlx.clone(), |card, mlx| {
                        card.child(info_row("MLX", mlx))
                    })
                    .when_some(self.about_runtimes.splash.clone(), |card, splash| {
                        card.child(info_row("Splash", splash))
                    })
                    .when_some(self.about_runtimes.moeshift.clone(), |card, moeshift| {
                        card.child(info_row("MoEShift", moeshift))
                    })
                    .when_some(self.about_runtimes.basalt.clone(), |card, basalt| {
                        card.child(info_row("Basalt", basalt))
                    })
                    .when_some(
                        self.about_runtimes.whisper_ane.clone(),
                        |card, whisper_ane| card.child(info_row("whisper.cpp (ANE)", whisper_ane)),
                    )
                    .child(info_row("Entropy", self.about_runtimes.entropy.clone()))
                    .child(info_row("Offline docs", self.about_runtimes.kiwix.clone())),
            )
            // Credits & quick actions
            .child(
                v_flex()
                    .w_full()
                    .items_center()
                    .gap_3()
                    .child(
                        v_flex()
                            .items_center()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .text_center()
                                    .child("Built with Entropy, llama.cpp, whisper.cpp, MLX, MoEShift, kiwix-tools, and safeagents."),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .child(format!("Licensed under {}.", env!("CARGO_PKG_LICENSE"))),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("about-copy-info")
                                    .small()
                                    .disabled(self.about_probing)
                                    .icon(if copied {
                                        IconName::Check
                                    } else {
                                        IconName::Copy
                                    })
                                    .label(if self.about_probing {
                                        "Checking…"
                                    } else if copied {
                                        "Copied"
                                    } else {
                                        "Copy info"
                                    })
                                    .tooltip(
                                        "Copy app version and runtime diagnostics to clipboard",
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let info = this.about_system_info_text();
                                        this.copy_text("about-info", info, cx);
                                    })),
                            )
                            .child(
                                Button::new("about-open-logs")
                                    .ghost()
                                    .small()
                                    .icon(IconName::FileText)
                                    .label("View logs")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.set_tab(SettingsTab::Logs, window, cx);
                                    })),
                            )
                            .child(
                                Button::new("about-open-github")
                                    .ghost()
                                    .small()
                                    .label("GitHub ↗")
                                    .on_click(|_, _, _| {
                                        if let Err(e) = files::open_url(REPO_URL) {
                                            tracing::warn!("opening repository URL failed: {e:#}");
                                        }
                                    }),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::release_url;

    #[test]
    fn version_links_to_its_release_page() {
        let repo = "https://github.com/aagedal/Aagedal_Agent_Superviser";
        assert_eq!(
            release_url(repo, "1.3.0").as_deref(),
            Some("https://github.com/aagedal/Aagedal_Agent_Superviser/releases/tag/v1.3.0")
        );
        assert_eq!(
            release_url(&format!("{repo}/"), "v1.4.2").as_deref(),
            Some("https://github.com/aagedal/Aagedal_Agent_Superviser/releases/tag/v1.4.2")
        );
        // Builds without a published release page of their own.
        assert_eq!(release_url(repo, "0.0.0"), None);
        assert_eq!(release_url(repo, "1.4.0-dev"), None);
        assert_eq!(release_url(repo, ""), None);
        assert_eq!(release_url(repo, "1..0"), None);
    }
}
