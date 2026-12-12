//! Native GPUI full-screen Presentation Mode for Agent Superviser.
//!
//! Renders structured [`PresentationDeck`] slides (`presentations/*.deck.json`) directly in Metal
//! via GPUI, reusing `visuals::render_visual_card` for native KPI cards, charts (Bar, HBar, Line,
//! Area, Pie, Donut), and rich tables—plus live theme switching, speaker notes, keyboard
//! navigation (`←`/`→`/`Space`/`F`/`N`/`Esc`), and one-click 16:9 vector PDF export.

use std::path::PathBuf;

use superviser_backend::export_project_presentation_pdf;
use superviser_docs::{
    DeckChartKind, DeckTableCell, DeckTheme, PresentationDeck, SlideLayout, SlideSpec, load_deck,
    save_deck,
};

use super::*;
use crate::theme::Palette;

/// Active state when Presentation Mode is open over the chat window.
#[derive(Clone)]
pub(super) struct ActivePresentation {
    pub path: PathBuf,
    pub project_root: PathBuf,
    pub deck: PresentationDeck,
    pub slide_idx: usize,
    pub show_notes: bool,
    pub entered_fullscreen: bool,
    pub status_msg: Option<String>,
}

/// Opens any local file (PDF, DOCX, PPTX, XLSX, etc.) in the OS default viewer without blocking
/// the GPUI foreground thread.
pub(super) fn open_path_in_os(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let res = std::process::Command::new("open").arg(path).spawn();
    #[cfg(target_os = "linux")]
    let res = std::process::Command::new("xdg-open").arg(path).spawn();
    #[cfg(target_os = "windows")]
    let res = std::process::Command::new("cmd")
        .args(["/C", "start", ""])
        .arg(path)
        .spawn();

    match res {
        Ok(mut child) => {
            let _ = std::thread::Builder::new()
                .name("superviser-os-open-reaper".into())
                .spawn(move || {
                    let _ = child.wait();
                });
            Ok(())
        }
        Err(e) => Err(format!("Could not launch OS viewer: {e}")),
    }
}

