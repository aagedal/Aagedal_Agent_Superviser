//! Native GPUI full-screen Presentation Mode for Agent Superviser.
//!
//! Renders structured [`PresentationDeck`] slides (`presentations/*.deck.json`) directly in Metal
//! via GPUI, with:
//! - 8 curated visual & typographic styles matching the 16:9 vector PDF exporter 1:1,
//! - proportional `card_w / 960.0` stage scaling so text size matches PDF export at every viewport,
//! - a compact visual Style Picker Popover in the top bar,
//! - direct Finder drag-and-drop of images onto slides (auto-copying into `<project>/assets/`),
//! - interactive drag/resize canvas editing for images and text blocks with live snap guides,
//!   undo/redo, keyboard nudging, and atomic `.deck.json` persistence.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::component::Selectable;
use gpui_kit::component::input::Textarea;
use gpui_kit::component::popover::Popover;
use gpui_kit::{
    AnyElement, AnyWindowHandle, DisplayId, FocusHandle, Focusable, KeyDownEvent,
    PlatformDisplay, Point, Render, WeakEntity, WindowBounds, WindowOptions, canvas,
};
use superviser_backend::{
    attachments, export_project_presentation_pdf_from_deck,
    export_project_presentation_pdf_from_deck_for_project,
};
use superviser_docs::{
    CANONICAL_STAGE_H, CANONICAL_STAGE_W, CanvasTextAlign, CanvasTextRole, DeckAccentMotif,
    DeckBulletMotif, DeckChartKind, DeckFontRole, DeckHeaderDivider, DeckImage, DeckImageFit,
    DeckTableCell, DeckTheme, PresentationDeck, STAGE_SAFE_BOTTOM, SlideCanvasElement,
    SlideLayout, SlideLayoutOverrides, SlideRect, SlideSlot, SlideSpec, default_slot_rects,
    detect_image_mime, inspect_image_bytes, load_deck, save_deck, transcode_image_to_png,
};

use super::*;
use crate::theme::Palette;

const MAX_PRESENTER_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_UNDO_HISTORY: usize = 40;
const MIN_BLOCK_W: f32 = 0.08;
const MIN_BLOCK_H: f32 = 0.06;
const SNAP_THRESHOLD: f32 = 0.012;
const FULLSCREEN_HUD_IDLE_MS: u64 = 2200;
const FULLSCREEN_HUD_LEAVE_MS: u64 = 1200;
const FULLSCREEN_HUD_MOVE_PX: f32 = 3.0;

/// Live handle to the dedicated fullscreen audience projection window on an external display.
#[derive(Clone)]
pub(super) struct ExternalStageHandle {
    pub window: AnyWindowHandle,
    pub entity: Entity<AudienceStageWindow>,
    pub display_id: DisplayId,
    pub started_at: Instant,
    pub timer_gen: u64,
}

/// Chrome-free fullscreen audience projection window rendered on an external monitor while
/// the laptop / primary window displays the Presenter Overview Console.
pub(super) struct AudienceStageWindow {
    deck: PresentationDeck,
    slide_images: HashMap<String, Arc<Image>>,
    slide_idx: usize,
    parent: WeakEntity<ChatWindow>,
    focus_handle: FocusHandle,
}

impl AudienceStageWindow {
    fn new(
        deck: PresentationDeck,
        slide_images: HashMap<String, Arc<Image>>,
        slide_idx: usize,
        parent: WeakEntity<ChatWindow>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            deck,
            slide_images,
            slide_idx,
            parent,
            focus_handle: cx.focus_handle(),
        }
    }

    fn sync(
        &mut self,
        deck: PresentationDeck,
        slide_images: HashMap<String, Arc<Image>>,
        slide_idx: usize,
        cx: &mut Context<Self>,
    ) {
        self.deck = deck;
        self.slide_images = slide_images;
        self.slide_idx = slide_idx;
        cx.notify();
    }
}

impl Focusable for AudienceStageWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for AudienceStageWindow {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let total = self.deck.slides.len();
        let style = slide_visual_style(self.deck.theme);
        let backdrop: Hsla = if style.is_dark {
            rgb(0x000000).into()
        } else {
            rgb(0x090a0b).into()
        };

        if total == 0 {
            return div()
                .id("audience-stage-empty")
                .size_full()
                .bg(backdrop)
                .into_any_element();
        }

        let idx = self.slide_idx.min(total - 1);
        let fallback = SlideSpec::default();
        let slide = self.deck.slides.get(idx).unwrap_or(&fallback);
        let vp = window.viewport_size();
        let vp_w: f32 = vp.width.into();
        let vp_h: f32 = vp.height.into();
        let card_w = vp_w.min(vp_h * (CANONICAL_STAGE_W / CANONICAL_STAGE_H)).max(320.0);
        let card_h = card_w * (CANONICAL_STAGE_H / CANONICAL_STAGE_W);
        let scale = (card_w / CANONICAL_STAGE_W).clamp(0.45, 4.0);

        let stage_card = render_readonly_slide_card(
            &self.deck,
            slide,
            idx,
            total,
            &self.slide_images,
            style,
            card_w,
            card_h,
            scale,
            false,
        );

        let parent = self.parent.clone();
        v_flex()
            .id("audience-stage-root")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(backdrop)
            .items_center()
            .justify_center()
            .on_key_down(move |ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                let mods = &ev.keystroke.modifiers;
                if mods.platform || mods.control || mods.alt {
                    return;
                }
                if matches!(key, "escape" | "f") {
                    if let Some(parent_ent) = parent.upgrade() {
                        parent_ent.update(cx, |this, cx| this.stop_external_presentation(cx));
                    } else {
                        window.remove_window();
                    }
                    return;
                }
                let Some(parent_ent) = parent.upgrade() else {
                    return;
                };
                match key {
                    "right" | "down" | "space" | "pagedown" => {
                        parent_ent.update(cx, |this, cx| this.presentation_step(1, cx));
                    }
                    "left" | "up" | "pageup" => {
                        parent_ent.update(cx, |this, cx| this.presentation_step(-1, cx));
                    }
                    _ => {}
                }
            })
            .child(stage_card)
            .into_any_element()
    }
}

/// Returns connected displays other than the one currently hosting `window`.
fn external_displays_for(window: &Window, cx: &App) -> Vec<Rc<dyn PlatformDisplay>> {
    let cur_id = window.display(cx).map(|d| d.id());
    cx.displays()
        .into_iter()
        .filter(|d| Some(d.id()) != cur_id)
        .collect()
}

fn format_elapsed_clock(secs: u64) -> String {
    let mins = secs / 60;
    let rem = secs % 60;
    if mins >= 60 {
        format!("{}:{:02}:{:02}", mins / 60, mins % 60, rem)
    } else {
        format!("{mins:02}:{rem:02}")
    }
}

/// Pure helper deciding whether the single-display fullscreen presentation should hide chrome
/// and use the cursor-activated floating HUD.
fn should_use_fullscreen_auto_hud(
    is_fullscreen: bool,
    editing: bool,
    show_grid: bool,
    has_external_stage: bool,
) -> bool {
    is_fullscreen && !editing && !show_grid && !has_external_stage
}

