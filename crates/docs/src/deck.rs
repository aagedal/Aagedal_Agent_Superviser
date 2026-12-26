//! Structured presentation deck model shared between:
//! - the agent's `create_presentation` tool,
//! - saved `presentations/<slug>.deck.json` files in a workspace,
//! - the native GPUI full-screen Presentation Mode (reusing Metal charts, KPIs, and tables),
//! - and the pure-Rust 16:9 vector PDF exporter.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

/// Canonical 16:9 presentation coordinate width (matches PDF page width in points).
pub const CANONICAL_STAGE_W: f32 = 960.0;
/// Canonical 16:9 presentation coordinate height (matches PDF page height in points).
pub const CANONICAL_STAGE_H: f32 = 540.0;
/// Safe bottom Y fraction above the slide footer strip.
pub const STAGE_SAFE_BOTTOM: f32 = 0.90;
/// Maximum number of freeform canvas overlay elements permitted on a single slide.
pub const MAX_SLIDE_CANVAS_ELEMENTS: usize = 32;

static DECK_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Abstract typographic family role mapped consistently to native GPUI fonts and PDF Standard 14 fonts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeckFontRole {
    Sans,
    Serif,
    Mono,
}

/// Decorative accent geometry applied to the slide canvas frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeckAccentMotif {
    /// Clean full-width top accent bar.
    TopBar,
    /// Structured vertical accent rail along the left edge.
    LeftRail,
    /// Editorial double hairline top rule + delicate inset border.
    TopDoubleRule,
    /// Bold asymmetric Swiss top-left block accent + crisp hairline.
    SwissRule,
    /// Technical blueprint corner brackets around the slide frame.
    CornerBrackets,
    /// Warm subtle accent bar anchored along the lower-left margin.
    BottomStripe,
}

/// Bullet point marker geometry matching the active visual style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeckBulletMotif {
    Dot,
    Square,
    Dash,
    Bar,
}

/// Slide header divider rule style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeckHeaderDivider {
    Hairline,
    BoldRule,
    DoubleRule,
    Dashed,
}

/// Complete visual & typographic specification shared by the GPUI Presenter and PDF exporter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DeckStyleSpec {
    pub is_dark: bool,
    pub bg: u32,
    pub panel: u32,
    pub card: u32,
    pub border: u32,
    pub text: u32,
    pub muted: u32,
    pub accent: u32,
    pub good: u32,
    pub warn: u32,
    pub bad: u32,
    pub series: [u32; 6],
    pub heading_font: DeckFontRole,
    pub body_font: DeckFontRole,
    pub kicker_font: DeckFontRole,
    pub quote_font: DeckFontRole,
    pub mono_font: DeckFontRole,
    pub quote_italic: bool,
    pub card_radius: f32,
    pub accent_motif: DeckAccentMotif,
    pub bullet_motif: DeckBulletMotif,
    pub header_divider: DeckHeaderDivider,
}

/// Visual & typographic style preset for both the GPUI presenter and the 16:9 PDF export.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeckTheme {
    #[default]
    Dark,
    Light,
    Slate,
    Forest,
    Editorial,
    Swiss,
    Terminal,
    Warm,
}

