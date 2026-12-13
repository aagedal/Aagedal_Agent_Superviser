//! Structured presentation deck model shared between:
//! - the agent's `create_presentation` tool,
//! - saved `presentations/<slug>.deck.json` files in a workspace,
//! - the native GPUI full-screen Presentation Mode (reusing Metal charts, KPIs, and tables),
//! - and the pure-Rust 16:9 vector PDF exporter.

use std::path::Path;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

/// Visual theme for both the GPUI presenter and the 16:9 PDF export.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeckTheme {
    #[default]
    Dark,
    Light,
    Slate,
    Forest,
}

impl DeckTheme {
    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::Slate => "Slate",
            Self::Forest => "Forest",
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckImage {
    /// Relative path to an image file inside the project workspace (e.g. `"assets/diagram.png"`
    /// or `"presentations/assets/fig1.jpg"`).
    pub path: String,
    #[serde(default)]
    pub alt: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub fit: DeckImageFit,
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

/// Validates a deck and ensures it has a title and at least one slide.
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
        if let Some(img) = &slide.image {
            let trimmed = img.path.trim();
            if trimmed.is_empty() {
                bail!("Slide {} image requires a non-empty `path`.", s_idx + 1);
            }
            if trimmed.contains('\0') {
                bail!("Slide {} image path contains an invalid NUL byte.", s_idx + 1);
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
                bail!(
                    "Slide {} image path '{}' must be a relative path inside the project workspace.",
                    s_idx + 1,
                    img.path
                );
            }
        }
        for (c_idx, chart) in slide.charts.iter().enumerate() {
            for item in &chart.items {
                if !item.value.is_finite() {
                    bail!(
                        "Slide {} chart {} datum '{}' has non-finite value.",
                        s_idx + 1,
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

/// Validates and writes a `.deck.json` presentation file cleanly to disk.
pub fn save_deck(path: &Path, deck: &PresentationDeck) -> anyhow::Result<()> {
    validate_deck(deck)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(deck)?;
    std::fs::write(path, json)
        .with_context(|| format!("writing presentation deck {}", path.display()))?;
    Ok(())
}