/// Identifies a selectable/movable block on the active slide canvas.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CanvasTarget {
    Slot(SlideSlot),
    Element(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResizeCorner {
    Nw,
    Ne,
    Sw,
    Se,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CanvasDragMode {
    Move,
    Resize(ResizeCorner),
}

#[derive(Clone, Debug)]
pub(super) struct CanvasDragState {
    pub target: CanvasTarget,
    pub mode: CanvasDragMode,
    pub start_mouse: Point<Pixels>,
    pub start_rect: SlideRect,
    pub stage_bounds: Bounds<Pixels>,
    pub aspect_ratio: Option<f32>,
    pub moved: bool,
    pub undo_recorded: bool,
}

/// Active state when Presentation Mode is open over the chat window.
#[derive(Clone)]
pub(super) struct ActivePresentation {
    pub path: PathBuf,
    pub project_root: PathBuf,
    pub deck: PresentationDeck,
    pub slide_images: HashMap<String, Arc<Image>>,
    pub image_dims: HashMap<String, (u32, u32)>,
    /// Pre-resolved citation click targets (computed off the UI thread when opening the deck).
    pub resolved_citations: HashMap<String, Option<(PathBuf, Option<usize>)>>,
    pub slide_idx: usize,
    pub show_notes: bool,
    pub show_grid: bool,
    pub editing: bool,
    pub entered_fullscreen: bool,
    pub status_msg: Option<String>,
    pub stage_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub selected: Option<CanvasTarget>,
    pub inline_editing: Option<CanvasTarget>,
    pub drag: Option<CanvasDragState>,
    pub snap_guides: (Option<f32>, Option<f32>),
    pub undo_stack: Vec<PresentationDeck>,
    pub redo_stack: Vec<PresentationDeck>,
    pub save_gen: u64,
    pub next_el_seq: u64,
    pub hud_visible: bool,
    pub hud_hovering: bool,
    pub hud_gen: u64,
    pub last_cursor_pos: Option<Point<Pixels>>,
    pub external_stage: Option<ExternalStageHandle>,
    pub external_timer_gen: u64,
    pub external_stage_opening_gen: u64,
    pub hydrating_inputs: bool,
    pub needs_edit_hydration: bool,
    pub notes_dirty: bool,
    pub notes_save_gen: u64,
}

/// Complete GPUI visual & typographic style resolved from [`DeckTheme`].
#[derive(Clone, Copy)]
struct SlideVisualStyle {
    palette: Palette,
    is_dark: bool,
    heading_font: &'static str,
    body_font: &'static str,
    kicker_font: &'static str,
    quote_font: &'static str,
    mono_font: &'static str,
    quote_italic: bool,
    card_radius: f32,
    accent_motif: DeckAccentMotif,
    bullet_motif: DeckBulletMotif,
    header_divider: DeckHeaderDivider,
}

fn font_for_role(role: DeckFontRole, theme: DeckTheme) -> &'static str {
    #[cfg(target_os = "macos")]
    {
        match role {
            DeckFontRole::Sans => match theme {
                DeckTheme::Swiss | DeckTheme::Slate => "Helvetica Neue",
                _ => "Avenir Next",
            },
            DeckFontRole::Serif => match theme {
                DeckTheme::Warm => "Baskerville",
                _ => "Georgia",
            },
            DeckFontRole::Mono => "Menlo",
        }
    }
    #[cfg(target_os = "windows")]
    {
        let _ = theme;
        match role {
            DeckFontRole::Sans => "Segoe UI",
            DeckFontRole::Serif => "Georgia",
            DeckFontRole::Mono => "Consolas",
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = theme;
        match role {
            DeckFontRole::Sans => "Liberation Sans",
            DeckFontRole::Serif => "DejaVu Serif",
            DeckFontRole::Mono => "DejaVu Sans Mono",
        }
    }
}

fn slide_visual_style(theme: DeckTheme) -> SlideVisualStyle {
    let spec = theme.style_spec();
    let mut p = crate::theme::palette(spec.is_dark);
    p.bg = rgb(spec.bg).into();
    p.panel = rgb(spec.panel).into();
    p.surface_subtle = rgb(spec.card).into();
    p.line = rgb(spec.border).into();
    p.text = rgb(spec.text).into();
    p.muted = rgb(spec.muted).into();
    p.accent = rgb(spec.accent).into();
    p.good = rgb(spec.good).into();
    p.warn = rgb(spec.warn).into();
    p.bad = rgb(spec.bad).into();
    SlideVisualStyle {
        palette: p,
        is_dark: spec.is_dark,
        heading_font: font_for_role(spec.heading_font, theme),
        body_font: font_for_role(spec.body_font, theme),
        kicker_font: font_for_role(spec.kicker_font, theme),
        quote_font: font_for_role(spec.quote_font, theme),
        mono_font: font_for_role(spec.mono_font, theme),
        quote_italic: spec.quote_italic,
        card_radius: spec.card_radius,
        accent_motif: spec.accent_motif,
        bullet_motif: spec.bullet_motif,
        header_divider: spec.header_divider,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PresBtnKind {
    Normal,
    Selected,
    Primary,
    Ghost,
}

/// High-contrast Presentation Mode toolbar/nav button styled strictly from the active slide
/// style's palette so controls (like `Esc`, `Grid`, `Edit`, `Notes`) stay crisp on bright styles
/// even when the OS is in Dark Mode (and vice versa).
#[allow(clippy::too_many_arguments)]
fn pres_chrome_btn(
    id: impl Into<SharedString>,
    icon: Option<IconName>,
    label: Option<&str>,
    tooltip: Option<&'static str>,
    kind: PresBtnKind,
    disabled: bool,
    style: SlideVisualStyle,
) -> Stateful<Div> {
    let sp = style.palette;
    let (bg, border, fg, hover_bg, hover_border) = match kind {
        PresBtnKind::Primary => (
            sp.accent,
            sp.accent,
            if style.is_dark {
                Hsla::from(rgb(0x090b0a))
            } else {
                Hsla::from(rgb(0xffffff))
            },
            sp.accent.opacity(0.88),
            sp.accent,
        ),
        PresBtnKind::Selected => (
            sp.accent.opacity(0.20),
            sp.accent.opacity(0.75),
            sp.accent,
            sp.accent.opacity(0.28),
            sp.accent,
        ),
        PresBtnKind::Normal => (
            sp.surface_subtle,
            sp.line,
            sp.text,
            sp.accent.opacity(0.14),
            sp.accent.opacity(0.75),
        ),
        PresBtnKind::Ghost => (
            sp.surface_subtle.opacity(0.72),
            sp.line,
            sp.text,
            sp.accent.opacity(0.14),
            sp.accent.opacity(0.75),
        ),
    };

    let mut el = h_flex()
        .id(id.into())
        .px_2()
        .py(px(3.5))
        .gap_1()
        .items_center()
        .rounded(px(6.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_size(px(11.0))
        .font_weight(if kind == PresBtnKind::Primary || kind == PresBtnKind::Selected {
            gpui_kit::FontWeight::SEMIBOLD
        } else {
            gpui_kit::FontWeight::MEDIUM
        })
        .text_color(fg)
        .flex_shrink_0();

    if disabled {
        el = el.opacity(0.42);
    } else {
        el = el
            .cursor_pointer()
            .hover(move |d| d.bg(hover_bg).border_color(hover_border));
    }
    if let Some(tip) = tooltip {
        el = el.tooltip(move |w, cx| Tooltip::new(tip).build(w, cx));
    }
    if let Some(ic) = icon {
        el = el.child(Icon::new(ic).size(px(12.0)).text_color(fg));
    }
    if let Some(lbl) = label {
        el = el.child(lbl.to_string());
    }
    el
}

/// Compact top-bar trigger for the visual Style Picker Popover.
struct StylePickerTrigger {
    theme: DeckTheme,
    sp: Palette,
    selected: bool,
}

impl Selectable for StylePickerTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for StylePickerTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let spec = self.theme.style_spec();
        let sp = self.sp;
        let bg_dot: Hsla = rgb(spec.bg).into();
        let accent_dot: Hsla = rgb(spec.accent).into();
        let text_dot: Hsla = rgb(spec.text).into();
        h_flex()
            .id("pres-style-picker-trigger")
            .cursor_pointer()
            .px_2()
            .py(px(3.5))
            .gap_1p5()
            .items_center()
            .rounded(px(6.0))
            .bg(if self.selected {
                sp.accent.opacity(0.18)
            } else {
                sp.surface_subtle
            })
            .border_1()
            .border_color(if self.selected {
                sp.accent.opacity(0.65)
            } else {
                sp.line
            })
            .hover(move |d| d.border_color(sp.accent.opacity(0.65)))
            .tooltip(|w, cx| Tooltip::new("Choose presentation style & typography").build(w, cx))
            .child(
                h_flex()
                    .gap(px(2.5))
                    .items_center()
                    .child(
                        div()
                            .size(px(8.0))
                            .rounded_full()
                            .bg(bg_dot)
                            .border_1()
                            .border_color(sp.line),
                    )
                    .child(div().size(px(8.0)).rounded_full().bg(accent_dot))
                    .child(
                        div()
                            .size(px(6.0))
                            .rounded_full()
                            .bg(text_dot.opacity(0.75)),
                    ),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(sp.text)
                    .child(self.theme.label()),
            )
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(11.0))
                    .text_color(sp.muted),
            )
    }
}

type LoadedSlideImage = (Arc<Image>, Option<(u32, u32)>);
type LoadedDeckImages = (HashMap<String, Arc<Image>>, HashMap<String, (u32, u32)>);

/// Decodes an image file strictly inside `canon_root` into a GPUI [`Image`] + natural `(w, h)`.
fn load_single_slide_image(
    canon_root: &std::path::Path,
    rel_path: &str,
) -> Option<LoadedSlideImage> {
    use std::io::Read as _;

    let rel = std::path::Path::new(rel_path.trim());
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
        return None;
    }
    let joined = canon_root.join(rel);
    let sym_meta = std::fs::symlink_metadata(&joined).ok()?;
    if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
        return None;
    }
    let canon = std::fs::canonicalize(&joined).ok()?;
    if !canon.starts_with(canon_root) {
        return None;
    }
    let meta = std::fs::metadata(&canon).ok()?;
    if meta.len() == 0 || meta.len() > MAX_PRESENTER_IMAGE_BYTES {
        return None;
    }
    let file = std::fs::File::open(&canon).ok()?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    if file
        .take(MAX_PRESENTER_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_PRESENTER_IMAGE_BYTES
    {
        return None;
    }
    let dims = inspect_image_bytes(&bytes)
        .ok()
        .filter(|m| m.technical.width > 0 && m.technical.height > 0)
        .map(|m| (m.technical.width, m.technical.height));
    let mime = detect_image_mime(&bytes)?;
    if let Some(format) = ImageFormat::from_mime_type(mime) {
        Some((Arc::new(Image::from_bytes(format, bytes)), dims))
    } else if matches!(mime, "image/avif" | "image/jxl")
        && let Ok(png_bytes) = transcode_image_to_png(&bytes)
    {
        Some((Arc::new(Image::from_bytes(ImageFormat::Png, png_bytes)), dims))
    } else {
        None
    }
}

/// Loads all unique slide images (primary + freeform canvas elements) referenced by `deck`
/// strictly inside `project_root` on a background thread so GPUI rendering never blocks on disk I/O.
fn load_deck_slide_images(
    project_root: &std::path::Path,
    deck: &PresentationDeck,
) -> LoadedDeckImages {
    let mut out = HashMap::new();
    let mut dims_out = HashMap::new();
    let Ok(canon_root) = std::fs::canonicalize(project_root) else {
        return (out, dims_out);
    };
    for slide in &deck.slides {
        for path in slide.image_paths() {
            if out.contains_key(path) {
                continue;
            }
            if let Some((img, dims)) = load_single_slide_image(&canon_root, path) {
                out.insert(path.to_string(), img);
                if let Some(d) = dims {
                    dims_out.insert(path.to_string(), d);
                }
            }
        }
    }
    (out, dims_out)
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

// ---------------------------------------------------------------------------
// Canvas Geometry, Snapping & Manipulation Pure Helpers
// ---------------------------------------------------------------------------

fn compute_dropped_image_rect(
    drop_center: (f32, f32),
    natural_dims: Option<(u32, u32)>,
    cascade_index: usize,
) -> SlideRect {
    let offset = cascade_index as f32 * 0.03;
    let cx = (drop_center.0 + offset).clamp(0.18, 0.82);
    let cy = (drop_center.1 + offset).clamp(0.18, 0.72);
    let default_w = 0.38_f32;
    let h = if let Some((iw, ih)) = natural_dims
        && iw > 0
        && ih > 0
    {
        let aspect = ih as f32 / iw as f32;
        // Convert image aspect ratio to 16:9 normalized height: h = w * (16/9) * (ih/iw)
        (default_w * (CANONICAL_STAGE_W / CANONICAL_STAGE_H) * aspect).clamp(0.18, 0.62)
    } else {
        0.42
    };
    let w = if let Some((iw, ih)) = natural_dims
        && iw > 0
        && ih > 0
    {
        let stage_ratio = CANONICAL_STAGE_W / CANONICAL_STAGE_H;
        let ideal_w = h / (stage_ratio * (ih as f32 / iw as f32));
        ideal_w.clamp(0.18, 0.56)
    } else {
        default_w
    };
    SlideRect::new(cx - w * 0.5, cy - h * 0.5, w, h).clamped(MIN_BLOCK_W, MIN_BLOCK_H)
}

fn collect_snap_candidates(slide: &SlideSpec, exclude: &CanvasTarget) -> (Vec<f32>, Vec<f32>) {
    let mut xs = vec![0.05625, 0.5, 0.94375]; // MARGIN_X, center, right margin
    let mut ys = vec![0.074, 0.45, STAGE_SAFE_BOTTOM - 0.02];
    let (defaults, def_img) = default_slot_rects(slide);
    let ov = slide.layout_overrides.as_ref();

    let mut push_rect = |r: SlideRect| {
        xs.push(r.x);
        xs.push(r.x + r.w * 0.5);
        xs.push(r.x + r.w);
        ys.push(r.y);
        ys.push(r.y + r.h * 0.5);
        ys.push(r.y + r.h);
    };

    for slot in [
        SlideSlot::Header,
        SlideSlot::Body,
        SlideSlot::Right,
        SlideSlot::Visual,
        SlideSlot::Callout,
    ] {
        if exclude == &CanvasTarget::Slot(slot) {
            continue;
        }
        if let Some(r) = ov.and_then(|o| o.get(slot)).or_else(|| defaults.get(slot)) {
            push_rect(r);
        }
    }
    if exclude != &CanvasTarget::Slot(SlideSlot::PrimaryImage)
        && let Some(im) = &slide.image
        && let Some(r) = im.rect.or(def_img)
    {
        push_rect(r);
    }
    for el in &slide.elements {
        if exclude == &CanvasTarget::Element(el.id().to_string()) {
            continue;
        }
        push_rect(el.rect());
    }
    (xs, ys)
}

fn initial_next_el_seq(deck: &PresentationDeck) -> u64 {
    let mut max_seq = 0u64;
    for slide in &deck.slides {
        for el in &slide.elements {
            if let Some(n) = el
                .id()
                .rsplit('-')
                .next()
                .and_then(|s| s.parse::<u64>().ok())
            {
                max_seq = max_seq.max(n);
            }
        }
    }
    max_seq.saturating_add(1)
}

fn alloc_canvas_element_id(
    next_seq: &mut u64,
    existing: &[SlideCanvasElement],
    prefix: &str,
    slide_num: usize,
) -> String {
    loop {
        let seq = (*next_seq).max(1);
        *next_seq = seq.saturating_add(1);
        let id = format!("{prefix}-{slide_num}-{seq}");
        if !existing.iter().any(|e| e.id() == id) {
            return id;
        }
    }
}

fn snap_moved_rect(
    mut rect: SlideRect,
    snap_xs: &[f32],
    snap_ys: &[f32],
    enable_snap: bool,
) -> (SlideRect, Option<f32>, Option<f32>) {
    if !enable_snap {
        return (rect.clamped(MIN_BLOCK_W, MIN_BLOCK_H), None, None);
    }
    let orig_x = rect.x;
    let orig_y = rect.y;
    let mut guide_x = None;
    let mut best_dx = SNAP_THRESHOLD;
    let mut best_offset_x = 0.0f32;
    for &tx in snap_xs {
        for anchor in [orig_x, orig_x + rect.w * 0.5, orig_x + rect.w] {
            let diff = tx - anchor;
            if diff.abs() < best_dx {
                best_dx = diff.abs();
                best_offset_x = diff;
                guide_x = Some(tx);
            }
        }
    }
    if guide_x.is_some() {
        rect.x = orig_x + best_offset_x;
    }
    let mut guide_y = None;
    let mut best_dy = SNAP_THRESHOLD;
    let mut best_offset_y = 0.0f32;
    for &ty in snap_ys {
        for anchor in [orig_y, orig_y + rect.h * 0.5, orig_y + rect.h] {
            let diff = ty - anchor;
            if diff.abs() < best_dy {
                best_dy = diff.abs();
                best_offset_y = diff;
                guide_y = Some(ty);
            }
        }
    }
    if guide_y.is_some() {
        rect.y = orig_y + best_offset_y;
    }
    (rect.clamped(MIN_BLOCK_W, MIN_BLOCK_H), guide_x, guide_y)
}

fn apply_resize_delta(
    start: SlideRect,
    corner: ResizeCorner,
    dx: f32,
    dy: f32,
    lock_aspect: Option<f32>,
) -> SlideRect {
    let right = start.x + start.w;
    let bottom = start.y + start.h;
    let (mut x, mut y, mut w, mut h) = match corner {
        ResizeCorner::Se => (start.x, start.y, start.w + dx, start.h + dy),
        ResizeCorner::Sw => (start.x + dx, start.y, start.w - dx, start.h + dy),
        ResizeCorner::Ne => (start.x, start.y + dy, start.w + dx, start.h - dy),
        ResizeCorner::Nw => (start.x + dx, start.y + dy, start.w - dx, start.h - dy),
    };

    if w < MIN_BLOCK_W {
        w = MIN_BLOCK_W;
        if matches!(corner, ResizeCorner::Sw | ResizeCorner::Nw) {
            x = right - w;
        }
    }
    if h < MIN_BLOCK_H {
        h = MIN_BLOCK_H;
        if matches!(corner, ResizeCorner::Ne | ResizeCorner::Nw) {
            y = bottom - h;
        }
    }

    if let Some(norm_aspect) = lock_aspect.filter(|a| a.is_finite() && *a > 0.05) {
        // norm_aspect = normalized h / normalized w
        let target_h = (w * norm_aspect).clamp(MIN_BLOCK_H, STAGE_SAFE_BOTTOM - 0.04);
        let target_w = (target_h / norm_aspect).clamp(MIN_BLOCK_W, 0.94);
        w = target_w;
        h = target_h;
        if matches!(corner, ResizeCorner::Sw | ResizeCorner::Nw) {
            x = right - w;
        }
        if matches!(corner, ResizeCorner::Ne | ResizeCorner::Nw) {
            y = bottom - h;
        }
    }

    SlideRect::new(x, y, w, h).clamped(MIN_BLOCK_W, MIN_BLOCK_H)
}

fn materialize_slide_slot_overrides(slide: &mut SlideSpec) {
    let (defaults, def_img) = default_slot_rects(slide);
    let ov = slide
        .layout_overrides
        .get_or_insert_with(SlideLayoutOverrides::default);
    if ov.header.is_none() {
        ov.header = defaults.header;
    }
    if ov.body.is_none() {
        ov.body = defaults.body;
    }
    if ov.right.is_none() {
        ov.right = defaults.right;
    }
    if ov.visual.is_none() {
        ov.visual = defaults.visual;
    }
    if ov.callout.is_none() {
        ov.callout = defaults.callout;
    }
    if let Some(im) = slide.image.as_mut()
        && im.rect.is_none()
    {
        im.rect = def_img;
    }
}

fn current_target_rect(slide: &SlideSpec, target: &CanvasTarget) -> Option<SlideRect> {
    let (defaults, def_img) = default_slot_rects(slide);
    match target {
        CanvasTarget::Slot(SlideSlot::PrimaryImage) => {
            slide.image.as_ref().and_then(|im| im.rect.or(def_img))
        }
        CanvasTarget::Slot(slot) => slide
            .layout_overrides
            .as_ref()
            .and_then(|o| o.get(*slot))
            .or_else(|| defaults.get(*slot)),
        CanvasTarget::Element(id) => slide
            .elements
            .iter()
            .find(|el| el.id() == id)
            .map(SlideCanvasElement::rect),
    }
}

fn read_editable_target_text(slide: &SlideSpec, target: &CanvasTarget) -> Option<String> {
    match target {
        CanvasTarget::Slot(SlideSlot::Header) => Some(slide.title.clone()),
        CanvasTarget::Slot(SlideSlot::Body) => match slide.layout {
            SlideLayout::Quote => Some(
                slide
                    .quote
                    .clone()
                    .or_else(|| slide.subtitle.clone())
                    .unwrap_or_else(|| slide.title.clone()),
            ),
            SlideLayout::TwoColumn if !slide.left_bullets.is_empty() => {
                Some(slide.left_bullets.join("\n"))
            }
            _ => Some(slide.bullets.join("\n")),
        },
        CanvasTarget::Slot(SlideSlot::Right) => Some(slide.right_bullets.join("\n")),
        CanvasTarget::Slot(SlideSlot::Callout) => Some(slide.callout.clone().unwrap_or_default()),
        CanvasTarget::Element(id) => slide.elements.iter().find_map(|el| match el {
            SlideCanvasElement::Text { id: eid, text, .. } if eid == id => Some(text.clone()),
            _ => None,
        }),
        CanvasTarget::Slot(SlideSlot::Visual | SlideSlot::PrimaryImage) => None,
    }
}

fn apply_editable_target_text(slide: &mut SlideSpec, target: &CanvasTarget, raw: &str) {
    let lines = || -> Vec<String> {
        raw.lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    };
    match target {
        CanvasTarget::Slot(SlideSlot::Header) => {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                slide.title = trimmed.to_string();
            }
        }
        CanvasTarget::Slot(SlideSlot::Body) => match slide.layout {
            SlideLayout::Quote => {
                let trimmed = raw.trim();
                slide.quote = (!trimmed.is_empty()).then(|| trimmed.to_string());
            }
            SlideLayout::TwoColumn if !slide.left_bullets.is_empty() => {
                slide.left_bullets = lines();
            }
            _ => {
                slide.bullets = lines();
            }
        },
        CanvasTarget::Slot(SlideSlot::Right) => {
            slide.right_bullets = lines();
        }
        CanvasTarget::Slot(SlideSlot::Callout) => {
            let trimmed = raw.trim();
            slide.callout = (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        CanvasTarget::Element(id) => {
            if let Some(SlideCanvasElement::Text { text, .. }) =
                slide.elements.iter_mut().find(|e| e.id() == id)
            {
                let trimmed = raw.trim();
                *text = if trimmed.is_empty() {
                    "Text".to_string()
                } else {
                    trimmed.to_string()
                };
            }
        }
        CanvasTarget::Slot(SlideSlot::Visual | SlideSlot::PrimaryImage) => {}
    }
}

fn set_target_rect(slide: &mut SlideSpec, target: &CanvasTarget, rect: SlideRect) {
    match target {
        CanvasTarget::Slot(SlideSlot::PrimaryImage) => {
            materialize_slide_slot_overrides(slide);
            if let Some(im) = slide.image.as_mut() {
                im.rect = Some(rect);
            }
        }
        CanvasTarget::Slot(slot) => {
            materialize_slide_slot_overrides(slide);
            if let Some(ov) = slide.layout_overrides.as_mut() {
                ov.set(*slot, Some(rect));
            }
        }
        CanvasTarget::Element(id) => {
            if let Some(el) = slide.elements.iter_mut().find(|e| e.id() == id) {
                *el.rect_mut() = rect;
            }
        }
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
        let root_bg = project_root.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = load_deck(&path_bg)
                .map(|deck| {
                    let (images, dims) = load_deck_slide_images(&root_bg, &deck);
                    let mut resolved_citations = HashMap::new();
                    for slide in &deck.slides {
                        for cite in &slide.citations {
                            resolved_citations
                                .entry(cite.clone())
                                .or_insert_with(|| resolve_slide_citation_target(&root_bg, cite));
                        }
                    }
                    (deck, images, dims, resolved_citations)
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
                    Ok((deck, slide_images, image_dims, resolved_citations)) => {
                        this.close_external_presentation_stage(cx);
                        let next_el_seq = initial_next_el_seq(&deck);
                        this.active_presentation = Some(ActivePresentation {
                            path,
                            project_root,
                            deck,
                            slide_images,
                            image_dims,
                            resolved_citations,
                            slide_idx: 0,
                            show_notes: false,
                            show_grid: false,
                            editing: false,
                            entered_fullscreen: false,
                            status_msg: None,
                            stage_bounds: Rc::new(Cell::new(None)),
                            selected: None,
                            inline_editing: None,
                            drag: None,
                            snap_guides: (None, None),
                            undo_stack: Vec::new(),
                            redo_stack: Vec::new(),
                            save_gen: 0,
                            next_el_seq,
                            hud_visible: false,
                            hud_hovering: false,
                            hud_gen: 0,
                            last_cursor_pos: None,
                            external_stage: None,
                            external_timer_gen: 0,
                            external_stage_opening_gen: 0,
                            hydrating_inputs: false,
                            needs_edit_hydration: false,
                            notes_dirty: false,
                            notes_save_gen: 0,
                        });
                        this.hydrate_presentation_edit_inputs(window, cx);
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

    /// Live-reloads the currently open Presentation Mode `.deck.json` when an external edit
    /// (such as the agent calling `update_presentation`) modifies it on disk. Preserves the
    /// active slide index, pushes the previous deck onto `undo_stack` so `⌘Z` cleanly reverts
    /// agent changes, refreshes slide images, and syncs any external audience stage.
    pub(super) fn reload_active_presentation_from_disk_if_changed(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((path, root, expected_save_gen)) = self
            .active_presentation
            .as_ref()
            .map(|p| (p.path.clone(), p.project_root.clone(), p.save_gen))
        else {
            return;
        };
        let path_bg = path.clone();
        let root_bg = root.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = load_deck(&path_bg).map(|deck| {
                let (images, dims) = load_deck_slide_images(&root_bg, &deck);
                let mut resolved_citations = HashMap::new();
                for slide in &deck.slides {
                    for cite in &slide.citations {
                        resolved_citations
                            .entry(cite.clone())
                            .or_insert_with(|| resolve_slide_citation_target(&root_bg, cite));
                    }
                }
                (deck, images, dims, resolved_citations)
            });
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok((new_deck, slide_images, image_dims, resolved_citations))) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(pres) = this.active_presentation.as_mut() else {
                    return;
                };
                if pres.path != path || pres.save_gen != expected_save_gen {
                    return;
                }
                if pres.deck == new_deck {
                    return;
                }
                if pres.undo_stack.len() >= MAX_UNDO_HISTORY {
                    pres.undo_stack.remove(0);
                }
                pres.undo_stack.push(pres.deck.clone());
                pres.redo_stack.clear();
                let new_total = new_deck.slides.len();
                pres.next_el_seq = pres.next_el_seq.max(initial_next_el_seq(&new_deck));
                pres.deck = new_deck;
                pres.slide_images = slide_images;
                pres.image_dims = image_dims;
                pres.resolved_citations = resolved_citations;
                if new_total > 0 {
                    pres.slide_idx = pres.slide_idx.min(new_total - 1);
                } else {
                    pres.slide_idx = 0;
                }
                pres.status_msg = Some("Updated by agent · ⌘Z to undo".into());
                this.sync_external_stage(cx);
                this.hydrate_presentation_edit_inputs(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Pushes a snapshot of the current deck onto the in-session undo stack.
    fn push_presentation_undo(&mut self) {
        let Some(pres) = self.active_presentation.as_mut() else {
            return;
        };
        if pres.undo_stack.len() >= MAX_UNDO_HISTORY {
            pres.undo_stack.remove(0);
        }
        pres.undo_stack.push(pres.deck.clone());
        pres.redo_stack.clear();
    }

    /// Persists the active presentation deck to `.deck.json` off the UI thread with serialized
    /// per-path locking and monotonic latest-seq coalescing so rapid edits never overwrite newer
    /// snapshots with older ones on disk, and keeps any external audience stage synced.
    fn persist_active_presentation_deck(&mut self, cx: &mut Context<Self>) {
        use std::sync::{Arc, Mutex, OnceLock, Weak};
        static DECK_SAVE_LOCKS: OnceLock<
            Mutex<HashMap<PathBuf, Weak<Mutex<u64>>>>,
        > = OnceLock::new();

        self.sync_external_stage(cx);
        let Some((path, deck, save_seq)) = self.active_presentation.as_mut().map(|pres| {
            pres.save_gen = pres.save_gen.wrapping_add(1);
            (pres.path.clone(), pres.deck.clone(), pres.save_gen)
        }) else {
            return;
        };
        let path_lock = {
            let mut map = DECK_SAVE_LOCKS
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.retain(|_, v| v.strong_count() > 0);
            if let Some(existing) = map.get(&path).and_then(Weak::upgrade) {
                existing
            } else {
                let lock = Arc::new(Mutex::new(0u64));
                map.insert(path.clone(), Arc::downgrade(&lock));
                lock
            }
        };
        let target_path = path.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let mut last_written = path_lock.lock().unwrap_or_else(|e| e.into_inner());
            if *last_written >= save_seq {
                let _ = tx.send(Ok(()));
                return;
            }
            let res = save_deck(&path, &deck).map_err(|e| format!("{e:#}"));
            if res.is_ok() {
                *last_written = save_seq;
            }
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    match res {
                        Ok(()) => {
                            if this
                                .active_presentation
                                .as_ref()
                                .is_some_and(|p| p.path == target_path && p.save_gen == save_seq)
                            {
                                this.refresh_desk_files(cx);
                            }
                        }
                        Err(e) => {
                            if let Some(pres) = this.active_presentation.as_mut()
                                && pres.path == target_path
                                && pres.save_gen == save_seq
                            {
                                pres.status_msg = Some(format!("Could not save deck: {e}"));
                            }
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn undo_presentation_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pres) = self.active_presentation.as_mut() else {
            return;
        };
        let Some(prev) = pres.undo_stack.pop() else {
            return;
        };
        pres.redo_stack.push(pres.deck.clone());
        pres.deck = prev;
        pres.drag = None;
        pres.snap_guides = (None, None);
        pres.selected = None;
        pres.inline_editing = None;
        pres.status_msg = Some("Undid last change".into());
        self.hydrate_presentation_edit_inputs(window, cx);
        self.persist_active_presentation_deck(cx);
        cx.notify();
    }

    pub(super) fn redo_presentation_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pres) = self.active_presentation.as_mut() else {
            return;
        };
        let Some(next) = pres.redo_stack.pop() else {
            return;
        };
        pres.undo_stack.push(pres.deck.clone());
        pres.deck = next;
        pres.drag = None;
        pres.snap_guides = (None, None);
        pres.selected = None;
        pres.inline_editing = None;
        pres.status_msg = Some("Redid change".into());
        self.hydrate_presentation_edit_inputs(window, cx);
        self.persist_active_presentation_deck(cx);
        cx.notify();
    }

    /// Pushes the active deck, images, and slide index to any open external monitor stage window.
    fn sync_external_stage(&self, cx: &mut Context<Self>) {
        let Some(pres) = self.active_presentation.as_ref() else {
            return;
        };
        let Some(stage) = pres.external_stage.as_ref() else {
            return;
        };
        let deck = pres.deck.clone();
        let images = pres.slide_images.clone();
        let idx = pres.slide_idx;
        let entity = stage.entity.clone();
        entity.update(cx, |stage_win, cx| {
            stage_win.sync(deck, images, idx, cx);
        });
    }

    /// Closes any dedicated external-monitor audience stage window without touching local state.
    pub(super) fn close_external_presentation_stage(&mut self, cx: &mut Context<Self>) {
        if let Some(pres) = self.active_presentation.as_mut() {
            pres.external_stage_opening_gen = pres.external_stage_opening_gen.wrapping_add(1);
        }
        let ext = self
            .active_presentation
            .as_mut()
            .and_then(|p| p.external_stage.take());
        if let Some(stage) = ext {
            let _ = stage.window.update(cx, |_, win, _| win.remove_window());
        }
    }

    /// Launches a chrome-free fullscreen audience stage on an external display while turning this
    /// window into a Keynote-style Presenter Overview Console.
    pub(super) fn start_external_presentation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let displays = external_displays_for(window, cx);
        let Some(ext_display) = displays.into_iter().next() else {
            self.toggle_local_presentation_fullscreen(window, cx);
            return;
        };
        self.close_external_presentation_stage(cx);
        if window.is_fullscreen()
            && self
                .active_presentation
                .as_ref()
                .is_some_and(|p| p.entered_fullscreen)
        {
            window.toggle_fullscreen();
            if let Some(pres) = self.active_presentation.as_mut() {
                pres.entered_fullscreen = false;
            }
        }
        let Some((deck, images, slide_idx, open_gen)) = self
            .active_presentation
            .as_mut()
            .map(|p| {
                p.external_stage_opening_gen = p.external_stage_opening_gen.wrapping_add(1).max(1);
                (
                    p.deck.clone(),
                    p.slide_images.clone(),
                    p.slide_idx,
                    p.external_stage_opening_gen,
                )
            })
        else {
            return;
        };
        let display_id = ext_display.id();
        let bounds = ext_display.bounds();
        let parent_weak = cx.entity().downgrade();
        let options = WindowOptions {
            display_id: Some(display_id),
            window_bounds: Some(WindowBounds::Fullscreen(bounds)),
            titlebar: None,
            focus: false,
            show: true,
            is_resizable: false,
            ..Default::default()
        };
        let parent_for_close = parent_weak.clone();
        let open_task = cx.open_window(options, move |ext_window, cx| {
            let closed_parent = parent_for_close.clone();
            ext_window.on_window_should_close(cx, move |_, cx| {
                if let Some(p) = closed_parent.upgrade() {
                    p.update(cx, |this, cx| {
                        if let Some(pres) = this.active_presentation.as_mut() {
                            pres.external_stage = None;
                            pres.status_msg = Some("External presentation ended".into());
                        }
                        cx.notify();
                    });
                }
                true
            });
            cx.new(|cx| AudienceStageWindow::new(deck, images, slide_idx, parent_weak, cx))
        });
        cx.spawn(async move |this, cx| match open_task.await {
            Ok(win_handle) => {
                let any_handle: AnyWindowHandle = win_handle.into();
                let next_timer_gen = this
                    .update(cx, |this, cx| {
                        let Some(pres) = this.active_presentation.as_mut() else {
                            let _ = any_handle.update(cx, |_, w, _| w.remove_window());
                            return None;
                        };
                        if pres.external_stage_opening_gen != open_gen {
                            let _ = any_handle.update(cx, |_, w, _| w.remove_window());
                            return None;
                        }
                        let Some(entity) = win_handle.entity(cx).ok() else {
                            let _ = any_handle.update(cx, |_, w, _| w.remove_window());
                            return None;
                        };
                        if let Some(old) = pres.external_stage.take() {
                            let _ = old.window.update(cx, |_, w, _| w.remove_window());
                        }
                        pres.external_timer_gen = pres.external_timer_gen.wrapping_add(1).max(1);
                        let next_timer_gen = pres.external_timer_gen;
                        pres.external_stage = Some(ExternalStageHandle {
                            window: any_handle,
                            entity,
                            display_id,
                            started_at: Instant::now(),
                            timer_gen: next_timer_gen,
                        });
                        pres.show_grid = false;
                        pres.hud_visible = false;
                        pres.status_msg =
                            Some("Presenting full screen on external display".into());
                        cx.notify();
                        Some(next_timer_gen)
                    })
                    .unwrap_or_else(|_| {
                        // Parent entity was dropped while the external stage was opening; close it
                        // immediately so a borderless fullscreen window is never stranded.
                        cx.update(|cx| {
                            let _ = any_handle.update(cx, |_, w, _| w.remove_window());
                        });
                        None
                    });
                let Some(next_timer_gen) = next_timer_gen else {
                    return;
                };
                // Start 1-second presenter clock ticker while external stage is live.
                loop {
                    cx.background_executor()
                        .timer(Duration::from_secs(1))
                        .await;
                    let keep_going = this
                        .update(cx, |this, cx| {
                            let active_display = this
                                .active_presentation
                                .as_ref()
                                .and_then(|p| p.external_stage.as_ref())
                                .filter(|s| s.timer_gen == next_timer_gen)
                                .map(|s| s.display_id);
                            let Some(ext_id) = active_display else {
                                return false;
                            };
                            let still_connected = cx.displays().iter().any(|d| d.id() == ext_id);
                            if !still_connected {
                                this.close_external_presentation_stage(cx);
                                if let Some(pres) = this.active_presentation.as_mut() {
                                    pres.status_msg = Some("External display disconnected".into());
                                }
                                cx.notify();
                                return false;
                            }
                            cx.notify();
                            true
                        })
                        .unwrap_or(false);
                    if !keep_going {
                        break;
                    }
                }
            }
            Err(e) => {
                let _ = this.update(cx, |this, cx| {
                    if let Some(pres) = this.active_presentation.as_mut() {
                        pres.status_msg =
                            Some(format!("Could not open external display: {e:#}"));
                    }
                    cx.notify();
                });
            }
        })
        .detach();
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub(super) fn stop_external_presentation(&mut self, cx: &mut Context<Self>) {
        self.close_external_presentation_stage(cx);
        if let Some(pres) = self.active_presentation.as_mut() {
            pres.status_msg = Some("Stopped external display presentation".into());
        }
        cx.notify();
    }

    pub(super) fn reset_external_presentation_timer(&mut self, cx: &mut Context<Self>) {
        if let Some(stage) = self
            .active_presentation
            .as_mut()
            .and_then(|p| p.external_stage.as_mut())
        {
            stage.started_at = Instant::now();
            cx.notify();
        }
    }

    /// Toggles OS full-screen on the local window (hiding all controls until cursor movement).
    pub(super) fn toggle_local_presentation_fullscreen(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_external_presentation_stage(cx);
        let was_fullscreen = window.is_fullscreen();
        window.toggle_fullscreen();
        if let Some(pres) = self.active_presentation.as_mut() {
            pres.entered_fullscreen = !was_fullscreen;
            pres.hud_visible = false;
            pres.hud_hovering = false;
            pres.last_cursor_pos = None;
            pres.hud_gen = pres.hud_gen.wrapping_add(1);
        }
        cx.notify();
    }

    /// Smart fullscreen toggle (`F`):
    /// - If presenting on an external display, stops the external presentation.
    /// - Else if an external monitor is connected, presents full-screen on the external monitor
    ///   with a Presenter Overview Console on this display.
    /// - Else toggles distraction-free single-display fullscreen with an auto-hiding floating HUD.
    pub(super) fn toggle_presentation_fullscreen(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .active_presentation
            .as_ref()
            .is_some_and(|p| p.external_stage.is_some())
        {
            self.stop_external_presentation(cx);
            return;
        }
        if !window.is_fullscreen() && !external_displays_for(window, cx).is_empty() {
            self.start_external_presentation(window, cx);
        } else {
            self.toggle_local_presentation_fullscreen(window, cx);
        }
    }

    /// Reveals the floating HUD in single-display fullscreen when the cursor moves and schedules
    /// an automatic idle hide.
    fn reveal_fullscreen_hud(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(pres) = self.active_presentation.as_mut() else {
            return;
        };
        if let Some(prev) = pres.last_cursor_pos {
            let dx = (pos.x - prev.x).as_f32().abs();
            let dy = (pos.y - prev.y).as_f32().abs();
            if dx < FULLSCREEN_HUD_MOVE_PX && dy < FULLSCREEN_HUD_MOVE_PX && pres.hud_visible {
                return;
            }
        }
        pres.last_cursor_pos = Some(pos);
        let was_visible = pres.hud_visible;
        pres.hud_visible = true;
        pres.hud_gen = pres.hud_gen.wrapping_add(1);
        let token = pres.hud_gen;
        if !was_visible {
            cx.notify();
        }
        self.schedule_fullscreen_hud_hide(token, FULLSCREEN_HUD_IDLE_MS, cx);
    }

    fn set_fullscreen_hud_hover(&mut self, hovering: bool, cx: &mut Context<Self>) {
        let Some(pres) = self.active_presentation.as_mut() else {
            return;
        };
        pres.hud_hovering = hovering;
        if hovering {
            pres.hud_visible = true;
            pres.hud_gen = pres.hud_gen.wrapping_add(1);
        } else {
            pres.hud_gen = pres.hud_gen.wrapping_add(1);
            let token = pres.hud_gen;
            self.schedule_fullscreen_hud_hide(token, FULLSCREEN_HUD_LEAVE_MS, cx);
        }
    }

    fn schedule_fullscreen_hud_hide(&self, token: u64, delay_ms: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(delay_ms))
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(pres) = this.active_presentation.as_mut()
                    && pres.hud_gen == token
                    && !pres.hud_hovering
                    && pres.hud_visible
                {
                    pres.hud_visible = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Exits Presentation Mode (closing any external audience window and only leaving OS
    /// full-screen if Presentation Mode entered it).
    pub(super) fn close_presentation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_inline_canvas_edit(window, cx);
        self.flush_presentation_inspector_edits(cx);
        self.flush_presentation_notes_save(cx);
        self.close_external_presentation_stage(cx);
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

    /// Commits any pending changes in the Edit Inspector inputs if they differ from the active
    /// slide/selected element, so clicking Done or stepping slides never silently discards edits.
    fn flush_presentation_inspector_edits(&mut self, cx: &mut Context<Self>) {
        let Some(pres) = self.active_presentation.as_ref() else {
            return;
        };
        if !pres.editing {
            return;
        }
        let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
        let Some(slide) = pres.deck.slides.get(idx) else {
            return;
        };
        let selected = pres.selected.clone();
        let mut changed = false;
        match selected {
            Some(CanvasTarget::Element(ref id))
                if slide
                    .elements
                    .iter()
                    .any(|e| matches!(e, SlideCanvasElement::Text { id: eid, .. } if eid == id)) =>
            {
                let new_text = self
                    .pres_edit_element_text_input
                    .read(cx)
                    .value()
                    .trim()
                    .to_string();
                let next_val = if new_text.is_empty() {
                    "Text".to_string()
                } else {
                    new_text
                };
                let prev_val = slide.elements.iter().find_map(|e| match e {
                    SlideCanvasElement::Text { id: eid, text, .. } if eid == id => Some(text.as_str()),
                    _ => None,
                });
                if prev_val != Some(next_val.as_str()) {
                    self.push_presentation_undo();
                    if let Some(pres) = self.active_presentation.as_mut()
                        && let Some(slide) = pres.deck.slides.get_mut(idx)
                        && let Some(SlideCanvasElement::Text { text, .. }) =
                            slide.elements.iter_mut().find(|e| e.id() == id)
                    {
                        *text = next_val;
                        changed = true;
                    }
                }
            }
            Some(CanvasTarget::Slot(SlideSlot::PrimaryImage)) => {
                let new_cap = self
                    .pres_edit_image_caption_input
                    .read(cx)
                    .value()
                    .trim()
                    .to_string();
                let next_opt = (!new_cap.is_empty()).then_some(new_cap);
                if slide.image.as_ref().is_some_and(|im| im.caption != next_opt) {
                    self.push_presentation_undo();
                    if let Some(pres) = self.active_presentation.as_mut()
                        && let Some(slide) = pres.deck.slides.get_mut(idx)
                        && let Some(im) = slide.image.as_mut()
                    {
                        im.caption = next_opt;
                        changed = true;
                    }
                }
            }
            Some(CanvasTarget::Element(ref id)) => {
                let new_cap = self
                    .pres_edit_image_caption_input
                    .read(cx)
                    .value()
                    .trim()
                    .to_string();
                let next_opt = (!new_cap.is_empty()).then_some(new_cap);
                let prev_differs = slide.elements.iter().any(|e| match e {
                    SlideCanvasElement::Image { id: eid, image, .. } if eid == id => {
                        image.caption != next_opt
                    }
                    _ => false,
                });
                if prev_differs {
                    self.push_presentation_undo();
                    if let Some(pres) = self.active_presentation.as_mut()
                        && let Some(slide) = pres.deck.slides.get_mut(idx)
                        && let Some(SlideCanvasElement::Image { image, .. }) =
                            slide.elements.iter_mut().find(|e| e.id() == id)
                    {
                        image.caption = next_opt;
                        changed = true;
                    }
                }
            }
            _ => {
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
                let next_notes = (!new_notes.is_empty()).then_some(new_notes);
                let title_changed = !new_title.is_empty() && new_title != slide.title;
                let cur_bullets = if slide.layout == SlideLayout::TwoColumn
                    && !slide.left_bullets.is_empty()
                {
                    &slide.left_bullets
                } else {
                    &slide.bullets
                };
                let bullets_changed = new_bullets != *cur_bullets;
                let notes_changed = next_notes != slide.speaker_notes;
                if title_changed || bullets_changed || notes_changed {
                    self.push_presentation_undo();
                    if let Some(pres) = self.active_presentation.as_mut()
                        && let Some(slide) = pres.deck.slides.get_mut(idx)
                    {
                        if title_changed {
                            slide.title = new_title;
                        }
                        if bullets_changed {
                            if slide.layout == SlideLayout::TwoColumn
                                && !slide.left_bullets.is_empty()
                            {
                                slide.left_bullets = new_bullets;
                            } else {
                                slide.bullets = new_bullets;
                            }
                        }
                        if notes_changed {
                            slide.speaker_notes = next_notes;
                        }
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.persist_active_presentation_deck(cx);
        }
    }

    /// Steps forward or backward by `delta` slides while Presentation Mode is open
    /// (preserving Edit mode and auto-committing any active inline or speaker-notes edit).
    pub(super) fn presentation_step_in(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit_inline_canvas_edit(window, cx);
        self.flush_presentation_inspector_edits(cx);
        self.flush_presentation_notes_save(cx);
        let changed = {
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
                pres.selected = None;
                pres.inline_editing = None;
                pres.drag = None;
                pres.snap_guides = (None, None);
                pres.status_msg = None;
                true
            } else {
                false
            }
        };
        if changed {
            self.hydrate_presentation_edit_inputs(window, cx);
            self.sync_external_stage(cx);
            cx.notify();
        }
    }

    /// Steps slides when invoked without a primary `Window` (e.g. keyboard event on the external
    /// audience display), preserving Edit mode.
    pub(super) fn presentation_step(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.commit_inline_canvas_edit_in_memory(cx);
        self.flush_presentation_notes_save(cx);
        let changed = {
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
                pres.selected = None;
                pres.inline_editing = None;
                pres.drag = None;
                pres.snap_guides = (None, None);
                pres.status_msg = None;
                pres.needs_edit_hydration = true;
                true
            } else {
                false
            }
        };
        if changed {
            self.sync_external_stage(cx);
            cx.notify();
        }
    }

    /// Jumps directly to 0-based slide `idx`, preserving Edit mode and re-hydrating slide inputs.
    pub(super) fn presentation_jump_in(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit_inline_canvas_edit(window, cx);
        self.flush_presentation_inspector_edits(cx);
        self.flush_presentation_notes_save(cx);
        let changed = {
            let Some(pres) = self.active_presentation.as_mut() else {
                return;
            };
            if idx < pres.deck.slides.len() {
                pres.slide_idx = idx;
                pres.show_grid = false;
                pres.selected = None;
                pres.inline_editing = None;
                pres.drag = None;
                pres.snap_guides = (None, None);
                pres.status_msg = None;
                true
            } else {
                false
            }
        };
        if changed {
            self.hydrate_presentation_edit_inputs(window, cx);
            self.sync_external_stage(cx);
            cx.notify();
        }
    }

    /// Toggles the editable Speaker Notes bar (`N`) and hydrates the active slide's notes.
    pub(super) fn toggle_presentation_notes(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.flush_presentation_notes_save(cx);
        let opened = if let Some(p) = self.active_presentation.as_mut() {
            p.show_notes = !p.show_notes;
            p.show_notes
        } else {
            false
        };
        if opened {
            self.hydrate_presentation_edit_inputs(window, cx);
        }
        cx.notify();
    }

    /// Live handler called when the user edits speaker notes directly in the notes bar, Presenter
    /// Overview console, or Edit inspector; updates the slide in memory and debounces disk save.
    pub(super) fn on_presentation_notes_changed(&mut self, cx: &mut Context<Self>) {
        if self
            .active_presentation
            .as_ref()
            .is_none_or(|p| p.hydrating_inputs || p.needs_edit_hydration)
        {
            return;
        }
        let val = self.pres_edit_notes_input.read(cx).value().to_string();
        let trimmed = val.trim();
        let next_notes = (!trimmed.is_empty()).then(|| trimmed.to_string());
        let token = {
            let Some(pres) = self.active_presentation.as_mut() else {
                return;
            };
            let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
            let Some(slide) = pres.deck.slides.get_mut(idx) else {
                return;
            };
            if slide.speaker_notes == next_notes {
                return;
            }
            slide.speaker_notes = next_notes;
            pres.notes_dirty = true;
            pres.notes_save_gen = pres.notes_save_gen.wrapping_add(1);
            pres.notes_save_gen
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(600))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this
                    .active_presentation
                    .as_ref()
                    .is_some_and(|p| p.notes_dirty && p.notes_save_gen == token)
                {
                    this.flush_presentation_notes_save(cx);
                }
            });
        })
        .detach();
    }

    /// Immediately persists pending live speaker-note edits to `.deck.json`.
    pub(super) fn flush_presentation_notes_save(&mut self, cx: &mut Context<Self>) {
        let dirty = self
            .active_presentation
            .as_mut()
            .map(|p| std::mem::replace(&mut p.notes_dirty, false))
            .unwrap_or(false);
        if dirty {
            self.persist_active_presentation_deck(cx);
        }
    }

    /// Toggles the Slide Overview Grid (`G`) inside Presentation Mode.
    pub(super) fn toggle_presentation_grid(&mut self, cx: &mut Context<Self>) {
        self.commit_inline_canvas_edit_in_memory(cx);
        self.flush_presentation_notes_save(cx);
        if let Some(pres) = self.active_presentation.as_mut() {
            pres.show_grid = !pres.show_grid;
            if pres.show_grid {
                pres.selected = None;
                pres.inline_editing = None;
                pres.drag = None;
            }
            cx.notify();
        }
    }

    fn hydrate_presentation_edit_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((slide, selected)) = self.active_presentation.as_ref().and_then(|pres| {
            let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
            pres.deck
                .slides
                .get(idx)
                .cloned()
                .map(|s| (s, pres.selected.clone()))
        }) else {
            return;
        };

        if let Some(pres) = self.active_presentation.as_mut() {
            pres.hydrating_inputs = true;
        }
        let title = slide.title.clone();
        let bullets =
            if slide.layout == SlideLayout::TwoColumn && !slide.left_bullets.is_empty() {
                slide.left_bullets.join("\n")
            } else if !slide.bullets.is_empty() {
                slide.bullets.join("\n")
            } else {
                slide.left_bullets.join("\n")
            };
        let notes = slide.speaker_notes.clone().unwrap_or_default();
        self.pres_edit_title_input
            .update(cx, |s, cx| s.set_value(title, window, cx));
        self.pres_edit_bullets_input
            .update(cx, |s, cx| s.set_value(bullets, window, cx));
        self.pres_edit_notes_input
            .update(cx, |s, cx| s.set_value(notes, window, cx));

        if let Some(target) = selected {
            match target {
                CanvasTarget::Slot(SlideSlot::PrimaryImage) => {
                    let cap = slide
                        .image
                        .as_ref()
                        .and_then(|im| im.caption.clone())
                        .unwrap_or_default();
                    self.pres_edit_image_caption_input
                        .update(cx, |s, cx| s.set_value(cap, window, cx));
                }
                CanvasTarget::Element(ref id) => {
                    if let Some(el) = slide.elements.iter().find(|e| e.id() == id) {
                        match el {
                            SlideCanvasElement::Text { text, .. } => {
                                self.pres_edit_element_text_input
                                    .update(cx, |s, cx| s.set_value(text.clone(), window, cx));
                            }
                            SlideCanvasElement::Image { image, .. } => {
                                let cap = image.caption.clone().unwrap_or_default();
                                self.pres_edit_image_caption_input
                                    .update(cx, |s, cx| s.set_value(cap, window, cx));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(pres) = self.active_presentation.as_mut() {
            pres.hydrating_inputs = false;
            pres.needs_edit_hydration = false;
        }
    }

    pub(super) fn clear_presentation_selection(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit_inline_canvas_edit(window, cx);
        if let Some(pres) = self.active_presentation.as_mut() {
            pres.selected = None;
            pres.drag = None;
            pres.snap_guides = (None, None);
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Starts inline text editing directly inside a canvas text block or template text slot
    /// (triggered by double-clicking the block on the slide canvas).
    pub(super) fn begin_inline_canvas_edit(
        &mut self,
        target: CanvasTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let already_same = self
            .active_presentation
            .as_ref()
            .and_then(|p| p.inline_editing.as_ref())
            == Some(&target);
        if already_same {
            self.pres_edit_element_text_input
                .update(cx, |s, cx| s.focus(window, cx));
            return;
        }
        self.commit_inline_canvas_edit(window, cx);

        let initial_text = {
            let Some(pres) = self.active_presentation.as_mut() else {
                return;
            };
            let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
            let Some(slide) = pres.deck.slides.get(idx) else {
                return;
            };
            let Some(text) = read_editable_target_text(slide, &target) else {
                return;
            };
            pres.editing = true;
            pres.selected = Some(target.clone());
            pres.inline_editing = Some(target);
            pres.drag = None;
            pres.snap_guides = (None, None);
            pres.status_msg = Some("Editing inline · ⌘↵, Esc, or click outside to apply".into());
            text
        };

        self.pres_edit_element_text_input.update(cx, |s, cx| {
            s.set_value(initial_text, window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    /// Commits any active inline canvas text edit back into the slide spec and persists `.deck.json`.
    /// Commits any active inline canvas edit into `pres.deck` and schedules disk persistence
    /// without requiring a `&mut Window` handle.
    fn commit_inline_canvas_edit_in_memory(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(target) = self
            .active_presentation
            .as_mut()
            .and_then(|p| p.inline_editing.take())
        else {
            return false;
        };
        let raw = self.pres_edit_element_text_input.read(cx).value().to_string();
        let changed = self
            .active_presentation
            .as_ref()
            .and_then(|p| {
                let idx = p.slide_idx.min(p.deck.slides.len().saturating_sub(1));
                p.deck
                    .slides
                    .get(idx)
                    .and_then(|s| read_editable_target_text(s, &target))
            })
            .is_some_and(|prev| prev != raw);

        if changed {
            self.push_presentation_undo();
            if let Some(pres) = self.active_presentation.as_mut() {
                let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
                if let Some(slide) = pres.deck.slides.get_mut(idx) {
                    apply_editable_target_text(slide, &target, &raw);
                }
                pres.status_msg = Some("Saved text changes".into());
                pres.needs_edit_hydration = true;
            }
            self.persist_active_presentation_deck(cx);
        }
        true
    }

    pub(super) fn commit_inline_canvas_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let had_edit = self.commit_inline_canvas_edit_in_memory(cx);
        if !had_edit {
            return false;
        }
        if self
            .active_presentation
            .as_ref()
            .is_some_and(|p| p.needs_edit_hydration)
        {
            self.hydrate_presentation_edit_inputs(window, cx);
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
        true
    }

    /// Toggles inline Canvas & Quick Edit (`E`) for the current slide.
    pub(super) fn toggle_presentation_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit_inline_canvas_edit(window, cx);
        self.flush_presentation_inspector_edits(cx);
        let entering = {
            let Some(pres) = self.active_presentation.as_mut() else {
                return;
            };
            if pres.editing {
                pres.editing = false;
                pres.selected = None;
                pres.inline_editing = None;
                pres.drag = None;
                pres.snap_guides = (None, None);
                false
            } else {
                pres.editing = true;
                pres.show_grid = false;
                true
            }
        };
        if !entering {
            self.focus_handle.focus(window, cx);
            cx.notify();
            return;
        }
        self.hydrate_presentation_edit_inputs(window, cx);
        cx.notify();
    }

    /// Saves Quick Edit or selected canvas element edits back into `.deck.json` off the UI thread.
    pub(super) fn save_presentation_slide_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.commit_inline_canvas_edit(window, cx) {
            return;
        }
        let selected = self
            .active_presentation
            .as_ref()
            .and_then(|p| p.selected.clone());

        match selected {
            Some(CanvasTarget::Element(ref id))
                if self.active_presentation.as_ref().is_some_and(|p| {
                    let idx = p.slide_idx.min(p.deck.slides.len().saturating_sub(1));
                    p.deck.slides.get(idx).is_some_and(|s| {
                        s.elements
                            .iter()
                            .any(|e| matches!(e, SlideCanvasElement::Text { id: eid, .. } if eid == id))
                    })
                }) =>
            {
                let new_text = self
                    .pres_edit_element_text_input
                    .read(cx)
                    .value()
                    .trim()
                    .to_string();
                self.push_presentation_undo();
                if let Some(pres) = self.active_presentation.as_mut() {
                    let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
                    if let Some(slide) = pres.deck.slides.get_mut(idx)
                        && let Some(SlideCanvasElement::Text { text, .. }) =
                            slide.elements.iter_mut().find(|e| e.id() == id)
                    {
                        *text = if new_text.is_empty() {
                            "Text".to_string()
                        } else {
                            new_text
                        };
                    }
                    pres.status_msg = Some("Updated text block".to_string());
                }
                self.focus_handle.focus(window, cx);
                self.persist_active_presentation_deck(cx);
                cx.notify();
                return;
            }
            Some(CanvasTarget::Slot(SlideSlot::PrimaryImage)) => {
                let new_cap = self
                    .pres_edit_image_caption_input
                    .read(cx)
                    .value()
                    .trim()
                    .to_string();
                self.push_presentation_undo();
                if let Some(pres) = self.active_presentation.as_mut() {
                    let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
                    if let Some(slide) = pres.deck.slides.get_mut(idx)
                        && let Some(im) = slide.image.as_mut()
                    {
                        im.caption = (!new_cap.is_empty()).then_some(new_cap);
                    }
                    pres.status_msg = Some("Updated image caption".to_string());
                }
                self.focus_handle.focus(window, cx);
                self.persist_active_presentation_deck(cx);
                cx.notify();
                return;
            }
            Some(CanvasTarget::Element(ref id)) => {
                let new_cap = self
                    .pres_edit_image_caption_input
                    .read(cx)
                    .value()
                    .trim()
                    .to_string();
                self.push_presentation_undo();
                if let Some(pres) = self.active_presentation.as_mut() {
                    let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
                    if let Some(slide) = pres.deck.slides.get_mut(idx)
                        && let Some(SlideCanvasElement::Image { image, .. }) =
                            slide.elements.iter_mut().find(|e| e.id() == id)
                    {
                        image.caption = (!new_cap.is_empty()).then_some(new_cap);
                    }
                    pres.status_msg = Some("Updated image caption".to_string());
                }
                self.focus_handle.focus(window, cx);
                self.persist_active_presentation_deck(cx);
                cx.notify();
                return;
            }
            _ => {}
        }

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

        self.push_presentation_undo();
        if let Some(pres) = self.active_presentation.as_mut() {
            let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
            if let Some(slide) = pres.deck.slides.get_mut(idx) {
                if !new_title.is_empty() {
                    slide.title = new_title;
                }
                if slide.layout == SlideLayout::TwoColumn && !slide.left_bullets.is_empty() {
                    slide.left_bullets = new_bullets;
                } else {
                    slide.bullets = new_bullets;
                }
                slide.speaker_notes = (!new_notes.is_empty()).then_some(new_notes);
            }
            pres.status_msg = Some("Saved slide changes".to_string());
        }
        self.focus_handle.focus(window, cx);
        self.persist_active_presentation_deck(cx);
        cx.notify();
    }

    /// Adds a movable, resizable freeform text block to the current slide.
    pub(super) fn add_presentation_text_block(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit_inline_canvas_edit(window, cx);
        let at_limit = self.active_presentation.as_ref().is_some_and(|pres| {
            let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
            pres.deck
                .slides
                .get(idx)
                .is_some_and(|s| s.elements.len() >= superviser_docs::MAX_SLIDE_CANVAS_ELEMENTS)
        });
        if at_limit {
            if let Some(pres) = self.active_presentation.as_mut() {
                pres.status_msg = Some("Slide reached the 32-element canvas limit.".into());
            }
            cx.notify();
            return;
        }
        self.push_presentation_undo();
        let new_id = {
            let Some(pres) = self.active_presentation.as_mut() else {
                return;
            };
            let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
            let Some(slide) = pres.deck.slides.get_mut(idx) else {
                return;
            };
            let id = alloc_canvas_element_id(&mut pres.next_el_seq, &slide.elements, "txt", idx + 1);
            let offset = (slide.elements.len() % 5) as f32 * 0.025;
            slide.elements.push(SlideCanvasElement::Text {
                id: id.clone(),
                text: "Double-click or edit text on the right".into(),
                role: CanvasTextRole::Body,
                align: CanvasTextAlign::Left,
                font_scale: Some(1.0),
                rect: SlideRect::new(0.28 + offset, 0.36 + offset, 0.42, 0.16)
                    .clamped(MIN_BLOCK_W, MIN_BLOCK_H),
            });
            pres.editing = true;
            pres.selected = Some(CanvasTarget::Element(id.clone()));
            pres.inline_editing = Some(CanvasTarget::Element(id.clone()));
            pres.status_msg = Some("Added text block — type directly or drag to move".into());
            id
        };
        self.hydrate_presentation_edit_inputs(window, cx);
        let _ = new_id;
        self.pres_edit_element_text_input
            .update(cx, |s, cx| s.focus(window, cx));
        self.persist_active_presentation_deck(cx);
        cx.notify();
    }

    /// Opens a native file chooser to add image(s) onto the current slide.
    pub(super) fn choose_presentation_slide_image(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Add image to slide".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            if paths.is_empty() {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.drop_images_onto_active_slide(paths, None, window, cx);
            });
        })
        .detach();
    }

    /// Safely copies dropped/picked image files into `<project>/assets/` off the UI thread,
    /// decodes them for Metal GPUI rendering, and places them onto the active slide at `drop_center`.
    pub(super) fn drop_images_onto_active_slide(
        &mut self,
        paths: Vec<PathBuf>,
        drop_center: Option<(f32, f32)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let supported: Vec<PathBuf> = paths
            .into_iter()
            .filter(|p| attachments::is_supported_image_path(p))
            .collect();
        if supported.is_empty() {
            if let Some(pres) = self.active_presentation.as_mut() {
                pres.status_msg =
                    Some("Unsupported file — drop PNG, JPG, WebP, GIF, AVIF, or JXL images.".into());
                cx.notify();
            }
            return;
        }
        let Some((project_root, deck_path, slide_idx)) =
            self.active_presentation
                .as_ref()
                .map(|p| (p.project_root.clone(), p.path.clone(), p.slide_idx))
        else {
            return;
        };
        if let Some(pres) = self.active_presentation.as_mut() {
            pres.status_msg = Some("Adding image to slide…".into());
        }
        cx.notify();

        let center = drop_center.unwrap_or((0.50, 0.46));
        let root_bg = project_root.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let Ok(canon_root) = std::fs::canonicalize(&root_bg) else {
                let _ = tx.send(Err("Could not resolve project folder.".to_string()));
                return;
            };
            let mut imported = Vec::new();
            let mut errs = Vec::new();
            for src in supported {
                match attachments::copy_image_path_into_project(&src, &canon_root) {
                    Ok((_dest, rel)) => {
                        if let Some((img, dims)) = load_single_slide_image(&canon_root, &rel) {
                            imported.push((rel, img, dims));
                        } else {
                            errs.push(format!("Could not decode {rel}"));
                        }
                    }
                    Err(e) => errs.push(format!("{e:#}")),
                }
            }
            let _ = tx.send(Ok((imported, errs)));
        });

        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok((imported, errs)) => {
                        if imported.is_empty() {
                            if let Some(pres) = this.active_presentation.as_mut()
                                && pres.path == deck_path
                            {
                                pres.status_msg = Some(
                                    errs.first()
                                        .cloned()
                                        .unwrap_or_else(|| "Could not import dropped image.".into()),
                                );
                            }
                            cx.notify();
                            return;
                        }
                        if this
                            .active_presentation
                            .as_ref()
                            .is_none_or(|p| p.path != deck_path)
                        {
                            return;
                        }
                        this.commit_inline_canvas_edit(window, cx);
                        this.push_presentation_undo();
                        let count = imported.len();
                        let mut first_rel = String::new();
                        if let Some(pres) = this.active_presentation.as_mut() {
                            let idx = slide_idx.min(pres.deck.slides.len().saturating_sub(1));
                            let mut last_target = None;
                            for (i, (rel, gpui_img, dims)) in imported.into_iter().enumerate() {
                                if i == 0 {
                                    first_rel = rel.clone();
                                }
                                pres.slide_images.insert(rel.clone(), gpui_img);
                                if let Some(d) = dims {
                                    pres.image_dims.insert(rel.clone(), d);
                                }
                                let rect = compute_dropped_image_rect(center, dims, i);
                                if let Some(slide) = pres.deck.slides.get_mut(idx) {
                                    let prefer_primary_slot = slide.image.is_none()
                                        && count == 1
                                        && !matches!(
                                            slide.layout,
                                            SlideLayout::Section | SlideLayout::Quote
                                        )
                                        && !(slide.layout == SlideLayout::TwoColumn
                                            && (!slide.right_bullets.is_empty()
                                                || !slide.charts.is_empty()
                                                || slide.table.is_some()));
                                    if prefer_primary_slot {
                                        slide.image = Some(DeckImage {
                                            path: rel,
                                            alt: None,
                                            caption: None,
                                            fit: DeckImageFit::Contain,
                                            rect: Some(rect),
                                        });
                                        last_target = Some(CanvasTarget::Slot(SlideSlot::PrimaryImage));
                                    } else if slide.elements.len()
                                        < superviser_docs::MAX_SLIDE_CANVAS_ELEMENTS
                                    {
                                        let id = alloc_canvas_element_id(
                                            &mut pres.next_el_seq,
                                            &slide.elements,
                                            "img",
                                            idx + 1,
                                        );
                                        slide.elements.push(SlideCanvasElement::Image {
                                            id: id.clone(),
                                            image: DeckImage {
                                                path: rel,
                                                alt: None,
                                                caption: None,
                                                fit: DeckImageFit::Contain,
                                                rect: None,
                                            },
                                            rect,
                                        });
                                        last_target = Some(CanvasTarget::Element(id));
                                    }
                                }
                            }
                            pres.editing = true;
                            pres.show_grid = false;
                            if pres.slide_idx == idx {
                                pres.selected = last_target;
                            }
                            pres.status_msg = Some(if count == 1 {
                                format!("Placed {first_rel} on slide — drag to move or resize")
                            } else {
                                format!("Placed {count} images in assets/ on slide")
                            });
                        }
                        this.hydrate_presentation_edit_inputs(window, cx);
                        this.persist_active_presentation_deck(cx);
                        this.refresh_workspace_files(cx);
                    }
                    Err(e) => {
                        if let Some(pres) = this.active_presentation.as_mut()
                            && pres.path == deck_path
                        {
                            pres.status_msg = Some(format!("Image drop failed: {e}"));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn reset_active_slide_layout(&mut self, cx: &mut Context<Self>) {
        self.push_presentation_undo();
        if let Some(pres) = self.active_presentation.as_mut() {
            let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
            if let Some(slide) = pres.deck.slides.get_mut(idx) {
                slide.layout_overrides = None;
                if let Some(im) = slide.image.as_mut() {
                    im.rect = None;
                }
            }
            pres.snap_guides = (None, None);
            pres.status_msg = Some("Reset slide layout to automatic template".into());
        }
        self.persist_active_presentation_deck(cx);
        cx.notify();
    }

    pub(super) fn nudge_selected_canvas_item(&mut self, dx: f32, dy: f32, cx: &mut Context<Self>) {
        let Some((target, next_rect)) = self.active_presentation.as_ref().and_then(|pres| {
            let target = pres.selected.clone()?;
            let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
            let slide = pres.deck.slides.get(idx)?;
            let r = current_target_rect(slide, &target)?;
            let next = SlideRect::new(r.x + dx, r.y + dy, r.w, r.h)
                .clamped(MIN_BLOCK_W, MIN_BLOCK_H);
            Some((target, next))
        }) else {
            return;
        };
        self.push_presentation_undo();
        if let Some(pres) = self.active_presentation.as_mut() {
            let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
            if let Some(slide) = pres.deck.slides.get_mut(idx) {
                set_target_rect(slide, &target, next_rect);
            }
        }
        self.persist_active_presentation_deck(cx);
        cx.notify();
    }

    pub(super) fn delete_selected_canvas_item(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self
            .active_presentation
            .as_ref()
            .and_then(|p| p.selected.clone())
        else {
            return;
        };
        match target {
            CanvasTarget::Element(ref id) => {
                self.push_presentation_undo();
                if let Some(pres) = self.active_presentation.as_mut() {
                    let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
                    if let Some(slide) = pres.deck.slides.get_mut(idx) {
                        slide.elements.retain(|e| e.id() != id);
                    }
                    pres.selected = None;
                    pres.inline_editing = None;
                    pres.status_msg = Some("Removed canvas element".into());
                }
                self.hydrate_presentation_edit_inputs(window, cx);
                self.persist_active_presentation_deck(cx);
                cx.notify();
            }
            CanvasTarget::Slot(SlideSlot::PrimaryImage) => {
                self.push_presentation_undo();
                if let Some(pres) = self.active_presentation.as_mut() {
                    let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
                    if let Some(slide) = pres.deck.slides.get_mut(idx) {
                        slide.image = None;
                    }
                    pres.selected = None;
                    pres.status_msg = Some("Removed slide image".into());
                }
                self.hydrate_presentation_edit_inputs(window, cx);
                self.persist_active_presentation_deck(cx);
                cx.notify();
            }
            _ => {}
        }
    }

    pub(super) fn update_selected_element_style(
        &mut self,
        mutate: impl FnOnce(&mut SlideSpec, &CanvasTarget),
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self
            .active_presentation
            .as_ref()
            .and_then(|p| p.selected.clone())
        else {
            return;
        };
        self.push_presentation_undo();
        if let Some(pres) = self.active_presentation.as_mut() {
            let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
            if let Some(slide) = pres.deck.slides.get_mut(idx) {
                mutate(slide, &target);
            }
        }
        self.persist_active_presentation_deck(cx);
        cx.notify();
    }

    fn start_canvas_drag(
        &mut self,
        target: CanvasTarget,
        mode: CanvasDragMode,
        mouse_pos: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit_inline_canvas_edit(window, cx);
        let drag_state = {
            let Some(pres) = self.active_presentation.as_ref() else {
                return;
            };
            let Some(bounds) = pres.stage_bounds.get() else {
                return;
            };
            if bounds.size.width.as_f32() < 40.0 || bounds.size.height.as_f32() < 40.0 {
                return;
            }
            let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
            let Some(slide) = pres.deck.slides.get(idx) else {
                return;
            };
            let Some(start_rect) = current_target_rect(slide, &target) else {
                return;
            };
            let img_path = match &target {
                CanvasTarget::Slot(SlideSlot::PrimaryImage) => {
                    slide.image.as_ref().map(|im| im.path.as_str())
                }
                CanvasTarget::Element(id) => slide.elements.iter().find_map(|el| match el {
                    SlideCanvasElement::Image { id: eid, image, .. } if eid == id => {
                        Some(image.path.as_str())
                    }
                    _ => None,
                }),
                _ => None,
            };
            let aspect_ratio = img_path
                .and_then(|p| pres.image_dims.get(p).copied())
                .filter(|&(w, h)| w > 0 && h > 0)
                .map(|(w, h)| (h as f32 / w as f32) * (CANONICAL_STAGE_W / CANONICAL_STAGE_H));
            CanvasDragState {
                target: target.clone(),
                mode,
                start_mouse: mouse_pos,
                start_rect,
                stage_bounds: bounds,
                aspect_ratio,
                moved: false,
                undo_recorded: false,
            }
        };
        if let Some(pres) = self.active_presentation.as_mut() {
            pres.selected = Some(target);
            pres.drag = Some(drag_state);
        }
        self.hydrate_presentation_edit_inputs(window, cx);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn handle_canvas_mouse_move(
        &mut self,
        ev: &gpui_kit::MouseMoveEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self
            .active_presentation
            .as_ref()
            .and_then(|p| p.drag.clone())
        else {
            return;
        };
        if ev.pressed_button != Some(MouseButton::Left) {
            self.finish_canvas_drag(cx);
            return;
        }
        let stage_w = drag.stage_bounds.size.width.as_f32().max(1.0);
        let stage_h = drag.stage_bounds.size.height.as_f32().max(1.0);
        let dx = (ev.position.x.as_f32() - drag.start_mouse.x.as_f32()) / stage_w;
        let dy = (ev.position.y.as_f32() - drag.start_mouse.y.as_f32()) / stage_h;
        if !drag.moved && dx.abs() < 0.0025 && dy.abs() < 0.0025 {
            return;
        }

        if !drag.undo_recorded {
            self.push_presentation_undo();
            if let Some(pres) = self.active_presentation.as_mut()
                && let Some(d) = pres.drag.as_mut()
            {
                d.undo_recorded = true;
            }
        }

        let Some(pres) = self.active_presentation.as_mut() else {
            return;
        };
        let idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
        let Some(slide) = pres.deck.slides.get_mut(idx) else {
            return;
        };

        let (next_rect, gx, gy) = match drag.mode {
            CanvasDragMode::Move => {
                let raw = SlideRect::new(
                    drag.start_rect.x + dx,
                    drag.start_rect.y + dy,
                    drag.start_rect.w,
                    drag.start_rect.h,
                );
                let (snap_xs, snap_ys) = collect_snap_candidates(slide, &drag.target);
                snap_moved_rect(raw, &snap_xs, &snap_ys, !ev.modifiers.alt)
            }
            CanvasDragMode::Resize(corner) => {
                let lock = if ev.modifiers.shift {
                    drag.aspect_ratio
                        .or_else(|| Some(drag.start_rect.h / drag.start_rect.w.max(0.01)))
                } else {
                    None
                };
                (
                    apply_resize_delta(drag.start_rect, corner, dx, dy, lock),
                    None,
                    None,
                )
            }
        };

        set_target_rect(slide, &drag.target, next_rect);
        pres.snap_guides = (gx, gy);
        if let Some(d) = pres.drag.as_mut() {
            d.moved = true;
        }
        self.sync_external_stage(cx);
        cx.notify();
    }

    fn finish_canvas_drag(&mut self, cx: &mut Context<Self>) {
        let should_save = if let Some(pres) = self.active_presentation.as_mut() {
            pres.snap_guides = (None, None);
            let moved = pres.drag.take().is_some_and(|d| d.moved);
            if moved {
                pres.status_msg = Some("Saved canvas layout".into());
            }
            moved
        } else {
            false
        };
        if should_save {
            self.persist_active_presentation_deck(cx);
        }
        cx.notify();
    }

    /// Switches the active presentation's visual style live and persists it to `.deck.json`.
    pub(super) fn set_presentation_theme(&mut self, theme: DeckTheme, cx: &mut Context<Self>) {
        let already = self
            .active_presentation
            .as_ref()
            .is_none_or(|p| p.deck.theme == theme);
        if already {
            return;
        }
        self.push_presentation_undo();
        if let Some(pres) = self.active_presentation.as_mut() {
            pres.deck.theme = theme;
            pres.status_msg = Some(format!("Style set to {}", theme.label()));
        }
        self.persist_active_presentation_deck(cx);
        cx.notify();
    }

    /// Exports the active presentation to a 16:9 vector PDF off the UI thread and opens it in the OS PDF viewer.
    pub(super) fn export_active_presentation_pdf(&mut self, cx: &mut Context<Self>) {
        self.commit_inline_canvas_edit_in_memory(cx);
        self.flush_presentation_notes_save(cx);
        let Some((root, deck_path, deck_snapshot)) = self
            .active_presentation
            .as_ref()
            .map(|p| (p.project_root.clone(), p.path.clone(), p.deck.clone()))
        else {
            return;
        };
        if let Some(pres) = self.active_presentation.as_mut() {
            pres.status_msg = Some("Exporting PDF…".to_string());
        }
        cx.notify();

        let active_proj = self.active_project();
        let target_path = deck_path.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = match active_proj.as_ref() {
                Some(proj) if proj.main() == root.as_path() => {
                    export_project_presentation_pdf_from_deck_for_project(
                        proj,
                        &deck_path,
                        &deck_snapshot,
                    )
                }
                _ => export_project_presentation_pdf_from_deck(&root, &deck_path, &deck_snapshot),
            }
            .map_err(|e| format!("{e:#}"));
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
        if pres.needs_edit_hydration {
            let entity = cx.entity().downgrade();
            window.defer(cx, move |window, cx| {
                if let Some(view) = entity.upgrade() {
                    view.update(cx, |this, cx| {
                        if this
                            .active_presentation
                            .as_ref()
                            .is_some_and(|p| p.needs_edit_hydration)
                        {
                            this.hydrate_presentation_edit_inputs(window, cx);
                        }
                    });
                }
            });
        }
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
        let style = slide_visual_style(pres.deck.theme);
        let sp = style.palette;
        let is_dark = style.is_dark;
        let is_fullscreen = window.is_fullscreen();
        let has_notes = slide
            .speaker_notes
            .as_deref()
            .is_some_and(|n| !n.trim().is_empty());

        let voice_live_pill = self.render_voice_live_privacy_pill("pres-voice-live-pill", sp, cx);
        let has_external_stage = pres.external_stage.is_some();
        let has_external_display = !external_displays_for(window, cx).is_empty();
        let pure_fullscreen =
            should_use_fullscreen_auto_hud(is_fullscreen, pres.editing, pres.show_grid, has_external_stage);
        let show_presenter_console = has_external_stage && !pres.editing && !pres.show_grid;
        let elapsed_label = pres
            .external_stage
            .as_ref()
            .map(|s| format_elapsed_clock(s.started_at.elapsed().as_secs()));

        let backdrop: Hsla = if pure_fullscreen {
            if is_dark {
                rgb(0x000000).into()
            } else {
                rgb(0x0b0c0e).into()
            }
        } else if is_dark {
            rgb(0x08090a).into()
        } else {
            rgb(0xe3e6ec).into()
        };

        // Compact Style Picker Popover in top bar
        let active_theme = pres.deck.theme;
        let ent_style = cx.entity().clone();
        let style_picker = Popover::new("pres-style-picker-pop")
            .anchor(Anchor::TopRight)
            .arrow(false)
            .trigger(StylePickerTrigger {
                theme: active_theme,
                sp,
                selected: false,
            })
            .content(move |_, _, cx| {
                let pop_state = cx.entity().downgrade();
                let ent = ent_style.clone();
                let mut grid = h_flex().w(px(396.0)).flex_wrap().gap_2();
                for &theme in DeckTheme::all() {
                    let st = slide_visual_style(theme);
                    let t_spec = theme.style_spec();
                    let t_bg: Hsla = rgb(t_spec.bg).into();
                    let t_accent: Hsla = rgb(t_spec.accent).into();
                    let t_text: Hsla = rgb(t_spec.text).into();
                    let t_muted: Hsla = rgb(t_spec.muted).into();
                    let t_border: Hsla = rgb(t_spec.border).into();
                    let is_cur = theme == active_theme;
                    let ent_pick = ent.clone();
                    let pop_pick = pop_state.clone();

                    let preview = div()
                        .relative()
                        .w_full()
                        .h(px(58.0))
                        .rounded(px(t_spec.card_radius.min(6.0)))
                        .bg(t_bg)
                        .border_1()
                        .border_color(t_border)
                        .overflow_hidden()
                        .child(render_mini_motif_preview(t_spec.accent_motif, t_accent, t_border))
                        .child(
                            v_flex()
                                .px_2p5()
                                .pt_2()
                                .gap_1()
                                .child(
                                    div()
                                        .text_size(px(15.0))
                                        .line_height(px(17.0))
                                        .font_family(st.heading_font)
                                        .font_weight(gpui_kit::FontWeight::BOLD)
                                        .text_color(t_text)
                                        .child("Aa  Slide Title"),
                                )
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            div()
                                                .w(px(28.0))
                                                .h(px(3.0))
                                                .rounded_full()
                                                .bg(t_accent),
                                        )
                                        .child(
                                            div()
                                                .w(px(54.0))
                                                .h(px(2.5))
                                                .rounded_full()
                                                .bg(t_muted.opacity(0.55)),
                                        ),
                                ),
                        );

                    grid = grid.child(
                        v_flex()
                            .id(SharedString::from(format!("pres-style-opt-{theme:?}")))
                            .w(px(192.0))
                            .p_1p5()
                            .gap_1()
                            .cursor_pointer()
                            .rounded(px(8.0))
                            .bg(if is_cur {
                                sp.accent.opacity(0.14)
                            } else {
                                sp.surface_subtle
                            })
                            .border_1()
                            .border_color(if is_cur { sp.accent } else { sp.line })
                            .hover(move |d| d.border_color(sp.accent.opacity(0.8)))
                            .on_click(move |_, window, cx| {
                                if let Some(pop) = pop_pick.upgrade() {
                                    pop.update(cx, |s, cx| s.dismiss(window, cx));
                                }
                                ent_pick.update(cx, |this, cx| {
                                    this.set_presentation_theme(theme, cx);
                                });
                            })
                            .child(preview)
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .px_0p5()
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(sp.text)
                                            .child(theme.label()),
                                    )
                                    .when(is_cur, |row| {
                                        row.child(
                                            Icon::new(IconName::Check)
                                                .size(px(11.0))
                                                .text_color(sp.accent),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .px_0p5()
                                    .text_size(px(9.5))
                                    .text_color(sp.muted)
                                    .truncate()
                                    .child(theme.subtitle()),
                            ),
                    );
                }

                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .px_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(sp.text)
                                    .child("Presentation Style & Typography"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(sp.muted)
                                    .child("Synced with 16:9 PDF"),
                            ),
                    )
                    .child(grid)
            });

        // Top control bar (docked in windowed/console/edit/grid; floating auto-hide pill in single-display fullscreen)
        let top_bar_left_pad = crate::design::traffic_light_left_padding(window);
        let top_bar_inner = h_flex()
            .when(!pure_fullscreen, |bar| {
                bar.w_full()
                    .min_h(px(42.0))
                    .pl(top_bar_left_pad)
                    .pr_5()
                    .py_2()
                    .bg(sp.panel.opacity(0.95))
                    .border_b_1()
                    .border_color(sp.line)
            })
            .when(pure_fullscreen, |bar| {
                bar.max_w(px(1160.0))
                    .px_4()
                    .py_2()
                    .rounded(px(12.0))
                    .bg(sp.panel.opacity(0.92))
                    .border_1()
                    .border_color(sp.line)
                    .shadow(crate::design::shadow::frame_lifted(is_dark))
            })
            .flex_wrap()
            .justify_between()
            .items_center()
            .gap_x_3()
            .gap_y_1p5()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_w(px(180.0))
                    .gap_2()
                    .items_center()
                    .child(
                        Icon::new(IconName::Presentation)
                            .size(px(15.0))
                            .flex_shrink_0()
                            .text_color(sp.accent),
                    )
                    .when_some(voice_live_pill, |row, pill| row.child(pill))
                    .when(has_external_stage, |row| {
                        row.child(
                            h_flex()
                                .px_2()
                                .py(px(2.0))
                                .gap_1()
                                .items_center()
                                .rounded_full()
                                .bg(sp.good.opacity(0.18))
                                .border_1()
                                .border_color(sp.good.opacity(0.55))
                                .flex_shrink_0()
                                .child(div().size(px(6.5)).rounded_full().bg(sp.good))
                                .child(
                                    div()
                                        .text_size(px(10.0))
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(sp.good)
                                        .child("EXTERNAL LIVE"),
                                ),
                        )
                    })
                    .when_some(elapsed_label.clone(), |row, clock| {
                        row.child(
                            div()
                                .id("pres-external-timer")
                                .cursor_pointer()
                                .px_2()
                                .py(px(2.0))
                                .rounded_full()
                                .bg(sp.surface_subtle)
                                .border_1()
                                .border_color(sp.line)
                                .text_xs()
                                .font_family(style.mono_font)
                                .text_color(sp.text)
                                .flex_shrink_0()
                                .tooltip(|w, cx| Tooltip::new("Click to reset presentation timer").build(w, cx))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.reset_external_presentation_timer(cx);
                                }))
                                .child(clock),
                        )
                    })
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
                            .font_family(style.mono_font)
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
                    .child(style_picker)
                    .child(
                        pres_chrome_btn(
                            "pres-toggle-grid",
                            Some(IconName::LayoutGrid),
                            Some("Grid"),
                            Some("Slide overview grid (G)"),
                            if pres.show_grid {
                                PresBtnKind::Selected
                            } else {
                                PresBtnKind::Normal
                            },
                            false,
                            style,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_presentation_grid(cx);
                        })),
                    )
                    .child(
                        pres_chrome_btn(
                            "pres-toggle-edit",
                            Some(IconName::Pencil),
                            Some("Edit"),
                            Some("Edit slide canvas & text (E)"),
                            if pres.editing {
                                PresBtnKind::Selected
                            } else {
                                PresBtnKind::Normal
                            },
                            false,
                            style,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_presentation_edit(window, cx);
                        })),
                    )
                    .when(!show_presenter_console, |row| {
                        row.child(
                            pres_chrome_btn(
                                "pres-toggle-notes",
                                Some(IconName::BookOpen),
                                Some(if has_notes { "Notes •" } else { "Notes" }),
                                Some("Toggle editable speaker notes (N)"),
                                if pres.show_notes {
                                    PresBtnKind::Selected
                                } else {
                                    PresBtnKind::Normal
                                },
                                false,
                                style,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_presentation_notes(window, cx);
                            })),
                        )
                    })
                    .child(
                        pres_chrome_btn(
                            "pres-export-pdf",
                            Some(IconName::Download),
                            Some("Export PDF"),
                            Some("Export crisp 16:9 vector PDF and open"),
                            PresBtnKind::Normal,
                            false,
                            style,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.export_active_presentation_pdf(cx);
                        })),
                    )
                    .child(
                        pres_chrome_btn(
                            "pres-fullscreen",
                            Some(if has_external_stage || is_fullscreen {
                                IconName::Minimize
                            } else {
                                IconName::Maximize
                            }),
                            Some(if has_external_stage {
                                "Stop external"
                            } else if is_fullscreen {
                                "Windowed"
                            } else if has_external_display {
                                "External screen"
                            } else {
                                "Full screen"
                            }),
                            Some(if has_external_stage {
                                "End external display presentation (F)"
                            } else if has_external_display {
                                "Present full screen on external display with Presenter Overview here (F · ⇧F for this screen)"
                            } else {
                                "Toggle full screen with auto-hide controls (F)"
                            }),
                            if has_external_stage {
                                PresBtnKind::Selected
                            } else {
                                PresBtnKind::Normal
                            },
                            false,
                            style,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_presentation_fullscreen(window, cx);
                        })),
                    )
                    .when(!has_external_stage && has_external_display && !is_fullscreen, |row| {
                        row.child(
                            pres_chrome_btn(
                                "pres-local-fullscreen",
                                Some(IconName::Maximize),
                                Some("This screen"),
                                Some("Full screen on this display with auto-hide controls (⇧F)"),
                                PresBtnKind::Ghost,
                                false,
                                style,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_local_presentation_fullscreen(window, cx);
                            })),
                        )
                    })
                    .child(
                        pres_chrome_btn(
                            "pres-close",
                            Some(IconName::Close),
                            Some("Esc"),
                            Some("Exit Presentation Mode (Esc)"),
                            PresBtnKind::Ghost,
                            false,
                            style,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_presentation(window, cx);
                        })),
                    ),
            );

        // Compute exact 16:9 stage dimensions & canonical 960×540 scale factor!
        let vp = window.viewport_size();
        let vp_w: f32 = vp.width.into();
        let vp_h: f32 = vp.height.into();
        let (stage_px, stage_py, card_w, card_h) = if pure_fullscreen {
            let notes_h = if pres.show_notes { 132.0 } else { 0.0 };
            let avail_w = vp_w.max(360.0);
            let avail_h = (vp_h - notes_h).max(220.0);
            let cw = avail_w.min(avail_h * (CANONICAL_STAGE_W / CANONICAL_STAGE_H));
            let ch = cw * (CANONICAL_STAGE_H / CANONICAL_STAGE_W);
            (0.0, 0.0, cw, ch)
        } else if show_presenter_console {
            let left_w = ((vp_w - 56.0) * 0.58).max(360.0);
            let left_h = (vp_h - 246.0).max(200.0);
            let cw = left_w.min(left_h * (CANONICAL_STAGE_W / CANONICAL_STAGE_H));
            let ch = cw * (CANONICAL_STAGE_H / CANONICAL_STAGE_W);
            (20.0, 14.0, cw, ch)
        } else {
            let spx = if is_fullscreen { 20.0 } else { 28.0 };
            let spy = if is_fullscreen { 12.0 } else { 20.0 };
            let edit_reserve = if pres.editing { 344.0 } else { 0.0 };
            let edit_bar_reserve = if pres.editing { 38.0 } else { 0.0 };
            let notes_reserve = if pres.show_notes { 132.0 } else { 0.0 };
            let avail_w = (vp_w - spx * 2.0 - edit_reserve).max(360.0);
            let avail_h = (vp_h - 106.0 - spy * 2.0 - edit_bar_reserve - notes_reserve).max(220.0);
            let cw = avail_w.min(avail_h * (CANONICAL_STAGE_W / CANONICAL_STAGE_H));
            let ch = cw * (CANONICAL_STAGE_H / CANONICAL_STAGE_W);
            (spx, spy, cw, ch)
        };
        let scale = (card_w / CANONICAL_STAGE_W).clamp(0.45, 4.0);

        let slide_footer = self.render_slide_footer(pres, slide, idx, total, style, scale, cx);
        let stage_bounds_cell = pres.stage_bounds.clone();
        let drop_accent = sp.accent;

        let use_positioned_canvas = pres.editing || slide.has_custom_slot_layout();
        let stage_surface: Div = if use_positioned_canvas {
            self.render_positioned_slide_stage(
                pres, slide, idx, style, card_w, card_h, scale, cx,
            )
        } else {
            let mut layer = div()
                .relative()
                .w_full()
                .h_full()
                .overflow_hidden()
                .child(render_auto_slide_body(
                    &pres.deck,
                    slide,
                    idx,
                    &pres.slide_images,
                    style,
                    scale,
                ));
            for el in &slide.elements {
                layer = layer.child(render_readonly_canvas_element(
                    el,
                    &pres.slide_images,
                    style,
                    card_w,
                    card_h,
                    scale,
                ));
            }
            layer
        };

        // Live alignment snap guides painted during active drag
        let (guide_x, guide_y) = pres.snap_guides;
        let slide_card = div()
            .id(("pres-slide-card", idx))
            .relative()
            .w(px(card_w))
            .h(px(card_h))
            .flex_shrink_0()
            .bg(sp.bg)
            .when(!pure_fullscreen, |c| {
                c.rounded(px((style.card_radius * scale).clamp(2.0, 20.0)))
                    .border_1()
                    .border_color(sp.line)
                    .shadow(crate::design::shadow::frame_lifted(is_dark))
            })
            .overflow_hidden()
            .can_drop(|value, _, _| {
                value.downcast_ref::<ExternalPaths>().is_some_and(|paths| {
                    paths
                        .paths()
                        .iter()
                        .any(|path| attachments::is_supported_image_path(path))
                })
            })
            .drag_over::<ExternalPaths>(move |st, paths, _, _| {
                if paths
                    .paths()
                    .iter()
                    .any(|path| attachments::is_supported_image_path(path))
                {
                    st.border_2()
                        .border_color(drop_accent)
                        .bg(drop_accent.opacity(0.08))
                } else {
                    st
                }
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                let mouse = window.mouse_position();
                let center = this
                    .active_presentation
                    .as_ref()
                    .and_then(|p| p.stage_bounds.get())
                    .filter(|b| b.size.width.as_f32() > 40.0 && b.size.height.as_f32() > 40.0)
                    .map(|b| {
                        let nx = ((mouse.x - b.origin.x).as_f32() / b.size.width.as_f32())
                            .clamp(0.12, 0.88);
                        let ny = ((mouse.y - b.origin.y).as_f32() / b.size.height.as_f32())
                            .clamp(0.14, 0.78);
                        (nx, ny)
                    });
                this.drop_images_onto_active_slide(paths.paths().to_vec(), center, window, cx);
                cx.stop_propagation();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if this.active_presentation.as_ref().is_some_and(|p| p.editing) {
                        this.clear_presentation_selection(window, cx);
                    } else {
                        this.focus_handle.focus(window, cx);
                    }
                    cx.stop_propagation();
                }),
            )
            // Zero-cost bounds tracker for exact screen <-> normalized 16:9 coordinate mapping
            .child(
                canvas(
                    move |bounds: Bounds<Pixels>, _, _| {
                        stage_bounds_cell.set(Some(bounds));
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            // Decorative style motif frame (1:1 parity with PDF)
            .child(render_stage_motif_gpui(style, scale))
            // Main slide content layer
            .child(stage_surface)
            // Footer pinned to bottom of the 16:9 slide
            .child(slide_footer)
            // Snap guides overlay
            .when_some(guide_x, |card, gx| {
                card.child(
                    div()
                        .absolute()
                        .left(px(gx * card_w))
                        .top_0()
                        .bottom_0()
                        .w(px(1.0))
                        .bg(sp.accent.opacity(0.8)),
                )
            })
            .when_some(guide_y, |card, gy| {
                card.child(
                    div()
                        .absolute()
                        .top(px(gy * card_h))
                        .left_0()
                        .right_0()
                        .h(px(1.0))
                        .bg(sp.accent.opacity(0.8)),
                )
            });

        // Slide progress dots (used in docked nav bar or floating fullscreen HUD)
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
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.presentation_jump_in(i, window, cx);
                    })),
            );
        }

        let stage_content: Div = if pres.show_grid {
            self.render_slide_grid(pres, idx, style, cx)
        } else if show_presenter_console {
            self.render_presenter_overview_console(
                pres, slide, idx, total, style, slide_card, vp_w, vp_h, cx,
            )
        } else if pres.editing {
            let canvas_toolbar = h_flex()
                .w(px(card_w))
                .justify_between()
                .items_center()
                .gap_2()
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            pres_chrome_btn(
                                "pres-add-text",
                                Some(IconName::Plus),
                                Some("Text"),
                                Some("Add movable text block onto slide"),
                                PresBtnKind::Normal,
                                false,
                                style,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_presentation_text_block(window, cx);
                            })),
                        )
                        .child(
                            pres_chrome_btn(
                                "pres-add-image",
                                Some(IconName::Upload),
                                Some("Image"),
                                Some("Pick image (or drag & drop from Finder onto slide)"),
                                PresBtnKind::Normal,
                                false,
                                style,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.choose_presentation_slide_image(window, cx);
                            })),
                        )
                        .child(
                            pres_chrome_btn(
                                "pres-reset-layout",
                                Some(IconName::RotateCcw),
                                Some("Reset layout"),
                                Some("Restore automatic template positioning for this slide"),
                                PresBtnKind::Ghost,
                                !slide.has_custom_slot_layout(),
                                style,
                            )
                            .when(slide.has_custom_slot_layout(), |b| {
                                b.on_click(cx.listener(|this, _, _, cx| {
                                    this.reset_active_slide_layout(cx);
                                }))
                            }),
                        ),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(sp.muted)
                                .child("Drag blocks · double-click text · drop images onto slide"),
                        )
                        .child(
                            pres_chrome_btn(
                                "pres-undo",
                                Some(IconName::Undo2),
                                None,
                                Some("Undo (⌘Z)"),
                                PresBtnKind::Ghost,
                                pres.undo_stack.is_empty(),
                                style,
                            )
                            .when(!pres.undo_stack.is_empty(), |b| {
                                b.on_click(cx.listener(|this, _, window, cx| {
                                    this.undo_presentation_edit(window, cx);
                                }))
                            }),
                        )
                        .child(
                            pres_chrome_btn(
                                "pres-redo",
                                Some(IconName::Redo2),
                                None,
                                Some("Redo (⇧⌘Z)"),
                                PresBtnKind::Ghost,
                                pres.redo_stack.is_empty(),
                                style,
                            )
                            .when(!pres.redo_stack.is_empty(), |b| {
                                b.on_click(cx.listener(|this, _, window, cx| {
                                    this.redo_presentation_edit(window, cx);
                                }))
                            }),
                        ),
                );

            let edit_panel = self.render_edit_inspector(
                pres,
                slide,
                idx,
                card_h + 34.0,
                style,
                !pres.show_notes && !show_presenter_console,
                cx,
            );
            h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .px(px(stage_px))
                .py(px(stage_py))
                .gap_4()
                .items_center()
                .justify_center()
                .child(v_flex().gap_2().items_center().child(canvas_toolbar).child(slide_card))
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
            .occlude()
            .w_full()
            .h_full()
            .bg(backdrop)
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_mouse_move(cx.listener(move |this, ev: &gpui_kit::MouseMoveEvent, window, cx| {
                this.handle_canvas_mouse_move(ev, cx);
                let is_pure = this.active_presentation.as_ref().is_some_and(|p| {
                    should_use_fullscreen_auto_hud(
                        window.is_fullscreen(),
                        p.editing,
                        p.show_grid,
                        p.external_stage.is_some(),
                    )
                });
                if is_pure {
                    this.reveal_fullscreen_hud(ev.position, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.finish_canvas_drag(cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.finish_canvas_drag(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if !this.active_presentation.as_ref().is_some_and(|p| p.editing) {
                        this.focus_handle.focus(window, cx);
                    }
                    cx.stop_propagation();
                }),
            );

        let mut top_bar_slot = Some(top_bar_inner);
        let mut dots_slot = Some(dots);

        if !pure_fullscreen
            && let Some(bar) = top_bar_slot.take()
        {
            overlay = overlay.child(bar);
        }
        overlay = overlay.child(stage_content);

        if pres.show_notes && !show_presenter_console {
            overlay = overlay.child(
                v_flex()
                    .w_full()
                    .h(px(136.0))
                    .flex_shrink_0()
                    .px_6()
                    .py_2p5()
                    .gap_1p5()
                    .bg(sp.surface_subtle)
                    .border_t_1()
                    .border_color(sp.line)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(sp.accent)
                                    .child(format!("SPEAKER NOTES · SLIDE {}", idx + 1)),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(sp.muted)
                                    .child("Editable · auto-saves to .deck.json (Esc to return to slides)"),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(
                                Textarea::new(&self.pres_edit_notes_input)
                                    .h_full()
                                    .w_full(),
                            ),
                    ),
            );
        }

        if !pure_fullscreen && !show_presenter_console {
            let nav_bar = h_flex()
                .w_full()
                .px_6()
                .py_2p5()
                .justify_between()
                .items_center()
                .gap_4()
                .bg(sp.panel.opacity(0.95))
                .border_t_1()
                .border_color(sp.line)
                .child(
                    pres_chrome_btn(
                        "pres-prev",
                        Some(IconName::ChevronLeft),
                        Some("Previous"),
                        None,
                        PresBtnKind::Normal,
                        idx == 0,
                        style,
                    )
                    .when(idx > 0, |b| {
                        b.on_click(cx.listener(|this, _, window, cx| {
                            this.presentation_step_in(-1, window, cx);
                        }))
                    }),
                )
                .when_some(dots_slot.take(), |row, d| row.child(d))
                .child(
                    pres_chrome_btn(
                        "pres-next",
                        Some(IconName::ChevronRight),
                        Some("Next"),
                        None,
                        PresBtnKind::Primary,
                        idx + 1 >= total,
                        style,
                    )
                    .when(idx + 1 < total, |b| {
                        b.on_click(cx.listener(|this, _, window, cx| {
                            this.presentation_step_in(1, window, cx);
                        }))
                    }),
                );
            overlay = overlay.child(nav_bar);
        } else if pure_fullscreen && pres.hud_visible {
            // Sleek floating top bar + floating bottom nav pill shown on cursor movement in fullscreen
            let floating_top = h_flex()
                .id("pres-floating-top-hud")
                .absolute()
                .top(px(14.0))
                .left_0()
                .right_0()
                .px_5()
                .justify_center()
                .on_hover(cx.listener(|this, &hovered, _, cx| {
                    this.set_fullscreen_hud_hover(hovered, cx);
                }))
                .when_some(top_bar_slot.take(), |row, bar| row.child(bar));

            let floating_nav = h_flex()
                .id("pres-floating-bottom-hud")
                .absolute()
                .bottom(px(if pres.show_notes { 146.0 } else { 18.0 }))
                .left_0()
                .right_0()
                .justify_center()
                .on_hover(cx.listener(|this, &hovered, _, cx| {
                    this.set_fullscreen_hud_hover(hovered, cx);
                }))
                .child(
                    h_flex()
                        .px_3()
                        .py_1p5()
                        .gap_3()
                        .items_center()
                        .rounded_full()
                        .bg(sp.panel.opacity(0.92))
                        .border_1()
                        .border_color(sp.line)
                        .shadow(crate::design::shadow::frame_lifted(is_dark))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            pres_chrome_btn(
                                "pres-hud-prev",
                                Some(IconName::ChevronLeft),
                                Some("Prev"),
                                None,
                                PresBtnKind::Ghost,
                                idx == 0,
                                style,
                            )
                            .when(idx > 0, |b| {
                                b.on_click(cx.listener(|this, _, window, cx| {
                                    this.presentation_step_in(-1, window, cx);
                                }))
                            }),
                        )
                        .when_some(dots_slot.take(), |row, d| row.child(d))
                        .child(
                            pres_chrome_btn(
                                "pres-hud-next",
                                Some(IconName::ChevronRight),
                                Some("Next"),
                                None,
                                PresBtnKind::Primary,
                                idx + 1 >= total,
                                style,
                            )
                            .when(idx + 1 < total, |b| {
                                b.on_click(cx.listener(|this, _, window, cx| {
                                    this.presentation_step_in(1, window, cx);
                                }))
                            }),
                        ),
                );

            overlay = overlay.child(floating_top).child(floating_nav);
        }

        overlay
    }

    /// Keynote-style Presenter Overview Console rendered on the laptop display while the
    /// external monitor projects the clean fullscreen audience stage.
    #[allow(clippy::too_many_arguments)]
    fn render_presenter_overview_console(
        &self,
        pres: &ActivePresentation,
        slide: &SlideSpec,
        idx: usize,
        total: usize,
        style: SlideVisualStyle,
        current_slide_card: Stateful<Div>,
        vp_w: f32,
        vp_h: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let sp = style.palette;
        let next_slide = pres.deck.slides.get(idx + 1);
        let right_w = ((vp_w - 64.0) * 0.39).clamp(260.0, 520.0);
        let next_max_h = ((vp_h - 260.0) * 0.46).clamp(130.0, 260.0);
        let next_card_w = (right_w - 24.0)
            .min(next_max_h * (CANONICAL_STAGE_W / CANONICAL_STAGE_H))
            .max(180.0);
        let next_card_h = next_card_w * (CANONICAL_STAGE_H / CANONICAL_STAGE_W);
        let next_scale = (next_card_w / CANONICAL_STAGE_W).clamp(0.22, 1.5);

        let next_preview_box: Stateful<Div> = if let Some(ns) = next_slide {
            div()
                .id(("pres-console-next-card", idx + 1))
                .cursor_pointer()
                .rounded(px(8.0))
                .overflow_hidden()
                .border_1()
                .border_color(sp.line)
                .hover(move |d| d.border_color(sp.accent))
                .tooltip(|w, cx| Tooltip::new("Click to advance to next slide").build(w, cx))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.presentation_step_in(1, window, cx);
                }))
                .child(render_readonly_slide_card(
                    &pres.deck,
                    ns,
                    idx + 1,
                    total,
                    &pres.slide_images,
                    style,
                    next_card_w,
                    next_card_h,
                    next_scale,
                    true,
                ))
        } else {
            v_flex()
                .id("pres-console-end-card")
                .w(px(next_card_w))
                .h(px(next_card_h))
                .items_center()
                .justify_center()
                .rounded(px(8.0))
                .bg(sp.surface_subtle)
                .border_1()
                .border_color(sp.line)
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(sp.muted)
                        .child("End of presentation"),
                )
        };

        let _ = slide;
        let mut filmstrip = h_flex().gap_2().items_center();
        for (si, s) in pres.deck.slides.iter().enumerate() {
            let is_cur = si == idx;
            let title_preview = if s.title.trim().is_empty() {
                format!("Slide {}", si + 1)
            } else {
                s.title.trim().to_string()
            };
            filmstrip = filmstrip.child(
                v_flex()
                    .id(("pres-strip-card", si))
                    .w(px(136.0))
                    .h(px(76.0))
                    .flex_shrink_0()
                    .cursor_pointer()
                    .p_2()
                    .justify_between()
                    .rounded(px(7.0))
                    .bg(sp.bg)
                    .border_2()
                    .border_color(if is_cur { sp.accent } else { sp.line })
                    .hover(move |d| d.border_color(sp.accent.opacity(0.85)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.presentation_jump_in(si, window, cx);
                    }))
                    .child(
                        div()
                            .text_size(px(9.5))
                            .font_family(style.mono_font)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(if is_cur { sp.accent } else { sp.muted })
                            .child(format!("Slide {}", si + 1)),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_family(style.heading_font)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(sp.text)
                            .truncate()
                            .child(title_preview),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(2.5))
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
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .px_5()
                    .py_3p5()
                    .gap_5()
                    .items_stretch()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .justify_center()
                            .child(
                                h_flex()
                                    .w_full()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(sp.accent)
                                            .child(format!("CURRENT SLIDE · {} OF {}", idx + 1, total)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(sp.muted)
                                            .child("Mirrored live on external display"),
                                    ),
                            )
                            .child(current_slide_card),
                    )
                    .child(
                        v_flex()
                            .w(px(right_w))
                            .flex_shrink_0()
                            .min_h_0()
                            .gap_3()
                            .child(
                                v_flex()
                                    .p_3()
                                    .gap_2()
                                    .rounded(px(10.0))
                                    .bg(sp.panel)
                                    .border_1()
                                    .border_color(sp.line)
                                    .items_center()
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .justify_between()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(px(10.5))
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(sp.muted)
                                                    .child("NEXT SLIDE"),
                                            )
                                            .when_some(next_slide, |row, ns| {
                                                row.child(
                                                    div()
                                                        .text_size(px(10.0))
                                                        .text_color(sp.muted)
                                                        .truncate()
                                                        .child(ns.title.clone()),
                                                )
                                            }),
                                    )
                                    .child(next_preview_box),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_h_0()
                                    .p_3p5()
                                    .gap_2()
                                    .rounded(px(10.0))
                                    .bg(sp.panel)
                                    .border_1()
                                    .border_color(sp.line)
                                    .child(
                                        h_flex()
                                            .justify_between()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_size(px(10.5))
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(sp.accent)
                                                    .child("SPEAKER NOTES"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .text_color(sp.muted)
                                                    .child("Editable · auto-saves"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_h_0()
                                            .w_full()
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation();
                                            })
                                            .child(
                                                Textarea::new(&self.pres_edit_notes_input)
                                                    .h_full()
                                                    .w_full(),
                                            ),
                                    ),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .px_5()
                    .py_2p5()
                    .gap_3()
                    .items_center()
                    .bg(sp.panel.opacity(0.95))
                    .border_t_1()
                    .border_color(sp.line)
                    .child(
                        pres_chrome_btn(
                            "pres-console-prev",
                            Some(IconName::ChevronLeft),
                            Some("Prev"),
                            None,
                            PresBtnKind::Normal,
                            idx == 0,
                            style,
                        )
                        .when(idx > 0, |b| {
                            b.on_click(cx.listener(|this, _, window, cx| {
                                this.presentation_step_in(-1, window, cx);
                            }))
                        }),
                    )
                    .child(
                        div()
                            .id("pres-console-filmstrip-scroll")
                            .flex_1()
                            .min_w_0()
                            .overflow_x_scrollbar()
                            .child(filmstrip),
                    )
                    .child(
                        pres_chrome_btn(
                            "pres-console-next",
                            Some(IconName::ChevronRight),
                            Some("Next"),
                            None,
                            PresBtnKind::Primary,
                            idx + 1 >= total,
                            style,
                        )
                        .when(idx + 1 < total, |b| {
                            b.on_click(cx.listener(|this, _, window, cx| {
                                this.presentation_step_in(1, window, cx);
                            }))
                        }),
                    ),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_slide_footer(
        &self,
        pres: &ActivePresentation,
        slide: &SlideSpec,
        idx: usize,
        total: usize,
        style: SlideVisualStyle,
        scale: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let sp = style.palette;
        let margin_x = 54.0 * scale;
        let footer_h = 34.0 * scale;
        let text_px = (9.5 * scale).max(8.5);
        let counter_px = (10.0 * scale).max(9.0);

        h_flex()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .h(px(footer_h))
            .px(px(margin_x))
            .justify_between()
            .items_center()
            .gap(px(12.0 * scale))
            .border_t_1()
            .border_color(sp.line.opacity(0.45))
            .child(if !slide.citations.is_empty() {
                let mut cite_row = h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(6.0 * scale))
                    .items_center()
                    .overflow_hidden()
                    .child(
                        div()
                            .text_size(px(text_px))
                            .font_family(style.body_font)
                            .text_color(sp.muted)
                            .flex_shrink_0()
                            .child("Sources:"),
                    );
                for (ci, cite_str) in slide.citations.iter().enumerate() {
                    let target = pres
                        .resolved_citations
                        .get(cite_str)
                        .and_then(|v| v.clone());
                    let clickable = target.is_some();
                    cite_row = cite_row.child(
                        div()
                            .id(("pres-slide-cite", idx * 32 + ci))
                            .px(px(5.0 * scale))
                            .py(px(1.0 * scale))
                            .rounded(px(3.5 * scale))
                            .bg(sp.surface_subtle)
                            .border_1()
                            .border_color(if clickable {
                                sp.accent.opacity(0.4)
                            } else {
                                sp.line.opacity(0.6)
                            })
                            .text_size(px(text_px))
                            .font_family(style.body_font)
                            .text_color(if clickable { sp.accent } else { sp.muted })
                            .truncate()
                            .when_some(target, |el, (path_open, page_open)| {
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
                            .text_size(px(text_px))
                            .font_family(style.body_font)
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
                    .text_size(px(counter_px))
                    .font_family(style.mono_font)
                    .text_color(sp.muted)
                    .flex_shrink_0()
                    .child(format!("{} / {}", idx + 1, total)),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_positioned_slide_stage(
        &self,
        pres: &ActivePresentation,
        slide: &SlideSpec,
        slide_idx: usize,
        style: SlideVisualStyle,
        card_w: f32,
        card_h: f32,
        scale: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let (defaults, def_img) = default_slot_rects(slide);
        let ov = slide.layout_overrides.as_ref();
        let mut stage = div().relative().w_full().h_full().overflow_hidden();

        // 1. Header / Title / Section slot
        if let Some(rect) = ov.and_then(|o| o.header).or(defaults.header) {
            let content = match slide.layout {
                SlideLayout::Title => render_title_hero_gpui(&pres.deck, slide, style, scale),
                SlideLayout::Section => render_section_hero_gpui(slide, style, scale),
                _ => render_slide_header_gpui(slide, style, scale),
            };
            stage = stage.child(self.wrap_canvas_block(
                pres,
                CanvasTarget::Slot(SlideSlot::Header),
                rect,
                card_w,
                card_h,
                style,
                content,
                cx,
            ));
        }

        // 2. Visual slot (KPIs / charts / tables)
        if let Some(rect) = ov.and_then(|o| o.visual).or(defaults.visual) {
            let vspec = if slide.layout == SlideLayout::Bullets {
                visuals::VisualSpec {
                    title: None,
                    subtitle: None,
                    kpis: convert_kpis(&slide.kpis),
                    charts: Vec::new(),
                    tables: Vec::new(),
                }
            } else {
                slide_to_visual_spec(slide)
            };
            let content = div()
                .w_full()
                .h_full()
                .overflow_hidden()
                .child(visuals::render_visual_card(
                    90_000 + slide_idx as u64,
                    String::new(),
                    &vspec,
                    style.palette,
                    style.is_dark,
                ));
            stage = stage.child(self.wrap_canvas_block(
                pres,
                CanvasTarget::Slot(SlideSlot::Visual),
                rect,
                card_w,
                card_h,
                style,
                content,
                cx,
            ));
        }

        // 3. Body slot (bullets / left col / quote)
        if let Some(rect) = ov.and_then(|o| o.body).or(defaults.body) {
            let sp = style.palette;
            let content = match slide.layout {
                SlideLayout::Quote => render_quote_card_gpui(slide, style, scale),
                SlideLayout::TwoColumn => render_two_col_left_gpui(slide, style, scale),
                SlideLayout::Image => v_flex()
                    .w_full()
                    .h_full()
                    .p(px(18.0 * scale))
                    .rounded(px(style.card_radius * scale))
                    .bg(sp.surface_subtle)
                    .border_1()
                    .border_color(sp.line)
                    .overflow_hidden()
                    .child(render_slide_bullets_gpui(&slide.bullets, 14.0, style, scale)),
                _ => {
                    let sz = if slide.image.is_some() { 15.0 } else { 16.0 };
                    div()
                        .w_full()
                        .h_full()
                        .overflow_hidden()
                        .child(render_slide_bullets_gpui(&slide.bullets, sz, style, scale))
                }
            };
            stage = stage.child(self.wrap_canvas_block(
                pres,
                CanvasTarget::Slot(SlideSlot::Body),
                rect,
                card_w,
                card_h,
                style,
                content,
                cx,
            ));
        }

        // 4. Right column slot (TwoColumn text)
        if slide.layout == SlideLayout::TwoColumn
            && let Some(rect) = ov.and_then(|o| o.right).or(defaults.right)
        {
            let content = render_two_col_right_gpui(slide, style, scale);
            stage = stage.child(self.wrap_canvas_block(
                pres,
                CanvasTarget::Slot(SlideSlot::Right),
                rect,
                card_w,
                card_h,
                style,
                content,
                cx,
            ));
        }

        // 5. Primary Slide Image slot
        if let Some(img_spec) = &slide.image
            && let Some(rect) = img_spec.rect.or(def_img)
        {
            let box_h = (rect.h * card_h).max(40.0);
            let content = render_slide_image_card_gpui(
                img_spec,
                &pres.slide_images,
                box_h,
                style,
                scale,
                true,
            );
            stage = stage.child(self.wrap_canvas_block(
                pres,
                CanvasTarget::Slot(SlideSlot::PrimaryImage),
                rect,
                card_w,
                card_h,
                style,
                content,
                cx,
            ));
        }

        // 6. Callout slot
        if let Some(callout) = &slide.callout
            && let Some(rect) = ov.and_then(|o| o.callout).or(defaults.callout)
        {
            let content = render_slide_callout_gpui(callout, style, scale);
            stage = stage.child(self.wrap_canvas_block(
                pres,
                CanvasTarget::Slot(SlideSlot::Callout),
                rect,
                card_w,
                card_h,
                style,
                content,
                cx,
            ));
        }

        // 7. Freeform overlay elements (z-order)
        for el in &slide.elements {
            let rect = el.rect();
            let content = match el {
                SlideCanvasElement::Image { image, .. } => render_slide_image_card_gpui(
                    image,
                    &pres.slide_images,
                    (rect.h * card_h).max(40.0),
                    style,
                    scale,
                    true,
                ),
                SlideCanvasElement::Text {
                    text,
                    role,
                    align,
                    font_scale,
                    ..
                } => render_canvas_text_box_gpui(
                    text,
                    *role,
                    *align,
                    font_scale.unwrap_or(1.0),
                    style,
                    scale,
                ),
            };
            stage = stage.child(self.wrap_canvas_block(
                pres,
                CanvasTarget::Element(el.id().to_string()),
                rect,
                card_w,
                card_h,
                style,
                content,
                cx,
            ));
        }

        stage
    }

    #[allow(clippy::too_many_arguments)]
    fn wrap_canvas_block(
        &self,
        pres: &ActivePresentation,
        target: CanvasTarget,
        rect: SlideRect,
        card_w: f32,
        card_h: f32,
        style: SlideVisualStyle,
        content: Div,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let sp = style.palette;
        let is_editing = pres.editing;
        let is_selected = is_editing && pres.selected.as_ref() == Some(&target);
        let is_inline_editing = is_editing && pres.inline_editing.as_ref() == Some(&target);
        let active_idx = pres.slide_idx.min(pres.deck.slides.len().saturating_sub(1));
        let can_inline_edit = pres
            .deck
            .slides
            .get(active_idx)
            .is_some_and(|s| read_editable_target_text(s, &target).is_some());
        let id_str = match &target {
            CanvasTarget::Slot(slot) => format!("pres-slot-{slot:?}"),
            CanvasTarget::Element(id) => format!("pres-el-{id}"),
        };

        let target_move = target.clone();
        let inner_body = if is_inline_editing {
            div()
                .w_full()
                .h_full()
                .p_1()
                .bg(sp.bg.opacity(0.96))
                .cursor_text()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    Textarea::new(&self.pres_edit_element_text_input)
                        .h_full()
                        .w_full(),
                )
        } else {
            div().w_full().h_full().overflow_hidden().child(content)
        };
        let mut wrapper = div()
            .id(SharedString::from(id_str.clone()))
            .absolute()
            .left(px(rect.x * card_w))
            .top(px(rect.y * card_h))
            .w(px(rect.w * card_w))
            .h(px(rect.h * card_h))
            .child(inner_body);

        if is_editing {
            wrapper = wrapper
                .when(!is_inline_editing, |d| d.cursor_pointer())
                .rounded(px(4.0))
                .border_1()
                .border_color(if is_selected {
                    sp.accent
                } else {
                    sp.line.opacity(0.0)
                })
                .hover(move |d| {
                    d.border_color(if is_selected {
                        sp.accent
                    } else {
                        sp.accent.opacity(0.5)
                    })
                })
                .when(!is_inline_editing, |el| {
                    el.on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &gpui_kit::MouseDownEvent, window, cx| {
                            if ev.click_count >= 2 && can_inline_edit {
                                this.begin_inline_canvas_edit(target_move.clone(), window, cx);
                            } else {
                                this.start_canvas_drag(
                                    target_move.clone(),
                                    CanvasDragMode::Move,
                                    ev.position,
                                    window,
                                    cx,
                                );
                            }
                            cx.stop_propagation();
                        }),
                    )
                });

            if is_selected {
                let badge_label = if is_inline_editing {
                    "Editing · ⌘↵ / Esc / click outside".to_string()
                } else if can_inline_edit {
                    match &target {
                        CanvasTarget::Slot(s) => format!("{} · Double-click to edit", s.label()),
                        CanvasTarget::Element(_) => "Text · Double-click to edit".to_string(),
                    }
                } else {
                    match &target {
                        CanvasTarget::Slot(s) => s.label().to_string(),
                        CanvasTarget::Element(_) => "Canvas Item".to_string(),
                    }
                };
                wrapper = wrapper.child(
                    div()
                        .absolute()
                        .top(px(-18.0))
                        .left_0()
                        .px_1p5()
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(sp.accent)
                        .text_size(px(9.5))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(if style.is_dark { rgb(0x090b0a) } else { rgb(0xffffff) })
                        .child(badge_label),
                );
                for corner in [
                    ResizeCorner::Nw,
                    ResizeCorner::Ne,
                    ResizeCorner::Sw,
                    ResizeCorner::Se,
                ] {
                    let target_resize = target.clone();
                    let handle_id = format!("{id_str}-h-{corner:?}");
                    let mut h = div()
                        .id(SharedString::from(handle_id))
                        .absolute()
                        .size(px(10.0))
                        .rounded(px(3.0))
                        .bg(sp.bg)
                        .border_2()
                        .border_color(sp.accent)
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &gpui_kit::MouseDownEvent, window, cx| {
                                this.start_canvas_drag(
                                    target_resize.clone(),
                                    CanvasDragMode::Resize(corner),
                                    ev.position,
                                    window,
                                    cx,
                                );
                                cx.stop_propagation();
                            }),
                        );
                    h = match corner {
                        ResizeCorner::Nw => h.left(px(-5.0)).top(px(-5.0)),
                        ResizeCorner::Ne => h.right(px(-5.0)).top(px(-5.0)),
                        ResizeCorner::Sw => h.left(px(-5.0)).bottom(px(-5.0)),
                        ResizeCorner::Se => h.right(px(-5.0)).bottom(px(-5.0)),
                    };
                    wrapper = wrapper.child(h);
                }
            }
        }

        wrapper
    }

    #[allow(clippy::too_many_arguments)]
    fn render_edit_inspector(
        &self,
        pres: &ActivePresentation,
        slide: &SlideSpec,
        idx: usize,
        panel_h: f32,
        style: SlideVisualStyle,
        show_inline_notes_field: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let sp = style.palette;
        let selected_el = match pres.selected.as_ref() {
            Some(CanvasTarget::Element(id)) => slide.elements.iter().find(|e| e.id() == id),
            _ => None,
        };
        let selected_primary_img = matches!(
            pres.selected.as_ref(),
            Some(CanvasTarget::Slot(SlideSlot::PrimaryImage))
        ) && slide.image.is_some();

        let body: AnyElement = if let Some(SlideCanvasElement::Text {
            role,
            align,
            font_scale,
            ..
        }) = selected_el
        {
            let cur_role = *role;
            let cur_align = *align;
            let cur_scale = font_scale.unwrap_or(1.0);
            let mut role_row = h_flex().gap_1().flex_wrap();
            for r in [
                CanvasTextRole::Heading,
                CanvasTextRole::Body,
                CanvasTextRole::Callout,
                CanvasTextRole::Caption,
            ] {
                let active = r == cur_role;
                role_row = role_row.child(
                    pres_chrome_btn(
                        SharedString::from(format!("pres-txt-role-{r:?}")),
                        None,
                        Some(r.label()),
                        None,
                        if active {
                            PresBtnKind::Selected
                        } else {
                            PresBtnKind::Normal
                        },
                        false,
                        style,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_selected_element_style(
                            |s, target| {
                                if let CanvasTarget::Element(id) = target
                                    && let Some(SlideCanvasElement::Text { role, .. }) =
                                        s.elements.iter_mut().find(|e| e.id() == id)
                                {
                                    *role = r;
                                }
                            },
                            cx,
                        );
                    })),
                );
            }
            let mut align_row = h_flex().gap_1();
            for (al, lbl) in [
                (CanvasTextAlign::Left, "Left"),
                (CanvasTextAlign::Center, "Center"),
                (CanvasTextAlign::Right, "Right"),
            ] {
                align_row = align_row.child(
                    pres_chrome_btn(
                        SharedString::from(format!("pres-txt-align-{al:?}")),
                        None,
                        Some(lbl),
                        None,
                        if al == cur_align {
                            PresBtnKind::Selected
                        } else {
                            PresBtnKind::Normal
                        },
                        false,
                        style,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.update_selected_element_style(
                            |s, target| {
                                if let CanvasTarget::Element(id) = target
                                    && let Some(SlideCanvasElement::Text { align, .. }) =
                                        s.elements.iter_mut().find(|e| e.id() == id)
                                {
                                    *align = al;
                                }
                            },
                            cx,
                        );
                    })),
                );
            }

            v_flex()
                .flex_1()
                .min_h_0()
                .gap_3()
                .child(if pres.inline_editing.is_some() {
                    v_flex()
                        .p_3()
                        .gap_1()
                        .rounded(px(8.0))
                        .bg(sp.accent.opacity(0.10))
                        .border_1()
                        .border_color(sp.accent.opacity(0.4))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(sp.accent)
                                .child("Editing directly on slide"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(sp.muted)
                                .child("Press ⌘↵, Esc, or click outside the box to save your text."),
                        )
                } else {
                    v_flex()
                        .flex_1()
                        .min_h(px(110.0))
                        .gap_1()
                        .child(div().text_xs().text_color(sp.muted).child("Text block content"))
                        .child(
                            div()
                                .flex_1()
                                .min_h(px(110.0))
                                .child(
                                    Textarea::new(&self.pres_edit_element_text_input)
                                        .h_full()
                                        .w_full(),
                                )
                        )
                })
                .child(
                    v_flex()
                        .gap_1()
                        .child(div().text_xs().text_color(sp.muted).child("Style role"))
                        .child(role_row),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .child(div().text_xs().text_color(sp.muted).child("Alignment"))
                        .child(align_row),
                )
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .child(
                            div()
                                .text_xs()
                                .text_color(sp.muted)
                                .child(format!("Size: {:.0}%", cur_scale * 100.0)),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .child(
                                    pres_chrome_btn(
                                        "pres-txt-smaller",
                                        None,
                                        Some("A−"),
                                        None,
                                        PresBtnKind::Normal,
                                        false,
                                        style,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.update_selected_element_style(
                                            |s, target| {
                                                if let CanvasTarget::Element(id) = target
                                                    && let Some(SlideCanvasElement::Text {
                                                        font_scale,
                                                        ..
                                                    }) =
                                                        s.elements.iter_mut().find(|e| e.id() == id)
                                                {
                                                    let v = (font_scale.unwrap_or(1.0) - 0.15)
                                                        .clamp(0.6, 2.5);
                                                    *font_scale = Some(v);
                                                }
                                            },
                                            cx,
                                        );
                                    })),
                                )
                                .child(
                                    pres_chrome_btn(
                                        "pres-txt-larger",
                                        None,
                                        Some("A+"),
                                        None,
                                        PresBtnKind::Normal,
                                        false,
                                        style,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.update_selected_element_style(
                                            |s, target| {
                                                if let CanvasTarget::Element(id) = target
                                                    && let Some(SlideCanvasElement::Text {
                                                        font_scale,
                                                        ..
                                                    }) =
                                                        s.elements.iter_mut().find(|e| e.id() == id)
                                                {
                                                    let v = (font_scale.unwrap_or(1.0) + 0.15)
                                                        .clamp(0.6, 2.5);
                                                    *font_scale = Some(v);
                                                }
                                            },
                                            cx,
                                        );
                                    })),
                                ),
                        ),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .child(
                            pres_chrome_btn(
                                "pres-el-front",
                                Some(IconName::Layers),
                                Some("Front"),
                                None,
                                PresBtnKind::Ghost,
                                false,
                                style,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.update_selected_element_style(
                                    |s, target| {
                                        if let CanvasTarget::Element(id) = target
                                            && let Some(pos) =
                                                s.elements.iter().position(|e| e.id() == id)
                                        {
                                            let item = s.elements.remove(pos);
                                            s.elements.push(item);
                                        }
                                    },
                                    cx,
                                );
                            })),
                        )
                        .child(
                            pres_chrome_btn(
                                "pres-el-delete",
                                Some(IconName::Trash),
                                Some("Delete"),
                                None,
                                PresBtnKind::Ghost,
                                false,
                                style,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.delete_selected_canvas_item(window, cx);
                            })),
                        ),
                )
                .into_any_element()
        } else if selected_primary_img
            || matches!(selected_el, Some(SlideCanvasElement::Image { .. }))
        {
            let (cur_fit, path_str) = if selected_primary_img {
                let im = slide.image.as_ref().unwrap();
                (im.fit, im.path.clone())
            } else if let Some(SlideCanvasElement::Image { image, .. }) = selected_el {
                (image.fit, image.path.clone())
            } else {
                (DeckImageFit::Contain, String::new())
            };
            v_flex()
                .flex_1()
                .min_h_0()
                .gap_3()
                .child(
                    v_flex()
                        .gap_1()
                        .child(div().text_xs().text_color(sp.muted).child("Workspace path"))
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .rounded(px(6.0))
                                .bg(sp.surface_subtle)
                                .border_1()
                                .border_color(sp.line)
                                .text_xs()
                                .font_family(crate::design::font::MONO)
                                .text_color(sp.text)
                                .truncate()
                                .child(path_str),
                        ),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .child(div().text_xs().text_color(sp.muted).child("Image fit"))
                        .child(
                            h_flex()
                                .gap_1p5()
                                .child(
                                    pres_chrome_btn(
                                        "pres-img-contain",
                                        None,
                                        Some("Contain"),
                                        None,
                                        if cur_fit == DeckImageFit::Contain {
                                            PresBtnKind::Selected
                                        } else {
                                            PresBtnKind::Normal
                                        },
                                        false,
                                        style,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.update_selected_element_style(
                                            |s, target| match target {
                                                CanvasTarget::Slot(SlideSlot::PrimaryImage) => {
                                                    if let Some(im) = s.image.as_mut() {
                                                        im.fit = DeckImageFit::Contain;
                                                    }
                                                }
                                                CanvasTarget::Element(id) => {
                                                    if let Some(SlideCanvasElement::Image {
                                                        image,
                                                        ..
                                                    }) =
                                                        s.elements.iter_mut().find(|e| e.id() == id)
                                                    {
                                                        image.fit = DeckImageFit::Contain;
                                                    }
                                                }
                                                _ => {}
                                            },
                                            cx,
                                        );
                                    })),
                                )
                                .child(
                                    pres_chrome_btn(
                                        "pres-img-cover",
                                        None,
                                        Some("Cover"),
                                        None,
                                        if cur_fit == DeckImageFit::Cover {
                                            PresBtnKind::Selected
                                        } else {
                                            PresBtnKind::Normal
                                        },
                                        false,
                                        style,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.update_selected_element_style(
                                            |s, target| match target {
                                                CanvasTarget::Slot(SlideSlot::PrimaryImage) => {
                                                    if let Some(im) = s.image.as_mut() {
                                                        im.fit = DeckImageFit::Cover;
                                                    }
                                                }
                                                CanvasTarget::Element(id) => {
                                                    if let Some(SlideCanvasElement::Image {
                                                        image,
                                                        ..
                                                    }) =
                                                        s.elements.iter_mut().find(|e| e.id() == id)
                                                    {
                                                        image.fit = DeckImageFit::Cover;
                                                    }
                                                }
                                                _ => {}
                                            },
                                            cx,
                                        );
                                    })),
                                ),
                        ),
                )
                .child(
                    v_flex()
                        .gap_1()
                        .child(div().text_xs().text_color(sp.muted).child("Caption"))
                        .child(Input::new(&self.pres_edit_image_caption_input)),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(sp.muted)
                        .child("Tip: Hold Shift while dragging a corner handle to lock aspect ratio."),
                )
                .child(
                    h_flex().gap_1p5().child(
                        pres_chrome_btn(
                            "pres-img-delete",
                            Some(IconName::Trash),
                            Some("Remove image"),
                            None,
                            PresBtnKind::Ghost,
                            false,
                            style,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.delete_selected_canvas_item(window, cx);
                        })),
                    ),
                )
                .into_any_element()
        } else {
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
                        .min_h(px(110.0))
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
                                .min_h(px(90.0))
                                .child(
                                    Textarea::new(&self.pres_edit_bullets_input)
                                        .h_full()
                                        .w_full(),
                                ),
                        ),
                )
                .child(if show_inline_notes_field {
                    v_flex()
                        .gap_1()
                        .child(div().text_xs().text_color(sp.muted).child("Speaker notes"))
                        .child(
                            div()
                                .h(px(88.0))
                                .child(
                                    Textarea::new(&self.pres_edit_notes_input)
                                        .h_full()
                                        .w_full(),
                                ),
                        )
                } else {
                    div()
                        .px_2p5()
                        .py_2()
                        .rounded(px(6.0))
                        .bg(sp.surface_subtle)
                        .border_1()
                        .border_color(sp.line)
                        .text_xs()
                        .text_color(sp.muted)
                        .child("Speaker notes are editable directly in the notes panel below.")
                })
                .into_any_element()
        };

        let header_title = match pres.selected.as_ref() {
            Some(CanvasTarget::Slot(s)) => format!("{} · Slide {}", s.label(), idx + 1),
            Some(CanvasTarget::Element(_)) => format!("Canvas Item · Slide {}", idx + 1),
            None => format!("Slide {} Editor", idx + 1),
        };

        v_flex()
            .w(px(328.0))
            .flex_shrink_0()
            .h(px(panel_h))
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
                            .child(header_title),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(sp.muted)
                            .child(".deck.json"),
                    ),
            )
            .child(body)
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_2()
                    .justify_end()
                    .child(
                        pres_chrome_btn(
                            "pres-edit-cancel",
                            None,
                            Some("Done"),
                            Some("Exit edit mode (E)"),
                            PresBtnKind::Ghost,
                            false,
                            style,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_presentation_edit(window, cx);
                        })),
                    )
                    .child(
                        pres_chrome_btn(
                            "pres-edit-save",
                            Some(IconName::Check),
                            Some("Apply text"),
                            Some("Save text changes (⌘S)"),
                            PresBtnKind::Primary,
                            false,
                            style,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.save_presentation_slide_edit(window, cx);
                        })),
                    ),
            )
    }

    fn render_slide_grid(
        &self,
        pres: &ActivePresentation,
        idx: usize,
        style: SlideVisualStyle,
        cx: &mut Context<Self>,
    ) -> Div {
        let sp = style.palette;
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
                    .rounded(px(style.card_radius.min(12.0)))
                    .bg(sp.bg)
                    .border_2()
                    .border_color(if is_cur { sp.accent } else { sp.line })
                    .hover(move |d| d.border_color(sp.accent.opacity(0.8)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.presentation_jump_in(si, window, cx);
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
                                            .font_family(style.mono_font)
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(if is_cur { sp.accent } else { sp.muted })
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
                                    .font_family(style.heading_font)
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(sp.text)
                                    .truncate()
                                    .child(s.title.clone()),
                            )
                            .when(!preview_text.is_empty(), |col| {
                                col.child(
                                    div()
                                        .text_xs()
                                        .font_family(style.body_font)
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
        v_flex().flex_1().min_h_0().w_full().child(
            div()
                .id("pres-grid-scroll")
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scrollbar()
                .child(v_flex().w_full().px_8().py_6().items_center().child(grid_cards)),
        )
    }
}

// ---------------------------------------------------------------------------
// 1:1 Scaled GPUI Slide Rendering Helpers (Canonical 960 × 540 * scale)
// ---------------------------------------------------------------------------

/// Renders a clean, chrome-free 16:9 slide card for the external-monitor audience stage and the
/// Presenter Console's "Next Slide" preview (handles both auto-layout and custom positioned slots
/// plus freeform overlay elements at exact `scale = card_w / 960.0`).
#[allow(clippy::too_many_arguments)]
fn render_readonly_slide_card(
    deck: &PresentationDeck,
    slide: &SlideSpec,
    idx: usize,
    total: usize,
    slide_images: &HashMap<String, Arc<Image>>,
    style: SlideVisualStyle,
    card_w: f32,
    card_h: f32,
    scale: f32,
    rounded: bool,
) -> Div {
    let sp = style.palette;
    let body_layer: Div = if slide.has_custom_slot_layout() {
        let (defaults, def_img) = default_slot_rects(slide);
        let ov = slide.layout_overrides.as_ref();
        let mut stage = div().relative().w_full().h_full().overflow_hidden();

        let place = |r: SlideRect, inner: Div| {
            div()
                .absolute()
                .left(px(r.x * card_w))
                .top(px(r.y * card_h))
                .w(px(r.w * card_w))
                .h(px(r.h * card_h))
                .overflow_hidden()
                .child(inner)
        };

        if let Some(rect) = ov.and_then(|o| o.header).or(defaults.header) {
            let content = match slide.layout {
                SlideLayout::Title => render_title_hero_gpui(deck, slide, style, scale),
                SlideLayout::Section => render_section_hero_gpui(slide, style, scale),
                _ => render_slide_header_gpui(slide, style, scale),
            };
            stage = stage.child(place(rect, content));
        }
        if let Some(rect) = ov.and_then(|o| o.visual).or(defaults.visual) {
            let vspec = if slide.layout == SlideLayout::Bullets {
                visuals::VisualSpec {
                    title: None,
                    subtitle: None,
                    kpis: convert_kpis(&slide.kpis),
                    charts: Vec::new(),
                    tables: Vec::new(),
                }
            } else {
                slide_to_visual_spec(slide)
            };
            stage = stage.child(place(
                rect,
                div()
                    .w_full()
                    .h_full()
                    .overflow_hidden()
                    .child(visuals::render_visual_card(
                        95_000 + idx as u64,
                        String::new(),
                        &vspec,
                        sp,
                        style.is_dark,
                    )),
            ));
        }
        if let Some(rect) = ov.and_then(|o| o.body).or(defaults.body) {
            let content = match slide.layout {
                SlideLayout::Quote => render_quote_card_gpui(slide, style, scale),
                SlideLayout::TwoColumn => render_two_col_left_gpui(slide, style, scale),
                SlideLayout::Image => v_flex()
                    .w_full()
                    .h_full()
                    .p(px(18.0 * scale))
                    .rounded(px(style.card_radius * scale))
                    .bg(sp.surface_subtle)
                    .border_1()
                    .border_color(sp.line)
                    .overflow_hidden()
                    .child(render_slide_bullets_gpui(&slide.bullets, 14.0, style, scale)),
                _ => {
                    let sz = if slide.image.is_some() { 15.0 } else { 16.0 };
                    div()
                        .w_full()
                        .h_full()
                        .overflow_hidden()
                        .child(render_slide_bullets_gpui(&slide.bullets, sz, style, scale))
                }
            };
            stage = stage.child(place(rect, content));
        }
        if slide.layout == SlideLayout::TwoColumn
            && let Some(rect) = ov.and_then(|o| o.right).or(defaults.right)
        {
            stage = stage.child(place(rect, render_two_col_right_gpui(slide, style, scale)));
        }
        if let Some(img_spec) = &slide.image
            && let Some(rect) = img_spec.rect.or(def_img)
        {
            stage = stage.child(place(
                rect,
                render_slide_image_card_gpui(
                    img_spec,
                    slide_images,
                    (rect.h * card_h).max(40.0),
                    style,
                    scale,
                    true,
                ),
            ));
        }
        if let Some(callout) = &slide.callout
            && let Some(rect) = ov.and_then(|o| o.callout).or(defaults.callout)
        {
            stage = stage.child(place(rect, render_slide_callout_gpui(callout, style, scale)));
        }
        for el in &slide.elements {
            stage = stage.child(render_readonly_canvas_element(
                el,
                slide_images,
                style,
                card_w,
                card_h,
                scale,
            ));
        }
        stage
    } else {
        let mut layer = div()
            .relative()
            .w_full()
            .h_full()
            .overflow_hidden()
            .child(render_auto_slide_body(
                deck,
                slide,
                idx,
                slide_images,
                style,
                scale,
            ));
        for el in &slide.elements {
            layer = layer.child(render_readonly_canvas_element(
                el,
                slide_images,
                style,
                card_w,
                card_h,
                scale,
            ));
        }
        layer
    };

    let footer_h = 34.0 * scale;
    let margin_x = 54.0 * scale;
    let text_px = (9.5 * scale).max(6.0);
    let counter_px = (10.0 * scale).max(6.5);
    let footer_left = if !slide.citations.is_empty() {
        format!("Sources: {}", slide.citations.join("  ·  "))
    } else if slide.layout != SlideLayout::Title {
        deck.title.clone()
    } else {
        String::new()
    };
    let footer = h_flex()
        .absolute()
        .left_0()
        .right_0()
        .bottom_0()
        .h(px(footer_h))
        .px(px(margin_x))
        .justify_between()
        .items_center()
        .gap(px(12.0 * scale))
        .border_t_1()
        .border_color(sp.line.opacity(0.45))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(text_px))
                .font_family(style.body_font)
                .text_color(sp.muted)
                .truncate()
                .child(footer_left),
        )
        .child(
            div()
                .text_size(px(counter_px))
                .font_family(style.mono_font)
                .text_color(sp.muted)
                .flex_shrink_0()
                .child(format!("{} / {}", idx + 1, total)),
        );

    div()
        .relative()
        .w(px(card_w))
        .h(px(card_h))
        .flex_shrink_0()
        .bg(sp.bg)
        .when(rounded, |c| {
            c.rounded(px((style.card_radius * scale).clamp(2.0, 12.0)))
        })
        .overflow_hidden()
        .child(render_stage_motif_gpui(style, scale))
        .child(body_layer)
        .child(footer)
}

fn render_mini_motif_preview(motif: DeckAccentMotif, accent: Hsla, border: Hsla) -> Div {
    let base = div().absolute().inset_0();
    match motif {
        DeckAccentMotif::TopBar => base.child(div().w_full().h(px(3.0)).bg(accent)),
        DeckAccentMotif::LeftRail => base.child(div().w(px(4.0)).h_full().bg(accent)),
        DeckAccentMotif::TopDoubleRule => base
            .child(div().mt(px(4.0)).mx_2().h(px(1.5)).bg(accent))
            .child(div().mt(px(2.0)).mx_2().h(px(1.0)).bg(border)),
        DeckAccentMotif::SwissRule => base
            .child(div().ml_2().w(px(26.0)).h(px(4.0)).bg(accent))
            .child(div().mt(px(3.0)).mx_2().h(px(1.0)).bg(border)),
        DeckAccentMotif::CornerBrackets => base
            .child(
                div()
                    .absolute()
                    .left(px(5.0))
                    .top(px(5.0))
                    .w(px(8.0))
                    .h(px(8.0))
                    .border_t_2()
                    .border_l_2()
                    .border_color(accent),
            )
            .child(
                div()
                    .absolute()
                    .right(px(5.0))
                    .bottom(px(5.0))
                    .w(px(8.0))
                    .h(px(8.0))
                    .border_b_2()
                    .border_r_2()
                    .border_color(accent),
            ),
        DeckAccentMotif::BottomStripe => base.child(
            div()
                .absolute()
                .left_2()
                .bottom(px(3.0))
                .w(px(36.0))
                .h(px(2.5))
                .bg(accent),
        ),
    }
}

fn render_stage_motif_gpui(style: SlideVisualStyle, scale: f32) -> Div {
    let sp = style.palette;
    let base = div().absolute().inset_0();
    match style.accent_motif {
        DeckAccentMotif::TopBar => base.child(div().w_full().h(px(4.0 * scale)).bg(sp.accent)),
        DeckAccentMotif::LeftRail => base
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top_0()
                    .bottom_0()
                    .w(px(6.0 * scale))
                    .bg(sp.accent),
            )
            .child(div().w_full().h(px(1.0)).bg(sp.line)),
        DeckAccentMotif::TopDoubleRule => base
            .child(
                div()
                    .absolute()
                    .left(px(14.0 * scale))
                    .right(px(14.0 * scale))
                    .top(px(10.0 * scale))
                    .bottom(px(10.0 * scale))
                    .border_1()
                    .border_color(sp.line.opacity(0.65)),
            )
            .child(
                div()
                    .absolute()
                    .left(px(22.0 * scale))
                    .right(px(22.0 * scale))
                    .top(px(16.0 * scale))
                    .h(px((1.5 * scale).max(1.0)))
                    .bg(sp.accent),
            )
            .child(
                div()
                    .absolute()
                    .left(px(22.0 * scale))
                    .right(px(22.0 * scale))
                    .top(px(20.0 * scale))
                    .h(px(1.0))
                    .bg(sp.line),
            ),
        DeckAccentMotif::SwissRule => base
            .child(
                div()
                    .absolute()
                    .left(px(54.0 * scale))
                    .top_0()
                    .w(px(74.0 * scale))
                    .h(px(7.0 * scale))
                    .bg(sp.accent),
            )
            .child(
                div()
                    .absolute()
                    .left(px(54.0 * scale))
                    .right(px(54.0 * scale))
                    .top(px(18.0 * scale))
                    .h(px((1.2 * scale).max(1.0)))
                    .bg(sp.line),
            ),
        DeckAccentMotif::CornerBrackets => {
            let m = px(16.0 * scale);
            let len = px(18.0 * scale);
            base.child(
                div()
                    .absolute()
                    .left(m)
                    .top(m)
                    .w(len)
                    .h(len)
                    .border_t_2()
                    .border_l_2()
                    .border_color(sp.accent),
            )
            .child(
                div()
                    .absolute()
                    .right(m)
                    .top(m)
                    .w(len)
                    .h(len)
                    .border_t_2()
                    .border_r_2()
                    .border_color(sp.accent),
            )
            .child(
                div()
                    .absolute()
                    .left(m)
                    .bottom(m)
                    .w(len)
                    .h(len)
                    .border_b_2()
                    .border_l_2()
                    .border_color(sp.accent),
            )
            .child(
                div()
                    .absolute()
                    .right(m)
                    .bottom(m)
                    .w(len)
                    .h(len)
                    .border_b_2()
                    .border_r_2()
                    .border_color(sp.accent),
            )
        }
        DeckAccentMotif::BottomStripe => base
            .child(div().w_full().h(px(2.5 * scale)).bg(sp.line))
            .child(
                div()
                    .absolute()
                    .left(px(54.0 * scale))
                    .bottom(px(3.0 * scale))
                    .w(px(120.0 * scale))
                    .h(px(3.5 * scale))
                    .bg(sp.accent),
            ),
    }
}