impl DeckTheme {
    /// Ordered catalog of all curated presentation styles.
    pub const fn all() -> &'static [Self] {
        &[
            Self::Dark,
            Self::Light,
            Self::Slate,
            Self::Forest,
            Self::Editorial,
            Self::Swiss,
            Self::Terminal,
            Self::Warm,
        ]
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Dark => "Studio Dark",
            Self::Light => "Studio Light",
            Self::Slate => "Executive Slate",
            Self::Forest => "Botanical",
            Self::Editorial => "Editorial Serif",
            Self::Swiss => "Swiss Grid",
            Self::Terminal => "Blueprint Mono",
            Self::Warm => "Sandstone",
        }
    }

    /// Short typographic pairing & mood descriptor for the style picker.
    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::Dark => "Geometric Sans · Crisp Dark",
            Self::Light => "Geometric Sans · Clean Paper",
            Self::Slate => "Clean Sans · Left Accent Rail",
            Self::Forest => "Serif + Sans · Deep Pine",
            Self::Editorial => "Classic Serif · Warm Ivory",
            Self::Swiss => "Bold Grotesque · High Contrast",
            Self::Terminal => "Mono + Sans · Blueprint Grid",
            Self::Warm => "Refined Serif · Sandstone",
        }
    }

    pub const fn style_spec(self) -> DeckStyleSpec {
        match self {
            Self::Dark => DeckStyleSpec {
                is_dark: true,
                bg: 0x121514,
                panel: 0x181C1A,
                card: 0x1B1F1D,
                border: 0x2C3330,
                text: 0xF3F6F4,
                muted: 0x98A29D,
                accent: 0x5CC47B,
                good: 0x5CC47B,
                warn: 0xF5B942,
                bad: 0xF06A6A,
                series: [0x5CC47B, 0x60A5FA, 0xF5B942, 0xC084FC, 0x38BDF8, 0xFB7185],
                heading_font: DeckFontRole::Sans,
                body_font: DeckFontRole::Sans,
                kicker_font: DeckFontRole::Sans,
                quote_font: DeckFontRole::Sans,
                mono_font: DeckFontRole::Mono,
                quote_italic: false,
                card_radius: 12.0,
                accent_motif: DeckAccentMotif::TopBar,
                bullet_motif: DeckBulletMotif::Dot,
                header_divider: DeckHeaderDivider::Hairline,
            },
            Self::Light => DeckStyleSpec {
                is_dark: false,
                bg: 0xFFFFFF,
                panel: 0xF9FAFB,
                card: 0xF6F7F9,
                border: 0xD8DDE6,
                text: 0x111827,
                muted: 0x5B6472,
                accent: 0x16A34A,
                good: 0x15803D,
                warn: 0xD97706,
                bad: 0xDC2626,
                series: [0x16A34A, 0x2563EB, 0xD97706, 0x7C3AED, 0x0891B2, 0xE11D48],
                heading_font: DeckFontRole::Sans,
                body_font: DeckFontRole::Sans,
                kicker_font: DeckFontRole::Sans,
                quote_font: DeckFontRole::Sans,
                mono_font: DeckFontRole::Mono,
                quote_italic: false,
                card_radius: 12.0,
                accent_motif: DeckAccentMotif::TopBar,
                bullet_motif: DeckBulletMotif::Dot,
                header_divider: DeckHeaderDivider::Hairline,
            },
            Self::Slate => DeckStyleSpec {
                is_dark: true,
                bg: 0x0F172A,
                panel: 0x131D33,
                card: 0x1E293B,
                border: 0x334155,
                text: 0xF8FAFC,
                muted: 0x94A3B8,
                accent: 0x38BDF8,
                good: 0x4ADE80,
                warn: 0xFBBF24,
                bad: 0xF87171,
                series: [0x38BDF8, 0x4ADE80, 0xFBBF24, 0xA78BFA, 0xFB7185, 0x2DD4BF],
                heading_font: DeckFontRole::Sans,
                body_font: DeckFontRole::Sans,
                kicker_font: DeckFontRole::Mono,
                quote_font: DeckFontRole::Sans,
                mono_font: DeckFontRole::Mono,
                quote_italic: false,
                card_radius: 10.0,
                accent_motif: DeckAccentMotif::LeftRail,
                bullet_motif: DeckBulletMotif::Square,
                header_divider: DeckHeaderDivider::Hairline,
            },
            Self::Forest => DeckStyleSpec {
                is_dark: true,
                bg: 0x0C1713,
                panel: 0x101E19,
                card: 0x14241E,
                border: 0x253C33,
                text: 0xF1F7F4,
                muted: 0x96AEA4,
                accent: 0x4ADE80,
                good: 0x4ADE80,
                warn: 0xFBBF24,
                bad: 0xF87171,
                series: [0x4ADE80, 0x38BDF8, 0xFBBF24, 0xC084FC, 0xFB7185, 0x2DD4BF],
                heading_font: DeckFontRole::Serif,
                body_font: DeckFontRole::Sans,
                kicker_font: DeckFontRole::Sans,
                quote_font: DeckFontRole::Serif,
                mono_font: DeckFontRole::Mono,
                quote_italic: true,
                card_radius: 10.0,
                accent_motif: DeckAccentMotif::BottomStripe,
                bullet_motif: DeckBulletMotif::Dash,
                header_divider: DeckHeaderDivider::Hairline,
            },
            Self::Editorial => DeckStyleSpec {
                is_dark: false,
                bg: 0xFAF7F2,
                panel: 0xF4EFE6,
                card: 0xF3EDE2,
                border: 0xD9CFC1,
                text: 0x1C1917,
                muted: 0x675E54,
                accent: 0xC2410C,
                good: 0x15803D,
                warn: 0xB45309,
                bad: 0xB91C1C,
                series: [0xC2410C, 0x1D4ED8, 0x0F766E, 0x7C2D12, 0x4338CA, 0xA16207],
                heading_font: DeckFontRole::Serif,
                body_font: DeckFontRole::Serif,
                kicker_font: DeckFontRole::Sans,
                quote_font: DeckFontRole::Serif,
                mono_font: DeckFontRole::Mono,
                quote_italic: true,
                card_radius: 4.0,
                accent_motif: DeckAccentMotif::TopDoubleRule,
                bullet_motif: DeckBulletMotif::Dash,
                header_divider: DeckHeaderDivider::DoubleRule,
            },
            Self::Swiss => DeckStyleSpec {
                is_dark: false,
                bg: 0xF8F8F6,
                panel: 0xF1F1EE,
                card: 0xFFFFFF,
                border: 0x222224,
                text: 0x0B0B0C,
                muted: 0x52525B,
                accent: 0xDC2626,
                good: 0x15803D,
                warn: 0xD97706,
                bad: 0xDC2626,
                series: [0xDC2626, 0x111827, 0x2563EB, 0xD97706, 0x0D9488, 0x7C3AED],
                heading_font: DeckFontRole::Sans,
                body_font: DeckFontRole::Sans,
                kicker_font: DeckFontRole::Mono,
                quote_font: DeckFontRole::Sans,
                mono_font: DeckFontRole::Mono,
                quote_italic: false,
                card_radius: 2.0,
                accent_motif: DeckAccentMotif::SwissRule,
                bullet_motif: DeckBulletMotif::Square,
                header_divider: DeckHeaderDivider::BoldRule,
            },
            Self::Terminal => DeckStyleSpec {
                is_dark: true,
                bg: 0x0B1020,
                panel: 0x0F162B,
                card: 0x131C36,
                border: 0x26365E,
                text: 0xE6F1FF,
                muted: 0x8BA3C7,
                accent: 0x38BDF8,
                good: 0x34D399,
                warn: 0xF59E0B,
                bad: 0xF87171,
                series: [0x38BDF8, 0xF59E0B, 0x34D399, 0xA78BFA, 0xFB7185, 0x2DD4BF],
                heading_font: DeckFontRole::Mono,
                body_font: DeckFontRole::Sans,
                kicker_font: DeckFontRole::Mono,
                quote_font: DeckFontRole::Mono,
                mono_font: DeckFontRole::Mono,
                quote_italic: false,
                card_radius: 4.0,
                accent_motif: DeckAccentMotif::CornerBrackets,
                bullet_motif: DeckBulletMotif::Bar,
                header_divider: DeckHeaderDivider::Dashed,
            },
            Self::Warm => DeckStyleSpec {
                is_dark: false,
                bg: 0xF4EFE6,
                panel: 0xEFE8DC,
                card: 0xECE5D8,
                border: 0xD5C9B6,
                text: 0x231F20,
                muted: 0x6B6258,
                accent: 0xB45309,
                good: 0x2E7D32,
                warn: 0xB45309,
                bad: 0xB91C1C,
                series: [0xB45309, 0x1E40AF, 0x2E7D32, 0x7C3AED, 0x0E7490, 0x9F1239],
                heading_font: DeckFontRole::Serif,
                body_font: DeckFontRole::Sans,
                kicker_font: DeckFontRole::Sans,
                quote_font: DeckFontRole::Serif,
                mono_font: DeckFontRole::Mono,
                quote_italic: true,
                card_radius: 10.0,
                accent_motif: DeckAccentMotif::BottomStripe,
                bullet_motif: DeckBulletMotif::Dot,
                header_divider: DeckHeaderDivider::Hairline,
            },
        }
    }
}

