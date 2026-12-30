//! Pure-Rust document reading (PDF, DOCX, PPTX, XLSX/ODS, CSV with exact page/slide/sheet
//! citations and embedded image extraction), image metadata inspection (technical, EXIF, IPTC,
//! XMP), structured presentation decks, 16:9 vector PDF export, DOCX export, and sanitized HTML
//! previews of office documents.

pub mod deck;
pub mod docx_export;
pub mod image_meta;
pub mod pdf_export;
pub mod preview;
pub mod reader;
mod sheet_open;
pub mod types;

pub use deck::{
    CANONICAL_STAGE_H, CANONICAL_STAGE_W, CanvasTextAlign, CanvasTextRole, DeckAccentMotif,
    DeckBulletMotif, DeckChart, DeckChartKind, DeckDatum, DeckFontRole, DeckHeaderDivider,
    DeckImage, DeckImageFit, DeckKpi, DeckStyleSpec, DeckTable, DeckTableCell, DeckTheme,
    MAX_SLIDE_CANVAS_ELEMENTS, PresentationDeck, STAGE_SAFE_BOTTOM, SlideCanvasElement,
    SlideLayout, SlideLayoutOverrides, SlideRect, SlideSlot, SlideSpec, default_slot_rects,
    load_deck, save_deck, validate_deck,
};
pub use docx_export::export_markdown_to_docx;
pub use image_meta::{
    ImageMetadata, ImageTechnicalMetadata, SUPPORTED_IMAGE_EXTENSIONS, decode_image_to_dynamic,
    detect_image_mime, format_image_metadata, inspect_image_bytes, inspect_image_file,
    is_supported_image_file, transcode_image_to_png,
};
pub use pdf_export::{export_deck_to_pdf, export_deck_to_pdf_with_base};
pub use preview::{
    DocumentPreview, PREVIEW_PAGE_CSP, PREVIEWABLE_DOCUMENT_EXTENSIONS, PreviewFormat,
    is_previewable_document, preview_page_html, render_document_preview,
    render_document_preview_cached,
};
pub use reader::{
    SUPPORTED_DOCUMENT_EXTENSIONS, detect_document_kind, extract_document_image, inspect_document,
    is_supported_document_file, read_document, search_document,
};
pub use types::{
    DocumentImageRef, DocumentKind, DocumentOutlineItem, DocumentReadResult, DocumentSearchHit,
    DocumentSummary, DocumentUnit, ExtractedDocumentImage, UnitKind,
};