fn render_auto_slide_body(
    deck: &PresentationDeck,
    slide: &SlideSpec,
    slide_idx: usize,
    slide_images: &HashMap<String, Arc<Image>>,
    style: SlideVisualStyle,
    scale: f32,
) -> Div {
    let sp = style.palette;
    let margin_x = 54.0 * scale;
    let margin_top = 40.0 * scale;
    let footer_reserve = 42.0 * scale;
    let mut wrap = v_flex()
        .w_full()
        .h_full()
        .px(px(margin_x))
        .pt(px(margin_top))
        .pb(px(footer_reserve))
        .gap(px(14.0 * scale))
        .overflow_hidden();

    match slide.layout {
        SlideLayout::Title => {
            let hero = render_title_hero_gpui(deck, slide, style, scale);
            if let Some(img_spec) = &slide.image {
                wrap = wrap.justify_center().child(
                    h_flex()
                        .w_full()
                        .gap(px(24.0 * scale))
                        .items_center()
                        .child(div().flex_1().min_w_0().child(hero))
                        .child(
                            div()
                                .w(px(365.0 * scale))
                                .flex_shrink_0()
                                .child(render_slide_image_card_gpui(
                                    img_spec,
                                    slide_images,
                                    370.0 * scale,
                                    style,
                                    scale,
                                    false,
                                )),
                        ),
                );
            } else {
                wrap = wrap.justify_center().child(hero);
            }
        }
        SlideLayout::Section => {
            wrap = wrap
                .justify_center()
                .child(render_section_hero_gpui(slide, style, scale));
        }
        SlideLayout::Quote => {
            wrap = wrap
                .child(render_slide_header_gpui(slide, style, scale))
                .child(
                    div()
                        .mt(px(14.0 * scale))
                        .child(render_quote_card_gpui(slide, style, scale)),
                );
        }
        SlideLayout::Image => {
            wrap = wrap.child(render_slide_header_gpui(slide, style, scale));
            if let Some(img_spec) = &slide.image {
                let max_h = if slide.callout.is_some() {
                    290.0 * scale
                } else {
                    355.0 * scale
                };
                if !slide.bullets.is_empty() {
                    let img_card = div().flex_1().min_w_0().child(render_slide_image_card_gpui(
                        img_spec,
                        slide_images,
                        max_h,
                        style,
                        scale,
                        false,
                    ));
                    let bullets_card = v_flex()
                        .w(px(320.0 * scale))
                        .flex_shrink_0()
                        .p(px(18.0 * scale))
                        .rounded(px(style.card_radius * scale))
                        .bg(sp.surface_subtle)
                        .border_1()
                        .border_color(sp.line)
                        .child(render_slide_bullets_gpui(&slide.bullets, 14.0, style, scale));
                    wrap = wrap.child(
                        h_flex()
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .gap(px(20.0 * scale))
                            .items_stretch()
                            .child(img_card)
                            .child(bullets_card),
                    );
                } else {
                    wrap = wrap.child(div().flex_1().min_h_0().child(
                        render_slide_image_card_gpui(
                            img_spec,
                            slide_images,
                            max_h,
                            style,
                            scale,
                            false,
                        ),
                    ));
                }
            } else if !slide.bullets.is_empty() {
                wrap = wrap.child(
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .p(px(18.0 * scale))
                        .rounded(px(style.card_radius * scale))
                        .bg(sp.surface_subtle)
                        .border_1()
                        .border_color(sp.line)
                        .child(render_slide_bullets_gpui(&slide.bullets, 15.0, style, scale)),
                );
            }
            wrap = wrap.when_some(slide.callout.clone(), |col, callout| {
                col.child(render_slide_callout_gpui(&callout, style, scale))
            });
        }
        SlideLayout::TwoColumn => {
            let right_has_image = slide.image.is_some();
            let right_has_visual =
                !right_has_image && (!slide.charts.is_empty() || slide.table.is_some());

            let left_card = div()
                .flex_1()
                .min_w_0()
                .child(render_two_col_left_gpui(slide, style, scale));

            let right_card: Div = if let Some(img_spec) = &slide.image {
                div().flex_1().min_w_0().child(render_slide_image_card_gpui(
                    img_spec,
                    slide_images,
                    320.0 * scale,
                    style,
                    scale,
                    false,
                ))
            } else if right_has_visual {
                let vspec = slide_to_visual_spec(slide);
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .p(px(14.0 * scale))
                    .rounded(px(style.card_radius * scale))
                    .bg(sp.surface_subtle)
                    .border_1()
                    .border_color(sp.line)
                    .overflow_hidden()
                    .child(visuals::render_visual_card(
                        90_000 + slide_idx as u64,
                        String::new(),
                        &vspec,
                        sp,
                        style.is_dark,
                    ))
            } else {
                div()
                    .flex_1()
                    .min_w_0()
                    .child(render_two_col_right_gpui(slide, style, scale))
            };

            wrap = wrap
                .child(render_slide_header_gpui(slide, style, scale))
                .child(
                    h_flex()
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .gap(px(20.0 * scale))
                        .items_stretch()
                        .child(left_card)
                        .child(right_card),
                )
                .when_some(slide.callout.clone(), |col, callout| {
                    col.child(render_slide_callout_gpui(&callout, style, scale))
                });
        }
        SlideLayout::Visual => {
            let vspec = slide_to_visual_spec(slide);
            let has_visual =
                !vspec.kpis.is_empty() || !vspec.charts.is_empty() || !vspec.tables.is_empty();
            wrap = wrap
                .child(render_slide_header_gpui(slide, style, scale))
                .when(has_visual && slide.image.is_some(), |col| {
                    col.child(
                        h_flex()
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .gap(px(18.0 * scale))
                            .items_stretch()
                            .child(div().flex_1().min_w_0().overflow_hidden().child(
                                visuals::render_visual_card(
                                    90_000 + slide_idx as u64,
                                    String::new(),
                                    &vspec,
                                    sp,
                                    style.is_dark,
                                ),
                            ))
                            .child(div().flex_1().min_w_0().child(
                                render_slide_image_card_gpui(
                                    slide.image.as_ref().unwrap(),
                                    slide_images,
                                    300.0 * scale,
                                    style,
                                    scale,
                                    false,
                                ),
                            )),
                    )
                })
                .when(has_visual && slide.image.is_none(), |col| {
                    col.child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .child(visuals::render_visual_card(
                                90_000 + slide_idx as u64,
                                String::new(),
                                &vspec,
                                sp,
                                style.is_dark,
                            )),
                    )
                })
                .when(!has_visual && slide.image.is_some(), |col| {
                    col.child(render_slide_image_card_gpui(
                        slide.image.as_ref().unwrap(),
                        slide_images,
                        340.0 * scale,
                        style,
                        scale,
                        false,
                    ))
                })
                .when(!has_visual && slide.image.is_none() && !slide.bullets.is_empty(), |col| {
                    col.child(render_slide_bullets_gpui(&slide.bullets, 15.0, style, scale))
                })
                .when_some(slide.callout.clone(), |col, callout| {
                    col.child(render_slide_callout_gpui(&callout, style, scale))
                });
        }
        SlideLayout::Bullets => {
            let has_kpis = !slide.kpis.is_empty();
            wrap = wrap
                .child(render_slide_header_gpui(slide, style, scale))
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
                        style.is_dark,
                    ))
                });
            if let Some(img_spec) = &slide.image {
                wrap = wrap.child(
                    h_flex()
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .gap(px(22.0 * scale))
                        .items_start()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(render_slide_bullets_gpui(&slide.bullets, 15.0, style, scale)),
                        )
                        .child(
                            div()
                                .w(px(385.0 * scale))
                                .flex_shrink_0()
                                .child(render_slide_image_card_gpui(
                                    img_spec,
                                    slide_images,
                                    310.0 * scale,
                                    style,
                                    scale,
                                    false,
                                )),
                        ),
                );
            } else {
                wrap = wrap.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .child(render_slide_bullets_gpui(&slide.bullets, 16.0, style, scale)),
                );
            }
            wrap = wrap.when_some(slide.callout.clone(), |col, callout| {
                col.child(render_slide_callout_gpui(&callout, style, scale))
            });
        }
    }

    wrap
}

