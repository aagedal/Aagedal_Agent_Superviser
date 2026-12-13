//! Native GPUI full-screen Presentation Mode for Agent Superviser.
//!
//! Renders structured [`PresentationDeck`] slides (`presentations/*.deck.json`) directly in Metal
//! via GPUI, reusing `visuals::render_visual_card` for native KPI cards, charts (Bar, HBar, Line,
//! Area, Pie, Donut), and rich tables—plus live theme switching, speaker notes, keyboard
//! navigation (`←`/`→`/`Space`/`F`/`N`/`Esc`), and one-click 16:9 vector PDF export.

use std::path::PathBuf;

use gpui_kit::component::input::Textarea;
use superviser_backend::export_project_presentation_pdf;
use superviser_docs::{
    DeckChartKind, DeckImage, DeckImageFit, DeckTableCell, DeckTheme, PresentationDeck,
    SlideLayout, SlideSpec, detect_image_mime, load_deck, save_deck, transcode_image_to_png,
};

use super::*;
use crate::theme::Palette;

/// Active state when Presentation Mode is open over the chat window.
#[derive(Clone)]
pub(super) struct ActivePresentation {
    pub path: PathBuf,
    pub project_root: PathBuf,
    pub deck: PresentationDeck,
    pub slide_images: HashMap<String, Arc<Image>>,
    pub slide_idx: usize,
    pub show_notes: bool,
    pub show_grid: bool,
    pub editing: bool,
    pub entered_fullscreen: bool,
    pub status_msg: Option<String>,
}

const MAX_PRESENTER_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

/// Loads all unique slide images referenced by `deck` strictly inside `project_root` on a
/// background thread so GPUI rendering never blocks on disk I/O.
fn load_deck_slide_images(
    project_root: &std::path::Path,
    deck: &PresentationDeck,
) -> HashMap<String, Arc<Image>> {
    use std::io::Read as _;

    let mut out = HashMap::new();
    let Ok(canon_root) = std::fs::canonicalize(project_root) else {
        return out;
    };
    for slide in &deck.slides {
        let Some(spec) = slide.image.as_ref() else {
            continue;
        };
        if out.contains_key(&spec.path) {
            continue;
        }
        let rel = std::path::Path::new(spec.path.trim());
        if rel.as_os_str().is_empty()
            || rel.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            continue;
        }
        let joined = canon_root.join(rel);
        let Ok(sym_meta) = std::fs::symlink_metadata(&joined) else {
            continue;
        };
        if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
            continue;
        }
        let Ok(canon) = std::fs::canonicalize(&joined) else {
            continue;
        };
        if !canon.starts_with(&canon_root) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&canon) else {
            continue;
        };
        if meta.len() == 0 || meta.len() > MAX_PRESENTER_IMAGE_BYTES {
            continue;
        }
        let Ok(file) = std::fs::File::open(&canon) else {
            continue;
        };
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        if file
            .take(MAX_PRESENTER_IMAGE_BYTES + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() as u64 > MAX_PRESENTER_IMAGE_BYTES
        {
            continue;
        }
        if let Some(mime) = detect_image_mime(&bytes) {
            if let Some(format) = ImageFormat::from_mime_type(mime) {
                out.insert(spec.path.clone(), Arc::new(Image::from_bytes(format, bytes)));
            } else if matches!(mime, "image/avif" | "image/jxl")
                && let Ok(png_bytes) = transcode_image_to_png(&bytes)
            {
                out.insert(
                    spec.path.clone(),
                    Arc::new(Image::from_bytes(ImageFormat::Png, png_bytes)),
                );
            }
        }
    }
    out
}

/// Opens any local file (PDF, DOCX, PPTX, XLSX, etc.) in the OS default viewer without blocking
/// the GPUI foreground thread.
pub(super) fn open_path_in_os(path: &std::path::Path) -> Result<(), String> {
    open_path_in_os_at_page(path, None)
}