impl ChatWindow {
    /// Loads a `.deck.json` presentation file off the UI thread and opens it in full-window GPUI
    /// Presentation Mode.
    pub(super) fn open_presentation_deck(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let origin_project = self.selected_project.clone();
        let project_root = self
            .active_project()
            .map(|p| p.main().to_path_buf())
            .or_else(|| path.parent().and_then(|p| p.parent()).map(PathBuf::from))
            .unwrap_or_default();
        self.presentation_load_gen = self.presentation_load_gen.wrapping_add(1);
        let req_gen = self.presentation_load_gen;
        let path_bg = path.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = load_deck(&path_bg).map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.presentation_load_gen != req_gen || this.selected_project != origin_project {
                    return;
                }
                match result {
                    Ok(deck) => {
                        this.active_presentation = Some(ActivePresentation {
                            path,
                            project_root,
                            deck,
                            slide_idx: 0,
                            show_notes: false,
                            entered_fullscreen: false,
                            status_msg: None,
                        });
                        this.desk_error = None;
                        this.focus_handle.focus(window, cx);
                    }
                    Err(e) => {
                        this.desk_error = Some(format!("Could not open presentation: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Toggles OS full-screen while Presentation Mode is open and tracks whether Presentation Mode
    /// itself initiated full-screen so closing restores the user's prior window state.
    pub(super) fn toggle_presentation_fullscreen(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_fullscreen = window.is_fullscreen();
        window.toggle_fullscreen();
        if let Some(pres) = self.active_presentation.as_mut() {
            pres.entered_fullscreen = !was_fullscreen;
        }
        cx.notify();
    }

    /// Exits Presentation Mode (only leaving OS full-screen if Presentation Mode entered it).
    pub(super) fn close_presentation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let should_exit_fullscreen = self
            .active_presentation
            .as_ref()
            .is_some_and(|p| p.entered_fullscreen);
        if should_exit_fullscreen && window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        self.active_presentation = None;
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Steps forward or backward by `delta` slides while Presentation Mode is open.
    pub(super) fn presentation_step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(pres) = self.active_presentation.as_mut() else {
            return;
        };
        let total = pres.deck.slides.len();
        if total == 0 {
            return;
        }
        let next = (pres.slide_idx as isize + delta).clamp(0, (total - 1) as isize) as usize;
        if next != pres.slide_idx {
            pres.slide_idx = next;
            pres.status_msg = None;
            cx.notify();
        }
    }

    /// Jumps directly to 0-based slide `idx`.
    pub(super) fn presentation_jump(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(pres) = self.active_presentation.as_mut() else {
            return;
        };
        if idx < pres.deck.slides.len() {
            pres.slide_idx = idx;
            pres.status_msg = None;
            cx.notify();
        }
    }

    /// Switches the active presentation's visual theme live and persists it to `.deck.json`.
    pub(super) fn set_presentation_theme(&mut self, theme: DeckTheme, cx: &mut Context<Self>) {
        let Some(pres) = self.active_presentation.as_mut() else {
            return;
        };
        if pres.deck.theme == theme {
            return;
        }
        let prev_theme = pres.deck.theme;
        pres.deck.theme = theme;
        let path = pres.path.clone();
        let deck = pres.deck.clone();
        pres.status_msg = Some(format!("Theme set to {}", theme.label()));
        cx.notify();

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let _ = tx.send(save_deck(&path, &deck).map_err(|e| format!("{e:#}")));
        });
        let target_path = self
            .active_presentation
            .as_ref()
            .map(|p| p.path.clone())
            .unwrap_or_default();
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    match res {
                        Ok(()) => {
                            this.refresh_desk_files(cx);
                        }
                        Err(e) => {
                            if let Some(pres) = this.active_presentation.as_mut()
                                && pres.path == target_path
                                && pres.deck.theme == theme
                            {
                                pres.deck.theme = prev_theme;
                                pres.status_msg = Some(format!("Could not save theme: {e}"));
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Exports the active presentation to a 16:9 vector PDF off the UI thread and opens it in the OS PDF viewer.
    pub(super) fn export_active_presentation_pdf(&mut self, cx: &mut Context<Self>) {
        let Some((root, deck_path)) = self
            .active_presentation
            .as_ref()
            .map(|p| (p.project_root.clone(), p.path.clone()))
        else {
            return;
        };
        if let Some(pres) = self.active_presentation.as_mut() {
            pres.status_msg = Some("Exporting PDF…".to_string());
        }
        cx.notify();

        let target_path = deck_path.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res =
                export_project_presentation_pdf(&root, &deck_path).map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("PDF export cancelled.".to_string()));
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(pdf_path) => {
                        let fname = pdf_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("presentation.pdf")
                            .to_string();
                        let open_err = open_path_in_os(&pdf_path).err();
                        if let Some(pres) = this.active_presentation.as_mut()
                            && pres.path == target_path
                        {
                            pres.status_msg = Some(match open_err {
                                Some(err) => format!("Exported presentations/{fname} ({err})"),
                                None => format!("Exported presentations/{fname}"),
                            });
                        }
                        this.refresh_desk_files(cx);
                    }
                    Err(e) => {
                        if let Some(pres) = this.active_presentation.as_mut()
                            && pres.path == target_path
                        {
                            pres.status_msg = Some(format!("PDF export failed: {e}"));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Renders the full-window / full-screen native GPUI Presentation Mode overlay.
    pub(super) fn render_presentation_overlay(
        &self,
        pres: &ActivePresentation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let total = pres.deck.slides.len();
        if total == 0 {
            return v_flex()
                .id("presentation-mode-overlay")
                .absolute()
                .inset_0()
                .w_full()
                .h_full()
                .items_center()
                .justify_center()
                .bg(rgb(0x090a0a))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        this.focus_handle.focus(window, cx);
                        cx.stop_propagation();
                    }),
                )
                .gap_3()
                .child(div().text_sm().text_color(rgb(0xe5e7eb)).child("Empty presentation deck."))
                .child(
                    Button::new("pres-empty-close")
                        .xsmall()
                        .ghost()
                        .icon(IconName::Close)
                        .label("Close (Esc)")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_presentation(window, cx);
                        })),
                );
        }
        let idx = pres.slide_idx.min(total - 1);
        let fallback = SlideSpec::default();
        let slide = pres.deck.slides.get(idx).unwrap_or(&fallback);
        let (sp, is_dark) = slide_palette(pres.deck.theme);
        let is_fullscreen = window.is_fullscreen();
        let has_notes = slide
            .speaker_notes
            .as_deref()
            .is_some_and(|n| !n.trim().is_empty());

        // Backdrop darker than slide canvas for crisp 16:9 theatre framing.
        let backdrop: Hsla = if is_dark {
            rgb(0x090a0a).into()
        } else {
            rgb(0xe5e7eb).into()
        };

        let mut theme_pills = h_flex().gap_1().items_center();
        for t in [
            DeckTheme::Dark,
            DeckTheme::Light,
            DeckTheme::Slate,
            DeckTheme::Forest,
        ] {
            let active = pres.deck.theme == t;
            theme_pills = theme_pills.child(
                div()
                    .id(SharedString::from(format!("pres-theme-{t:?}")))
                    .cursor_pointer()
                    .px_2()
                    .py(px(3.0))
                    .rounded(px(6.0))
                    .bg(if active {
                        sp.accent.opacity(0.22)
                    } else {
                        sp.panel
                    })
                    .border_1()
                    .border_color(if active {
                        sp.accent.opacity(0.6)
                    } else {
                        sp.line
                    })
                    .text_size(px(10.5))
                    .font_weight(if active {
                        gpui_kit::FontWeight::SEMIBOLD
                    } else {
                        gpui_kit::FontWeight::NORMAL
                    })
                    .text_color(if active { sp.accent } else { sp.muted })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_presentation_theme(t, cx);
                    }))
                    .child(t.label()),
            );
        }