fn render_title_hero_gpui(
    deck: &PresentationDeck,
    slide: &SlideSpec,
    style: SlideVisualStyle,
    scale: f32,
) -> Div {
    let sp = style.palette;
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
    v_flex()
        .w_full()
        .justify_center()
        .gap(px(14.0 * scale))
        .when_some(slide.kicker.clone(), |col, k| {
            col.child(
                div()
                    .text_size(px(12.0 * scale))
                    .font_family(style.kicker_font)
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(sp.accent)
                    .child(k.to_uppercase()),
            )
        })
        .child(
            div()
                .text_size(px(42.0 * scale))
                .line_height(px(50.0 * scale))
                .font_family(style.heading_font)
                .font_weight(gpui_kit::FontWeight::BOLD)
                .text_color(sp.text)
                .child(title_text),
        )
        .when_some(sub, |col, s| {
            col.child(
                div()
                    .max_w(px(760.0 * scale))
                    .text_size(px(19.0 * scale))
                    .line_height(px(26.0 * scale))
                    .font_family(style.body_font)
                    .text_color(sp.muted)
                    .child(s),
            )
        })
        .child(
            div()
                .w(px(72.0 * scale))
                .h(px(3.5 * scale))
                .rounded_full()
                .bg(sp.accent),
        )
        .when(!meta_parts.is_empty(), |col| {
            col.child(
                div()
                    .pt(px(6.0 * scale))
                    .text_size(px(13.0 * scale))
                    .font_family(style.body_font)
                    .text_color(sp.muted)
                    .child(meta_parts.join("  ·  ")),
            )
        })
}

