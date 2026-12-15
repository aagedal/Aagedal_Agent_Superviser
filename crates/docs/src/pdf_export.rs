//! Pure-Rust 16:9 widescreen vector PDF 1.4 slide deck exporter (`flate2` compressed streams,
//! built-in Standard 14 Helvetica / Times / Courier WinAnsi fonts, zero external binaries).
//!
//! Renders every [`SlideLayout`] including KPI cards, vector Bar/HBar/Line/Area/Pie/Donut charts,
//! data tables, callout boxes, style-matched typography & visual motifs, interactive canvas
//! overrides and freeform overlay elements, footer source citations, and slide numbers.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use flate2::Compression;
use flate2::write::ZlibEncoder;

use crate::deck::{
    CANONICAL_STAGE_H, CANONICAL_STAGE_W, CanvasTextAlign, CanvasTextRole, DeckAccentMotif,
    DeckBulletMotif, DeckChart, DeckChartKind, DeckFontRole, DeckHeaderDivider, DeckImage,
    DeckImageFit, DeckKpi, DeckTable, DeckTheme, PresentationDeck, SlideCanvasElement, SlideLayout,
    SlideRect, SlideSpec, default_slot_rects, validate_deck,
};
use crate::image_meta::{decode_image_to_dynamic, detect_image_mime, inspect_image_bytes};

const PAGE_W: f32 = CANONICAL_STAGE_W;
const PAGE_H: f32 = CANONICAL_STAGE_H;
const MARGIN_X: f32 = 54.0;
const MARGIN_TOP: f32 = 44.0;
const FOOTER_Y: f32 = 22.0;

#[derive(Clone, Copy)]
struct Rgb(f32, f32, f32);

impl Rgb {
    const fn from_hex(hex: u32) -> Self {
        Self(
            ((hex >> 16) & 0xFF) as f32 / 255.0,
            ((hex >> 8) & 0xFF) as f32 / 255.0,
            (hex & 0xFF) as f32 / 255.0,
        )
    }

    fn blend(self, other: Self, t: f32) -> Self {
        let inv = 1.0 - t;
        Self(
            self.0 * inv + other.0 * t,
            self.1 * inv + other.1 * t,
            self.2 * inv + other.2 * t,
        )
    }
}

/// Built-in Standard 14 PDF Type1 font faces registered in every page's `/Font` resource dictionary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PdfFontFace {
    Sans,
    SansBold,
    SansItalic,
    Serif,
    SerifBold,
    SerifItalic,
    Mono,
    MonoBold,
}

impl PdfFontFace {
    const fn resource_name(self) -> &'static str {
        match self {
            Self::Sans => "F1",
            Self::SansBold => "F2",
            Self::SansItalic => "F3",
            Self::Serif => "F4",
            Self::SerifBold => "F5",
            Self::SerifItalic => "F6",
            Self::Mono => "F7",
            Self::MonoBold => "F8",
        }
    }

    const fn from_role(role: DeckFontRole, bold: bool, italic: bool) -> Self {
        match (role, bold, italic) {
            (DeckFontRole::Sans, true, _) => Self::SansBold,
            (DeckFontRole::Sans, false, true) => Self::SansItalic,
            (DeckFontRole::Sans, false, false) => Self::Sans,
            (DeckFontRole::Serif, true, _) => Self::SerifBold,
            (DeckFontRole::Serif, false, true) => Self::SerifItalic,
            (DeckFontRole::Serif, false, false) => Self::Serif,
            (DeckFontRole::Mono, true, _) => Self::MonoBold,
            (DeckFontRole::Mono, false, _) => Self::Mono,
        }
    }
}

#[derive(Clone, Copy)]
struct PdfTheme {
    bg: Rgb,
    card: Rgb,
    border: Rgb,
    text: Rgb,
    muted: Rgb,
    accent: Rgb,
    good: Rgb,
    warn: Rgb,
    bad: Rgb,
    series: [Rgb; 6],
    heading_face: PdfFontFace,
    body_face: PdfFontFace,
    body_bold_face: PdfFontFace,
    kicker_face: PdfFontFace,
    quote_face: PdfFontFace,
    mono_face: PdfFontFace,
    mono_bold_face: PdfFontFace,
    accent_motif: DeckAccentMotif,
    bullet_motif: DeckBulletMotif,
    header_divider: DeckHeaderDivider,
}

fn pdf_theme(theme: DeckTheme) -> PdfTheme {
    let spec = theme.style_spec();
    PdfTheme {
        bg: Rgb::from_hex(spec.bg),
        card: Rgb::from_hex(spec.card),
        border: Rgb::from_hex(spec.border),
        text: Rgb::from_hex(spec.text),
        muted: Rgb::from_hex(spec.muted),
        accent: Rgb::from_hex(spec.accent),
        good: Rgb::from_hex(spec.good),
        warn: Rgb::from_hex(spec.warn),
        bad: Rgb::from_hex(spec.bad),
        series: [
            Rgb::from_hex(spec.series[0]),
            Rgb::from_hex(spec.series[1]),
            Rgb::from_hex(spec.series[2]),
            Rgb::from_hex(spec.series[3]),
            Rgb::from_hex(spec.series[4]),
            Rgb::from_hex(spec.series[5]),
        ],
        heading_face: PdfFontFace::from_role(spec.heading_font, true, false),
        body_face: PdfFontFace::from_role(spec.body_font, false, false),
        body_bold_face: PdfFontFace::from_role(spec.body_font, true, false),
        kicker_face: PdfFontFace::from_role(spec.kicker_font, true, false),
        quote_face: PdfFontFace::from_role(spec.quote_font, false, spec.quote_italic),
        mono_face: PdfFontFace::from_role(spec.mono_font, false, false),
        mono_bold_face: PdfFontFace::from_role(spec.mono_font, true, false),
        accent_motif: spec.accent_motif,
        bullet_motif: spec.bullet_motif,
        header_divider: spec.header_divider,
    }
}

const MAX_DECK_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_PDF_EMBED_EDGE: u32 = 2400;

struct PdfEmbeddedImage {
    resource_name: String,
    width: u32,
    height: u32,
    color_space: &'static str, // "/DeviceRGB" or "/DeviceGray"
    filter: &'static str,      // "/DCTDecode" or "/FlateDecode"
    data: Vec<u8>,
    smask_flate: Option<Vec<u8>>,
}

struct PdfImageStore {
    asset_root: Option<PathBuf>,
    by_rel_path: HashMap<String, Option<usize>>,
    images: Vec<PdfEmbeddedImage>,
}

impl PdfImageStore {
    fn new(asset_root: Option<&Path>) -> Self {
        let canon_root = asset_root.and_then(|p| std::fs::canonicalize(p).ok());
        Self {
            asset_root: canon_root,
            by_rel_path: HashMap::new(),
            images: Vec::new(),
        }
    }

    fn resolve_and_embed(&mut self, rel_path: &str) -> Option<(String, u32, u32)> {
        if let Some(cached) = self.by_rel_path.get(rel_path) {
            return cached.map(|idx| {
                let im = &self.images[idx];
                (im.resource_name.clone(), im.width, im.height)
            });
        }
        let embedded = self.load_image_for_pdf(rel_path);
        match embedded {
            Some(img) => {
                let idx = self.images.len();
                let res = (img.resource_name.clone(), img.width, img.height);
                self.images.push(img);
                self.by_rel_path.insert(rel_path.to_string(), Some(idx));
                Some(res)
            }
            None => {
                self.by_rel_path.insert(rel_path.to_string(), None);
                None
            }
        }
    }

    fn load_image_for_pdf(&self, rel_path: &str) -> Option<PdfEmbeddedImage> {
        let root = self.asset_root.as_deref()?;
        let rel = Path::new(rel_path.trim());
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
        let joined = root.join(rel);
        let sym_meta = std::fs::symlink_metadata(&joined).ok()?;
        if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
            return None;
        }
        let canon = std::fs::canonicalize(&joined).ok()?;
        if !canon.starts_with(root) {
            return None;
        }
        let meta = std::fs::metadata(&canon).ok()?;
        if meta.len() == 0 || meta.len() > MAX_DECK_IMAGE_BYTES {
            return None;
        }
        let mut raw = Vec::with_capacity(meta.len() as usize);
        std::fs::File::open(&canon)
            .ok()?
            .take(MAX_DECK_IMAGE_BYTES + 1)
            .read_to_end(&mut raw)
            .ok()?;
        if raw.len() as u64 > MAX_DECK_IMAGE_BYTES {
            return None;
        }
        let resource_name = format!("Im{}", self.images.len() + 1);
        build_pdf_embedded_image(resource_name, &raw)
    }
}