        // Top control bar
        let top_bar = h_flex()
            .w_full()
            .px_5()
            .py_2p5()
            .justify_between()
            .items_center()
            .gap_3()
            .bg(sp.panel.opacity(0.94))
            .border_b_1()
            .border_color(sp.line)
            .child(
                h_flex()
                    .min_w_0()
                    .gap_2p5()
                    .items_center()
                    .child(
                        Icon::new(IconName::Presentation)
                            .size(px(15.0))
                            .flex_shrink_0()
                            .text_color(sp.accent),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(sp.text)
                            .truncate()
                            .child(pres.deck.title.clone()),
                    )
                    .child(
                        div()
                            .px_2()
                            .py(px(2.0))
                            .rounded_full()
                            .bg(sp.surface_subtle)
                            .border_1()
                            .border_color(sp.line)
                            .text_xs()
                            .font_family("Menlo")
                            .text_color(sp.muted)
                            .flex_shrink_0()
                            .child(format!("{} / {}", idx + 1, total)),
                    )
                    .when_some(pres.status_msg.clone(), |row, msg| {
                        row.child(
                            div()
                                .text_xs()
                                .text_color(sp.accent)
                                .truncate()
                                .child(msg),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_shrink_0()
                    .child(theme_pills)
                    .child(
                        Button::new("pres-toggle-notes")
                            .xsmall()
                            .selected(pres.show_notes)
                            .icon(IconName::BookOpen)
                            .label(if has_notes { "Notes •" } else { "Notes" })
                            .tooltip("Toggle speaker notes (N)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(p) = this.active_presentation.as_mut() {
                                    p.show_notes = !p.show_notes;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("pres-export-pdf")
                            .xsmall()
                            .icon(IconName::Download)
                            .label("Export PDF")
                            .tooltip("Export crisp 16:9 vector PDF and open")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.export_active_presentation_pdf(cx);
                            })),
                    )
                    .child(
                        Button::new("pres-fullscreen")
                            .xsmall()
                            .icon(if is_fullscreen {
                                IconName::Minimize
                            } else {
                                IconName::Maximize
                            })
                            .label(if is_fullscreen { "Windowed" } else { "Full screen" })
                            .tooltip("Toggle full screen (F)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_presentation_fullscreen(window, cx);
                            })),
                    )
                    .child(
                        Button::new("pres-close")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Close)
                            .label("Esc")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_presentation(window, cx);
                            })),
                    ),
            );

        // Slide canvas (responsive 16:9 card centered inside the stage)
        let slide_body = render_slide_body(&pres.deck, slide, idx, sp, is_dark);

        let slide_footer = h_flex()
            .w_full()
            .px_8()
            .py_3()
            .justify_between()
            .items_center()
            .gap_4()
            .border_t_1()
            .border_color(sp.line.opacity(0.6))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(sp.muted)
                    .truncate()
                    .child(if !slide.citations.is_empty() {
                        format!("Sources: {}", slide.citations.join("  ·  "))
                    } else if slide.layout != SlideLayout::Title {
                        pres.deck.title.clone()
                    } else {
                        String::new()
                    }),
            )
            .child(
                div()
                    .text_xs()
                    .font_family("Menlo")
                    .text_color(sp.muted)
                    .flex_shrink_0()
                    .child(format!("{} / {}", idx + 1, total)),
            );

        let slide_card = v_flex()
            .w_full()
            .max_w(px(1140.0))
            .flex_1()
            .min_h(px(420.0))
            .max_h(px(680.0))
            .rounded(px(16.0))
            .bg(sp.bg)
            .border_1()
            .border_color(sp.line)
            .shadow(crate::design::shadow::frame_lifted(is_dark))
            .overflow_hidden()
            // Top accent stripe
            .child(div().w_full().h(px(4.0)).flex_shrink_0().bg(sp.accent))
            .child(
                div()
                    .id(("pres-slide-scroll", idx))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(slide_body),
            )
            .child(slide_footer);

        // Bottom navigation + optional speaker notes bar
        let mut dots = h_flex().gap_1p5().items_center().flex_wrap().justify_center();
        for i in 0..total {
            let active = i == idx;
            dots = dots.child(
                div()
                    .id(("pres-dot", i))
                    .cursor_pointer()
                    .h(px(8.0))
                    .w(if active { px(24.0) } else { px(8.0) })
                    .rounded_full()
                    .bg(if active { sp.accent } else { sp.line })
                    .hover(move |d| d.bg(sp.accent.opacity(0.75)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.presentation_jump(i, cx);
                    })),
            );
        }

        let nav_bar = h_flex()
            .w_full()
            .px_6()
            .py_3()
            .justify_between()
            .items_center()
            .gap_4()
            .bg(sp.panel.opacity(0.94))
            .border_t_1()
            .border_color(sp.line)
            .child(
                Button::new("pres-prev")
                    .small()
                    .disabled(idx == 0)
                    .icon(IconName::ChevronLeft)
                    .label("Previous")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.presentation_step(-1, cx);
                    })),
            )
            .child(dots)
            .child(
                Button::new("pres-next")
                    .small()
                    .primary()
                    .disabled(idx + 1 >= total)
                    .icon(IconName::ChevronRight)
                    .label("Next")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.presentation_step(1, cx);
                    })),
            );

        let mut overlay = v_flex()
            .id("presentation-mode-overlay")
            .absolute()
            .inset_0()
            .w_full()
            .h_full()
            .bg(backdrop)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.focus_handle.focus(window, cx);
                    cx.stop_propagation();
                }),
            )
            .child(top_bar)
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .px_8()
                    .py_6()
                    .items_center()
                    .justify_center()
                    .child(slide_card),
            );

        if pres.show_notes {
            let notes_text = slide
                .speaker_notes
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("No speaker notes on this slide.");
            overlay = overlay.child(
                v_flex()
                    .w_full()
                    .px_8()
                    .py_3()
                    .gap_1()
                    .bg(sp.surface_subtle)
                    .border_t_1()
                    .border_color(sp.line)
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(sp.accent)
                            .child("SPEAKER NOTES"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(sp.text.opacity(0.92))
                            .child(notes_text.to_string()),
                    ),
            );
        }

        overlay.child(nav_bar)
    }
}