fn render_section_hero_gpui(slide: &SlideSpec, style: SlideVisualStyle, scale: f32) -> Div {
    let sp = style.palette;
    h_flex()
        .w_full()
        .gap(px(18.0 * scale))
        .items_stretch()
        .child(
            div()
                .w(px(4.5 * scale))
                .rounded_full()
                .bg(sp.accent),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap(px(8.0 * scale))
                .when_some(slide.kicker.clone(), |col, k| {
                    col.child(
                        div()
                            .text_size(px(12.0 * scale))
                            .font_family(style.kicker_font)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(sp.accent)
                            .child(k.to_uppercase()),
                    )
                })
                .child(
                    div()
                        .text_size(px(36.0 * scale))
                        .line_height(px(44.0 * scale))
                        .font_family(style.heading_font)
                        .font_weight(gpui_kit::FontWeight::BOLD)
                        .text_color(sp.text)
                        .child(slide.title.clone()),
                )
                .when_some(slide.subtitle.clone(), |col, s| {
                    col.child(
                        div()
                            .max_w(px(720.0 * scale))
                            .text_size(px(17.0 * scale))
                            .line_height(px(24.0 * scale))
                            .font_family(style.body_font)
                            .text_color(sp.muted)
                            .child(s),
                    )
                }),
        )
}