fn build_pdf_embedded_image(resource_name: String, raw: &[u8]) -> Option<PdfEmbeddedImage> {
    let mime = detect_image_mime(raw)?;
    let meta = inspect_image_bytes(raw).ok();
    let orientation = meta
        .as_ref()
        .and_then(|m| m.technical.orientation.as_deref())
        .and_then(|s| s.chars().next())
        .and_then(|c| c.to_digit(10))
        .unwrap_or(1);

    // Direct JPEG `/DCTDecode` pass-through only for 8-bit, unrotated, Huffman-coded DCT YCbCr or
    // Grayscale JPEGs within pixel bounds. Lossless/arithmetic JPEGs, non-8-bit JPEGs, and raw RGB
    // JPEGs (which lack `/DecodeParms << /ColorTransform 0 >>`) decode via `decode_image_to_dynamic`
    // + Flate instead so PDF viewers never reject the stream or misapply YCbCr->RGB conversion.
    let is_huffman_dct = meta
        .as_ref()
        .and_then(|m| m.technical.encoding.as_deref())
        .is_some_and(|enc| {
            matches!(
                enc,
                "Baseline DCT (Huffman)"
                    | "Extended Sequential DCT (Huffman)"
                    | "Progressive DCT (Huffman)"
            )
        });
    if mime == "image/jpeg"
        && orientation == 1
        && is_huffman_dct
        && let Some(ref m) = meta
        && m.technical.bit_depth_per_channel == Some(8)
        && m.technical.width > 0
        && m.technical.height > 0
        && m.technical.width <= MAX_PDF_EMBED_EDGE
        && m.technical.height <= MAX_PDF_EMBED_EDGE
        && matches!(m.technical.color_model.as_str(), "YCbCr" | "Grayscale")
    {
        let cs = if m.technical.color_model == "Grayscale" {
            "/DeviceGray"
        } else {
            "/DeviceRGB"
        };
        return Some(PdfEmbeddedImage {
            resource_name,
            width: m.technical.width,
            height: m.technical.height,
            color_space: cs,
            filter: "/DCTDecode",
            data: raw.to_vec(),
            smask_flate: None,
        });
    }

    let mut dyn_img = decode_image_to_dynamic(raw).ok()?;
    // AVIF (`irot`/`imir`) and JPEG XL already apply orientation during decode.
    if mime != "image/avif" && mime != "image/jxl" {
        dyn_img = apply_exif_orientation(dyn_img, orientation);
    }
    let (w, h) = (dyn_img.width(), dyn_img.height());
    if w == 0 || h == 0 {
        return None;
    }
    if w > MAX_PDF_EMBED_EDGE || h > MAX_PDF_EMBED_EDGE {
        dyn_img = dyn_img.resize(
            MAX_PDF_EMBED_EDGE,
            MAX_PDF_EMBED_EDGE,
            image::imageops::FilterType::Triangle,
        );
    }
    let rgba = dyn_img.to_rgba8();
    let (fw, fh) = (rgba.width(), rgba.height());
    let pixel_count = (fw as usize).saturating_mul(fh as usize);
    let mut rgb_bytes = Vec::with_capacity(pixel_count * 3);
    let mut alpha_bytes = Vec::with_capacity(pixel_count);
    let mut any_transparent = false;
    for px in rgba.pixels() {
        rgb_bytes.extend_from_slice(&px.0[0..3]);
        alpha_bytes.push(px.0[3]);
        if px.0[3] < 255 {
            any_transparent = true;
        }
    }
    let flate_rgb = compress_stream(&rgb_bytes).ok()?;
    let smask_flate = if any_transparent {
        compress_stream(&alpha_bytes).ok()
    } else {
        None
    };

    Some(PdfEmbeddedImage {
        resource_name,
        width: fw,
        height: fh,
        color_space: "/DeviceRGB",
        filter: "/FlateDecode",
        data: flate_rgb,
        smask_flate,
    })
}

fn apply_exif_orientation(img: image::DynamicImage, orientation: u32) -> image::DynamicImage {
    match orientation {
        2 => img.fliph(),
        3 => img.rotate180(),
        4 => img.flipv(),
        5 => img.rotate90().fliph(),
        6 => img.rotate90(),
        7 => img.rotate270().fliph(),
        8 => img.rotate270(),
        _ => img,
    }
}

/// Exports a [`PresentationDeck`] to a crisp 16:9 vector PDF file at `output_path`.
///
/// Relative slide image paths are resolved against the parent project directory (if `output_path`
/// lives inside a `presentations/` directory, its parent is used; otherwise `output_path`'s parent).
pub fn export_deck_to_pdf(output_path: &Path, deck: &PresentationDeck) -> anyhow::Result<()> {
    let parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let inferred_root = if parent
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("presentations"))
    {
        parent
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    } else {
        parent
    };
    export_deck_to_pdf_with_base(output_path, deck, Some(inferred_root))
}

/// Exports a [`PresentationDeck`] to a 16:9 vector PDF file, resolving relative slide image paths
/// strictly inside `asset_root`.
pub fn export_deck_to_pdf_with_base(
    output_path: &Path,
    deck: &PresentationDeck,
    asset_root: Option<&Path>,
) -> anyhow::Result<()> {
    validate_deck(deck)?;
    if let Some(parent) = output_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }

    let palette = pdf_theme(deck.theme);
    let total = deck.slides.len();
    let mut image_store = PdfImageStore::new(asset_root);
    let mut pages: Vec<(Vec<u8>, Vec<String>)> = Vec::with_capacity(total);
    for (idx, slide) in deck.slides.iter().enumerate() {
        let (content, used_images) =
            render_slide_stream(deck, slide, idx + 1, total, palette, &mut image_store);
        pages.push((compress_stream(content.as_bytes())?, used_images));
    }

    let pdf_bytes = assemble_pdf(&deck.title, &pages, &image_store.images);
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        output_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("presentation"),
        std::process::id(),
        seq
    );
    let tmp_path = output_path.with_file_name(tmp_name);
    if let Err(err) = std::fs::write(&tmp_path, pdf_bytes) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err)
            .with_context(|| format!("writing presentation PDF {}", output_path.display()));
    }
    #[cfg(target_os = "windows")]
    if output_path.exists() {
        let _ = std::fs::remove_file(output_path);
    }
    if let Err(err) = std::fs::rename(&tmp_path, output_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err)
            .with_context(|| format!("committing presentation PDF {}", output_path.display()));
    }
    Ok(())
}

/// Helper wrapping top-down Y coordinates (0 at top, `PAGE_H` at bottom) into PDF bottom-up coords.
struct Canvas {
    ops: String,
}

impl Canvas {
    fn new() -> Self {
        Self {
            ops: String::with_capacity(4096),
        }
    }

    fn pdf_y(top_y: f32) -> f32 {
        PAGE_H - top_y
    }

    fn push_clip(&mut self, x: f32, top_y: f32, w: f32, h: f32) {
        let y = PAGE_H - top_y - h;
        self.ops
            .push_str(&format!("q {x:.2} {y:.2} {w:.2} {h:.2} re W n\n"));
    }

    fn pop_clip(&mut self) {
        self.ops.push_str("Q\n");
    }

    fn fill_rect(&mut self, x: f32, top_y: f32, w: f32, h: f32, color: Rgb) {
        let y = PAGE_H - top_y - h;
        self.ops.push_str(&format!(
            "{:.3} {:.3} {:.3} rg {:.2} {:.2} {:.2} {:.2} re f\n",
            color.0, color.1, color.2, x, y, w, h
        ));
    }

    fn stroke_rect(&mut self, x: f32, top_y: f32, w: f32, h: f32, color: Rgb, width: f32) {
        let y = PAGE_H - top_y - h;
        self.ops.push_str(&format!(
            "{:.2} w {:.3} {:.3} {:.3} RG {:.2} {:.2} {:.2} {:.2} re S\n",
            width, color.0, color.1, color.2, x, y, w, h
        ));
    }

    fn draw_line(&mut self, x1: f32, top_y1: f32, x2: f32, top_y2: f32, color: Rgb, width: f32) {
        self.ops.push_str(&format!(
            "{:.2} w {:.3} {:.3} {:.3} RG {:.2} {:.2} m {:.2} {:.2} l S\n",
            width,
            color.0,
            color.1,
            color.2,
            x1,
            Self::pdf_y(top_y1),
            x2,
            Self::pdf_y(top_y2)
        ));
    }

    fn draw_dashed_line(
        &mut self,
        x1: f32,
        top_y1: f32,
        x2: f32,
        top_y2: f32,
        color: Rgb,
        width: f32,
    ) {
        self.ops.push_str(&format!(
            "q [4 3] 0 d {:.2} w {:.3} {:.3} {:.3} RG {:.2} {:.2} m {:.2} {:.2} l S Q\n",
            width,
            color.0,
            color.1,
            color.2,
            x1,
            Self::pdf_y(top_y1),
            x2,
            Self::pdf_y(top_y2)
        ));
    }

    fn fill_polygon(&mut self, pts: &[(f32, f32)], color: Rgb) {
        if pts.len() < 3 {
            return;
        }
        self.ops
            .push_str(&format!("{:.3} {:.3} {:.3} rg ", color.0, color.1, color.2));
        self.ops
            .push_str(&format!("{:.2} {:.2} m ", pts[0].0, Self::pdf_y(pts[0].1)));
        for &(x, y) in &pts[1..] {
            self.ops
                .push_str(&format!("{:.2} {:.2} l ", x, Self::pdf_y(y)));
        }
        self.ops.push_str("h f\n");
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, color: Rgb) {
        let mut pts = Vec::with_capacity(14);
        for i in 0..14 {
            let a = std::f32::consts::TAU * (i as f32 / 14.0);
            pts.push((cx + r * a.cos(), cy + r * a.sin()));
        }
        self.fill_polygon(&pts, color);
    }

    fn draw_text(
        &mut self,
        x: f32,
        baseline_top_y: f32,
        size: f32,
        face: PdfFontFace,
        color: Rgb,
        text: &str,
    ) {
        let font = face.resource_name();
        let encoded = pdf_escape_winansi(text);
        self.ops.push_str(&format!(
            "BT /{font} {size:.1} Tf {:.3} {:.3} {:.3} rg 1 0 0 1 {:.2} {:.2} Tm ({encoded}) Tj ET\n",
            color.0,
            color.1,
            color.2,
            x,
            Self::pdf_y(baseline_top_y)
        ));
    }