/// Opens a local file in the OS default viewer; on macOS, when `path` is a `.pdf` and `page` is
/// `Some(n)` (`n >= 1`), navigates Preview directly to page `n` on a background helper thread.
pub(super) fn open_path_in_os_at_page(
    path: &std::path::Path,
    page: Option<usize>,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let is_pdf = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
        if is_pdf && let Some(page_num) = page.filter(|&n| n >= 1) {
            let owned = path.to_path_buf();
            let _ = std::thread::Builder::new()
                .name("superviser-pdf-page-jump".into())
                .spawn(move || {
                    let opened = std::process::Command::new("open")
                        .args(["-a", "Preview"])
                        .arg(&owned)
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                    if !opened {
                        let _ = std::process::Command::new("open").arg(&owned).status();
                        return;
                    }
                    // Give Preview a moment to load the PDF window, then jump via Go To Page (⌥⌘G).
                    std::thread::sleep(std::time::Duration::from_millis(450));
                    let script = format!(
                        "tell application \"Preview\" to activate\n\
                         tell application \"System Events\"\n\
                             tell process \"Preview\"\n\
                                 keystroke \"g\" using {{option down, command down}}\n\
                                 delay 0.15\n\
                                 keystroke \"{page_num}\"\n\
                                 key code 36\n\
                             end tell\n\
                         end tell"
                    );
                    let _ = std::process::Command::new("osascript")
                        .args(["-e", &script])
                        .status();
                });
            return Ok(());
        }
        let res = std::process::Command::new("open").arg(path).spawn();
        reap_spawned_open(res)
    }

    #[cfg(target_os = "linux")]
    {
        let _ = page;
        let res = std::process::Command::new("xdg-open").arg(path).spawn();
        reap_spawned_open(res)
    }

    #[cfg(target_os = "windows")]
    {
        let _ = page;
        let res = std::process::Command::new("explorer.exe").arg(path).spawn();
        reap_spawned_open(res)
    }
}

fn reap_spawned_open(res: std::io::Result<std::process::Child>) -> Result<(), String> {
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

/// Extracts a 1-based page number from citation labels such as `"Page 4"`, `"p. 12"`, `"pp. 3-5"`.
pub(super) fn parse_cited_page_number(raw: &str) -> Option<usize> {
    let lower = raw.to_ascii_lowercase();
    for needle in ["page ", "pp. ", "pp.", "p. ", "p."] {
        if let Some(idx) = lower.find(needle) {
            let rest = raw[idx + needle.len()..].trim_start();
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<usize>()
                && n >= 1
            {
                return Some(n);
            }
        }
    }
    None
}

/// Converts a citation section label (such as `"Page 4"`, `"Slide 3 · Q4 Highlights"`,
/// `"Sheet 1: Revenue · Revenue"`) into a selector accepted by `superviser_docs::read_document`.
pub(super) fn parse_cited_unit_selector(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let primary = trimmed.split('·').next().map(str::trim).unwrap_or(trimmed);
    if let Some(page) = parse_cited_page_number(primary) {
        return Some(page.to_string());
    }
    let lower = primary.to_ascii_lowercase();
    for needle in ["slide ", "sheet ", "section "] {
        if let Some(idx) = lower.find(needle) {
            let rest = primary[idx + needle.len()..].trim_start();
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<usize>()
                && n >= 1
            {
                return Some(n.to_string());
            }
        }
    }
    if !primary.is_empty() {
        Some(primary.to_string())
    } else {
        Some(trimmed.to_string())
    }
}

fn is_safe_citation_file(path: &std::path::Path) -> bool {
    if superviser_docs::is_supported_document_file(path) {
        return true;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "txt" | "rst" | "log"
            )
        })
}