fn render_quote_card_gpui(slide: &SlideSpec, style: SlideVisualStyle, scale: f32) -> Div {
    let sp = style.palette;
    let quote = slide
        .quote
        .clone()
        .or_else(|| slide.subtitle.clone())
        .unwrap_or_else(|| slide.title.clone());
    h_flex()
        .w_full()
        .rounded(px(style.card_radius * scale))
        .bg(sp.surface_subtle)
        .border_1()
        .border_color(sp.line)
        .overflow_hidden()
        .child(div().w(px(5.0 * scale)).flex_shrink_0().bg(sp.accent))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .p(px(28.0 * scale))
                .gap(px(16.0 * scale))
                .child(
                    div()
                        .text_size(px(24.0 * scale))
                        .line_height(px(34.0 * scale))
                        .font_family(style.quote_font)
                        .when(style.quote_italic, |d| d.italic())
                        .text_color(sp.text)
                        .child(format!("“{quote}”")),
                )
                .when_some(slide.quote_author.clone(), |col, author| {
                    col.child(
                        div()
                            .text_size(px(14.0 * scale))
                            .font_family(style.body_font)
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(sp.accent)
                            .child(format!("— {author}")),
                    )
                }),
        )
}

fn render_two_col_left_gpui(slide: &SlideSpec, style: SlideVisualStyle, scale: f32) -> Div {
    let sp = style.palette;
    let left_items = if !slide.left_bullets.is_empty() {
        &slide.left_bullets
    } else {
        &slide.bullets
    };
    v_flex()
        .w_full()
        .h_full()
        .p(px(18.0 * scale))
        .gap(px(10.0 * scale))
        .rounded(px(style.card_radius * scale))
        .bg(sp.surface_subtle)
        .border_1()
        .border_color(sp.line)
        .overflow_hidden()
        .when_some(slide.left_title.clone(), |col, t| {
            col.child(
                div()
                    .text_size(px(15.0 * scale))
                    .font_family(style.heading_font)
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(sp.accent)
                    .child(t),
            )
        })
        .child(render_slide_bullets_gpui(left_items, 14.0, style, scale))
}

