//! Pure-Rust document reading (PDF, DOCX, PPTX, XLSX/ODS, CSV with exact page/slide/sheet
//! citations), structured presentation decks, 16:9 vector PDF export, and DOCX export.

pub mod deck;
pub mod docx_export;
pub mod pdf_export;
pub mod reader;
pub mod types;

pub use deck::{
    DeckChart, DeckChartKind, DeckDatum, DeckKpi, DeckTable, DeckTableCell, DeckTheme,
    PresentationDeck, SlideLayout, SlideSpec, load_deck, save_deck, validate_deck,
};
pub use docx_export::export_markdown_to_docx;
pub use pdf_export::export_deck_to_pdf;
pub use reader::{
    SUPPORTED_DOCUMENT_EXTENSIONS, detect_document_kind, inspect_document,
    is_supported_document_file, read_document, search_document,
};
pub use types::{
    DocumentKind, DocumentOutlineItem, DocumentReadResult, DocumentSearchHit, DocumentSummary,
    DocumentUnit, UnitKind,
};