/// Normalized bounding box on the 16:9 slide canvas (`0.0..=1.0` fractions of stage width/height).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SlideRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl SlideRect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    /// Converts canonical `960 × 540` coordinates into normalized `0.0..=1.0` coordinates.
    pub fn from_canonical(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self {
            x: x / CANONICAL_STAGE_W,
            y: y / CANONICAL_STAGE_H,
            w: w / CANONICAL_STAGE_W,
            h: h / CANONICAL_STAGE_H,
        }
    }

    pub fn is_valid(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.w.is_finite()
            && self.h.is_finite()
            && self.w >= 0.02
            && self.h >= 0.02
            && self.w <= 1.5
            && self.h <= 1.5
            && self.x >= -0.25
            && self.x <= 1.0
            && self.y >= -0.25
            && self.y <= 1.0
    }

    /// Clamps position and dimensions inside safe visible slide canvas bounds above the footer.
    pub fn clamped(self, min_w: f32, min_h: f32) -> Self {
        let w = self.w.clamp(min_w, 0.96);
        let h = self.h.clamp(min_h, STAGE_SAFE_BOTTOM - 0.02);
        let x = self.x.clamp(0.01, (0.99 - w).max(0.01));
        let y = self.y.clamp(0.02, (STAGE_SAFE_BOTTOM - h).max(0.02));
        Self { x, y, w, h }
    }

    pub fn center(self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
}

/// Named template slots that can be moved/resized directly on the slide canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SlideSlot {
    Header,
    Body,
    Right,
    Visual,
    Callout,
    PrimaryImage,
}

impl SlideSlot {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Header => "Header",
            Self::Body => "Body",
            Self::Right => "Right Column",
            Self::Visual => "Data Visual",
            Self::Callout => "Callout",
            Self::PrimaryImage => "Slide Image",
        }
    }
}

/// Optional per-slot normalized bounding boxes overriding automatic template placement.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SlideLayoutOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<SlideRect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<SlideRect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right: Option<SlideRect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual: Option<SlideRect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callout: Option<SlideRect>,
}