fn render_two_col_right_gpui(slide: &SlideSpec, style: SlideVisualStyle, scale: f32) -> Div {
    let sp = style.palette;
    v_flex()
        .w_full()
        .h_full()
        .p(px(18.0 * scale))
        .gap(px(10.0 * scale))
        .rounded(px(style.card_radius * scale))
        .bg(sp.surface_subtle)
        .border_1()
        .border_color(sp.line)
        .overflow_hidden()
        .when_some(slide.right_title.clone(), |col, t| {
            col.child(
                div()
                    .text_size(px(15.0 * scale))
                    .font_family(style.heading_font)
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(sp.accent)
                    .child(t),
            )
        })
        .child(render_slide_bullets_gpui(&slide.right_bullets, 14.0, style, scale))
}

fn render_canvas_text_box_gpui(
    text: &str,
    role: CanvasTextRole,
    align: CanvasTextAlign,
    font_scale: f32,
    style: SlideVisualStyle,
    scale: f32,
) -> Div {
    let sp = style.palette;
    let font_px = role.base_pt() * font_scale.clamp(0.5, 3.0) * scale;
    let line_px = font_px * 1.38;
    let (family, weight, color) = match role {
        CanvasTextRole::Heading => (style.heading_font, gpui_kit::FontWeight::BOLD, sp.text),
        CanvasTextRole::Body => (style.body_font, gpui_kit::FontWeight::NORMAL, sp.text),
        CanvasTextRole::Callout => (style.body_font, gpui_kit::FontWeight::SEMIBOLD, sp.text),
        CanvasTextRole::Caption => (style.body_font, gpui_kit::FontWeight::NORMAL, sp.muted),
    };
    let mut box_el = v_flex()
        .w_full()
        .h_full()
        .p(px(if role == CanvasTextRole::Callout {
            10.0 * scale
        } else {
            6.0 * scale
        }))
        .overflow_hidden();

    if role == CanvasTextRole::Callout {
        box_el = box_el
            .rounded(px(style.card_radius.min(8.0) * scale))
            .bg(sp.accent.opacity(0.12))
            .border_1()
            .border_color(sp.accent.opacity(0.4))
            .border_l_4();
    }

    let mut text_el = div()
        .w_full()
        .text_size(px(font_px))
        .line_height(px(line_px))
        .font_family(family)
        .font_weight(weight)
        .text_color(color);
    text_el = match align {
        CanvasTextAlign::Left => text_el.text_left(),
        CanvasTextAlign::Center => text_el.text_center(),
        CanvasTextAlign::Right => text_el.text_right(),
    };

    box_el.child(text_el.child(text.to_string()))
}