fn render_slide_body(
    deck: &PresentationDeck,
    slide: &SlideSpec,
    slide_idx: usize,
    sp: Palette,
    is_dark: bool,
) -> Div {
    let mut wrap = v_flex().w_full().min_h_full().px_10().py_8().gap_5();

    match slide.layout {
        SlideLayout::Title => {
            let title_text = if slide.title.is_empty() {
                deck.title.clone()
            } else {
                slide.title.clone()
            };
            let sub = slide.subtitle.clone().or_else(|| deck.subtitle.clone());
            let mut meta_parts = Vec::new();
            if let Some(a) = &deck.author {
                meta_parts.push(a.clone());
            }
            if let Some(d) = &deck.date {
                meta_parts.push(d.clone());
            }
            wrap = wrap
                .justify_center()
                .pt_12()
                .when_some(slide.kicker.clone(), |col, k| {
                    col.child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(sp.accent)
                            .child(k.to_uppercase()),
                    )
                })
                .child(
                    div()
                        .text_size(px(42.0))
                        .line_height(px(50.0))
                        .font_weight(gpui_kit::FontWeight::BOLD)
                        .text_color(sp.text)
                        .child(title_text),
                )
                .when_some(sub, |col, s| {
                    col.child(
                        div()
                            .max_w(px(780.0))
                            .text_size(px(20.0))
                            .line_height(px(28.0))
                            .text_color(sp.muted)
                            .child(s),
                    )
                })
                .child(div().w(px(76.0)).h(px(4.0)).rounded_full().bg(sp.accent))
                .when(!meta_parts.is_empty(), |col| {
                    col.child(
                        div()
                            .pt_2()
                            .text_sm()
                            .text_color(sp.muted)
                            .child(meta_parts.join("  ·  ")),
                    )
                });
        }
        SlideLayout::Section => {
            wrap = wrap.justify_center().pt_12().child(
                h_flex()
                    .gap_5()
                    .items_stretch()
                    .child(div().w(px(5.0)).rounded_full().bg(sp.accent))
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_2()
                            .when_some(slide.kicker.clone(), |col, k| {
                                col.child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(sp.accent)
                                        .child(k.to_uppercase()),
                                )
                            })
                            .child(
                                div()
                                    .text_size(px(36.0))
                                    .line_height(px(44.0))
                                    .font_weight(gpui_kit::FontWeight::BOLD)
                                    .text_color(sp.text)
                                    .child(slide.title.clone()),
                            )
                            .when_some(slide.subtitle.clone(), |col, s| {
                                col.child(
                                    div()
                                        .max_w(px(720.0))
                                        .text_size(px(18.0))
                                        .line_height(px(26.0))
                                        .text_color(sp.muted)
                                        .child(s),
                                )
                            }),
                    ),
            );
        }
        SlideLayout::Quote => {
            let quote = slide
                .quote
                .clone()
                .or_else(|| slide.subtitle.clone())
                .unwrap_or_else(|| slide.title.clone());
            wrap = wrap
                .child(render_slide_header_gpui(slide, sp))
                .child(
                    v_flex()
                        .mt_4()
                        .p_8()
                        .gap_4()
                        .rounded(px(12.0))
                        .bg(sp.surface_subtle)
                        .border_1()
                        .border_color(sp.line)
                        .border_l_4()
                        .border_color(sp.accent)
                        .child(
                            div()
                                .text_size(px(26.0))
                                .line_height(px(36.0))
                                .text_color(sp.text)
                                .child(format!("“{quote}”")),
                        )
                        .when_some(slide.quote_author.clone(), |col, author| {
                            col.child(
                                div()
                                    .text_base()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(sp.accent)
                                    .child(format!("— {author}")),
                            )
                        }),
                );
        }
        SlideLayout::TwoColumn => {
            let left_items = if !slide.left_bullets.is_empty() {
                &slide.left_bullets
            } else {
                &slide.bullets
            };
            let right_has_visual = !slide.charts.is_empty() || slide.table.is_some();

            let left_card = v_flex()
                .flex_1()
                .min_w_0()
                .p_5()
                .gap_3()
                .rounded(px(12.0))
                .bg(sp.surface_subtle)
                .border_1()
                .border_color(sp.line)
                .when_some(slide.left_title.clone(), |col, t| {
                    col.child(
                        div()
                            .text_base()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(sp.accent)
                            .child(t),
                    )
                })
                .child(render_slide_bullets_gpui(left_items, 16.0, sp));

            let right_card = v_flex()
                .flex_1()
                .min_w_0()
                .p_5()
                .gap_3()
                .rounded(px(12.0))
                .bg(sp.surface_subtle)
                .border_1()
                .border_color(sp.line)
                .when(right_has_visual, |col| {
                    let vspec = slide_to_visual_spec(slide);
                    col.child(visuals::render_visual_card(
                        90_000 + slide_idx as u64,
                        String::new(),
                        &vspec,
                        sp,
                        is_dark,
                    ))
                })
                .when(!right_has_visual, |col| {
                    col.when_some(slide.right_title.clone(), |c, t| {
                        c.child(
                            div()
                                .text_base()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(sp.accent)
                                .child(t),
                        )
                    })
                    .child(render_slide_bullets_gpui(&slide.right_bullets, 16.0, sp))
                });

            wrap = wrap
                .child(render_slide_header_gpui(slide, sp))
                .child(h_flex().w_full().gap_5().items_stretch().child(left_card).child(right_card))
                .when_some(slide.callout.clone(), |col, callout| {
                    col.child(render_slide_callout_gpui(&callout, sp))
                });
        }
        SlideLayout::Visual => {
            let vspec = slide_to_visual_spec(slide);
            let has_visual =
                !vspec.kpis.is_empty() || !vspec.charts.is_empty() || !vspec.tables.is_empty();
            wrap = wrap
                .child(render_slide_header_gpui(slide, sp))
                .when(has_visual, |col| {
                    col.child(visuals::render_visual_card(
                        90_000 + slide_idx as u64,
                        String::new(),
                        &vspec,
                        sp,
                        is_dark,
                    ))
                })
                .when(!slide.bullets.is_empty(), |col| {
                    col.child(render_slide_bullets_gpui(&slide.bullets, 15.0, sp))
                })
                .when_some(slide.callout.clone(), |col, callout| {
                    col.child(render_slide_callout_gpui(&callout, sp))
                });
        }
        SlideLayout::Bullets => {
            let has_kpis = !slide.kpis.is_empty();
            wrap = wrap
                .child(render_slide_header_gpui(slide, sp))
                .when(has_kpis, |col| {
                    let vspec = visuals::VisualSpec {
                        title: None,
                        subtitle: None,
                        kpis: convert_kpis(&slide.kpis),
                        charts: Vec::new(),
                        tables: Vec::new(),
                    };
                    col.child(visuals::render_visual_card(
                        90_000 + slide_idx as u64,
                        String::new(),
                        &vspec,
                        sp,
                        is_dark,
                    ))
                })
                .child(render_slide_bullets_gpui(&slide.bullets, 18.0, sp))
                .when_some(slide.callout.clone(), |col, callout| {
                    col.child(render_slide_callout_gpui(&callout, sp))
                });
        }
    }

    wrap
}