impl SlideLayoutOverrides {
    pub fn is_empty(&self) -> bool {
        self.header.is_none()
            && self.body.is_none()
            && self.right.is_none()
            && self.visual.is_none()
            && self.callout.is_none()
    }

    pub fn get(&self, slot: SlideSlot) -> Option<SlideRect> {
        match slot {
            SlideSlot::Header => self.header,
            SlideSlot::Body => self.body,
            SlideSlot::Right => self.right,
            SlideSlot::Visual => self.visual,
            SlideSlot::Callout => self.callout,
            SlideSlot::PrimaryImage => None,
        }
    }

    pub fn set(&mut self, slot: SlideSlot, rect: Option<SlideRect>) {
        match slot {
            SlideSlot::Header => self.header = rect,
            SlideSlot::Body => self.body = rect,
            SlideSlot::Right => self.right = rect,
            SlideSlot::Visual => self.visual = rect,
            SlideSlot::Callout => self.callout = rect,
            SlideSlot::PrimaryImage => {}
        }
    }
}

/// Semantic typography role for a freeform text block on a slide canvas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanvasTextRole {
    Heading,
    #[default]
    Body,
    Callout,
    Caption,
}

impl CanvasTextRole {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Heading => "Heading",
            Self::Body => "Body",
            Self::Callout => "Callout",
            Self::Caption => "Caption",
        }
    }

    /// Canonical font size in 960×540 points before optional `font_scale`.
    pub const fn base_pt(self) -> f32 {
        match self {
            Self::Heading => 24.0,
            Self::Body => 16.0,
            Self::Callout => 14.0,
            Self::Caption => 11.5,
        }
    }
}

/// Horizontal text alignment inside a freeform canvas text block.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanvasTextAlign {
    #[default]
    Left,
    Center,
    Right,
}

/// Movable, resizable freeform element layered onto a slide canvas (rendered in array z-order).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[serde(into = "SlideCanvasElementWire")]
pub enum SlideCanvasElement {
    Image {
        id: String,
        #[serde(flatten)]
        image: DeckImage,
        rect: SlideRect,
    },
    Text {
        id: String,
        text: String,
        #[serde(default)]
        role: CanvasTextRole,
        #[serde(default)]
        align: CanvasTextAlign,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        font_scale: Option<f32>,
        rect: SlideRect,
    },
}

/// Serialization proxy for [`SlideCanvasElement`] that strips `DeckImage::rect` on `Image`
/// elements so `#[serde(flatten)]` can never emit a duplicate `"rect"` JSON key.
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SlideCanvasElementWire {
    Image {
        id: String,
        path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        alt: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        caption: Option<String>,
        fit: DeckImageFit,
        rect: SlideRect,
    },
    Text {
        id: String,
        text: String,
        role: CanvasTextRole,
        align: CanvasTextAlign,
        #[serde(skip_serializing_if = "Option::is_none")]
        font_scale: Option<f32>,
        rect: SlideRect,
    },
}

impl From<SlideCanvasElement> for SlideCanvasElementWire {
    fn from(el: SlideCanvasElement) -> Self {
        match el {
            SlideCanvasElement::Image { id, image, rect } => Self::Image {
                id,
                path: image.path,
                alt: image.alt,
                caption: image.caption,
                fit: image.fit,
                rect,
            },
            SlideCanvasElement::Text {
                id,
                text,
                role,
                align,
                font_scale,
                rect,
            } => Self::Text {
                id,
                text,
                role,
                align,
                font_scale,
                rect,
            },
        }
    }
}

impl SlideCanvasElement {
    pub fn id(&self) -> &str {
        match self {
            Self::Image { id, .. } | Self::Text { id, .. } => id,
        }
    }

    pub fn rect(&self) -> SlideRect {
        match self {
            Self::Image { rect, .. } | Self::Text { rect, .. } => *rect,
        }
    }

    pub fn rect_mut(&mut self) -> &mut SlideRect {
        match self {
            Self::Image { rect, .. } | Self::Text { rect, .. } => rect,
        }
    }
}

/// Layout template for an individual slide.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlideLayout {
    /// Hero cover slide (title, subtitle, author/date).
    Title,
    /// Section break / chapter divider slide.
    Section,
    /// Standard title + clean bullet list (+ optional callout).
    #[default]
    Bullets,
    /// Side-by-side two-column comparison or text + visual.
    TwoColumn,
    /// Full-bleed native data visual slide (KPIs, charts, and/or table).
    Visual,
    /// Highlighted quote or executive takeaway slide.
    Quote,
    /// Dedicated image showcase slide (hero image + optional caption/bullets).
    Image,
}

/// How an embedded slide image scales inside its container.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeckImageFit {
    /// Fit the whole image inside the frame while preserving aspect ratio (no cropping).
    #[default]
    Contain,
    /// Fill the entire frame while preserving aspect ratio (cropping overflow).
    Cover,
}