/// Resolves a slide citation label (e.g. `"Q4_Report.pdf (p. 4)"` or `"docs/plan.docx, p. 2"`)
/// to a safe document file strictly inside `project_root` plus an optional 1-based page number.
fn resolve_slide_citation_target(
    project_root: &std::path::Path,
    citation: &str,
) -> Option<(PathBuf, Option<usize>)> {
    let page = parse_cited_page_number(citation);
    let candidate_raw = citation
        .split(['(', ',', '§', ';'])
        .next()
        .map(str::trim)
        .unwrap_or("")
        .trim_matches('`');
    if candidate_raw.is_empty() {
        return None;
    }
    let rel = std::path::Path::new(candidate_raw);
    if rel.components().any(|c| {
        matches!(
            c,
            std::path::Component::RootDir
                | std::path::Component::Prefix(_)
                | std::path::Component::ParentDir
        )
    }) {
        return None;
    }
    let canon_root = std::fs::canonicalize(project_root).ok()?;
    let check_candidate = |p: PathBuf| -> Option<PathBuf> {
        let meta = std::fs::symlink_metadata(&p).ok()?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return None;
        }
        let canon = std::fs::canonicalize(&p).ok()?;
        if !canon.starts_with(&canon_root) || !is_safe_citation_file(&canon) {
            return None;
        }
        Some(canon)
    };
    if let Some(found) = check_candidate(project_root.join(rel)) {
        return Some((found, page));
    }
    for sub in ["documents", "docs", "meetings"] {
        if let Some(found) = check_candidate(project_root.join(sub).join(rel)) {
            return Some((found, page));
        }
    }
    None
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
        let root_bg = project_root.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = load_deck(&path_bg)
                .map(|deck| {
                    let images = load_deck_slide_images(&root_bg, &deck);
                    (deck, images)
                })
                .map_err(|e| format!("{e:#}"));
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
                    Ok((deck, slide_images)) => {
                        this.active_presentation = Some(ActivePresentation {
                            path,
                            project_root,
                            deck,
                            slide_images,
                            slide_idx: 0,
                            show_notes: false,
                            show_grid: false,
                            editing: false,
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
            pres.editing = false;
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
            pres.show_grid = false;
            pres.editing = false;
            pres.status_msg = None;
            cx.notify();
        }
    }

    /// Toggles the Slide Overview Grid (`G`) inside Presentation Mode.
    pub(super) fn toggle_presentation_grid(&mut self, cx: &mut Context<Self>) {
        if let Some(pres) = self.active_presentation.as_mut() {
            pres.show_grid = !pres.show_grid;
            if pres.show_grid {
                pres.editing = false;
            }
            cx.notify();
        }
    }

    /// Toggles inline Quick Edit (`E`) for the current slide, hydrating title/bullets/notes inputs.
    pub(super) fn toggle_presentation_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let slide_snapshot = {
            let Some(pres) = self.active_presentation.as_mut() else {
                return;
            };
            if pres.editing {
                pres.editing = false;
                self.focus_handle.focus(window, cx);
                cx.notify();
                return;
            }
            let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
            let Some(slide) = pres.deck.slides.get(idx).cloned() else {
                return;
            };
            pres.editing = true;
            pres.show_grid = false;
            slide
        };
        let title = slide_snapshot.title;
        let bullets = if slide_snapshot.layout == SlideLayout::TwoColumn
            && !slide_snapshot.left_bullets.is_empty()
        {
            slide_snapshot.left_bullets.join("\n")
        } else if !slide_snapshot.bullets.is_empty() {
            slide_snapshot.bullets.join("\n")
        } else {
            slide_snapshot.left_bullets.join("\n")
        };
        let notes = slide_snapshot.speaker_notes.unwrap_or_default();
        self.pres_edit_title_input.update(cx, |s, cx| {
            s.set_value(title, window, cx);
            s.focus(window, cx);
        });
        self.pres_edit_bullets_input
            .update(cx, |s, cx| s.set_value(bullets, window, cx));
        self.pres_edit_notes_input
            .update(cx, |s, cx| s.set_value(notes, window, cx));
        cx.notify();
    }

    /// Saves Quick Edit changes for the current slide back into `.deck.json` off the UI thread.
    pub(super) fn save_presentation_slide_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new_title = self
            .pres_edit_title_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let new_bullets: Vec<String> = self
            .pres_edit_bullets_input
            .read(cx)
            .value()
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let new_notes = self
            .pres_edit_notes_input
            .read(cx)
            .value()
            .trim()
            .to_string();

        let (path, deck) = {
            let Some(pres) = self.active_presentation.as_mut() else {
                return;
            };
            let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
            let Some(slide) = pres.deck.slides.get_mut(idx) else {
                return;
            };
            if !new_title.is_empty() {
                slide.title = new_title;
            }
            if slide.layout == SlideLayout::TwoColumn && !slide.left_bullets.is_empty() {
                slide.left_bullets = new_bullets;
            } else {
                slide.bullets = new_bullets;
            }
            slide.speaker_notes = (!new_notes.is_empty()).then_some(new_notes);
            pres.editing = false;
            pres.status_msg = Some("Saved slide changes".to_string());
            (pres.path.clone(), pres.deck.clone())
        };
        self.focus_handle.focus(window, cx);
        cx.notify();

        let target_path = path.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let _ = tx.send(save_deck(&path, &deck).map_err(|e| format!("{e:#}")));
        });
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
                            {
                                pres.status_msg = Some(format!("Could not save slide: {e}"));
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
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
            .py_2()
            .flex_wrap()
            .justify_between()
            .items_center()
            .gap_x_3()
            .gap_y_1p5()
            .bg(sp.panel.opacity(0.94))
            .border_b_1()
            .border_color(sp.line)
            .child(
                h_flex()
                    .flex_1()
                    .min_w(px(180.0))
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
                    .gap_1p5()
                    .items_center()
                    .flex_wrap()
                    .justify_end()
                    .child(theme_pills)
                    .child(
                        Button::new("pres-toggle-grid")
                            .xsmall()
                            .selected(pres.show_grid)
                            .icon(IconName::LayoutGrid)
                            .label("Grid")
                            .tooltip("Slide overview grid (G)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_presentation_grid(cx);
                            })),
                    )
                    .child(
                        Button::new("pres-toggle-edit")
                            .xsmall()
                            .selected(pres.editing)
                            .icon(IconName::Pencil)
                            .label("Edit")
                            .tooltip("Quick edit current slide (E)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_presentation_edit(window, cx);
                            })),
                    )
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
        let slide_body =
            render_slide_body(&pres.deck, slide, idx, &pres.slide_images, sp, is_dark);

        let slide_footer = h_flex()
            .w_full()
            .px_8()
            .py_3()
            .justify_between()
            .items_center()
            .gap_4()
            .border_t_1()
            .border_color(sp.line.opacity(0.6))
            .child(if !slide.citations.is_empty() {
                let mut cite_row = h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .items_center()
                    .flex_wrap()
                    .child(
                        div()
                            .text_xs()
                            .text_color(sp.muted)
                            .child("Sources:"),
                    );
                for (ci, cite_str) in slide.citations.iter().enumerate() {
                    let target = resolve_slide_citation_target(&pres.project_root, cite_str);
                    let clickable = target.is_some();
                    cite_row = cite_row.child(
                        div()
                            .id(("pres-slide-cite", idx * 32 + ci))
                            .px_1p5()
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(sp.surface_subtle)
                            .border_1()
                            .border_color(if clickable {
                                sp.accent.opacity(0.4)
                            } else {
                                sp.line.opacity(0.6)
                            })
                            .text_size(px(11.0))
                            .text_color(if clickable { sp.accent } else { sp.muted })
                            .when(clickable, |el| {
                                let (path_open, page_open) = target.unwrap();
                                el.cursor_pointer()
                                    .hover(move |d| d.bg(sp.accent.opacity(0.14)))
                                    .tooltip(|w, cx| {
                                        Tooltip::new("Open cited source document").build(w, cx)
                                    })
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        if let Err(err) =
                                            open_path_in_os_at_page(&path_open, page_open)
                                            && let Some(p) = this.active_presentation.as_mut()
                                        {
                                            p.status_msg = Some(err);
                                            cx.notify();
                                        }
                                    }))
                            })
                            .child(cite_str.clone()),
                    );
                }
                cite_row
            } else {
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(sp.muted)
                            .truncate()
                            .child(if slide.layout != SlideLayout::Title {
                                pres.deck.title.clone()
                            } else {
                                String::new()
                            }),
                    )
            })
            .child(
                div()
                    .text_xs()
                    .font_family("Menlo")
                    .text_color(sp.muted)
                    .flex_shrink_0()
                    .child(format!("{} / {}", idx + 1, total)),
            );

        let vp = window.viewport_size();
        let vp_w: f32 = vp.width.into();
        let vp_h: f32 = vp.height.into();
        let stage_px = if is_fullscreen { 24.0 } else { 32.0 };
        let stage_py = if is_fullscreen { 16.0 } else { 24.0 };
        let edit_reserve = if pres.editing { 360.0 } else { 0.0 };
        let notes_reserve = if pres.show_notes { 136.0 } else { 0.0 };
        let avail_w = (vp_w - stage_px * 2.0 - edit_reserve).max(360.0);
        let avail_h = (vp_h - 108.0 - stage_py * 2.0 - notes_reserve).max(240.0);
        let card_w = avail_w.min(avail_h * (16.0 / 9.0));
        let card_h = card_w * (9.0 / 16.0);

        let slide_card = v_flex()
            .w(px(card_w))
            .h(px(card_h))
            .flex_shrink_0()
            .rounded(px(16.0))
            .bg(sp.bg)
            .border_1()
            .border_color(sp.line)
            .shadow(crate::design::shadow::frame_lifted(is_dark))
            .overflow_hidden()
            // Top accent stripe (inset from rounded corners so it never pokes past the radius)
            .child(
                div()
                    .w_full()
                    .px_4()
                    .flex_shrink_0()
                    .child(div().w_full().h(px(3.0)).rounded_b_full().bg(sp.accent)),
            )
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
        for (i, s) in pres.deck.slides.iter().enumerate() {
            let active = i == idx;
            let dot_tip = if s.title.trim().is_empty() {
                format!("Slide {}", i + 1)
            } else {
                format!("Slide {}: {}", i + 1, s.title.trim())
            };
            dots = dots.child(
                div()
                    .id(("pres-dot", i))
                    .cursor_pointer()
                    .h(px(8.0))
                    .w(if active { px(24.0) } else { px(8.0) })
                    .rounded_full()
                    .bg(if active { sp.accent } else { sp.line })
                    .hover(move |d| d.bg(sp.accent.opacity(0.75)))
                    .tooltip(move |w, cx| Tooltip::new(dot_tip.clone()).build(w, cx))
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

        let stage_content: Div = if pres.show_grid {
            let mut grid_cards = h_flex()
                .w_full()
                .max_w(px(1200.0))
                .gap_4()
                .flex_wrap()
                .items_stretch();
            for (si, s) in pres.deck.slides.iter().enumerate() {
                let is_cur = si == idx;
                let preview_text = s
                    .subtitle
                    .as_deref()
                    .filter(|t| !t.trim().is_empty())
                    .or_else(|| s.bullets.first().map(String::as_str))
                    .or_else(|| s.left_bullets.first().map(String::as_str))
                    .unwrap_or("")
                    .to_string();
                let layout_tag = match s.layout {
                    SlideLayout::Title => "Title",
                    SlideLayout::Section => "Section",
                    SlideLayout::TwoColumn => "2-Col",
                    SlideLayout::Visual => "Visual",
                    SlideLayout::Bullets => "Bullets",
                    SlideLayout::Quote => "Quote",
                    SlideLayout::Image => "Image",
                };
                grid_cards = grid_cards.child(
                    v_flex()
                        .id(("pres-grid-card", si))
                        .w(px(268.0))
                        .h(px(164.0))
                        .cursor_pointer()
                        .p_3p5()
                        .gap_2()
                        .justify_between()
                        .rounded(px(10.0))
                        .bg(sp.bg)
                        .border_2()
                        .border_color(if is_cur { sp.accent } else { sp.line })
                        .hover(move |d| d.border_color(sp.accent.opacity(0.8)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.presentation_jump(si, cx);
                        }))
                        .child(
                            v_flex()
                                .gap_1p5()
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .font_family("Menlo")
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(if is_cur {
                                                    sp.accent
                                                } else {
                                                    sp.muted
                                                })
                                                .child(format!("Slide {}", si + 1)),
                                        )
                                        .child(
                                            div()
                                                .px_1p5()
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(sp.surface_subtle)
                                                .text_size(px(10.0))
                                                .text_color(sp.muted)
                                                .child(layout_tag),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(sp.text)
                                        .truncate()
                                        .child(s.title.clone()),
                                )
                                .when(!preview_text.is_empty(), |col| {
                                    col.child(
                                        div()
                                            .text_xs()
                                            .text_color(sp.muted)
                                            .line_height(px(15.0))
                                            .child(preview_text.chars().take(110).collect::<String>()),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(3.0))
                                .rounded_full()
                                .bg(if is_cur {
                                    sp.accent
                                } else {
                                    sp.line.opacity(0.5)
                                }),
                        ),
                );
            }
            v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(
                    div()
                        .id("pres-grid-scroll")
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_y_scrollbar()
                        .child(
                            v_flex()
                                .w_full()
                                .px_8()
                                .py_6()
                                .items_center()
                                .child(grid_cards),
                        ),
                )
        } else if pres.editing {
            let edit_panel = v_flex()
                .w(px(340.0))
                .flex_shrink_0()
                .h(px(card_h))
                .min_h_0()
                .p_4()
                .gap_3()
                .rounded(px(14.0))
                .bg(sp.panel)
                .border_1()
                .border_color(sp.line)
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .justify_between()
                        .items_center()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(sp.text)
                                .child(format!("Quick edit · Slide {}", idx + 1)),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(sp.muted)
                                .child("Saves directly to .deck.json"),
                        ),
                )
                .child(
                    v_flex()
                        .id("pres-edit-fields-scroll")
                        .flex_1()
                        .min_h_0()
                        .gap_3()
                        .overflow_y_scrollbar()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(div().text_xs().text_color(sp.muted).child("Title"))
                                .child(Input::new(&self.pres_edit_title_input)),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_h(px(120.0))
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(sp.muted)
                                        .child("Bullet points (one per line)"),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_h(px(100.0))
                                        .child(Textarea::new(&self.pres_edit_bullets_input)),
                                ),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(div().text_xs().text_color(sp.muted).child("Speaker notes"))
                                .child(
                                    div()
                                        .h(px(96.0))
                                        .child(Textarea::new(&self.pres_edit_notes_input)),
                                ),
                        ),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("pres-edit-cancel")
                                .small()
                                .ghost()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_presentation_edit(window, cx);
                                })),
                        )
                        .child(
                            Button::new("pres-edit-save")
                                .small()
                                .primary()
                                .icon(IconName::Check)
                                .label("Save slide")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_presentation_slide_edit(window, cx);
                                })),
                        ),
                );
            h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .px(px(stage_px))
                .py(px(stage_py))
                .gap_5()
                .items_center()
                .justify_center()
                .child(slide_card)
                .child(edit_panel)
        } else {
            v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .px(px(stage_px))
                .py(px(stage_py))
                .items_center()
                .justify_center()
                .child(slide_card)
        };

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
                    if !this.active_presentation.as_ref().is_some_and(|p| p.editing) {
                        this.focus_handle.focus(window, cx);
                    }
                    cx.stop_propagation();
                }),
            )
            .child(top_bar)
            .child(stage_content);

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
    slide_images: &HashMap<String, Arc<Image>>,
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
            let text_col = v_flex()
                .flex_1()
                .min_w_0()
                .justify_center()
                .gap_5()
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

            if let Some(img_spec) = &slide.image {
                wrap = wrap.justify_center().child(
                    h_flex()
                        .w_full()
                        .gap_6()
                        .items_center()
                        .child(text_col)
                        .child(
                            div()
                                .w(px(420.0))
                                .flex_shrink_0()
                                .child(render_slide_image_card_gpui(
                                    img_spec,
                                    slide_images,
                                    380.0,
                                    sp,
                                )),
                        ),
                );
            } else {
                wrap = wrap.justify_center().pt_12().child(text_col);
            }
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
                    h_flex()
                        .mt_4()
                        .rounded(px(12.0))
                        .bg(sp.surface_subtle)
                        .border_1()
                        .border_color(sp.line)
                        .overflow_hidden()
                        .child(div().w(px(4.0)).flex_shrink_0().bg(sp.accent))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .p_8()
                                .gap_4()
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
                        ),
                );
        }
        SlideLayout::Image => {
            wrap = wrap.child(render_slide_header_gpui(slide, sp));
            if let Some(img_spec) = &slide.image {
                if !slide.bullets.is_empty() {
                    let img_card = div().flex_1().min_w_0().child(render_slide_image_card_gpui(
                        img_spec,
                        slide_images,
                        380.0,
                        sp,
                    ));
                    let bullets_card = v_flex()
                        .w(px(360.0))
                        .flex_shrink_0()
                        .p_5()
                        .gap_3()
                        .rounded(px(12.0))
                        .bg(sp.surface_subtle)
                        .border_1()
                        .border_color(sp.line)
                        .child(render_slide_bullets_gpui(&slide.bullets, 15.0, sp));
                    wrap = wrap.child(
                        h_flex()
                            .w_full()
                            .gap_5()
                            .items_stretch()
                            .child(img_card)
                            .child(bullets_card),
                    );
                } else {
                    wrap = wrap.child(render_slide_image_card_gpui(
                        img_spec,
                        slide_images,
                        420.0,
                        sp,
                    ));
                }
            }
            wrap = wrap.when_some(slide.callout.clone(), |col, callout| {
                col.child(render_slide_callout_gpui(&callout, sp))
            });
        }
        SlideLayout::TwoColumn => {
            let left_items = if !slide.left_bullets.is_empty() {
                &slide.left_bullets
            } else {
                &slide.bullets
            };
            let right_has_image = slide.image.is_some();
            let right_has_visual = !right_has_image && (!slide.charts.is_empty() || slide.table.is_some());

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

            let right_card: Div = if let Some(img_spec) = &slide.image {
                div().flex_1().min_w_0().child(render_slide_image_card_gpui(
                    img_spec,
                    slide_images,
                    360.0,
                    sp,
                ))
            } else {
                v_flex()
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
                    })
            };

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
                .when_some(slide.image.as_ref(), |col, img_spec| {
                    col.child(render_slide_image_card_gpui(
                        img_spec,
                        slide_images,
                        if has_visual { 280.0 } else { 400.0 },
                        sp,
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
                });
            if let Some(img_spec) = &slide.image {
                wrap = wrap.child(
                    h_flex()
                        .w_full()
                        .gap_6()
                        .items_start()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(render_slide_bullets_gpui(&slide.bullets, 16.0, sp)),
                        )
                        .child(
                            div()
                                .w(px(420.0))
                                .flex_shrink_0()
                                .child(render_slide_image_card_gpui(
                                    img_spec,
                                    slide_images,
                                    340.0,
                                    sp,
                                )),
                        ),
                );
            } else {
                wrap = wrap.child(render_slide_bullets_gpui(&slide.bullets, 18.0, sp));
            }
            wrap = wrap.when_some(slide.callout.clone(), |col, callout| {
                col.child(render_slide_callout_gpui(&callout, sp))
            });
        }
    }

    wrap
}