fn render_readonly_canvas_element(
    el: &SlideCanvasElement,
    slide_images: &HashMap<String, Arc<Image>>,
    style: SlideVisualStyle,
    card_w: f32,
    card_h: f32,
    scale: f32,
) -> Div {
    let rect = el.rect();
    let inner = match el {
        SlideCanvasElement::Image { image, .. } => render_slide_image_card_gpui(
            image,
            slide_images,
            (rect.h * card_h).max(40.0),
            style,
            scale,
            true,
        ),
        SlideCanvasElement::Text {
            text,
            role,
            align,
            font_scale,
            ..
        } => render_canvas_text_box_gpui(
            text,
            *role,
            *align,
            font_scale.unwrap_or(1.0),
            style,
            scale,
        ),
    };
    div()
        .absolute()
        .left(px(rect.x * card_w))
        .top(px(rect.y * card_h))
        .w(px(rect.w * card_w))
        .h(px(rect.h * card_h))
        .overflow_hidden()
        .child(inner)
}

fn render_slide_image_card_gpui(
    spec: &DeckImage,
    slide_images: &HashMap<String, Arc<Image>>,
    max_height_px: f32,
    style: SlideVisualStyle,
    scale: f32,
    fill_parent_height: bool,
) -> Div {
    let sp = style.palette;
    let fit = match spec.fit {
        DeckImageFit::Contain => ObjectFit::Contain,
        DeckImageFit::Cover => ObjectFit::Cover,
    };
    let pad = 10.0 * scale;
    let has_caption = spec
        .caption
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let caption_reserve = if has_caption { 22.0 * scale } else { 0.0 };
    let img_h = (max_height_px - pad * 2.0 - caption_reserve).max(40.0);

    let mut card = v_flex()
        .w_full()
        .when(fill_parent_height, |d| d.h_full())
        .p(px(pad))
        .gap(px(6.0 * scale))
        .rounded(px(style.card_radius * scale))
        .bg(sp.surface_subtle)
        .border_1()
        .border_color(sp.line)
        .overflow_hidden();

    if let Some(loaded) = slide_images.get(&spec.path).cloned() {
        let mut frame = div()
            .w_full()
            .when(fill_parent_height, |d| d.flex_1().min_h_0())
            .rounded(px((style.card_radius * 0.65 * scale).max(2.0)))
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center();
        if !fill_parent_height {
            if spec.fit == DeckImageFit::Cover {
                frame = frame.h(px(img_h));
            } else {
                frame = frame.max_h(px(img_h));
            }
        }
        let img_el = if fill_parent_height {
            img(loaded).w_full().h_full().object_fit(fit)
        } else if spec.fit == DeckImageFit::Cover {
            img(loaded).w_full().h(px(img_h)).object_fit(fit)
        } else {
            img(loaded).w_full().max_h(px(img_h)).object_fit(fit)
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
                .when(fill_parent_height, |d| d.flex_1().min_h_0())
                .when(!fill_parent_height, |d| d.h(px((img_h * 0.7).max(90.0))))
                .items_center()
                .justify_center()
                .rounded(px(6.0 * scale))
                .bg(sp.bg)
                .border_1()
                .border_color(sp.line)
                .child(
                    div()
                        .text_size(px(11.5 * scale))
                        .font_family(style.body_font)
                        .text_color(sp.muted)
                        .child(label),
                ),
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
                .flex_shrink_0()
                .text_size(px(10.5 * scale))
                .font_family(style.body_font)
                .text_color(sp.muted)
                .truncate()
                .child(caption.to_string()),
        );
    }

    card
}

fn render_slide_header_gpui(slide: &SlideSpec, style: SlideVisualStyle, scale: f32) -> Div {
    let sp = style.palette;
    let divider = match style.header_divider {
        DeckHeaderDivider::Hairline => div().w_full().h(px(1.0)).bg(sp.line),
        DeckHeaderDivider::BoldRule => div().w_full().h(px((1.8 * scale).max(1.5))).bg(sp.line),
        DeckHeaderDivider::DoubleRule => v_flex()
            .w_full()
            .gap(px(2.5 * scale))
            .child(div().w_full().h(px((1.2 * scale).max(1.0))).bg(sp.accent))
            .child(div().w_full().h(px(1.0)).bg(sp.line)),
        DeckHeaderDivider::Dashed => div()
            .w_full()
            .h(px(1.0))
            .bg(sp.accent.opacity(0.45)),
    };

    v_flex()
        .w_full()
        .gap(px(4.0 * scale))
        .when_some(slide.kicker.clone(), |col, k| {
            col.child(
                div()
                    .text_size(px(10.5 * scale))
                    .font_family(style.kicker_font)
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(sp.accent)
                    .child(k.to_uppercase()),
            )
        })
        .child(
            div()
                .text_size(px(26.0 * scale))
                .line_height(px(32.0 * scale))
                .font_family(style.heading_font)
                .font_weight(gpui_kit::FontWeight::BOLD)
                .text_color(sp.text)
                .child(slide.title.clone()),
        )
        .when_some(slide.subtitle.clone(), |col, sub| {
            col.child(
                div()
                    .text_size(px(13.5 * scale))
                    .line_height(px(18.0 * scale))
                    .font_family(style.body_font)
                    .text_color(sp.muted)
                    .child(sub),
            )
        })
        .child(div().pt(px(6.0 * scale)).w_full().child(divider))
}

fn render_slide_bullets_gpui(
    bullets: &[String],
    base_pt: f32,
    style: SlideVisualStyle,
    scale: f32,
) -> Div {
    let sp = style.palette;
    let font_px = base_pt * scale;
    let mut list = v_flex().w_full().gap(px(10.0 * scale));
    for item in bullets {
        let marker = match style.bullet_motif {
            DeckBulletMotif::Dot => div()
                .mt(px(font_px * 0.45))
                .size(px(6.0 * scale))
                .flex_shrink_0()
                .rounded_full()
                .bg(sp.accent),
            DeckBulletMotif::Square => div()
                .mt(px(font_px * 0.44))
                .size(px(5.5 * scale))
                .flex_shrink_0()
                .bg(sp.accent),
            DeckBulletMotif::Dash => div()
                .mt(px(font_px * 0.62))
                .w(px(9.0 * scale))
                .h(px(2.0 * scale))
                .flex_shrink_0()
                .bg(sp.accent),
            DeckBulletMotif::Bar => div()
                .mt(px(font_px * 0.22))
                .w(px(2.8 * scale))
                .h(px(font_px * 0.85))
                .flex_shrink_0()
                .bg(sp.accent),
        };
        list = list.child(
            h_flex()
                .w_full()
                .gap(px(10.0 * scale))
                .items_start()
                .child(marker)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(font_px))
                        .line_height(px(font_px * 1.42))
                        .font_family(style.body_font)
                        .text_color(sp.text)
                        .child(item.clone()),
                ),
        );
    }
    list
}

fn render_slide_callout_gpui(callout: &str, style: SlideVisualStyle, scale: f32) -> Div {
    let sp = style.palette;
    h_flex()
        .w_full()
        .px(px(14.0 * scale))
        .py(px(10.0 * scale))
        .gap(px(10.0 * scale))
        .items_center()
        .rounded(px((style.card_radius * 0.85 * scale).max(2.0)))
        .bg(sp.accent.opacity(0.11))
        .border_1()
        .border_color(sp.accent.opacity(0.35))
        .child(
            div()
                .w(px(3.5 * scale))
                .h(px(20.0 * scale))
                .flex_shrink_0()
                .rounded_full()
                .bg(sp.accent),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(12.5 * scale))
                .line_height(px(16.5 * scale))
                .font_family(style.body_font)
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

    #[test]
    fn canvas_snap_and_resize_helpers_clamp_and_preserve_aspect() {
        let start = SlideRect::new(0.20, 0.20, 0.30, 0.30);
        // Snapping near center (0.5) snaps center of rect to 0.5 => x = 0.35
        let (snapped, gx, _) = snap_moved_rect(
            SlideRect::new(0.355, 0.20, 0.30, 0.30),
            &[0.5],
            &[0.45],
            true,
        );
        assert_eq!(gx, Some(0.5));
        assert!((snapped.x - 0.35).abs() < 1e-4);

        // Aspect-locked resize from SE corner preserves h/w ratio
        let resized = apply_resize_delta(start, ResizeCorner::Se, 0.15, 0.02, Some(1.0));
        assert!((resized.w - resized.h).abs() < 1e-4);
        assert!(resized.is_valid());

        // Dropped wide 16:9 image fits cleanly inside safe stage bounds
        let dropped = compute_dropped_image_rect((0.5, 0.5), Some((1920, 1080)), 0);
        assert!(dropped.is_valid());
        assert!((dropped.w - dropped.h).abs() < 0.05);
    }

    #[test]
    fn fullscreen_auto_hud_only_activates_for_single_display_viewing() {
        assert!(should_use_fullscreen_auto_hud(true, false, false, false));
        assert!(!should_use_fullscreen_auto_hud(false, false, false, false));
        assert!(!should_use_fullscreen_auto_hud(true, true, false, false));
        assert!(!should_use_fullscreen_auto_hud(true, false, true, false));
        assert!(!should_use_fullscreen_auto_hud(true, false, false, true));

        assert_eq!(format_elapsed_clock(0), "00:00");
        assert_eq!(format_elapsed_clock(65), "01:05");
        assert_eq!(format_elapsed_clock(3661), "1:01:01");
    }

    #[test]
    fn inline_text_read_and_apply_roundtrips_slots_and_canvas_text() {
        let mut slide = SlideSpec {
            layout: SlideLayout::Bullets,
            title: "Original Title".into(),
            bullets: vec!["First".into(), "Second".into()],
            callout: Some("Key takeaway".into()),
            elements: vec![SlideCanvasElement::Text {
                id: "txt-1".into(),
                text: "Note".into(),
                role: CanvasTextRole::Body,
                align: CanvasTextAlign::Left,
                font_scale: Some(1.0),
                rect: SlideRect::new(0.2, 0.2, 0.3, 0.15),
            }],
            ..SlideSpec::default()
        };

        assert_eq!(
            read_editable_target_text(&slide, &CanvasTarget::Slot(SlideSlot::Header)).as_deref(),
            Some("Original Title")
        );
        apply_editable_target_text(&mut slide, &CanvasTarget::Slot(SlideSlot::Header), "New Title");
        assert_eq!(slide.title, "New Title");

        apply_editable_target_text(
            &mut slide,
            &CanvasTarget::Slot(SlideSlot::Body),
            "Alpha\n\nBeta",
        );
        assert_eq!(slide.bullets, vec!["Alpha", "Beta"]);

        apply_editable_target_text(
            &mut slide,
            &CanvasTarget::Element("txt-1".into()),
            "Updated note",
        );
        assert_eq!(
            read_editable_target_text(&slide, &CanvasTarget::Element("txt-1".into())).as_deref(),
            Some("Updated note")
        );

        assert!(read_editable_target_text(&slide, &CanvasTarget::Slot(SlideSlot::PrimaryImage)).is_none());
    }

    #[test]
    fn canvas_element_ids_never_collide_and_snap_does_not_ratchet() {
        let slide = SlideSpec {
            elements: vec![SlideCanvasElement::Text {
                id: "txt-1-7".into(),
                text: "Existing".into(),
                role: CanvasTextRole::Body,
                align: CanvasTextAlign::Left,
                font_scale: Some(1.0),
                rect: SlideRect::new(0.2, 0.2, 0.3, 0.15),
            }],
            ..SlideSpec::default()
        };
        let deck = PresentationDeck {
            title: "Test".into(),
            subtitle: None,
            author: None,
            date: None,
            theme: DeckTheme::Editorial,
            slides: vec![slide.clone()],
        };
        let mut seq = initial_next_el_seq(&deck);
        assert_eq!(seq, 8);
        let id = alloc_canvas_element_id(&mut seq, &slide.elements, "txt", 1);
        assert_eq!(id, "txt-1-8");

        // Nearby snap lines must measure against the original rect position, never ratcheting.
        let orig = SlideRect::new(0.50, 0.40, 0.20, 0.10);
        let (snapped, gx, _) = snap_moved_rect(orig, &[0.508, 0.514], &[], true);
        assert_eq!(gx, Some(0.508));
        assert!((snapped.x - 0.508).abs() < 1e-4, "got {}", snapped.x);
    }
}