/// An image embedded on a presentation slide (resolved relative to the project root).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeckImage {
    /// Relative path to an image file inside the project workspace (e.g. `"assets/diagram.png"`
    /// or `"presentations/assets/fig1.jpg"`).
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(default)]
    pub fit: DeckImageFit,
    /// Optional explicit normalized bounding box on the 16:9 slide canvas.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rect: Option<SlideRect>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckKpi {
    pub label: String,
    pub value: String,
    #[serde(default)]
    pub detail: Option<String>,
    /// Optional semantic tone: `"good"`, `"warn"`, `"bad"`, `"accent"`.
    #[serde(default)]
    pub tone: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeckChartKind {
    #[default]
    Bar,
    Hbar,
    Line,
    Area,
    Pie,
    Donut,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeckDatum {
    pub label: String,
    pub value: f64,
    #[serde(default)]
    pub display: Option<String>,
    #[serde(default)]
    pub badge: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeckChart {
    #[serde(default)]
    pub kind: DeckChartKind,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub items: Vec<DeckDatum>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DeckTableCell {
    Text(String),
    Rich {
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        badge: Option<String>,
        #[serde(default)]
        detail: Option<String>,
    },
}

impl DeckTableCell {
    pub fn plain_text(&self) -> String {
        match self {
            Self::Text(s) => s.clone(),
            Self::Rich {
                text,
                badge,
                detail,
            } => {
                let mut parts = Vec::new();
                if let Some(t) = text.as_deref().filter(|s| !s.trim().is_empty()) {
                    parts.push(t.trim().to_string());
                }
                if let Some(b) = badge.as_deref().filter(|s| !s.trim().is_empty()) {
                    parts.push(format!("[{}]", b.trim()));
                }
                if let Some(d) = detail.as_deref().filter(|s| !s.trim().is_empty()) {
                    parts.push(format!("({})", d.trim()));
                }
                if parts.is_empty() {
                    "—".to_string()
                } else {
                    parts.join(" ")
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckTable {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub columns: Vec<String>,
    #[serde(default)]
    pub rows: Vec<Vec<DeckTableCell>>,
}

/// One slide inside a [`PresentationDeck`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SlideSpec {
    #[serde(default)]
    pub layout: SlideLayout,
    #[serde(default)]
    pub kicker: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub bullets: Vec<String>,
    #[serde(default)]
    pub left_title: Option<String>,
    #[serde(default)]
    pub left_bullets: Vec<String>,
    #[serde(default)]
    pub right_title: Option<String>,
    #[serde(default)]
    pub right_bullets: Vec<String>,
    #[serde(default)]
    pub quote: Option<String>,
    #[serde(default)]
    pub quote_author: Option<String>,
    #[serde(default)]
    pub kpis: Vec<DeckKpi>,
    #[serde(default)]
    pub charts: Vec<DeckChart>,
    #[serde(default)]
    pub table: Option<DeckTable>,
    /// Optional slide image (displayed prominently in `image`, `two_column`, `visual`, or `bullets`
    /// layouts, and embedded directly into the 16:9 PDF export).
    #[serde(default)]
    pub image: Option<DeckImage>,
    #[serde(default)]
    pub callout: Option<String>,
    #[serde(default)]
    pub speaker_notes: Option<String>,
    /// Source citations shown discreetly in the slide footer (e.g. `"Q4_Report.pdf, p. 12"`).
    #[serde(default)]
    pub citations: Vec<String>,
    /// Optional per-slot manual position/size overrides from interactive canvas editing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_overrides: Option<SlideLayoutOverrides>,
    /// Optional freeform overlay elements (additional dropped images or movable text blocks).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub elements: Vec<SlideCanvasElement>,
}

impl SlideSpec {
    /// Whether this slide has any manual template-slot or primary-image positioning overrides.
    pub fn has_custom_slot_layout(&self) -> bool {
        self.layout_overrides
            .as_ref()
            .is_some_and(|ov| !ov.is_empty())
            || self.image.as_ref().is_some_and(|im| im.rect.is_some())
    }

    /// Collects all unique workspace-relative image paths referenced on this slide (primary + elements).
    pub fn image_paths(&self) -> Vec<&str> {
        let mut out = Vec::new();
        if let Some(im) = &self.image {
            out.push(im.path.as_str());
        }
        for el in &self.elements {
            if let SlideCanvasElement::Image { image, .. } = el
                && !out.contains(&image.path.as_str())
            {
                out.push(image.path.as_str());
            }
        }
        out
    }
}

/// Computes canonical normalized bounding boxes (`0.0..=1.0`) for all active template slots on `slide`.
///
/// Shared between the GPUI interactive canvas and the 16:9 PDF exporter so dragging any template
/// block starts from its exact visual location and exports with 1:1 geometry fidelity.
pub fn default_slot_rects(slide: &SlideSpec) -> (SlideLayoutOverrides, Option<SlideRect>) {
    const MARGIN_X: f32 = 54.0;
    const CONTENT_W: f32 = CANONICAL_STAGE_W - MARGIN_X * 2.0; // 852.0
    const CALLOUT_H: f32 = 46.0;
    const CALLOUT_Y: f32 = CANONICAL_STAGE_H - 92.0; // 448.0

    let mut ov = SlideLayoutOverrides::default();
    let mut img_rect = None;

    let has_callout = slide
        .callout
        .as_deref()
        .is_some_and(|c| !c.trim().is_empty());
    let bottom_y: f32 = if has_callout { 436.0 } else { 484.0 };
    if has_callout && !matches!(slide.layout, SlideLayout::Title | SlideLayout::Section) {
        ov.callout = Some(SlideRect::from_canonical(
            MARGIN_X, CALLOUT_Y, CONTENT_W, CALLOUT_H,
        ));
    }

    let header_h: f32 = {
        let mut h: f32 = 58.0;
        if slide.kicker.as_deref().is_some_and(|k| !k.trim().is_empty()) {
            h += 18.0;
        }
        if slide.subtitle.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            h += 24.0;
        }
        h
    };
    let body_top = 40.0 + header_h + 12.0;
    let body_h = (bottom_y - body_top).max(110.0);

    match slide.layout {
        SlideLayout::Title => {
            let has_img = slide.image.is_some();
            let text_w = if has_img {
                CONTENT_W * 0.54
            } else {
                CONTENT_W * 0.88
            };
            ov.header = Some(SlideRect::from_canonical(MARGIN_X, 118.0, text_w, 290.0));
            if has_img {
                let ix = MARGIN_X + text_w + 26.0;
                let iw = CONTENT_W - text_w - 26.0;
                img_rect = Some(SlideRect::from_canonical(ix, 84.0, iw, 370.0));
            }
        }
        SlideLayout::Section => {
            ov.header = Some(SlideRect::from_canonical(MARGIN_X, 150.0, CONTENT_W, 210.0));
        }
        SlideLayout::Quote => {
            ov.header = Some(SlideRect::from_canonical(MARGIN_X, 40.0, CONTENT_W, header_h));
            ov.body = Some(SlideRect::from_canonical(
                MARGIN_X,
                body_top + 16.0,
                CONTENT_W,
                (bottom_y - (body_top + 16.0)).clamp(140.0, 250.0),
            ));
        }
        SlideLayout::Image => {
            ov.header = Some(SlideRect::from_canonical(MARGIN_X, 40.0, CONTENT_W, header_h));
            if !slide.bullets.is_empty() {
                let img_w = CONTENT_W * 0.58;
                let gap = 22.0;
                let text_x = MARGIN_X + img_w + gap;
                let text_w = CONTENT_W - img_w - gap;
                if slide.image.is_some() {
                    img_rect = Some(SlideRect::from_canonical(MARGIN_X, body_top, img_w, body_h));
                }
                ov.body = Some(SlideRect::from_canonical(text_x, body_top, text_w, body_h));
            } else if slide.image.is_some() {
                img_rect = Some(SlideRect::from_canonical(
                    MARGIN_X, body_top, CONTENT_W, body_h,
                ));
            }
        }
        SlideLayout::TwoColumn => {
            ov.header = Some(SlideRect::from_canonical(MARGIN_X, 40.0, CONTENT_W, header_h));
            let gap = 22.0;
            let col_w = (CONTENT_W - gap) / 2.0;
            let rx = MARGIN_X + col_w + gap;
            ov.body = Some(SlideRect::from_canonical(MARGIN_X, body_top, col_w, body_h));
            if slide.image.is_some() {
                img_rect = Some(SlideRect::from_canonical(rx, body_top, col_w, body_h));
            } else if !slide.charts.is_empty() || slide.table.is_some() {
                ov.visual = Some(SlideRect::from_canonical(rx, body_top, col_w, body_h));
            } else {
                ov.right = Some(SlideRect::from_canonical(rx, body_top, col_w, body_h));
            }
        }
        SlideLayout::Visual => {
            ov.header = Some(SlideRect::from_canonical(MARGIN_X, 40.0, CONTENT_W, header_h));
            let has_visual =
                !slide.kpis.is_empty() || !slide.charts.is_empty() || slide.table.is_some();
            if has_visual && slide.image.is_some() {
                let gap = 20.0;
                let half = (CONTENT_W - gap) / 2.0;
                ov.visual = Some(SlideRect::from_canonical(MARGIN_X, body_top, half, body_h));
                img_rect = Some(SlideRect::from_canonical(
                    MARGIN_X + half + gap,
                    body_top,
                    half,
                    body_h,
                ));
            } else if has_visual {
                ov.visual = Some(SlideRect::from_canonical(
                    MARGIN_X, body_top, CONTENT_W, body_h,
                ));
            } else if slide.image.is_some() {
                img_rect = Some(SlideRect::from_canonical(
                    MARGIN_X, body_top, CONTENT_W, body_h,
                ));
            } else if !slide.bullets.is_empty() {
                ov.body = Some(SlideRect::from_canonical(
                    MARGIN_X, body_top, CONTENT_W, body_h,
                ));
            }
        }
        SlideLayout::Bullets => {
            ov.header = Some(SlideRect::from_canonical(MARGIN_X, 40.0, CONTENT_W, header_h));
            let mut y = body_top;
            if !slide.kpis.is_empty() {
                ov.visual = Some(SlideRect::from_canonical(MARGIN_X, y, CONTENT_W, 82.0));
                y += 94.0;
            }
            let rem_h = (bottom_y - y).max(100.0);
            if slide.image.is_some() {
                let gap = 22.0;
                let left_w = CONTENT_W * 0.52;
                let right_w = CONTENT_W - left_w - gap;
                ov.body = Some(SlideRect::from_canonical(MARGIN_X, y, left_w, rem_h));
                img_rect = Some(SlideRect::from_canonical(
                    MARGIN_X + left_w + gap,
                    y,
                    right_w,
                    rem_h,
                ));
            } else {
                ov.body = Some(SlideRect::from_canonical(MARGIN_X, y, CONTENT_W, rem_h));
            }
        }
    }

    (ov, img_rect)
}

/// Complete structured slide deck persisted as `presentations/<slug>.deck.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresentationDeck {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub theme: DeckTheme,
    pub slides: Vec<SlideSpec>,
}

fn validate_relative_image_path(path_raw: &str, context_label: &str) -> anyhow::Result<()> {
    let trimmed = path_raw.trim();
    if trimmed.is_empty() {
        bail!("{context_label} requires a non-empty `path`.");
    }
    if trimmed.contains('\0') {
        bail!("{context_label} path contains an invalid NUL byte.");
    }
    let p = Path::new(trimmed);
    if p.components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_)
        )
    }) {
        bail!("{context_label} path '{path_raw}' must be a relative path inside the project workspace.");
    }
    Ok(())
}

fn validate_slide_rect(rect: SlideRect, context_label: &str) -> anyhow::Result<()> {
    if !rect.is_valid() {
        bail!("{context_label} has an invalid or out-of-bounds layout rect.");
    }
    Ok(())
}

/// Validates a deck and ensures it has a title, at least one slide, valid image paths, and valid
/// canvas coordinates.
pub fn validate_deck(deck: &PresentationDeck) -> anyhow::Result<()> {
    if deck.title.trim().is_empty() {
        bail!("Presentation deck requires a non-empty `title`.");
    }
    if deck.slides.is_empty() {
        bail!("Presentation deck requires at least one slide.");
    }
    if deck.slides.len() > 80 {
        bail!("Presentation deck exceeds the 80-slide safety limit.");
    }
    for (s_idx, slide) in deck.slides.iter().enumerate() {
        let slide_no = s_idx + 1;
        if let Some(img) = &slide.image {
            validate_relative_image_path(&img.path, &format!("Slide {slide_no} image"))?;
            if let Some(r) = img.rect {
                validate_slide_rect(r, &format!("Slide {slide_no} image"))?;
            }
        }
        if let Some(ov) = &slide.layout_overrides {
            for (name, r) in [
                ("header", ov.header),
                ("body", ov.body),
                ("right", ov.right),
                ("visual", ov.visual),
                ("callout", ov.callout),
            ] {
                if let Some(rect) = r {
                    validate_slide_rect(rect, &format!("Slide {slide_no} {name} override"))?;
                }
            }
        }
        if slide.elements.len() > MAX_SLIDE_CANVAS_ELEMENTS {
            bail!(
                "Slide {slide_no} exceeds the {MAX_SLIDE_CANVAS_ELEMENTS}-element canvas limit."
            );
        }
        for (e_idx, el) in slide.elements.iter().enumerate() {
            let label = format!("Slide {slide_no} canvas element {}", e_idx + 1);
            if el.id().trim().is_empty() {
                bail!("{label} requires a non-empty `id`.");
            }
            validate_slide_rect(el.rect(), &label)?;
            match el {
                SlideCanvasElement::Image { image, .. } => {
                    validate_relative_image_path(&image.path, &label)?;
                }
                SlideCanvasElement::Text { font_scale, .. } => {
                    if let Some(scale) = font_scale
                        && (!scale.is_finite() || !(0.5..=3.0).contains(scale))
                    {
                        bail!("{label} has invalid `font_scale` (expected 0.5..=3.0).");
                    }
                }
            }
        }
        for (c_idx, chart) in slide.charts.iter().enumerate() {
            for item in &chart.items {
                if !item.value.is_finite() {
                    bail!(
                        "Slide {slide_no} chart {} datum '{}' has non-finite value.",
                        c_idx + 1,
                        item.label
                    );
                }
            }
        }
    }
    Ok(())
}

/// Loads a `.deck.json` presentation file from disk.
pub fn load_deck(path: &Path) -> anyhow::Result<PresentationDeck> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading presentation deck {}", path.display()))?;
    let deck: PresentationDeck = serde_json::from_str(&raw)
        .with_context(|| format!("parsing presentation deck JSON {}", path.display()))?;
    validate_deck(&deck)?;
    Ok(deck)
}