fn render_slide_image_card_gpui(
    spec: &DeckImage,
    slide_images: &HashMap<String, Arc<Image>>,
    max_height_px: f32,
    sp: Palette,
) -> Div {
    let fit = match spec.fit {
        DeckImageFit::Contain => ObjectFit::Contain,
        DeckImageFit::Cover => ObjectFit::Cover,
    };
    let mut card = v_flex()
        .w_full()
        .p_3()
        .gap_2()
        .rounded(px(12.0))
        .bg(sp.surface_subtle)
        .border_1()
        .border_color(sp.line);

    if let Some(loaded) = slide_images.get(&spec.path).cloned() {
        let mut frame = div()
            .w_full()
            .rounded(px(8.0))
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center();
        if spec.fit == DeckImageFit::Cover {
            frame = frame.h(px(max_height_px));
        } else {
            frame = frame.max_h(px(max_height_px));
        }
        let img_el = if spec.fit == DeckImageFit::Cover {
            img(loaded)
                .w_full()
                .h(px(max_height_px))
                .object_fit(fit)
        } else {
            img(loaded)
                .w_full()
                .max_h(px(max_height_px))
                .object_fit(fit)
        };
        card = card.child(frame.child(img_el));
    } else {
        let label = spec
            .alt
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|a| format!("Image unavailable: {a}"))
            .unwrap_or_else(|| format!("Image unavailable: {}", spec.path));
        card = card.child(
            v_flex()
                .w_full()
                .h(px((max_height_px * 0.65).max(160.0)))
                .items_center()
                .justify_center()
                .rounded(px(8.0))
                .bg(sp.bg)
                .border_1()
                .border_color(sp.line)
                .child(div().text_sm().text_color(sp.muted).child(label)),
        );
    }

    if let Some(caption) = spec
        .caption
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        card = card.child(
            div()
                .text_xs()
                .text_color(sp.muted)
                .child(caption.to_string()),
        );
    }

    card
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cited_unit_selector_handles_pages_slides_and_sheets() {
        assert_eq!(parse_cited_unit_selector("Page 4"), Some("4".to_string()));
        assert_eq!(
            parse_cited_unit_selector("Slide 3 · Q4 Highlights"),
            Some("3".to_string())
        );
        assert_eq!(
            parse_cited_unit_selector("Sheet 1: Revenue · Revenue"),
            Some("1".to_string())
        );
        assert_eq!(
            parse_cited_unit_selector("Section 2 · Overview"),
            Some("2".to_string())
        );
        assert_eq!(
            parse_cited_unit_selector("Summary · Extra"),
            Some("Summary".to_string())
        );
        assert_eq!(parse_cited_unit_selector("   "), None);
    }

    #[test]
    fn resolve_slide_citation_target_blocks_traversal_and_unsafe_extensions() {
        let base = std::env::temp_dir().join(format!(
            "superviser-presenter-cite-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let proj = base.join("proj");
        std::fs::create_dir_all(proj.join("docs")).unwrap();
        let safe_doc = proj.join("docs").join("report.pdf");
        std::fs::write(&safe_doc, b"%PDF-1.4").unwrap();
        let unsafe_script = proj.join("payload.sh");
        std::fs::write(&unsafe_script, b"#!/bin/sh\necho hi").unwrap();
        let outside_doc = base.join("secret.pdf");
        std::fs::write(&outside_doc, b"%PDF-1.4").unwrap();

        let ok = resolve_slide_citation_target(&proj, "report.pdf (p. 4)");
        assert!(ok.is_some());
        assert_eq!(ok.unwrap().1, Some(4));

        assert!(resolve_slide_citation_target(&proj, "../secret.pdf (p. 1)").is_none());
        assert!(
            resolve_slide_citation_target(&proj, &outside_doc.display().to_string()).is_none()
        );
        assert!(resolve_slide_citation_target(&proj, "payload.sh").is_none());

        let _ = std::fs::remove_dir_all(&base);
    }
}