fn render_slide_header_gpui(slide: &SlideSpec, sp: Palette) -> Div {
    v_flex()
        .w_full()
        .gap_1()
        .pb_3()
        .border_b_1()
        .border_color(sp.line)
        .when_some(slide.kicker.clone(), |col, k| {
            col.child(
                div()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(sp.accent)
                    .child(k.to_uppercase()),
            )
        })
        .child(
            div()
                .text_size(px(28.0))
                .line_height(px(34.0))
                .font_weight(gpui_kit::FontWeight::BOLD)
                .text_color(sp.text)
                .child(slide.title.clone()),
        )
        .when_some(slide.subtitle.clone(), |col, sub| {
            col.child(div().text_sm().text_color(sp.muted).child(sub))
        })
}

fn render_slide_bullets_gpui(bullets: &[String], font_px: f32, sp: Palette) -> Div {
    let mut list = v_flex().w_full().gap_3();
    for item in bullets {
        list = list.child(
            h_flex()
                .w_full()
                .gap_3()
                .items_start()
                .child(
                    div()
                        .mt(px(font_px * 0.45))
                        .size(px(7.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(sp.accent),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(font_px))
                        .line_height(px(font_px * 1.45))
                        .text_color(sp.text)
                        .child(item.clone()),
                ),
        );
    }
    list
}

fn render_slide_callout_gpui(callout: &str, sp: Palette) -> Div {
    h_flex()
        .w_full()
        .px_4()
        .py_3()
        .gap_3()
        .items_center()
        .rounded(px(10.0))
        .bg(sp.accent.opacity(0.11))
        .border_1()
        .border_color(sp.accent.opacity(0.35))
        .child(
            div()
                .w(px(3.5))
                .h(px(22.0))
                .flex_shrink_0()
                .rounded_full()
                .bg(sp.accent),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_sm()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(sp.text)
                .child(callout.to_string()),
        )
}

fn convert_kpis(kpis: &[superviser_docs::DeckKpi]) -> Vec<visuals::KpiCard> {
    kpis.iter()
        .map(|k| visuals::KpiCard {
            label: k.label.clone(),
            value: k.value.clone(),
            detail: k.detail.clone(),
            tone: k.tone.clone(),
        })
        .collect()
}

fn slide_to_visual_spec(slide: &SlideSpec) -> visuals::VisualSpec {
    let charts = slide
        .charts
        .iter()
        .map(|ch| visuals::ChartSpec {
            kind: match ch.kind {
                DeckChartKind::Hbar => visuals::ChartKind::HBar,
                DeckChartKind::Bar => visuals::ChartKind::Bar,
                DeckChartKind::Line => visuals::ChartKind::Line,
                DeckChartKind::Area => visuals::ChartKind::Area,
                DeckChartKind::Pie => visuals::ChartKind::Pie,
                DeckChartKind::Donut => visuals::ChartKind::Donut,
            },
            title: ch.title.clone(),
            subtitle: ch.subtitle.clone(),
            note: None,
            unit: ch.unit.clone(),
            items: ch
                .items
                .iter()
                .map(|d| visuals::ChartDatum {
                    label: d.label.clone(),
                    value: d.value,
                    display: d.display.clone(),
                    badge: d.badge.clone(),
                    color: d.color.clone(),
                })
                .collect(),
        })
        .collect();

    let tables = slide
        .table
        .as_ref()
        .map(|t| {
            vec![visuals::TableSpec {
                title: t.title.clone(),
                subtitle: None,
                note: None,
                columns: t.columns.clone(),
                rows: t
                    .rows
                    .iter()
                    .map(|row| {
                        row.iter()
                            .map(|cell| match cell {
                                DeckTableCell::Text(s) => visuals::TableCell {
                                    text: Some(s.clone()),
                                    badge: None,
                                    detail: None,
                                    tone: None,
                                    mono: false,
                                },
                                DeckTableCell::Rich {
                                    text,
                                    badge,
                                    detail,
                                } => visuals::TableCell {
                                    text: text.clone(),
                                    badge: badge.clone(),
                                    detail: detail.clone(),
                                    tone: None,
                                    mono: false,
                                },
                            })
                            .collect()
                    })
                    .collect(),
            }]
        })
        .unwrap_or_default();

    visuals::VisualSpec {
        title: None,
        subtitle: None,
        kpis: convert_kpis(&slide.kpis),
        charts,
        tables,
    }
}

fn slide_palette(theme: DeckTheme) -> (Palette, bool) {
    match theme {
        DeckTheme::Light => (crate::theme::palette(false), false),
        DeckTheme::Dark => (crate::theme::palette(true), true),
        DeckTheme::Slate => {
            let mut p = crate::theme::palette(true);
            p.bg = rgb(0x0f172a).into();
            p.panel = rgb(0x131d33).into();
            p.surface_subtle = rgb(0x1e293b).into();
            p.line = rgb(0x334155).into();
            p.text = rgb(0xf8fafc).into();
            p.muted = rgb(0x94a3b8).into();
            p.accent = rgb(0x38bdf8).into();
            (p, true)
        }
        DeckTheme::Forest => {
            let mut p = crate::theme::palette(true);
            p.bg = rgb(0x0c1713).into();
            p.panel = rgb(0x101e19).into();
            p.surface_subtle = rgb(0x162922).into();
            p.line = rgb(0x253c33).into();
            p.text = rgb(0xf1f7f4).into();
            p.muted = rgb(0x96aea4).into();
            p.accent = rgb(0x4ade80).into();
            (p, true)
        }
    }
}
