//! Pure-Rust 16:9 widescreen vector PDF 1.4 slide deck exporter (`flate2` compressed streams,
//! built-in Helvetica / Helvetica-Bold WinAnsi fonts, zero external binaries).
//!
//! Renders every [`SlideLayout`] including KPI cards, vector Bar/HBar/Line/Area/Pie/Donut charts,
//! data tables, callout boxes, footer source citations, and slide numbers.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use flate2::Compression;
use flate2::write::ZlibEncoder;

use crate::deck::{
    DeckChart, DeckChartKind, DeckImage, DeckImageFit, DeckKpi, DeckTable, DeckTheme,
    PresentationDeck, SlideLayout, SlideSpec, validate_deck,
};
use crate::image_meta::{decode_image_to_dynamic, detect_image_mime, inspect_image_bytes};

const PAGE_W: f32 = 960.0;
const PAGE_H: f32 = 540.0;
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
}

fn pdf_theme(theme: DeckTheme) -> PdfTheme {
    match theme {
        DeckTheme::Light => PdfTheme {
            bg: Rgb::from_hex(0xFFFFFF),
            card: Rgb::from_hex(0xF6F7F9),
            border: Rgb::from_hex(0xD8DDE6),
            text: Rgb::from_hex(0x111827),
            muted: Rgb::from_hex(0x5B6472),
            accent: Rgb::from_hex(0x16A34A),
            good: Rgb::from_hex(0x15803D),
            warn: Rgb::from_hex(0xD97706),
            bad: Rgb::from_hex(0xDC2626),
            series: [
                Rgb::from_hex(0x16A34A),
                Rgb::from_hex(0x2563EB),
                Rgb::from_hex(0xD97706),
                Rgb::from_hex(0x7C3AED),
                Rgb::from_hex(0x0891B2),
                Rgb::from_hex(0xE11D48),
            ],
        },
        DeckTheme::Slate => PdfTheme {
            bg: Rgb::from_hex(0x0F172A),
            card: Rgb::from_hex(0x1E293B),
            border: Rgb::from_hex(0x334155),
            text: Rgb::from_hex(0xF8FAFC),
            muted: Rgb::from_hex(0x94A3B8),
            accent: Rgb::from_hex(0x38BDF8),
            good: Rgb::from_hex(0x4ADE80),
            warn: Rgb::from_hex(0xFBBF24),
            bad: Rgb::from_hex(0xF87171),
            series: [
                Rgb::from_hex(0x38BDF8),
                Rgb::from_hex(0x4ADE80),
                Rgb::from_hex(0xFBBF24),
                Rgb::from_hex(0xA78BFA),
                Rgb::from_hex(0xFB7185),
                Rgb::from_hex(0x2DD4BF),
            ],
        },
        DeckTheme::Forest => PdfTheme {
            bg: Rgb::from_hex(0x0C1713),
            card: Rgb::from_hex(0x14241E),
            border: Rgb::from_hex(0x253C33),
            text: Rgb::from_hex(0xF1F7F4),
            muted: Rgb::from_hex(0x96AEA4),
            accent: Rgb::from_hex(0x4ADE80),
            good: Rgb::from_hex(0x4ADE80),
            warn: Rgb::from_hex(0xFBBF24),
            bad: Rgb::from_hex(0xF87171),
            series: [
                Rgb::from_hex(0x4ADE80),
                Rgb::from_hex(0x38BDF8),
                Rgb::from_hex(0xFBBF24),
                Rgb::from_hex(0xC084FC),
                Rgb::from_hex(0xFB7185),
                Rgb::from_hex(0x2DD4BF),
            ],
        },
        DeckTheme::Dark => PdfTheme {
            bg: Rgb::from_hex(0x121514),
            card: Rgb::from_hex(0x1B1F1D),
            border: Rgb::from_hex(0x2C3330),
            text: Rgb::from_hex(0xF3F6F4),
            muted: Rgb::from_hex(0x98A29D),
            accent: Rgb::from_hex(0x5CC47B),
            good: Rgb::from_hex(0x5CC47B),
            warn: Rgb::from_hex(0xF5B942),
            bad: Rgb::from_hex(0xF06A6A),
            series: [
                Rgb::from_hex(0x5CC47B),
                Rgb::from_hex(0x60A5FA),
                Rgb::from_hex(0xF5B942),
                Rgb::from_hex(0xC084FC),
                Rgb::from_hex(0x38BDF8),
                Rgb::from_hex(0xFB7185),
            ],
        },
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

    // Direct JPEG pass-through when unrotated, non-CMYK, and within reasonable pixel bounds.
    if mime == "image/jpeg"
        && orientation == 1
        && let Some(ref m) = meta
        && m.technical.width > 0
        && m.technical.height > 0
        && m.technical.width <= MAX_PDF_EMBED_EDGE
        && m.technical.height <= MAX_PDF_EMBED_EDGE
        && matches!(
            m.technical.color_model.as_str(),
            "YCbCr" | "RGB" | "Grayscale"
        )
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
    let inferred_root = output_path.parent().map(|parent| {
        if parent
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("presentations"))
        {
            parent.parent().unwrap_or(parent)
        } else {
            parent
        }
    });
    export_deck_to_pdf_with_base(output_path, deck, inferred_root)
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
    std::fs::write(output_path, pdf_bytes)
        .with_context(|| format!("writing presentation PDF {}", output_path.display()))?;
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

    fn draw_text(&mut self, x: f32, baseline_top_y: f32, size: f32, bold: bool, color: Rgb, text: &str) {
        let font = if bold { "F2" } else { "F1" };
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
        bold: bool,
        color: Rgb,
        text: &str,
        max_lines: usize,
    ) -> f32 {
        let lines = wrap_text(text, max_w, size, bold, max_lines);
        let mut y = top_y;
        for line in lines {
            self.draw_text(x, y + size, size, bold, color, &line);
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

    // Background
    c.fill_rect(0.0, 0.0, PAGE_W, PAGE_H, p.bg);
    // Subtle top accent bar
    c.fill_rect(0.0, 0.0, PAGE_W, 4.0, p.accent);

    let content_w = PAGE_W - MARGIN_X * 2.0;

    match slide.layout {
        SlideLayout::Title => {
            let has_img = slide.image.is_some();
            let text_w = if has_img {
                content_w * 0.54
            } else {
                content_w
            };
            if let Some(kicker) = &slide.kicker {
                c.draw_text(MARGIN_X, 148.0, 12.0, true, p.accent, &kicker.to_uppercase());
            }
            let title_text = if slide.title.is_empty() {
                deck.title.as_str()
            } else {
                slide.title.as_str()
            };
            let mut y = c.draw_wrapped(MARGIN_X, 165.0, text_w, 42.0, 50.0, true, p.text, title_text, 3);
            let sub = slide.subtitle.as_deref().or(deck.subtitle.as_deref());
            if let Some(sub) = sub {
                y = c.draw_wrapped(MARGIN_X, y + 12.0, text_w * 0.92, 19.0, 26.0, false, p.muted, sub, 3);
            }
            c.fill_rect(MARGIN_X, y + 22.0, 72.0, 3.0, p.accent);
            let mut meta_parts = Vec::new();
            if let Some(a) = &deck.author {
                meta_parts.push(a.clone());
            }
            if let Some(d) = &deck.date {
                meta_parts.push(d.clone());
            }
            if !meta_parts.is_empty() {
                c.draw_text(MARGIN_X, y + 54.0, 13.0, false, p.muted, &meta_parts.join("  ·  "));
            }
            if let Some(img) = &slide.image {
                let ix = MARGIN_X + text_w + 26.0;
                let iw = content_w - text_w - 26.0;
                draw_image_card(&mut c, ix, 86.0, iw, 370.0, img, p, image_store, &mut used_images);
            }
        }
        SlideLayout::Section => {
            c.fill_rect(MARGIN_X, 170.0, 4.0, 120.0, p.accent);
            let text_x = MARGIN_X + 20.0;
            let text_w = content_w - 20.0;
            if let Some(kicker) = &slide.kicker {
                c.draw_text(text_x, 185.0, 12.0, true, p.accent, &kicker.to_uppercase());
            }
            let y = c.draw_wrapped(text_x, 200.0, text_w, 36.0, 44.0, true, p.text, &slide.title, 2);
            if let Some(sub) = &slide.subtitle {
                c.draw_wrapped(text_x, y + 10.0, text_w * 0.85, 17.0, 24.0, false, p.muted, sub, 3);
            }
        }
        SlideLayout::Quote => {
            let mut y = draw_slide_header(&mut c, slide, content_w, p);
            y += 24.0;
            let quote = slide
                .quote
                .as_deref()
                .or(slide.subtitle.as_deref())
                .unwrap_or(&slide.title);
            c.fill_rect(MARGIN_X, y, content_w, 210.0, p.card);
            c.fill_rect(MARGIN_X, y, 5.0, 210.0, p.accent);
            let qy = c.draw_wrapped(
                MARGIN_X + 34.0,
                y + 34.0,
                content_w - 68.0,
                24.0,
                34.0,
                false,
                p.text,
                &format!("\"{quote}\""),
                4,
            );
            if let Some(author) = &slide.quote_author {
                c.draw_text(
                    MARGIN_X + 34.0,
                    (qy + 22.0).min(y + 188.0),
                    14.0,
                    true,
                    p.accent,
                    &format!("— {author}"),
                );
            }
        }
        SlideLayout::Image => {
            let mut y = draw_slide_header(&mut c, slide, content_w, p);
            y += 12.0;
            let bottom_limit = if slide.callout.is_some() { PAGE_H - 96.0 } else { PAGE_H - 52.0 };
            let avail_h = (bottom_limit - y).max(140.0);

            if !slide.bullets.is_empty() {
                let img_w = content_w * 0.60;
                let gap = 22.0;
                let text_x = MARGIN_X + img_w + gap;
                let text_w = content_w - img_w - gap;
                if let Some(img) = &slide.image {
                    draw_image_card(&mut c, MARGIN_X, y, img_w, avail_h, img, p, image_store, &mut used_images);
                }
                c.fill_rect(text_x, y, text_w, avail_h, p.card);
                c.stroke_rect(text_x, y, text_w, avail_h, p.border, 0.8);
                draw_bullet_list(&mut c, text_x + 18.0, y + 20.0, text_w - 36.0, y + avail_h - 16.0, &slide.bullets, 14.0, p);
            } else if let Some(img) = &slide.image {
                draw_image_card(&mut c, MARGIN_X, y, content_w, avail_h, img, p, image_store, &mut used_images);
            }

            if let Some(callout) = &slide.callout {
                draw_callout(&mut c, MARGIN_X, PAGE_H - 86.0, content_w, callout, p);
            }
        }
        SlideLayout::TwoColumn => {
            let mut y = draw_slide_header(&mut c, slide, content_w, p);
            y += 12.0;
            let gap = 22.0;
            let col_w = (content_w - gap) / 2.0;
            let bottom_limit = if slide.callout.is_some() { PAGE_H - 96.0 } else { PAGE_H - 52.0 };
            let body_h = (bottom_limit - y).max(120.0);

            // Left column card
            c.fill_rect(MARGIN_X, y, col_w, body_h, p.card);
            c.stroke_rect(MARGIN_X, y, col_w, body_h, p.border, 0.8);
            let mut ly = y + 20.0;
            if let Some(lt) = &slide.left_title {
                c.draw_text(MARGIN_X + 18.0, ly + 15.0, 15.0, true, p.accent, lt);
                ly += 28.0;
            }
            let left_items = if !slide.left_bullets.is_empty() {
                &slide.left_bullets
            } else {
                &slide.bullets
            };
            draw_bullet_list(&mut c, MARGIN_X + 18.0, ly, col_w - 36.0, y + body_h - 16.0, left_items, 14.0, p);

            // Right column card (image, chart, table, or right bullets)
            let rx = MARGIN_X + col_w + gap;
            if let Some(img) = &slide.image {
                draw_image_card(&mut c, rx, y, col_w, body_h, img, p, image_store, &mut used_images);
            } else {
                c.fill_rect(rx, y, col_w, body_h, p.card);
                c.stroke_rect(rx, y, col_w, body_h, p.border, 0.8);
                if let Some(chart) = slide.charts.first() {
                    draw_chart_box(&mut c, rx + 14.0, y + 14.0, col_w - 28.0, body_h - 28.0, chart, p);
                } else if let Some(table) = &slide.table {
                    draw_table_box(&mut c, rx + 14.0, y + 14.0, col_w - 28.0, body_h - 28.0, table, p);
                } else {
                    let mut ry = y + 20.0;
                    if let Some(rt) = &slide.right_title {
                        c.draw_text(rx + 18.0, ry + 15.0, 15.0, true, p.accent, rt);
                        ry += 28.0;
                    }
                    draw_bullet_list(&mut c, rx + 18.0, ry, col_w - 36.0, y + body_h - 16.0, &slide.right_bullets, 14.0, p);
                }
            }

            if let Some(callout) = &slide.callout {
                draw_callout(&mut c, MARGIN_X, PAGE_H - 86.0, content_w, callout, p);
            }
        }
        SlideLayout::Visual => {
            let mut y = draw_slide_header(&mut c, slide, content_w, p);
            y += 10.0;

            if !slide.kpis.is_empty() {
                draw_kpi_row(&mut c, MARGIN_X, y, content_w, 78.0, &slide.kpis, p);
                y += 92.0;
            }

            let bottom_limit = if slide.callout.is_some() { PAGE_H - 96.0 } else { PAGE_H - 52.0 };
            let avail_h = (bottom_limit - y).max(120.0);

            match (
                slide.charts.first(),
                slide.charts.get(1),
                slide.table.as_ref(),
                slide.image.as_ref(),
            ) {
                (Some(c1), Some(c2), _, _) => {
                    let half = (content_w - 18.0) / 2.0;
                    draw_chart_card(&mut c, MARGIN_X, y, half, avail_h, c1, p);
                    draw_chart_card(&mut c, MARGIN_X + half + 18.0, y, half, avail_h, c2, p);
                }
                (Some(c1), None, Some(tbl), _) => {
                    let left_w = content_w * 0.56;
                    let right_w = content_w - left_w - 18.0;
                    draw_chart_card(&mut c, MARGIN_X, y, left_w, avail_h, c1, p);
                    draw_table_card(&mut c, MARGIN_X + left_w + 18.0, y, right_w, avail_h, tbl, p);
                }
                (Some(c1), None, None, Some(img)) => {
                    let half = (content_w - 18.0) / 2.0;
                    draw_chart_card(&mut c, MARGIN_X, y, half, avail_h, c1, p);
                    draw_image_card(&mut c, MARGIN_X + half + 18.0, y, half, avail_h, img, p, image_store, &mut used_images);
                }
                (None, None, Some(tbl), Some(img)) => {
                    let half = (content_w - 18.0) / 2.0;
                    draw_table_card(&mut c, MARGIN_X, y, half, avail_h, tbl, p);
                    draw_image_card(&mut c, MARGIN_X + half + 18.0, y, half, avail_h, img, p, image_store, &mut used_images);
                }
                (Some(c1), None, None, None) => {
                    draw_chart_card(&mut c, MARGIN_X, y, content_w, avail_h, c1, p);
                }
                (None, None, Some(tbl), None) => {
                    draw_table_card(&mut c, MARGIN_X, y, content_w, avail_h, tbl, p);
                }
                (None, None, None, Some(img)) => {
                    draw_image_card(&mut c, MARGIN_X, y, content_w, avail_h, img, p, image_store, &mut used_images);
                }
                _ => {
                    draw_bullet_list(&mut c, MARGIN_X, y + 6.0, content_w, bottom_limit, &slide.bullets, 15.0, p);
                }
            }

            if let Some(callout) = &slide.callout {
                draw_callout(&mut c, MARGIN_X, PAGE_H - 86.0, content_w, callout, p);
            }
        }
        SlideLayout::Bullets => {
            let mut y = draw_slide_header(&mut c, slide, content_w, p);
            y += 14.0;
            if !slide.kpis.is_empty() {
                draw_kpi_row(&mut c, MARGIN_X, y, content_w, 72.0, &slide.kpis, p);
                y += 86.0;
            }
            let bottom_limit = if slide.callout.is_some() { PAGE_H - 100.0 } else { PAGE_H - 54.0 };
            if let Some(img) = &slide.image {
                let gap = 22.0;
                let left_w = content_w * 0.52;
                let right_w = content_w - left_w - gap;
                let avail_h = (bottom_limit - y).max(120.0);
                draw_bullet_list(&mut c, MARGIN_X, y, left_w, bottom_limit, &slide.bullets, 15.0, p);
                draw_image_card(&mut c, MARGIN_X + left_w + gap, y, right_w, avail_h, img, p, image_store, &mut used_images);
            } else {
                draw_bullet_list(&mut c, MARGIN_X, y, content_w, bottom_limit, &slide.bullets, 16.0, p);
            }
            if let Some(callout) = &slide.callout {
                draw_callout(&mut c, MARGIN_X, PAGE_H - 88.0, content_w, callout, p);
            }
        }
    }

    // Footer: source citations on left, slide counter on right.
    let footer_baseline = PAGE_H - FOOTER_Y;
    if !slide.citations.is_empty() {
        let cite_str = format!("Sources: {}", slide.citations.join("  ·  "));
        let clipped = wrap_text(&cite_str, content_w - 90.0, 9.5, false, 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        c.draw_text(MARGIN_X, footer_baseline, 9.5, false, p.muted, &clipped);
    } else if slide.layout != SlideLayout::Title {
        let clipped = wrap_text(&deck.title, content_w - 90.0, 9.5, false, 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        c.draw_text(MARGIN_X, footer_baseline, 9.5, false, p.muted, &clipped);
    }
    let counter = format!("{slide_num} / {total_slides}");
    let counter_w = estimate_text_width(&counter, 10.0, false);
    c.draw_text(PAGE_W - MARGIN_X - counter_w, footer_baseline, 10.0, false, p.muted, &counter);

    (c.ops, used_images)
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

    let pad = 12.0;
    let caption = img
        .caption
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let caption_h = if caption.is_some() { 22.0 } else { 0.0 };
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
            false,
            p.muted,
            &label,
            2,
        );
    }

    if let Some(cap) = caption {
        let clipped = wrap_text(cap, w - pad * 2.0, 10.5, false, 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        c.draw_text(x + pad, y + h - 8.0, 10.5, false, p.muted, &clipped);
    }
}

fn draw_slide_header(c: &mut Canvas, slide: &SlideSpec, content_w: f32, p: PdfTheme) -> f32 {
    let mut y = MARGIN_TOP;
    if let Some(kicker) = &slide.kicker {
        c.draw_text(MARGIN_X, y + 11.0, 10.5, true, p.accent, &kicker.to_uppercase());
        y += 18.0;
    }
    y = c.draw_wrapped(MARGIN_X, y, content_w, 26.0, 32.0, true, p.text, &slide.title, 2);
    if let Some(sub) = &slide.subtitle {
        y = c.draw_wrapped(MARGIN_X, y + 4.0, content_w, 13.5, 18.0, false, p.muted, sub, 2);
    }
    c.draw_line(MARGIN_X, y + 8.0, MARGIN_X + content_w, y + 8.0, p.border, 0.7);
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
        c.fill_rect(x, y + size * 0.45, 5.5, 5.5, p.accent);
        y = c.draw_wrapped(x + 16.0, y, w - 16.0, size, line_h, false, p.text, item, 3);
        y += 8.0;
    }
}

fn draw_callout(c: &mut Canvas, x: f32, y: f32, w: f32, text: &str, p: PdfTheme) {
    let h = 44.0;
    c.fill_rect(x, y, w, h, p.card);
    c.fill_rect(x, y, 4.0, h, p.accent);
    c.stroke_rect(x, y, w, h, p.border, 0.7);
    c.draw_wrapped(x + 16.0, y + 11.0, w - 28.0, 12.5, 16.0, true, p.text, text, 2);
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
        let lbl = wrap_text(&kpi.label.to_uppercase(), card_w - 24.0, 9.5, true, 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        c.draw_text(cx + 12.0, y + 20.0, 9.5, true, p.muted, &lbl);
        let val = wrap_text(&kpi.value, card_w - 24.0, 22.0, true, 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        c.draw_text(cx + 12.0, y + 48.0, 22.0, true, val_color, &val);
        if let Some(det) = &kpi.detail {
            let det_line = wrap_text(det, card_w - 24.0, 10.0, false, 1)
                .into_iter()
                .next()
                .unwrap_or_default();
            c.draw_text(cx + 12.0, y + 66.0, 10.0, false, p.muted, &det_line);
        }
    }
}

fn draw_chart_card(c: &mut Canvas, x: f32, y: f32, w: f32, h: f32, chart: &DeckChart, p: PdfTheme) {
    c.fill_rect(x, y, w, h, p.card);
    c.stroke_rect(x, y, w, h, p.border, 0.8);
    draw_chart_box(c, x + 16.0, y + 14.0, w - 32.0, h - 28.0, chart, p);
}

fn draw_chart_box(c: &mut Canvas, x: f32, mut y: f32, w: f32, mut h: f32, chart: &DeckChart, p: PdfTheme) {
    if let Some(t) = &chart.title {
        c.draw_text(x, y + 13.0, 13.0, true, p.text, t);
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
                let lbl = wrap_text(&item.label, label_w - 6.0, 10.5, false, 1)
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                c.draw_text(x, ry + row_h * 0.62, 10.5, false, p.text, &lbl);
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
                c.fill_rect(bar_x, bar_y, bw.min(bar_area_w), bar_h, p.series[i % p.series.len()]);
                let vstr = item
                    .display
                    .clone()
                    .unwrap_or_else(|| format_num(item.value, unit));
                c.draw_text(x + label_w + bar_area_w + 8.0, ry + row_h * 0.62, 10.0, true, p.muted, &vstr);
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
                let sweep = (((item.value.max(0.0) / scale) / total_norm) as f32) * std::f32::consts::TAU;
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
            // Legend on the right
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
                let clipped = wrap_text(&entry, legend_max_w, 10.5, false, 1)
                    .into_iter()
                    .next()
                    .unwrap_or(entry);
                c.draw_text(lx + 15.0, ly + 10.5, 10.5, false, p.text, &clipped);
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
            let step = if count > 1 { w / (count - 1) as f32 } else { 0.0 };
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
                let tint = Rgb(
                    p.card.0 * 0.72 + p.accent.0 * 0.28,
                    p.card.1 * 0.72 + p.accent.1 * 0.28,
                    p.card.2 * 0.72 + p.accent.2 * 0.28,
                );
                c.fill_polygon(&poly, tint);
            }
            for pair in pts.windows(2) {
                c.draw_line(pair[0].0, pair[0].1, pair[1].0, pair[1].1, p.accent, 2.2);
            }
            for (i, &(px, py)) in pts.iter().enumerate() {
                c.fill_rect(px - 3.0, py - 3.0, 6.0, 6.0, p.accent);
                let lbl = wrap_text(&visible_items[i].label, 60.0_f32.min(w), 9.5, false, 1)
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                let lw = estimate_text_width(&lbl, 9.5, false);
                let max_x = (x + w - lw).max(x);
                c.draw_text((px - lw / 2.0).clamp(x, max_x), plot_y + plot_h + 15.0, 9.5, false, p.muted, &lbl);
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
                let vw = estimate_text_width(&vstr, 9.5, true);
                c.draw_text(bx + (bar_w - vw) * 0.5, label_y, 9.5, true, p.text, &vstr);
                let lbl = wrap_text(&item.label, slot_w - 4.0, 9.5, false, 1)
                    .into_iter()
                    .next()
                    .unwrap_or_default();
                let lw = estimate_text_width(&lbl, 9.5, false);
                c.draw_text(bx + (bar_w - lw) * 0.5, plot_y + plot_h + 14.0, 9.5, false, p.muted, &lbl);
            }
        }
    }
}

fn draw_table_card(c: &mut Canvas, x: f32, y: f32, w: f32, h: f32, table: &DeckTable, p: PdfTheme) {
    c.fill_rect(x, y, w, h, p.card);
    c.stroke_rect(x, y, w, h, p.border, 0.8);
    draw_table_box(c, x + 14.0, y + 14.0, w - 28.0, h - 28.0, table, p);
}

fn draw_table_box(c: &mut Canvas, x: f32, mut y: f32, w: f32, h: f32, table: &DeckTable, p: PdfTheme) {
    let bottom = y + h;
    if let Some(t) = &table.title {
        c.draw_text(x, y + 13.0, 13.0, true, p.text, t);
        y += 22.0;
    }
    let cols = table
        .columns
        .len()
        .max(table.rows.iter().map(Vec::len).max().unwrap_or(0))
        .max(1);
    let col_w = w / cols as f32;
    let row_h = 24.0;
    // Header
    c.fill_rect(x, y, w, row_h, p.border);
    for (ci, col) in table.columns.iter().enumerate() {
        let text = wrap_text(col, col_w - 10.0, 10.0, true, 1)
            .into_iter()
            .next()
            .unwrap_or_default();
        c.draw_text(x + ci as f32 * col_w + 6.0, y + 15.5, 10.0, true, p.text, &text);
    }
    y += row_h;
    for row in &table.rows {
        if y + row_h > bottom {
            break;
        }
        c.draw_line(x, y + row_h, x + w, y + row_h, p.border, 0.5);
        for (ci, cell) in row.iter().take(cols).enumerate() {
            let text = wrap_text(&cell.plain_text(), col_w - 10.0, 10.0, false, 1)
                .into_iter()
                .next()
                .unwrap_or_default();
            c.draw_text(x + ci as f32 * col_w + 6.0, y + 15.5, 10.0, false, p.text, &text);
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

fn estimate_text_width(text: &str, size: f32, bold: bool) -> f32 {
    let factor = if bold { 0.56 } else { 0.52 };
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

fn truncate_word_to_width(word: &str, max_w: f32, size: f32, bold: bool) -> String {
    if max_w <= 0.0 {
        return String::new();
    }
    if estimate_text_width(word, size, bold) <= max_w {
        return word.to_string();
    }
    let ellipsis = "...";
    let ellipsis_w = estimate_text_width(ellipsis, size, bold);
    let mut out = String::new();
    for ch in word.chars() {
        let mut next = out.clone();
        next.push(ch);
        if !out.is_empty() && estimate_text_width(&next, size, bold) + ellipsis_w > max_w {
            break;
        }
        out = next;
    }
    if estimate_text_width(&out, size, bold) + ellipsis_w <= max_w {
        out.push_str(ellipsis);
    }
    out
}

fn wrap_text(text: &str, max_w: f32, size: f32, bold: bool, max_lines: usize) -> Vec<String> {
    if max_lines == 0 || max_w <= 0.0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        if cur.is_empty() {
            cur = truncate_word_to_width(word, max_w, size, bold);
            continue;
        }
        let candidate = format!("{cur} {word}");
        if estimate_text_width(&candidate, size, bold) <= max_w {
            cur = candidate;
        } else {
            lines.push(cur);
            if lines.len() >= max_lines {
                if let Some(last) = lines.last_mut()
                    && !last.ends_with('…')
                    && !last.ends_with("...")
                {
                    let ellipsis = "...";
                    let ellipsis_w = estimate_text_width(ellipsis, size, bold);
                    while !last.is_empty()
                        && estimate_text_width(last, size, bold) + ellipsis_w > max_w
                    {
                        last.pop();
                    }
                    if estimate_text_width(last, size, bold) + ellipsis_w <= max_w {
                        last.push_str(ellipsis);
                    }
                }
                return lines;
            }
            cur = truncate_word_to_width(word, max_w, size, bold);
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
        let ch = if matches!(ch, '\t' | '\n' | '\r') { ' ' } else { ch };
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

/// Assembles a valid PDF 1.4 binary with Catalog, Pages, Helvetica + Helvetica-Bold fonts,
/// embedded Image XObjects (JPEG / Flate RGB + optional SMask alpha), and Flate-compressed
/// 16:9 slide pages.
fn assemble_pdf(
    title: &str,
    pages: &[(Vec<u8>, Vec<String>)],
    images: &[PdfEmbeddedImage],
) -> Vec<u8> {
    // Object layout:
    // 1: Catalog
    // 2: Pages
    // 3: Font F1 (Helvetica, WinAnsiEncoding)
    // 4: Font F2 (Helvetica-Bold, WinAnsiEncoding)
    // 5: Info dict
    // Next: embedded image XObjects (plus optional SMask objects)
    // Next: per-slide Page + Content stream pairs
    let mut next_id = 6usize;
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

    write_obj(
        &mut out,
        &mut offsets,
        3,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
    );
    write_obj(
        &mut out,
        &mut offsets,
        4,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold /Encoding /WinAnsiEncoding >>",
    );
    let info_dict = format!(
        "<< /Title <{}> /Creator (Agent Superviser) >>",
        pdf_utf16be_hex(title)
    );
    write_obj(&mut out, &mut offsets, 5, info_dict.as_bytes());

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
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {:.0} {:.0}] /Resources << /Font << /F1 3 0 R /F2 4 0 R >>{xobj_res} >> /Contents {content_id} 0 R >>",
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
            "trailer\n<< /Size {} /Root 1 0 R /Info 5 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            total_objs + 1
        )
        .as_bytes(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_word_and_wrap_respect_non_positive_and_tight_widths() {
        assert_eq!(truncate_word_to_width("Revenue", 0.0, 10.0, false), "");
        assert_eq!(truncate_word_to_width("Revenue", -5.0, 10.0, false), "");
        assert!(wrap_text("Hello world", 0.0, 10.0, false, 2).is_empty());

        let max_w = 50.0;
        let wrapped = wrap_text("Quarterly revenue forecast summary", max_w, 10.0, false, 1);
        assert_eq!(wrapped.len(), 1);
        assert!(
            estimate_text_width(&wrapped[0], 10.0, false) <= max_w + 0.01,
            "wrapped line {:?} exceeded max_w={max_w}",
            wrapped[0]
        );
    }

    #[test]
    fn negative_chart_values_render_distinct_bar_positions_and_footer_clips_long_title() {
        use crate::deck::{DeckChart, DeckDatum, DeckTheme, PresentationDeck, SlideSpec};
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
                        DeckDatum { label: "Q1".into(), value: -40.0, display: None, badge: None, color: None },
                        DeckDatum { label: "Q2".into(), value: 60.0, display: None, badge: None, color: None },
                    ],
                }],
                ..SlideSpec::default()
            }],
        };
        let mut img_store = PdfImageStore::new(None);
        let (ops, _) = render_slide_stream(&deck, &deck.slides[0], 1, 1, pdf_theme(deck.theme), &mut img_store);
        // Long title must be clipped rather than emitted verbatim across the slide counter.
        assert!(!ops.contains(long_title), "long footer title should be clipped");
        // Negative bar (-40) must NOT collapse to the same height as a 0-value bar (3.0pt).
        assert!(ops.contains("-40M"), "negative value label missing");
        // Check that there are two distinct large bar rects (> 20pt tall) for -40 and +60.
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
}
