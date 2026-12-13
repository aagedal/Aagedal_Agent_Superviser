//! Core types for page/slide/sheet-cited document reading.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Supported rich document & spreadsheet formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentKind {
    Pdf,
    Docx,
    Pptx,
    Spreadsheet,
    Csv,
}

impl DocumentKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pdf => "PDF",
            Self::Docx => "Word (DOCX)",
            Self::Pptx => "PowerPoint (PPTX)",
            Self::Spreadsheet => "Spreadsheet",
            Self::Csv => "CSV",
        }
    }

    pub fn unit_kind(self) -> UnitKind {
        match self {
            Self::Pdf => UnitKind::Page,
            Self::Docx => UnitKind::Page,
            Self::Pptx => UnitKind::Slide,
            Self::Spreadsheet => UnitKind::Sheet,
            Self::Csv => UnitKind::Section,
        }
    }
}

/// How individual navigable locations inside a document are numbered/cited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitKind {
    Page,
    Slide,
    Sheet,
    Section,
}

impl UnitKind {
    pub fn singular(self) -> &'static str {
        match self {
            Self::Page => "Page",
            Self::Slide => "Slide",
            Self::Sheet => "Sheet",
            Self::Section => "Section",
        }
    }

    pub fn plural(self) -> &'static str {
        match self {
            Self::Page => "pages",
            Self::Slide => "slides",
            Self::Sheet => "sheets",
            Self::Section => "sections",
        }
    }

    pub fn short_cite_prefix(self) -> &'static str {
        match self {
            Self::Page => "p.",
            Self::Slide => "slide",
            Self::Sheet => "sheet",
            Self::Section => "§",
        }
    }
}

/// Metadata describing one embedded image detected on a document page, slide, or worksheet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentImageRef {
    /// 1-based image index within this page, slide, or worksheet.
    pub index: usize,
    /// Filename or archive/XObject label (e.g. `"image1.png"`, `"Im0"`).
    pub name: String,
    /// Canonical MIME type (e.g. `"image/png"`, `"image/jpeg"`).
    pub mime_type: String,
    /// Pixel width when known.
    #[serde(default)]
    pub width: Option<u32>,
    /// Pixel height when known.
    #[serde(default)]
    pub height: Option<u32>,
    /// Encoded payload size in bytes when known.
    #[serde(default)]
    pub size_bytes: Option<usize>,
    /// Optional alt text, description, or shape name from the source document.
    #[serde(default)]
    pub alt: Option<String>,
}

/// Extracted embedded image payload from a document page, slide, or worksheet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedDocumentImage {
    /// 1-based page/slide/sheet index where this image appears.
    pub unit_index: usize,
    /// Human-readable unit label (e.g. `"Page 2"`, `"Slide 4"`).
    pub unit_label: String,
    /// Short citation (e.g. `"p. 2"`, `"slide 4"`).
    pub unit_short_cite: String,
    /// Metadata describing this image.
    pub info: DocumentImageRef,
    /// Raw encoded image bytes (PNG, JPEG, WebP, GIF, BMP, or TIFF).
    pub bytes: Vec<u8>,
}

/// One extracted page, slide, worksheet, or logical section inside a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentUnit {
    /// 1-based page/slide/sheet index.
    pub index: usize,
    /// Human-readable citation label (e.g. `"Page 4"`, `"Slide 7"`, `"Sheet: Revenue"`).
    pub label: String,
    /// Short citation suffix (e.g. `"p. 4"`, `"slide 7"`, `"sheet \"Revenue\""`).
    pub short_cite: String,
    /// Optional detected heading, slide title, or worksheet name.
    pub title: Option<String>,
    /// Extracted Markdown-friendly body text.
    pub text: String,
    /// Optional speaker notes (PPTX) or footnotes (DOCX).
    pub notes: Option<String>,
    pub char_count: usize,
    /// Embedded images detected on this page, slide, or worksheet.
    #[serde(default)]
    pub images: Vec<DocumentImageRef>,
}

/// Compact outline entry returned by `inspect_document` without pulling full text into context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentOutlineItem {
    pub index: usize,
    pub label: String,
    pub short_cite: String,
    pub title: String,
    pub preview: String,
    pub char_count: usize,
    #[serde(default)]
    pub image_count: usize,
}

/// High-level metadata + outline of a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentSummary {
    pub path: PathBuf,
    pub filename: String,
    pub kind: DocumentKind,
    pub unit_kind: UnitKind,
    pub unit_count: usize,
    pub title: Option<String>,
    pub total_chars: usize,
    #[serde(default)]
    pub total_images: usize,
    pub outline: Vec<DocumentOutlineItem>,
}

/// One full-text search hit with exact page/slide/sheet citation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentSearchHit {
    pub index: usize,
    pub label: String,
    pub short_cite: String,
    pub title: Option<String>,
    pub snippet: String,
    pub match_count: usize,
}

/// Result of reading a requested slice of pages/slides/sheets from a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentReadResult {
    pub summary: DocumentSummary,
    pub units: Vec<DocumentUnit>,
    pub truncated: bool,
}