    /// Draws word-wrapped text starting at `top_y` (baseline is `top_y + size`) and returns the
    /// next available `top_y`.
    #[allow(clippy::too_many_arguments)]
    fn draw_wrapped(
        &mut self,
        x: f32,
        top_y: f32,
        max_w: f32,
        size: f32,
        line_h: f32,
        face: PdfFontFace,
        color: Rgb,
        text: &str,
        max_lines: usize,
    ) -> f32 {
        self.draw_wrapped_aligned(
            x,
            top_y,
            max_w,
            size,
            line_h,
            face,
            color,
            text,
            max_lines,
            CanvasTextAlign::Left,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_wrapped_aligned(
        &mut self,
        x: f32,
        top_y: f32,
        max_w: f32,
        size: f32,
        line_h: f32,
        face: PdfFontFace,
        color: Rgb,
        text: &str,
        max_lines: usize,
        align: CanvasTextAlign,
    ) -> f32 {
        let lines = wrap_text(text, max_w, size, face, max_lines);
        let mut y = top_y;
        for line in lines {
            let lx = match align {
                CanvasTextAlign::Left => x,
                CanvasTextAlign::Center => {
                    let lw = estimate_text_width(&line, size, face);
                    x + ((max_w - lw) * 0.5).max(0.0)
                }
                CanvasTextAlign::Right => {
                    let lw = estimate_text_width(&line, size, face);
                    x + (max_w - lw).max(0.0)
                }
            };
            self.draw_text(lx, y + size, size, face, color, &line);
            y += line_h;
        }
        y
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_image_xobject(
        &mut self,
        resource_name: &str,
        box_x: f32,
        box_top_y: f32,
        box_w: f32,
        box_h: f32,
        img_w: u32,
        img_h: u32,
        fit: DeckImageFit,
    ) {
        if box_w <= 1.0 || box_h <= 1.0 || img_w == 0 || img_h == 0 {
            return;
        }
        let iw = img_w as f32;
        let ih = img_h as f32;
        let scale = match fit {
            DeckImageFit::Contain => (box_w / iw).min(box_h / ih),
            DeckImageFit::Cover => (box_w / iw).max(box_h / ih),
        };
        let dw = iw * scale;
        let dh = ih * scale;
        let dx = box_x + (box_w - dw) / 2.0;
        let top_dy = box_top_y + (box_h - dh) / 2.0;
        let pdf_bottom_y = PAGE_H - top_dy - dh;
        let box_pdf_bottom = PAGE_H - box_top_y - box_h;

        self.ops.push_str("q\n");
        if fit == DeckImageFit::Cover {
            self.ops.push_str(&format!(
                "{box_x:.2} {box_pdf_bottom:.2} {box_w:.2} {box_h:.2} re W n\n"
            ));
        }
        self.ops.push_str(&format!(
            "{dw:.2} 0 0 {dh:.2} {dx:.2} {pdf_bottom_y:.2} cm /{resource_name} Do\nQ\n"
        ));
    }
}

fn rect_to_page(r: SlideRect) -> (f32, f32, f32, f32) {
    (r.x * PAGE_W, r.y * PAGE_H, r.w * PAGE_W, r.h * PAGE_H)
}

fn draw_stage_motif(c: &mut Canvas, p: PdfTheme) {
    match p.accent_motif {
        DeckAccentMotif::TopBar => {
            c.fill_rect(0.0, 0.0, PAGE_W, 4.0, p.accent);
        }
        DeckAccentMotif::LeftRail => {
            c.fill_rect(0.0, 0.0, 6.0, PAGE_H, p.accent);
            c.fill_rect(6.0, 0.0, PAGE_W - 6.0, 1.0, p.border);
        }
        DeckAccentMotif::TopDoubleRule => {
            c.draw_line(22.0, 16.0, PAGE_W - 22.0, 16.0, p.accent, 1.4);
            c.draw_line(22.0, 20.0, PAGE_W - 22.0, 20.0, p.border, 0.6);
            c.stroke_rect(14.0, 10.0, PAGE_W - 28.0, PAGE_H - 20.0, p.border, 0.5);
        }
        DeckAccentMotif::SwissRule => {
            c.fill_rect(MARGIN_X, 0.0, 74.0, 7.0, p.accent);
            c.draw_line(MARGIN_X, 18.0, PAGE_W - MARGIN_X, 18.0, p.border, 1.0);
        }
        DeckAccentMotif::CornerBrackets => {
            let m = 18.0;
            let len = 18.0;
            // Top-left
            c.draw_line(m, m, m + len, m, p.accent, 1.2);
            c.draw_line(m, m, m, m + len, p.accent, 1.2);
            // Top-right
            c.draw_line(PAGE_W - m - len, m, PAGE_W - m, m, p.accent, 1.2);
            c.draw_line(PAGE_W - m, m, PAGE_W - m, m + len, p.accent, 1.2);
            // Bottom-left
            c.draw_line(m, PAGE_H - m, m + len, PAGE_H - m, p.accent, 1.2);
            c.draw_line(m, PAGE_H - m - len, m, PAGE_H - m, p.accent, 1.2);
            // Bottom-right
            c.draw_line(
                PAGE_W - m - len,
                PAGE_H - m,
                PAGE_W - m,
                PAGE_H - m,
                p.accent,
                1.2,
            );
            c.draw_line(
                PAGE_W - m,
                PAGE_H - m - len,
                PAGE_W - m,
                PAGE_H - m,
                p.accent,
                1.2,
            );
        }
        DeckAccentMotif::BottomStripe => {
            c.fill_rect(0.0, 0.0, PAGE_W, 2.5, p.border);
            c.fill_rect(MARGIN_X, PAGE_H - 6.0, 120.0, 3.5, p.accent);
        }
    }
}

fn draw_header_divider(c: &mut Canvas, x1: f32, x2: f32, y: f32, p: PdfTheme) {
    match p.header_divider {
        DeckHeaderDivider::Hairline => {
            c.draw_line(x1, y, x2, y, p.border, 0.7);
        }
        DeckHeaderDivider::BoldRule => {
            c.draw_line(x1, y, x2, y, p.border, 1.6);
        }
        DeckHeaderDivider::DoubleRule => {
            c.draw_line(x1, y, x2, y, p.accent, 1.0);
            c.draw_line(x1, y + 3.0, x2, y + 3.0, p.border, 0.6);
        }
        DeckHeaderDivider::Dashed => {
            c.draw_dashed_line(x1, y, x2, y, p.border, 0.8);
        }
    }
}

fn render_slide_stream(
    deck: &PresentationDeck,
    slide: &SlideSpec,
    slide_num: usize,
    total_slides: usize,
    p: PdfTheme,
    image_store: &mut PdfImageStore,
) -> (String, Vec<String>) {
    let mut c = Canvas::new();
    let mut used_images: Vec<String> = Vec::new();

    // Background + style motif
    c.fill_rect(0.0, 0.0, PAGE_W, PAGE_H, p.bg);
    draw_stage_motif(&mut c, p);

    let content_w = PAGE_W - MARGIN_X * 2.0;

    if slide.has_custom_slot_layout() {
        render_positioned_slots(deck, slide, &mut c, p, image_store, &mut used_images);
    } else {
        render_auto_layout_slide(
            deck,
            slide,
            content_w,
            &mut c,
            p,
            image_store,
            &mut used_images,
        );
    }

    // Freeform overlay canvas elements (rendered in z-order above template slots)
    for element in &slide.elements {
        draw_canvas_element(&mut c, element, p, image_store, &mut used_images);
    }

    // Footer: source citations on left, slide counter on right.
    let footer_baseline = PAGE_H - FOOTER_Y;
    if !slide.citations.is_empty() {
        let cite_str = format!("Sources: {}", slide.citations.join("  ·  "));
        let clipped = wrap_text(&cite_str, content_w - 90.0, 9.5, p.body_face, 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        c.draw_text(MARGIN_X, footer_baseline, 9.5, p.body_face, p.muted, &clipped);
    } else if slide.layout != SlideLayout::Title {
        let clipped = wrap_text(&deck.title, content_w - 90.0, 9.5, p.body_face, 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        c.draw_text(MARGIN_X, footer_baseline, 9.5, p.body_face, p.muted, &clipped);
    }
    let counter = format!("{slide_num} / {total_slides}");
    let counter_w = estimate_text_width(&counter, 10.0, p.mono_face);
    c.draw_text(
        PAGE_W - MARGIN_X - counter_w,
        footer_baseline,
        10.0,
        p.mono_face,
        p.muted,
        &counter,
    );

    (c.ops, used_images)
}

fn render_auto_layout_slide(
    deck: &PresentationDeck,
    slide: &SlideSpec,
    content_w: f32,
    c: &mut Canvas,
    p: PdfTheme,
    image_store: &mut PdfImageStore,
    used_images: &mut Vec<String>,
) {
    match slide.layout {
        SlideLayout::Title => {
            let has_img = slide.image.is_some();
            let text_w = if has_img {
                content_w * 0.54
            } else {
                content_w
            };
            draw_title_hero_in_box(c, deck, slide, MARGIN_X, 128.0, text_w, 300.0, p);
            if let Some(img) = &slide.image {
                let ix = MARGIN_X + text_w + 26.0;
                let iw = content_w - text_w - 26.0;
                draw_image_card(c, ix, 86.0, iw, 370.0, img, p, image_store, used_images);
            }
        }
        SlideLayout::Section => {
            draw_section_hero_in_box(c, slide, MARGIN_X, 165.0, content_w, 200.0, p);
        }
        SlideLayout::Quote => {
            let mut y = draw_slide_header(c, slide, MARGIN_X, MARGIN_TOP, content_w, p);
            y += 24.0;
            draw_quote_card(c, slide, MARGIN_X, y, content_w, 210.0, p);
        }
        SlideLayout::Image => {
            let mut y = draw_slide_header(c, slide, MARGIN_X, MARGIN_TOP, content_w, p);
            y += 12.0;
            let bottom_limit = if slide.callout.is_some() {
                PAGE_H - 96.0
            } else {
                PAGE_H - 52.0
            };
            let avail_h = (bottom_limit - y).max(140.0);

            if !slide.bullets.is_empty() {
                let img_w = content_w * 0.60;
                let gap = 22.0;
                let text_x = MARGIN_X + img_w + gap;
                let text_w = content_w - img_w - gap;
                if let Some(img) = &slide.image {
                    draw_image_card(c, MARGIN_X, y, img_w, avail_h, img, p, image_store, used_images);
                }
                c.fill_rect(text_x, y, text_w, avail_h, p.card);
                c.stroke_rect(text_x, y, text_w, avail_h, p.border, 0.8);
                draw_bullet_list(
                    c,
                    text_x + 18.0,
                    y + 20.0,
                    text_w - 36.0,
                    y + avail_h - 16.0,
                    &slide.bullets,
                    14.0,
                    p,
                );
            } else if let Some(img) = &slide.image {
                draw_image_card(
                    c,
                    MARGIN_X,
                    y,
                    content_w,
                    avail_h,
                    img,
                    p,
                    image_store,
                    used_images,
                );
            }

            if let Some(callout) = &slide.callout {
                draw_callout(c, MARGIN_X, PAGE_H - 86.0, content_w, 44.0, callout, p);
            }
        }
        SlideLayout::TwoColumn => {
            let mut y = draw_slide_header(c, slide, MARGIN_X, MARGIN_TOP, content_w, p);
            y += 12.0;
            let gap = 22.0;
            let col_w = (content_w - gap) / 2.0;
            let bottom_limit = if slide.callout.is_some() {
                PAGE_H - 96.0
            } else {
                PAGE_H - 52.0
            };
            let body_h = (bottom_limit - y).max(120.0);

            draw_two_col_left(c, slide, MARGIN_X, y, col_w, body_h, p);

            let rx = MARGIN_X + col_w + gap;
            if let Some(img) = &slide.image {
                draw_image_card(c, rx, y, col_w, body_h, img, p, image_store, used_images);
            } else if !slide.charts.is_empty() || slide.table.is_some() {
                draw_visual_in_box(c, slide, rx, y, col_w, body_h, p, true);
            } else {
                draw_two_col_right(c, slide, rx, y, col_w, body_h, p);
            }

            if let Some(callout) = &slide.callout {
                draw_callout(c, MARGIN_X, PAGE_H - 86.0, content_w, 44.0, callout, p);
            }
        }
        SlideLayout::Visual => {
            let mut y = draw_slide_header(c, slide, MARGIN_X, MARGIN_TOP, content_w, p);
            y += 10.0;

            if !slide.kpis.is_empty() {
                draw_kpi_row(c, MARGIN_X, y, content_w, 78.0, &slide.kpis, p);
                y += 92.0;
            }

            let bottom_limit = if slide.callout.is_some() {
                PAGE_H - 96.0
            } else {
                PAGE_H - 52.0
            };
            let avail_h = (bottom_limit - y).max(120.0);

            match (
                slide.charts.first(),
                slide.charts.get(1),
                slide.table.as_ref(),
                slide.image.as_ref(),
            ) {
                (Some(c1), Some(c2), _, _) => {
                    let half = (content_w - 18.0) / 2.0;
                    draw_chart_card(c, MARGIN_X, y, half, avail_h, c1, p);
                    draw_chart_card(c, MARGIN_X + half + 18.0, y, half, avail_h, c2, p);
                }
                (Some(c1), None, Some(tbl), _) => {
                    let left_w = content_w * 0.56;
                    let right_w = content_w - left_w - 18.0;
                    draw_chart_card(c, MARGIN_X, y, left_w, avail_h, c1, p);
                    draw_table_card(c, MARGIN_X + left_w + 18.0, y, right_w, avail_h, tbl, p);
                }
                (Some(c1), None, None, Some(img)) => {
                    let half = (content_w - 18.0) / 2.0;
                    draw_chart_card(c, MARGIN_X, y, half, avail_h, c1, p);
                    draw_image_card(
                        c,
                        MARGIN_X + half + 18.0,
                        y,
                        half,
                        avail_h,
                        img,
                        p,
                        image_store,
                        used_images,
                    );
                }
                (None, None, Some(tbl), Some(img)) => {
                    let half = (content_w - 18.0) / 2.0;
                    draw_table_card(c, MARGIN_X, y, half, avail_h, tbl, p);
                    draw_image_card(
                        c,
                        MARGIN_X + half + 18.0,
                        y,
                        half,
                        avail_h,
                        img,
                        p,
                        image_store,
                        used_images,
                    );
                }
                (Some(c1), None, None, None) => {
                    draw_chart_card(c, MARGIN_X, y, content_w, avail_h, c1, p);
                }
                (None, None, Some(tbl), None) => {
                    draw_table_card(c, MARGIN_X, y, content_w, avail_h, tbl, p);
                }
                (None, None, None, Some(img)) => {
                    draw_image_card(
                        c,
                        MARGIN_X,
                        y,
                        content_w,
                        avail_h,
                        img,
                        p,
                        image_store,
                        used_images,
                    );
                }
                _ => {
                    draw_bullet_list(
                        c,
                        MARGIN_X,
                        y + 6.0,
                        content_w,
                        bottom_limit,
                        &slide.bullets,
                        15.0,
                        p,
                    );
                }
            }

            if let Some(callout) = &slide.callout {
                draw_callout(c, MARGIN_X, PAGE_H - 86.0, content_w, 44.0, callout, p);
            }
        }
        SlideLayout::Bullets => {
            let mut y = draw_slide_header(c, slide, MARGIN_X, MARGIN_TOP, content_w, p);
            y += 14.0;
            if !slide.kpis.is_empty() {
                draw_kpi_row(c, MARGIN_X, y, content_w, 72.0, &slide.kpis, p);
                y += 86.0;
            }
            let bottom_limit = if slide.callout.is_some() {
                PAGE_H - 100.0
            } else {
                PAGE_H - 54.0
            };
            if let Some(img) = &slide.image {
                let gap = 22.0;
                let left_w = content_w * 0.52;
                let right_w = content_w - left_w - gap;
                let avail_h = (bottom_limit - y).max(120.0);
                draw_bullet_list(c, MARGIN_X, y, left_w, bottom_limit, &slide.bullets, 15.0, p);
                draw_image_card(
                    c,
                    MARGIN_X + left_w + gap,
                    y,
                    right_w,
                    avail_h,
                    img,
                    p,
                    image_store,
                    used_images,
                );
            } else {
                draw_bullet_list(
                    c,
                    MARGIN_X,
                    y,
                    content_w,
                    bottom_limit,
                    &slide.bullets,
                    16.0,
                    p,
                );
            }
            if let Some(callout) = &slide.callout {
                draw_callout(c, MARGIN_X, PAGE_H - 88.0, content_w, 44.0, callout, p);
            }
        }
    }
}

/// Renders a slide whose template slots or primary image have explicit normalized rects.
fn render_positioned_slots(
    deck: &PresentationDeck,
    slide: &SlideSpec,
    c: &mut Canvas,
    p: PdfTheme,
    image_store: &mut PdfImageStore,
    used_images: &mut Vec<String>,
) {
    let (defaults, default_img) = default_slot_rects(slide);
    let ov = slide.layout_overrides.as_ref();

    let header_rect = ov.and_then(|o| o.header).or(defaults.header);
    let body_rect = ov.and_then(|o| o.body).or(defaults.body);
    let right_rect = ov.and_then(|o| o.right).or(defaults.right);
    let visual_rect = ov.and_then(|o| o.visual).or(defaults.visual);
    let callout_rect = ov.and_then(|o| o.callout).or(defaults.callout);

    if let Some(hr) = header_rect {
        let (x, y, w, h) = rect_to_page(hr);
        c.push_clip(x, y, w, h);
        match slide.layout {
            SlideLayout::Title => draw_title_hero_in_box(c, deck, slide, x, y, w, h, p),
            SlideLayout::Section => draw_section_hero_in_box(c, slide, x, y, w, h, p),
            _ => {
                draw_slide_header(c, slide, x, y, w, p);
            }
        }
        c.pop_clip();
    }

    if let Some(vr) = visual_rect {
        let (x, y, w, h) = rect_to_page(vr);
        c.push_clip(x, y, w, h);
        if slide.layout == SlideLayout::Bullets && !slide.kpis.is_empty() {
            draw_kpi_row(c, x, y, w, h.min(82.0), &slide.kpis, p);
        } else {
            draw_visual_in_box(
                c,
                slide,
                x,
                y,
                w,
                h,
                p,
                slide.layout == SlideLayout::TwoColumn,
            );
        }
        c.pop_clip();
    }

    if let Some(br) = body_rect {
        let (x, y, w, h) = rect_to_page(br);
        c.push_clip(x, y, w, h);
        match slide.layout {
            SlideLayout::Quote => draw_quote_card(c, slide, x, y, w, h, p),
            SlideLayout::TwoColumn => draw_two_col_left(c, slide, x, y, w, h, p),
            SlideLayout::Image => {
                c.fill_rect(x, y, w, h, p.card);
                c.stroke_rect(x, y, w, h, p.border, 0.8);
                draw_bullet_list(c, x + 16.0, y + 18.0, w - 32.0, y + h - 12.0, &slide.bullets, 14.0, p);
            }
            _ => {
                let sz = if slide.image.is_some() { 15.0 } else { 16.0 };
                draw_bullet_list(c, x, y + 4.0, w, y + h, &slide.bullets, sz, p);
            }
        }
        c.pop_clip();
    }

    if let Some(rr) = right_rect
        && slide.layout == SlideLayout::TwoColumn
    {
        let (x, y, w, h) = rect_to_page(rr);
        c.push_clip(x, y, w, h);
        draw_two_col_right(c, slide, x, y, w, h, p);
        c.pop_clip();
    }

    if let Some(img) = &slide.image
        && let Some(ir) = img.rect.or(default_img)
    {
        let (x, y, w, h) = rect_to_page(ir);
        c.push_clip(x, y, w, h);
        draw_image_card(c, x, y, w, h, img, p, image_store, used_images);
        c.pop_clip();
    }

    if let Some(callout) = &slide.callout
        && let Some(cr) = callout_rect
    {
        let (x, y, w, h) = rect_to_page(cr);
        c.push_clip(x, y, w, h);
        draw_callout(c, x, y, w, h.max(36.0), callout, p);
        c.pop_clip();
    }
}

fn draw_canvas_element(
    c: &mut Canvas,
    element: &SlideCanvasElement,
    p: PdfTheme,
    image_store: &mut PdfImageStore,
    used_images: &mut Vec<String>,
) {
    match element {
        SlideCanvasElement::Image { image, rect, .. } => {
            let (x, y, w, h) = rect_to_page(*rect);
            c.push_clip(x, y, w, h);
            draw_image_card(c, x, y, w, h, image, p, image_store, used_images);
            c.pop_clip();
        }
        SlideCanvasElement::Text {
            text,
            role,
            align,
            font_scale,
            rect,
            ..
        } => {
            let (x, y, w, h) = rect_to_page(*rect);
            let scale = font_scale.unwrap_or(1.0).clamp(0.5, 3.0);
            let size = role.base_pt() * scale;
            let line_h = size * 1.38;
            let pad = match role {
                CanvasTextRole::Callout => 12.0,
                _ => 6.0,
            };
            let (face, color) = match role {
                CanvasTextRole::Heading => (p.heading_face, p.text),
                CanvasTextRole::Body => (p.body_face, p.text),
                CanvasTextRole::Callout => (p.body_bold_face, p.text),
                CanvasTextRole::Caption => (p.body_face, p.muted),
            };
            c.push_clip(x, y, w, h);
            if *role == CanvasTextRole::Callout {
                let tint = p.card.blend(p.accent, 0.14);
                c.fill_rect(x, y, w, h, tint);
                c.fill_rect(x, y, 4.0, h, p.accent);
                c.stroke_rect(x, y, w, h, p.border, 0.7);
            }
            let max_lines = (((h - pad * 2.0) / line_h).floor().max(1.0)) as usize;
            let mut cur_y = y + pad;
            let inner_x = if *role == CanvasTextRole::Callout {
                x + pad + 4.0
            } else {
                x + pad
            };
            let inner_w = (w - pad * 2.0 - if *role == CanvasTextRole::Callout { 4.0 } else { 0.0 })
                .max(16.0);
            let mut rem_lines = max_lines;
            for para in text.lines() {
                if rem_lines == 0 {
                    break;
                }
                if para.trim().is_empty() {
                    cur_y += line_h * 0.6;
                    continue;
                }
                let next_y = c.draw_wrapped_aligned(
                    inner_x,
                    cur_y,
                    inner_w,
                    size,
                    line_h,
                    face,
                    color,
                    para,
                    rem_lines,
                    *align,
                );
                let used = (((next_y - cur_y) / line_h).round().max(1.0)) as usize;
                rem_lines = rem_lines.saturating_sub(used);
                cur_y = next_y;
            }
            c.pop_clip();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_title_hero_in_box(
    c: &mut Canvas,
    deck: &PresentationDeck,
    slide: &SlideSpec,
    x: f32,
    y_start: f32,
    w: f32,
    _h: f32,
    p: PdfTheme,
) {
    let mut y = y_start + 12.0;
    if let Some(kicker) = &slide.kicker {
        c.draw_text(x, y + 12.0, 12.0, p.kicker_face, p.accent, &kicker.to_uppercase());
        y += 24.0;
    }
    let title_text = if slide.title.is_empty() {
        deck.title.as_str()
    } else {
        slide.title.as_str()
    };
    y = c.draw_wrapped(x, y, w, 42.0, 50.0, p.heading_face, p.text, title_text, 3);
    let sub = slide.subtitle.as_deref().or(deck.subtitle.as_deref());
    if let Some(sub) = sub {
        y = c.draw_wrapped(
            x,
            y + 10.0,
            w * 0.94,
            19.0,
            26.0,
            p.body_face,
            p.muted,
            sub,
            3,
        );
    }
    c.fill_rect(x, y + 18.0, 72.0, 3.0, p.accent);
    let mut meta_parts = Vec::new();
    if let Some(a) = &deck.author {
        meta_parts.push(a.clone());
    }
    if let Some(d) = &deck.date {
        meta_parts.push(d.clone());
    }
    if !meta_parts.is_empty() {
        c.draw_text(
            x,
            y + 48.0,
            13.0,
            p.body_face,
            p.muted,
            &meta_parts.join("  ·  "),
        );
    }
}

fn draw_section_hero_in_box(
    c: &mut Canvas,
    slide: &SlideSpec,
    x: f32,
    y_start: f32,
    w: f32,
    h: f32,
    p: PdfTheme,
) {
    let bar_h = (h * 0.65).clamp(72.0, 140.0);
    c.fill_rect(x, y_start + 8.0, 4.5, bar_h, p.accent);
    let text_x = x + 20.0;
    let text_w = (w - 20.0).max(40.0);
    let mut y = y_start + 10.0;
    if let Some(kicker) = &slide.kicker {
        c.draw_text(
            text_x,
            y + 12.0,
            12.0,
            p.kicker_face,
            p.accent,
            &kicker.to_uppercase(),
        );
        y += 22.0;
    }
    y = c.draw_wrapped(
        text_x,
        y,
        text_w,
        36.0,
        44.0,
        p.heading_face,
        p.text,
        &slide.title,
        2,
    );
    if let Some(sub) = &slide.subtitle {
        c.draw_wrapped(
            text_x,
            y + 10.0,
            text_w * 0.88,
            17.0,
            24.0,
            p.body_face,
            p.muted,
            sub,
            3,
        );
    }
}

fn draw_quote_card(
    c: &mut Canvas,
    slide: &SlideSpec,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    p: PdfTheme,
) {
    let quote = slide
        .quote
        .as_deref()
        .or(slide.subtitle.as_deref())
        .unwrap_or(&slide.title);
    c.fill_rect(x, y, w, h, p.card);
    c.fill_rect(x, y, 5.0, h, p.accent);
    let qy = c.draw_wrapped(
        x + 34.0,
        y + 30.0,
        (w - 68.0).max(40.0),
        24.0,
        34.0,
        p.quote_face,
        p.text,
        &format!("\"{quote}\""),
        4,
    );
    if let Some(author) = &slide.quote_author {
        c.draw_text(
            x + 34.0,
            (qy + 22.0).min(y + h - 18.0),
            14.0,
            p.body_bold_face,
            p.accent,
            &format!("— {author}"),
        );
    }
}

fn draw_two_col_left(
    c: &mut Canvas,
    slide: &SlideSpec,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    p: PdfTheme,
) {
    c.fill_rect(x, y, w, h, p.card);
    c.stroke_rect(x, y, w, h, p.border, 0.8);
    let mut ly = y + 20.0;
    if let Some(lt) = &slide.left_title {
        c.draw_text(x + 18.0, ly + 15.0, 15.0, p.heading_face, p.accent, lt);
        ly += 28.0;
    }
    let left_items = if !slide.left_bullets.is_empty() {
        &slide.left_bullets
    } else {
        &slide.bullets
    };
    draw_bullet_list(c, x + 18.0, ly, w - 36.0, y + h - 16.0, left_items, 14.0, p);
}

fn draw_two_col_right(
    c: &mut Canvas,
    slide: &SlideSpec,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    p: PdfTheme,
) {
    c.fill_rect(x, y, w, h, p.card);
    c.stroke_rect(x, y, w, h, p.border, 0.8);
    let mut ry = y + 20.0;
    if let Some(rt) = &slide.right_title {
        c.draw_text(x + 18.0, ry + 15.0, 15.0, p.heading_face, p.accent, rt);
        ry += 28.0;
    }
    draw_bullet_list(
        c,
        x + 18.0,
        ry,
        w - 36.0,
        y + h - 16.0,
        &slide.right_bullets,
        14.0,
        p,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_visual_in_box(
    c: &mut Canvas,
    slide: &SlideSpec,
    x: f32,
    mut y: f32,
    w: f32,
    mut h: f32,
    p: PdfTheme,
    single_card_wrap: bool,
) {
    if single_card_wrap {
        c.fill_rect(x, y, w, h, p.card);
        c.stroke_rect(x, y, w, h, p.border, 0.8);
        if let Some(chart) = slide.charts.first() {
            draw_chart_box(c, x + 14.0, y + 14.0, w - 28.0, h - 28.0, chart, p);
        } else if let Some(table) = &slide.table {
            draw_table_box(c, x + 14.0, y + 14.0, w - 28.0, h - 28.0, table, p);
        }
        return;
    }

    if !slide.kpis.is_empty() {
        let kpi_h = 74.0_f32.min(h * 0.35).max(46.0);
        draw_kpi_row(c, x, y, w, kpi_h, &slide.kpis, p);
        y += kpi_h + 12.0;
        h = (h - kpi_h - 12.0).max(40.0);
    }

    match (slide.charts.first(), slide.charts.get(1), slide.table.as_ref()) {
        (Some(c1), Some(c2), _) => {
            let half = (w - 16.0) / 2.0;
            draw_chart_card(c, x, y, half, h, c1, p);
            draw_chart_card(c, x + half + 16.0, y, half, h, c2, p);
        }
        (Some(c1), None, Some(tbl)) => {
            let lw = w * 0.56;
            let rw = w - lw - 16.0;
            draw_chart_card(c, x, y, lw, h, c1, p);
            draw_table_card(c, x + lw + 16.0, y, rw, h, tbl, p);
        }
        (Some(c1), None, None) => draw_chart_card(c, x, y, w, h, c1, p),
        (None, None, Some(tbl)) => draw_table_card(c, x, y, w, h, tbl, p),
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_image_card(
    c: &mut Canvas,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    img: &DeckImage,
    p: PdfTheme,
    image_store: &mut PdfImageStore,
    used_images: &mut Vec<String>,
) {
    c.fill_rect(x, y, w, h, p.card);
    c.stroke_rect(x, y, w, h, p.border, 0.8);

    let pad = 10.0;
    let caption = img
        .caption
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let caption_h = if caption.is_some() { 20.0 } else { 0.0 };
    let img_x = x + pad;
    let img_y = y + pad;
    let img_w = (w - pad * 2.0).max(16.0);
    let img_h = (h - pad * 2.0 - caption_h).max(16.0);

    if let Some((res_name, pw, ph)) = image_store.resolve_and_embed(&img.path) {
        if !used_images.contains(&res_name) {
            used_images.push(res_name.clone());
        }
        c.draw_image_xobject(&res_name, img_x, img_y, img_w, img_h, pw, ph, img.fit);
    } else {
        let label = img
            .alt
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|a| format!("[Image: {a}]"))
            .unwrap_or_else(|| format!("[Image unavailable: {}]", img.path));
        c.draw_wrapped(
            img_x + 12.0,
            img_y + img_h / 2.0 - 8.0,
            (img_w - 24.0).max(20.0),
            11.5,
            16.0,
            p.body_face,
            p.muted,
            &label,
            2,
        );
    }

    if let Some(cap) = caption {
        let clipped = wrap_text(cap, w - pad * 2.0, 10.5, p.body_face, 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        c.draw_text(x + pad, y + h - 7.0, 10.5, p.body_face, p.muted, &clipped);
    }
}

fn draw_slide_header(
    c: &mut Canvas,
    slide: &SlideSpec,
    x: f32,
    mut y: f32,
    content_w: f32,
    p: PdfTheme,
) -> f32 {
    if let Some(kicker) = &slide.kicker {
        c.draw_text(
            x,
            y + 11.0,
            10.5,
            p.kicker_face,
            p.accent,
            &kicker.to_uppercase(),
        );
        y += 18.0;
    }
    y = c.draw_wrapped(
        x,
        y,
        content_w,
        26.0,
        32.0,
        p.heading_face,
        p.text,
        &slide.title,
        2,
    );
    if let Some(sub) = &slide.subtitle {
        y = c.draw_wrapped(
            x,
            y + 4.0,
            content_w,
            13.5,
            18.0,
            p.body_face,
            p.muted,
            sub,
            2,
        );
    }
    draw_header_divider(c, x, x + content_w, y + 8.0, p);
    y + 16.0
}

#[allow(clippy::too_many_arguments)]
fn draw_bullet_list(
    c: &mut Canvas,
    x: f32,
    mut y: f32,
    w: f32,
    max_y: f32,
    bullets: &[String],
    size: f32,
    p: PdfTheme,
) {
    let line_h = size * 1.42;
    for item in bullets {
        if y + line_h > max_y {
            break;
        }
        match p.bullet_motif {
            DeckBulletMotif::Dot => {
                c.fill_circle(x + 3.0, y + size * 0.62, 2.8, p.accent);
            }
            DeckBulletMotif::Square => {
                c.fill_rect(x, y + size * 0.44, 5.5, 5.5, p.accent);
            }
            DeckBulletMotif::Dash => {
                c.fill_rect(x, y + size * 0.58, 9.0, 2.0, p.accent);
            }
            DeckBulletMotif::Bar => {
                c.fill_rect(x + 1.0, y + size * 0.22, 2.6, size * 0.85, p.accent);
            }
        }
        y = c.draw_wrapped(
            x + 16.0,
            y,
            (w - 16.0).max(20.0),
            size,
            line_h,
            p.body_face,
            p.text,
            item,
            3,
        );
        y += 8.0;
    }
}

fn draw_callout(c: &mut Canvas, x: f32, y: f32, w: f32, h: f32, text: &str, p: PdfTheme) {
    c.fill_rect(x, y, w, h, p.card);
    c.fill_rect(x, y, 4.0, h, p.accent);
    c.stroke_rect(x, y, w, h, p.border, 0.7);
    c.draw_wrapped(
        x + 16.0,
        y + 11.0,
        (w - 28.0).max(24.0),
        12.5,
        16.0,
        p.body_bold_face,
        p.text,
        text,
        2,
    );
}

fn draw_kpi_row(c: &mut Canvas, x: f32, y: f32, w: f32, h: f32, kpis: &[DeckKpi], p: PdfTheme) {
    let count = kpis.len().min(4);
    if count == 0 {
        return;
    }
    let gap = 14.0;
    let card_w = (w - gap * (count - 1) as f32) / count as f32;
    for (i, kpi) in kpis.iter().take(count).enumerate() {
        let cx = x + i as f32 * (card_w + gap);
        c.fill_rect(cx, y, card_w, h, p.card);
        c.stroke_rect(cx, y, card_w, h, p.border, 0.8);
        let val_color = match kpi.tone.as_deref() {
            Some("good") => p.good,
            Some("warn") => p.warn,
            Some("bad") => p.bad,
            Some("accent") => p.accent,
            _ => p.text,
        };
        let lbl = wrap_text(&kpi.label.to_uppercase(), card_w - 24.0, 9.5, p.kicker_face, 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        c.draw_text(cx + 12.0, y + 20.0, 9.5, p.kicker_face, p.muted, &lbl);
        let val = wrap_text(&kpi.value, card_w - 24.0, 22.0, p.heading_face, 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        c.draw_text(cx + 12.0, y + 48.0, 22.0, p.heading_face, val_color, &val);
        if let Some(det) = &kpi.detail {
            let det_line = wrap_text(det, card_w - 24.0, 10.0, p.body_face, 1)
                .into_iter()
                .next()
                .unwrap_or_default();
            c.draw_text(cx + 12.0, y + 66.0, 10.0, p.body_face, p.muted, &det_line);
        }
    }
}

fn draw_chart_card(c: &mut Canvas, x: f32, y: f32, w: f32, h: f32, chart: &DeckChart, p: PdfTheme) {
    c.fill_rect(x, y, w, h, p.card);
    c.stroke_rect(x, y, w, h, p.border, 0.8);
    draw_chart_box(c, x + 16.0, y + 14.0, w - 32.0, h - 28.0, chart, p);
}

fn draw_chart_box(
    c: &mut Canvas,
    x: f32,
    mut y: f32,
    w: f32,
    mut h: f32,
    chart: &DeckChart,
    p: PdfTheme,
) {
    if let Some(t) = &chart.title {
        c.draw_text(x, y + 13.0, 13.0, p.heading_face, p.text, t);
        y += 22.0;
        h -= 22.0;
    }
    if chart.items.is_empty() || h < 40.0 {
        return;
    }

    let unit = chart.unit.as_deref().unwrap_or("");
    let visible_count = match chart.kind {
        DeckChartKind::Hbar | DeckChartKind::Pie | DeckChartKind::Donut => chart.items.len().min(8),
        DeckChartKind::Bar => chart.items.len().min(10),
        DeckChartKind::Line | DeckChartKind::Area => chart.items.len(),
    };
    let visible_items = &chart.items[..visible_count];
    let min_val = visible_items
        .iter()
        .map(|d| d.value)
        .fold(0.0_f64, f64::min);
    let pos_max = visible_items
        .iter()
        .map(|d| d.value)
        .fold(0.0_f64, f64::max);
    let span = (pos_max - min_val).max(1e-6);

    match chart.kind {
        DeckChartKind::Hbar => {
            let count = visible_items.len();
            let row_h = (h / count as f32).min(30.0);
            let label_w = (w * 0.30).min(130.0);
            let val_w = 54.0;
            let bar_area_w = (w - label_w - val_w - 14.0).max(40.0);
            let zero_x = x + label_w + bar_area_w * ((-min_val) / span) as f32;
            for (i, item) in visible_items.iter().enumerate() {
                let ry = y + i as f32 * row_h;
                let lbl = wrap_text(&item.label, label_w - 6.0, 10.5, p.body_face, 1)
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                c.draw_text(x, ry + row_h * 0.62, 10.5, p.body_face, p.text, &lbl);
                let frac = (item.value.abs() / span) as f32;
                let bw = if item.value == 0.0 {
                    2.0
                } else {
                    (bar_area_w * frac).max(3.0)
                };
                let bar_x = if item.value < 0.0 {
                    (zero_x - bw).max(x + label_w)
                } else {
                    zero_x
                };
                let bar_y = ry + row_h * 0.22;
                let bar_h = (row_h * 0.52).clamp(6.0, 16.0);
                c.fill_rect(x + label_w, bar_y, bar_area_w, bar_h, p.border);
                c.fill_rect(
                    bar_x,
                    bar_y,
                    bw.min(bar_area_w),
                    bar_h,
                    p.series[i % p.series.len()],
                );
                let vstr = item
                    .display
                    .clone()
                    .unwrap_or_else(|| format_num(item.value, unit));
                c.draw_text(
                    x + label_w + bar_area_w + 8.0,
                    ry + row_h * 0.62,
                    10.0,
                    p.mono_bold_face,
                    p.muted,
                    &vstr,
                );
            }
            if min_val < 0.0 {
                c.draw_line(zero_x, y, zero_x, y + count as f32 * row_h, p.muted, 0.8);
            }
        }
        DeckChartKind::Pie | DeckChartKind::Donut => {
            let scale = visible_items
                .iter()
                .map(|d| d.value.max(0.0))
                .fold(0.0_f64, f64::max)
                .max(1e-6);
            let total_norm: f64 = visible_items
                .iter()
                .map(|d| d.value.max(0.0) / scale)
                .sum::<f64>()
                .max(1e-6);
            let radius = (h * 0.42).min(w * 0.22).max(28.0);
            let cx = x + radius + 16.0;
            let cy = y + h * 0.5;
            let mut angle = -std::f32::consts::FRAC_PI_2;
            for (i, item) in visible_items.iter().enumerate() {
                let sweep =
                    (((item.value.max(0.0) / scale) / total_norm) as f32) * std::f32::consts::TAU;
                let steps = ((sweep / 0.14).ceil() as usize).clamp(3, 48);
                let mut pts = Vec::with_capacity(steps + 2);
                pts.push((cx, cy));
                for s in 0..=steps {
                    let a = angle + sweep * (s as f32 / steps as f32);
                    pts.push((cx + radius * a.cos(), cy + radius * a.sin()));
                }
                c.fill_polygon(&pts, p.series[i % p.series.len()]);
                angle += sweep;
            }
            if chart.kind == DeckChartKind::Donut {
                let inner_r = radius * 0.52;
                let mut hole = Vec::with_capacity(32);
                for s in 0..32 {
                    let a = std::f32::consts::TAU * (s as f32 / 32.0);
                    hole.push((cx + inner_r * a.cos(), cy + inner_r * a.sin()));
                }
                c.fill_polygon(&hole, p.card);
            }
            let lx = cx + radius + 28.0;
            let legend_max_w = (x + w - (lx + 15.0)).max(24.0);
            let mut ly = y + 14.0;
            for (i, item) in visible_items.iter().enumerate() {
                if ly + 14.0 > y + h {
                    break;
                }
                let pct = ((item.value.max(0.0) / scale) / total_norm) * 100.0;
                c.fill_rect(lx, ly + 2.0, 9.0, 9.0, p.series[i % p.series.len()]);
                let entry = format!("{} ({:.0}%)", item.label, pct);
                let clipped = wrap_text(&entry, legend_max_w, 10.5, p.body_face, 1)
                    .into_iter()
                    .next()
                    .unwrap_or(entry);
                c.draw_text(lx + 15.0, ly + 10.5, 10.5, p.body_face, p.text, &clipped);
                ly += 20.0;
            }
        }
        DeckChartKind::Line | DeckChartKind::Area => {
            let count = visible_items.len();
            let plot_h = (h - 32.0).max(30.0);
            let plot_y = y + 8.0;
            let usable_h = plot_h * 0.90;
            let top_y = plot_y + plot_h * 0.05;
            let zero_y = top_y + usable_h * (pos_max / span) as f32;
            c.draw_line(x, zero_y, x + w, zero_y, p.border, 0.8);
            if min_val < 0.0 {
                c.draw_line(x, plot_y + plot_h, x + w, plot_y + plot_h, p.border, 0.5);
            }
            let step = if count > 1 {
                w / (count - 1) as f32
            } else {
                0.0
            };
            let pts: Vec<(f32, f32)> = visible_items
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    let px = x + i as f32 * step;
                    let py = top_y + usable_h * ((pos_max - d.value) / span) as f32;
                    (px, py)
                })
                .collect();
            if chart.kind == DeckChartKind::Area && pts.len() >= 2 {
                let mut poly = pts.clone();
                poly.push((pts.last().unwrap().0, zero_y));
                poly.push((pts[0].0, zero_y));
                let tint = p.card.blend(p.accent, 0.28);
                c.fill_polygon(&poly, tint);
            }
            for pair in pts.windows(2) {
                c.draw_line(pair[0].0, pair[0].1, pair[1].0, pair[1].1, p.accent, 2.2);
            }
            for (i, &(px, py)) in pts.iter().enumerate() {
                c.fill_rect(px - 3.0, py - 3.0, 6.0, 6.0, p.accent);
                let lbl = wrap_text(&visible_items[i].label, 60.0_f32.min(w), 9.5, p.body_face, 1)
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                let lw = estimate_text_width(&lbl, 9.5, p.body_face);
                let max_x = (x + w - lw).max(x);
                c.draw_text(
                    (px - lw / 2.0).clamp(x, max_x),
                    plot_y + plot_h + 15.0,
                    9.5,
                    p.body_face,
                    p.muted,
                    &lbl,
                );
            }
        }
        DeckChartKind::Bar => {
            let count = visible_items.len();
            let plot_h = (h - 36.0).max(30.0);
            let plot_y = y + 14.0;
            let usable_h = plot_h * 0.88;
            let top_y = plot_y + plot_h * 0.06;
            let zero_y = top_y + usable_h * (pos_max / span) as f32;
            c.draw_line(x, zero_y, x + w, zero_y, p.border, 0.8);
            let slot_w = w / count as f32;
            let bar_w = (slot_w * 0.56).clamp(10.0, 56.0);
            for (i, item) in visible_items.iter().enumerate() {
                let frac = (item.value.abs() / span) as f32;
                let bh = if item.value == 0.0 {
                    2.0
                } else {
                    (usable_h * frac).max(3.0)
                };
                let bx = x + i as f32 * slot_w + (slot_w - bar_w) * 0.5;
                let (by, label_y) = if item.value < 0.0 {
                    (zero_y, (zero_y + bh + 10.0).min(plot_y + plot_h - 1.0))
                } else {
                    (zero_y - bh, zero_y - bh - 4.0)
                };
                c.fill_rect(bx, by, bar_w, bh, p.series[i % p.series.len()]);
                let vstr = item
                    .display
                    .clone()
                    .unwrap_or_else(|| format_num(item.value, unit));
                let vw = estimate_text_width(&vstr, 9.5, p.mono_bold_face);
                c.draw_text(
                    bx + (bar_w - vw) * 0.5,
                    label_y,
                    9.5,
                    p.mono_bold_face,
                    p.text,
                    &vstr,
                );
                let lbl = wrap_text(&item.label, slot_w - 4.0, 9.5, p.body_face, 1)
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                let lw = estimate_text_width(&lbl, 9.5, p.body_face);
                c.draw_text(
                    bx + (bar_w - lw) * 0.5,
                    plot_y + plot_h + 14.0,
                    9.5,
                    p.body_face,
                    p.muted,
                    &lbl,
                );
            }
        }
    }
}

fn draw_table_card(c: &mut Canvas, x: f32, y: f32, w: f32, h: f32, table: &DeckTable, p: PdfTheme) {
    c.fill_rect(x, y, w, h, p.card);
    c.stroke_rect(x, y, w, h, p.border, 0.8);
    draw_table_box(c, x + 14.0, y + 14.0, w - 28.0, h - 28.0, table, p);
}

fn draw_table_box(
    c: &mut Canvas,
    x: f32,
    mut y: f32,
    w: f32,
    h: f32,
    table: &DeckTable,
    p: PdfTheme,
) {
    let bottom = y + h;
    if let Some(t) = &table.title {
        c.draw_text(x, y + 13.0, 13.0, p.heading_face, p.text, t);
        y += 22.0;
    }
    let cols = table
        .columns
        .len()
        .max(table.rows.iter().map(Vec::len).max().unwrap_or(0))
        .max(1);
    let col_w = w / cols as f32;
    let row_h = 24.0;
    c.fill_rect(x, y, w, row_h, p.border);
    for (ci, col) in table.columns.iter().enumerate() {
        let text = wrap_text(col, col_w - 10.0, 10.0, p.body_bold_face, 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        c.draw_text(
            x + ci as f32 * col_w + 6.0,
            y + 15.5,
            10.0,
            p.body_bold_face,
            p.text,
            &text,
        );
    }
    y += row_h;
    for row in &table.rows {
        if y + row_h > bottom {
            break;
        }
        c.draw_line(x, y + row_h, x + w, y + row_h, p.border, 0.5);
        for (ci, cell) in row.iter().take(cols).enumerate() {
            let text = wrap_text(&cell.plain_text(), col_w - 10.0, 10.0, p.body_face, 1)
                .into_iter()
                .next()
                .unwrap_or_default();
            c.draw_text(
                x + ci as f32 * col_w + 6.0,
                y + 15.5,
                10.0,
                p.body_face,
                p.text,
                &text,
            );
        }
        y += row_h;
    }
}

fn format_num(v: f64, unit: &str) -> String {
    let base = if v.fract().abs() < 1e-6 {
        format!("{:.0}", v)
    } else {
        format!("{:.1}", v)
    };
    if unit.is_empty() {
        base
    } else {
        format!("{base}{unit}")
    }
}

// ---------------------------------------------------------------------------
// Typography wrapping & WinAnsi PDF string encoding
// ---------------------------------------------------------------------------

fn estimate_text_width(text: &str, size: f32, face: PdfFontFace) -> f32 {
    match face {
        PdfFontFace::Mono | PdfFontFace::MonoBold => text.chars().count() as f32 * 0.60 * size,
        PdfFontFace::Serif | PdfFontFace::SerifBold | PdfFontFace::SerifItalic => {
            let bold_mul = if face == PdfFontFace::SerifBold {
                1.05
            } else {
                0.96
            };
            text.chars()
                .map(|ch| match ch {
                    'i' | 'l' | 'I' | '.' | ',' | ':' | ';' | '!' | '|' | '\'' => 0.27,
                    'f' | 'j' | 'r' | 't' | ' ' => 0.32,
                    'm' | 'w' | 'M' | 'W' | '—' => 0.78,
                    c if c.is_uppercase() => 0.63,
                    _ => 0.49,
                })
                .sum::<f32>()
                * bold_mul
                * size
        }
        PdfFontFace::Sans | PdfFontFace::SansBold | PdfFontFace::SansItalic => {
            let factor = if face == PdfFontFace::SansBold {
                0.56
            } else {
                0.52
            };
            text.chars()
                .map(|ch| match ch {
                    'i' | 'l' | 'I' | '.' | ',' | ':' | ';' | '!' | '|' | '\'' => 0.28,
                    'f' | 'j' | 'r' | 't' | ' ' => 0.34,
                    'm' | 'w' | 'M' | 'W' | '—' => 0.82,
                    c if c.is_uppercase() => 0.66,
                    _ => factor,
                })
                .sum::<f32>()
                * size
        }
    }
}

fn truncate_word_to_width(word: &str, max_w: f32, size: f32, face: PdfFontFace) -> String {
    if max_w <= 0.0 {
        return String::new();
    }
    if estimate_text_width(word, size, face) <= max_w {
        return word.to_string();
    }
    let ellipsis = "...";
    let ellipsis_w = estimate_text_width(ellipsis, size, face);
    let mut out = String::new();
    let mut cur_w = 0.0f32;
    let mut ch_buf = [0u8; 4];
    for ch in word.chars() {
        let ch_w = estimate_text_width(ch.encode_utf8(&mut ch_buf), size, face);
        if !out.is_empty() && cur_w + ch_w + ellipsis_w > max_w {
            break;
        }
        out.push(ch);
        cur_w += ch_w;
    }
    if cur_w + ellipsis_w <= max_w {
        out.push_str(ellipsis);
    }
    out
}

fn wrap_text(
    text: &str,
    max_w: f32,
    size: f32,
    face: PdfFontFace,
    max_lines: usize,
) -> Vec<String> {
    if max_lines == 0 || max_w <= 0.0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        if cur.is_empty() {
            cur = truncate_word_to_width(word, max_w, size, face);
            continue;
        }
        let candidate = format!("{cur} {word}");
        if estimate_text_width(&candidate, size, face) <= max_w {
            cur = candidate;
        } else {
            lines.push(cur);
            if lines.len() >= max_lines {
                if let Some(last) = lines.last_mut()
                    && !last.ends_with('…')
                    && !last.ends_with("...")
                {
                    let ellipsis = "...";
                    let ellipsis_w = estimate_text_width(ellipsis, size, face);
                    while !last.is_empty()
                        && estimate_text_width(last, size, face) + ellipsis_w > max_w
                    {
                        last.pop();
                    }
                    if estimate_text_width(last, size, face) + ellipsis_w <= max_w {
                        last.push_str(ellipsis);
                    }
                }
                return lines;
            }
            cur = truncate_word_to_width(word, max_w, size, face);
        }
    }
    if !cur.is_empty() && lines.len() < max_lines {
        lines.push(cur);
    }
    lines
}

fn pdf_escape_winansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        let byte = match ch {
            '\t' | '\n' | '\r' => b' ',
            '\x20'..='\x7E' => ch as u8,
            '€' => 0x80,
            '…' => 0x85,
            '–' => 0x96,
            '—' => 0x97,
            '•' => 0x95,
            '‘' => 0x91,
            '’' => 0x92,
            '“' => 0x93,
            '”' => 0x94,
            '\u{00A0}'..='\u{00FF}' => ch as u8, // Latin-1 (includes æ ø å Æ Ø Å ä ö ü ß é è ê)
            _ => b'?',
        };
        match byte {
            b'(' => out.push_str("\\("),
            b')' => out.push_str("\\)"),
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7E => out.push(byte as char),
            other => out.push_str(&format!("\\{:03o}", other)),
        }
    }
    out
}

fn pdf_utf16be_hex(s: &str) -> String {
    let mut out = String::with_capacity(4 + s.len() * 4);
    out.push_str("FEFF");
    let mut buf = [0u16; 2];
    for ch in s.chars() {
        let ch = if matches!(ch, '\t' | '\n' | '\r') {
            ' '
        } else {
            ch
        };
        for unit in ch.encode_utf16(&mut buf) {
            out.push_str(&format!("{unit:04X}"));
        }
    }
    out
}

fn compress_stream(raw: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(raw)?;
    Ok(encoder.finish()?)
}

/// Assembles a valid PDF 1.4 binary with Catalog, Pages, 8 Standard 14 Type1 fonts
/// (Helvetica / Times / Courier families), embedded Image XObjects (JPEG / Flate RGB + optional
/// SMask alpha), and Flate-compressed 16:9 slide pages.
fn assemble_pdf(
    title: &str,
    pages: &[(Vec<u8>, Vec<String>)],
    images: &[PdfEmbeddedImage],
) -> Vec<u8> {
    // Object layout:
    // 1: Catalog
    // 2: Pages
    // 3..=10: Standard 14 Type1 Fonts F1..F8
    // 11: Info dict
    // Next: embedded image XObjects (plus optional SMask objects)
    // Next: per-slide Page + Content stream pairs
    let font_defs: [(&str, &str); 8] = [
        ("F1", "Helvetica"),
        ("F2", "Helvetica-Bold"),
        ("F3", "Helvetica-Oblique"),
        ("F4", "Times-Roman"),
        ("F5", "Times-Bold"),
        ("F6", "Times-Italic"),
        ("F7", "Courier"),
        ("F8", "Courier-Bold"),
    ];
    let info_obj_id = 3 + font_defs.len(); // 11
    let mut next_id = info_obj_id + 1; // 12

    let mut img_obj_ids: HashMap<String, (usize, Option<usize>)> = HashMap::new();
    for im in images {
        let img_id = next_id;
        next_id += 1;
        let smask_id = if im.smask_flate.is_some() {
            let id = next_id;
            next_id += 1;
            Some(id)
        } else {
            None
        };
        img_obj_ids.insert(im.resource_name.clone(), (img_id, smask_id));
    }

    let first_page_obj = next_id;
    let n = pages.len();
    let total_objs = first_page_obj - 1 + n * 2;
    let mut out: Vec<u8> = Vec::with_capacity(4096 + n * 2048);
    out.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");

    let mut offsets: Vec<usize> = vec![0; total_objs + 1];

    let write_obj = |out: &mut Vec<u8>, offsets: &mut [usize], id: usize, body: &[u8]| {
        offsets[id] = out.len();
        out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    };

    write_obj(
        &mut out,
        &mut offsets,
        1,
        b"<< /Type /Catalog /Pages 2 0 R >>",
    );

    let kids: Vec<String> = (0..n)
        .map(|i| format!("{} 0 R", first_page_obj + i * 2))
        .collect();
    let pages_dict = format!(
        "<< /Type /Pages /Kids [{}] /Count {} /MediaBox [0 0 {:.0} {:.0}] >>",
        kids.join(" "),
        n,
        PAGE_W,
        PAGE_H
    );
    write_obj(&mut out, &mut offsets, 2, pages_dict.as_bytes());

    let mut font_res_entries = Vec::with_capacity(font_defs.len());
    for (idx, (res, base_font)) in font_defs.iter().enumerate() {
        let obj_id = 3 + idx;
        let body = format!(
            "<< /Type /Font /Subtype /Type1 /BaseFont /{base_font} /Encoding /WinAnsiEncoding >>"
        );
        write_obj(&mut out, &mut offsets, obj_id, body.as_bytes());
        font_res_entries.push(format!("/{res} {obj_id} 0 R"));
    }
    let font_res_dict = font_res_entries.join(" ");

    let info_dict = format!(
        "<< /Title <{}> /Creator (Agent Superviser) >>",
        pdf_utf16be_hex(title)
    );
    write_obj(&mut out, &mut offsets, info_obj_id, info_dict.as_bytes());

    // Emit image XObjects
    for im in images {
        let (img_id, smask_id) = img_obj_ids[&im.resource_name];
        let smask_entry = smask_id
            .map(|sid| format!(" /SMask {sid} 0 R"))
            .unwrap_or_default();
        offsets[img_id] = out.len();
        out.extend_from_slice(
            format!(
                "{img_id} 0 obj\n<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace {} /BitsPerComponent 8 /Filter {}{smask_entry} /Length {} >>\nstream\n",
                im.width,
                im.height,
                im.color_space,
                im.filter,
                im.data.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(&im.data);
        out.extend_from_slice(b"\nendstream\nendobj\n");

        if let (Some(sid), Some(smask_data)) = (smask_id, im.smask_flate.as_ref()) {
            offsets[sid] = out.len();
            out.extend_from_slice(
                format!(
                    "{sid} 0 obj\n<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
                    im.width,
                    im.height,
                    smask_data.len()
                )
                .as_bytes(),
            );
            out.extend_from_slice(smask_data);
            out.extend_from_slice(b"\nendstream\nendobj\n");
        }
    }

    // Emit slide pages + content streams
    for (i, (stream_bytes, used_imgs)) in pages.iter().enumerate() {
        let page_id = first_page_obj + i * 2;
        let content_id = first_page_obj + i * 2 + 1;
        let xobj_res = if used_imgs.is_empty() {
            String::new()
        } else {
            let entries: Vec<String> = used_imgs
                .iter()
                .filter_map(|name| img_obj_ids.get(name).map(|(id, _)| format!("/{name} {id} 0 R")))
                .collect();
            if entries.is_empty() {
                String::new()
            } else {
                format!(" /XObject << {} >>", entries.join(" "))
            }
        };
        let page_dict = format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {:.0} {:.0}] /Resources << /Font << {font_res_dict} >>{xobj_res} >> /Contents {content_id} 0 R >>",
            PAGE_W, PAGE_H
        );
        write_obj(&mut out, &mut offsets, page_id, page_dict.as_bytes());

        offsets[content_id] = out.len();
        out.extend_from_slice(
            format!(
                "{content_id} 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                stream_bytes.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(stream_bytes);
        out.extend_from_slice(b"\nendstream\nendobj\n");
    }

    let xref_offset = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n", total_objs + 1).as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for off in &offsets[1..] {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R /Info {info_obj_id} 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            total_objs + 1
        )
        .as_bytes(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deck::{
        CanvasTextAlign, CanvasTextRole, DeckChart, DeckDatum, DeckTheme, PresentationDeck,
        SlideCanvasElement, SlideLayoutOverrides, SlideRect, SlideSpec,
    };

    #[test]
    fn truncate_word_and_wrap_respect_non_positive_and_tight_widths() {
        assert_eq!(
            truncate_word_to_width("Revenue", 0.0, 10.0, PdfFontFace::Sans),
            ""
        );
        assert_eq!(
            truncate_word_to_width("Revenue", -5.0, 10.0, PdfFontFace::Sans),
            ""
        );
        assert!(wrap_text("Hello world", 0.0, 10.0, PdfFontFace::Sans, 2).is_empty());

        let max_w = 50.0;
        let wrapped = wrap_text(
            "Quarterly revenue forecast summary",
            max_w,
            10.0,
            PdfFontFace::Sans,
            1,
        );
        assert_eq!(wrapped.len(), 1);
        assert!(
            estimate_text_width(&wrapped[0], 10.0, PdfFontFace::Sans) <= max_w + 0.01,
            "wrapped line {:?} exceeded max_w={max_w}",
            wrapped[0]
        );
    }

    #[test]
    fn negative_chart_values_render_distinct_bar_positions_and_footer_clips_long_title() {
        let long_title = "Very Long Quarterly Financial Analysis Deck Title That Would Otherwise Overlap The Slide Counter In The Bottom Right Corner Of The Widescreen Sixteen By Nine Slide Canvas When Unclipped In The Footer Area";
        let deck = PresentationDeck {
            title: long_title.to_string(),
            subtitle: None,
            author: None,
            date: None,
            theme: DeckTheme::Light,
            slides: vec![SlideSpec {
                layout: SlideLayout::Visual,
                title: "Net Cash Flow".to_string(),
                charts: vec![DeckChart {
                    kind: DeckChartKind::Bar,
                    title: Some("Quarterly Delta".to_string()),
                    subtitle: None,
                    unit: Some("M".to_string()),
                    items: vec![
                        DeckDatum {
                            label: "Q1".into(),
                            value: -40.0,
                            display: None,
                            badge: None,
                            color: None,
                        },
                        DeckDatum {
                            label: "Q2".into(),
                            value: 60.0,
                            display: None,
                            badge: None,
                            color: None,
                        },
                    ],
                }],
                ..SlideSpec::default()
            }],
        };
        let mut img_store = PdfImageStore::new(None);
        let (ops, _) = render_slide_stream(
            &deck,
            &deck.slides[0],
            1,
            1,
            pdf_theme(deck.theme),
            &mut img_store,
        );
        assert!(
            !ops.contains(long_title),
            "long footer title should be clipped"
        );
        assert!(ops.contains("-40M"), "negative value label missing");
        let rect_heights: Vec<f32> = ops
            .lines()
            .filter_map(|l| l.strip_suffix(" re f"))
            .filter_map(|l| l.split_whitespace().last()?.parse::<f32>().ok())
            .filter(|&h| h > 20.0 && h < 350.0)
            .collect();
        assert!(
            rect_heights.len() >= 2,
            "expected distinct tall bars for both negative and positive values, got {rect_heights:?}"
        );
    }

    #[test]
    fn all_themes_use_expected_font_faces_and_export_canvas_elements() {
        for &theme in DeckTheme::all() {
            let deck = PresentationDeck {
                title: format!("Deck {}", theme.label()),
                subtitle: Some("Typographic Showcase".into()),
                author: Some("Team".into()),
                date: Some("2026".into()),
                theme,
                slides: vec![
                    SlideSpec {
                        layout: SlideLayout::Title,
                        kicker: Some("Overview".into()),
                        title: "Keynote Title".into(),
                        ..SlideSpec::default()
                    },
                    SlideSpec {
                        layout: SlideLayout::Bullets,
                        title: "Custom Canvas Slide".into(),
                        bullets: vec!["First key point".into(), "Second key point".into()],
                        layout_overrides: Some(SlideLayoutOverrides {
                            header: Some(SlideRect::new(0.06, 0.07, 0.88, 0.16)),
                            body: Some(SlideRect::new(0.06, 0.28, 0.45, 0.52)),
                            ..SlideLayoutOverrides::default()
                        }),
                        elements: vec![SlideCanvasElement::Text {
                            id: "note-1".into(),
                            text: "Floating annotation box".into(),
                            role: CanvasTextRole::Callout,
                            align: CanvasTextAlign::Center,
                            font_scale: Some(1.1),
                            rect: SlideRect::new(0.55, 0.30, 0.38, 0.20),
                        }],
                        ..SlideSpec::default()
                    },
                ],
            };
            let mut img_store = PdfImageStore::new(None);
            let (ops0, _) = render_slide_stream(
                &deck,
                &deck.slides[0],
                1,
                2,
                pdf_theme(theme),
                &mut img_store,
            );
            let (ops1, _) = render_slide_stream(
                &deck,
                &deck.slides[1],
                2,
                2,
                pdf_theme(theme),
                &mut img_store,
            );
            assert!(ops1.contains("Floating annotation box"));
            match theme {
                DeckTheme::Editorial | DeckTheme::Warm | DeckTheme::Forest => {
                    assert!(ops0.contains("/F5 "), "expected Times-Bold (/F5) for {theme:?}");
                }
                DeckTheme::Terminal => {
                    assert!(ops0.contains("/F8 "), "expected Courier-Bold (/F8) for {theme:?}");
                }
                _ => {
                    assert!(ops0.contains("/F2 "), "expected Helvetica-Bold (/F2) for {theme:?}");
                }
            }
            let bytes = assemble_pdf(
                &deck.title,
                &[
                    (compress_stream(ops0.as_bytes()).unwrap(), vec![]),
                    (compress_stream(ops1.as_bytes()).unwrap(), vec![]),
                ],
                &img_store.images,
            );
            assert!(bytes.starts_with(b"%PDF-1.4"));
            let raw = String::from_utf8_lossy(&bytes);
            assert!(raw.contains("/BaseFont /Times-Bold"));
            assert!(raw.contains("/BaseFont /Courier-Bold"));
        }
    }
}
