//! Native About window showing app identity, version, live local runtime diagnostics,
//! open-source credits, and quick links (GitHub, Logs, Copy system info).

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::theme::{ActiveTheme, ThemeMode};
use gpui_kit::component::{Disableable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, ClipboardItem, Context, FocusHandle, Focusable, Image, ImageFormat, InteractiveElement,
    IntoElement, ObjectFit, ParentElement, Render, Styled, StyledImage, Window, div, img, px,
};
use superviser_backend::files;
use superviser_core::basalt::BasaltRuntimeStatus;
use superviser_core::entropy_runtime::EntropyRuntimeStatus;
use superviser_core::mlx::{self, MlxRuntimeStatus};
use superviser_core::moeshift::MoeshiftRuntimeStatus;
use superviser_core::splash::SplashRuntimeStatus;

use crate::Dismiss;
use crate::backend::Backend;
use crate::theme::{gib, palette, whole_gib};
use crate::windows::open_logs_folder;

const REPO_URL: &str = env!("CARGO_PKG_REPOSITORY");

#[derive(Clone)]
struct RuntimeProbe {
    llama: String,
    mlx: Option<String>,
    splash: Option<String>,
    moeshift: Option<String>,
    basalt: Option<String>,
    whisper_ane: Option<String>,
    entropy: String,
    kiwix: String,
}

impl Default for RuntimeProbe {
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
        }
    }
}

pub struct AboutWindow {
    backend: Arc<Backend>,
    focus_handle: FocusHandle,
    app_icon: Arc<Image>,
    runtimes: RuntimeProbe,
    probing: bool,
    copied_info: bool,
    copied_info_gen: u64,
}

impl Focusable for AboutWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl AboutWindow {
    pub fn new(backend: Arc<Backend>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        let app_icon = Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../icons/128x128.png").to_vec(),
        ));

        let app = backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        backend.tokio.spawn(async move {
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
                RuntimeProbe {
                    llama,
                    mlx,
                    splash,
                    moeshift,
                    basalt,
                    whisper_ane,
                    entropy,
                    kiwix,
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
                this.probing = false;
                if let Ok(probe) = res {
                    this.runtimes = probe;
                }
                cx.notify();
            });
        })
        .detach();

        Self {
            backend,
            focus_handle,
            app_icon,
            runtimes: RuntimeProbe::default(),
            probing: true,
            copied_info: false,
            copied_info_gen: 0,
        }
    }

    fn system_info_text(&self) -> String {
        let hw = &self.backend.app.hardware;
        let model_hw = self.backend.app.model_hardware();
        let mut lines = vec![
            format!("Agent Superviser v{}", env!("CARGO_PKG_VERSION")),
            format!("Platform: {} / {}", std::env::consts::OS, std::env::consts::ARCH),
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
            format!("llama.cpp: {}", self.runtimes.llama),
        ];
        if let Some(mlx) = &self.runtimes.mlx {
            lines.push(format!("MLX: {mlx}"));
        }
        if let Some(splash) = &self.runtimes.splash {
            lines.push(format!("Splash: {splash}"));
        }
        if let Some(moeshift) = &self.runtimes.moeshift {
            lines.push(format!("MoEShift: {moeshift}"));
        }
        if let Some(basalt) = &self.runtimes.basalt {
            lines.push(format!("Basalt: {basalt}"));
        }
        if let Some(whisper_ane) = &self.runtimes.whisper_ane {
            lines.push(format!("whisper.cpp (ANE): {whisper_ane}"));
        }
        lines.push(format!("Entropy: {}", self.runtimes.entropy));
        lines.push(format!("kiwix-serve: {}", self.runtimes.kiwix));
        lines.join("\n")
    }
}

impl Render for AboutWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
        let copied = self.copied_info;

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

        div()
            .size_full()
            .bg(p.bg)
            .text_color(p.text)
            .track_focus(&self.focus_handle)
            .key_context("AboutWindow")
            .on_action(cx.listener(|_, _: &Dismiss, window, _| {
                window.remove_window();
            }))
            .child(
                div()
                    .id("about-body")
                    .size_full()
                    .overflow_y_scrollbar()
                    .child(
                        v_flex()
                            .w_full()
                            .min_h_full()
                            .p_6()
                            .gap_4()
                            .items_center()
                            .justify_between()
            // Identity hero
            .child(
                v_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .size(px(68.0))
                            .rounded(px(16.0))
                            .overflow_hidden()
                            .shadow(crate::design::shadow::frame_lifted(is_dark))
                            .child(
                                img(self.app_icon.clone())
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
                            .child(
                                div()
                                    .text_xs()
                                    .font_family(crate::design::font::MONO)
                                    .text_color(p.muted)
                                    .child(format!("Version {}", env!("CARGO_PKG_VERSION"))),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .text_center()
                            .child("Local AI coding agent & guarded OpenAI/Anthropic API server."),
                    ),
            )
            // Compact diagnostics card
            .child(
                v_flex()
                    .w_full()
                    .p_3()
                    .gap_1p5()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(info_row("Hardware", hw_summary))
                    .child(info_row("llama.cpp", self.runtimes.llama.clone()))
                    .when_some(self.runtimes.mlx.clone(), |card, mlx| {
                        card.child(info_row("MLX", mlx))
                    })
                    .when_some(self.runtimes.splash.clone(), |card, splash| {
                        card.child(info_row("Splash", splash))
                    })
                    .when_some(self.runtimes.moeshift.clone(), |card, moeshift| {
                        card.child(info_row("MoEShift", moeshift))
                    })
                    .when_some(self.runtimes.basalt.clone(), |card, basalt| {
                        card.child(info_row("Basalt", basalt))
                    })
                    .when_some(self.runtimes.whisper_ane.clone(), |card, whisper_ane| {
                        card.child(info_row("whisper.cpp (ANE)", whisper_ane))
                    })
                    .child(info_row("Entropy", self.runtimes.entropy.clone()))
                    .child(info_row("Offline docs", self.runtimes.kiwix.clone())),
            )
            // Credits & quick actions
            .child(
                v_flex()
                    .w_full()
                    .items_center()
                    .gap_2p5()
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
                                    .disabled(self.probing)
                                    .icon(if copied {
                                        IconName::Check
                                    } else {
                                        IconName::Copy
                                    })
                                    .label(if self.probing {
                                        "Checking…"
                                    } else if copied {
                                        "Copied"
                                    } else {
                                        "Copy info"
                                    })
                                    .tooltip("Copy app version and runtime diagnostics to clipboard")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let info = this.system_info_text();
                                        cx.write_to_clipboard(ClipboardItem::new_string(info));
                                        this.copied_info = true;
                                        this.copied_info_gen =
                                            this.copied_info_gen.wrapping_add(1);
                                        let copy_gen = this.copied_info_gen;
                                        cx.notify();
                                        cx.spawn(async move |this, cx| {
                                            cx.background_executor()
                                                .timer(std::time::Duration::from_secs(2))
                                                .await;
                                            let _ = this.update(cx, |this, cx| {
                                                if this.copied_info
                                                    && this.copied_info_gen == copy_gen
                                                {
                                                    this.copied_info = false;
                                                    cx.notify();
                                                }
                                            });
                                        })
                                        .detach();
                                    })),
                            )
                            .child(
                                Button::new("about-open-logs")
                                    .ghost()
                                    .small()
                                    .icon(IconName::FolderOpen)
                                    .label("Logs")
                                    .on_click(|_, _, cx| {
                                        open_logs_folder(cx);
                                    }),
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
            ),
                    ),
            )
    }
}