/// Validates and atomically writes a `.deck.json` presentation file cleanly to disk.
pub fn save_deck(path: &Path, deck: &PresentationDeck) -> anyhow::Result<()> {
    validate_deck(deck)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let json = serde_json::to_string_pretty(deck)?;
    let seq = DECK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".deck-save-{}-{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, &json)
        .with_context(|| format!("writing temp presentation deck {}", tmp.display()))?;
    #[cfg(target_os = "windows")]
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err)
            .with_context(|| format!("finalizing presentation deck {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_deck_json_deserializes_with_full_backward_compatibility() {
        let legacy = r#"{
            "title": "Q4 Review",
            "theme": "slate",
            "slides": [
                {
                    "layout": "bullets",
                    "title": "Highlights",
                    "bullets": ["Revenue up 24%", "Churn down 1.2%"],
                    "image": { "path": "assets/chart.png", "fit": "contain" }
                }
            ]
        }"#;
        let deck: PresentationDeck = serde_json::from_str(legacy).unwrap();
        assert_eq!(deck.theme, DeckTheme::Slate);
        assert!(!deck.slides[0].has_custom_slot_layout());
        assert!(deck.slides[0].elements.is_empty());
        assert!(deck.slides[0].image.as_ref().unwrap().rect.is_none());
        validate_deck(&deck).unwrap();
    }

    #[test]
    fn all_themes_have_valid_style_specs_and_roundtrip_serde() {
        assert_eq!(DeckTheme::all().len(), 8);
        for &theme in DeckTheme::all() {
            let json = serde_json::to_string(&theme).unwrap();
            let back: DeckTheme = serde_json::from_str(&json).unwrap();
            assert_eq!(back, theme);
            assert!(!theme.label().is_empty());
            assert!(!theme.subtitle().is_empty());
            let spec = theme.style_spec();
            assert!(spec.card_radius >= 0.0);
        }
    }

    #[test]
    fn validate_deck_rejects_bad_rects_and_traversal_in_canvas_elements() {
        let mut deck = PresentationDeck {
            title: "Test".into(),
            subtitle: None,
            author: None,
            date: None,
            theme: DeckTheme::Editorial,
            slides: vec![SlideSpec {
                layout: SlideLayout::Bullets,
                title: "Slide 1".into(),
                elements: vec![SlideCanvasElement::Image {
                    id: "img-1".into(),
                    image: DeckImage {
                        path: "../secret.png".into(),
                        alt: None,
                        caption: None,
                        fit: DeckImageFit::Contain,
                        rect: None,
                    },
                    rect: SlideRect::new(0.1, 0.1, 0.3, 0.3),
                }],
                ..SlideSpec::default()
            }],
        };
        assert!(validate_deck(&deck).is_err());

        deck.slides[0].elements = vec![SlideCanvasElement::Text {
            id: "txt-1".into(),
            text: "Note".into(),
            role: CanvasTextRole::Body,
            align: CanvasTextAlign::Left,
            font_scale: Some(1.0),
            rect: SlideRect::new(0.1, 0.1, f32::NAN, 0.2),
        }];
        assert!(validate_deck(&deck).is_err());

        deck.slides[0].elements = vec![SlideCanvasElement::Text {
            id: "txt-1".into(),
            text: "Note".into(),
            role: CanvasTextRole::Body,
            align: CanvasTextAlign::Center,
            font_scale: Some(1.2),
            rect: SlideRect::new(0.2, 0.3, 0.4, 0.15),
        }];
        validate_deck(&deck).unwrap();
    }

    #[test]
    fn default_slot_rects_are_valid_for_every_layout() {
        for layout in [
            SlideLayout::Title,
            SlideLayout::Section,
            SlideLayout::Bullets,
            SlideLayout::TwoColumn,
            SlideLayout::Visual,
            SlideLayout::Quote,
            SlideLayout::Image,
        ] {
            let slide = SlideSpec {
                layout,
                kicker: Some("Kicker".into()),
                title: "Title".into(),
                subtitle: Some("Subtitle".into()),
                bullets: vec!["One".into(), "Two".into()],
                quote: Some("Quote".into()),
                callout: Some("Takeaway".into()),
                image: Some(DeckImage {
                    path: "assets/fig.png".into(),
                    alt: None,
                    caption: None,
                    fit: DeckImageFit::Contain,
                    rect: None,
                }),
                ..SlideSpec::default()
            };
            let (ov, img_rect) = default_slot_rects(&slide);
            for r in [ov.header, ov.body, ov.right, ov.visual, ov.callout, img_rect]
                .into_iter()
                .flatten()
            {
                assert!(r.is_valid(), "invalid rect {r:?} for layout {layout:?}");
            }
        }
    }
}
