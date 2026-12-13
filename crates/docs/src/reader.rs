//! Pure-Rust document reader supporting PDF, Word (`.docx`), PowerPoint (`.pptx`),
//! Excel/OpenDocument spreadsheets (`.xlsx`, `.xls`, `.xlsb`, `.ods`), and `.csv`/`.tsv`,
//! preserving exact 1-based page, slide, and worksheet numbers for verifiable citations.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, bail};
use calamine::{Data, Reader, open_workbook_auto};
use quick_xml::Reader as XmlReader;
use quick_xml::events::Event;

use crate::types::{
    DocumentKind, DocumentOutlineItem, DocumentReadResult, DocumentSearchHit, DocumentSummary,
    DocumentUnit,
};

/// File extensions handled by `superviser-docs`.
pub const SUPPORTED_DOCUMENT_EXTENSIONS: &[&str] = &[
    "pdf", "docx", "pptx", "xlsx", "xls", "xlsb", "ods", "csv", "tsv",
];

/// Returns `true` if `path` has a supported rich-document or spreadsheet extension.
pub fn is_supported_document_file(path: &Path) -> bool {
    detect_document_kind(path).is_some()
}

/// Detects the document format from the file extension.
pub fn detect_document_kind(path: &Path) -> Option<DocumentKind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => Some(DocumentKind::Pdf),
        "docx" => Some(DocumentKind::Docx),
        "pptx" => Some(DocumentKind::Pptx),
        "xlsx" | "xls" | "xlsb" | "ods" => Some(DocumentKind::Spreadsheet),
        "csv" | "tsv" => Some(DocumentKind::Csv),
        _ => None,
    }
}

/// Inspects a document and returns its metadata and per-page/slide/sheet outline (lightweight,
/// safe to call on huge documents before deciding which pages to read).
pub fn inspect_document(path: &Path) -> anyhow::Result<DocumentSummary> {
    let (kind, units) = extract_all_units(path)?;
    Ok(build_summary(path, kind, &units))
}

/// Reads specific pages, slides, or sheets from a document.
///
/// `selector` accepts:
/// - `None` or `"all"` → reads from page/slide/sheet 1 up to `max_chars`
/// - `"1-5"` or `"2,4,8-10"` → 1-based page/slide/sheet numbers or ranges
/// - A worksheet name (e.g. `"Revenue"`) for spreadsheets
pub fn read_document(
    path: &Path,
    selector: Option<&str>,
    max_chars: usize,
) -> anyhow::Result<DocumentReadResult> {
    let (kind, all_units) = extract_all_units(path)?;
    let summary = build_summary(path, kind, &all_units);
    let max_chars = max_chars.clamp(1_000, 120_000);

    let max_index = all_units.iter().map(|u| u.index).max().unwrap_or(0);
    let selected: Vec<DocumentUnit> = match selector.map(str::trim).filter(|s| !s.is_empty()) {
        None => all_units,
        Some(sel) if sel.eq_ignore_ascii_case("all") => all_units,
        Some(sel) => match parse_page_selector(sel, max_index) {
            PageSelector::Indices(indices) => all_units
                .into_iter()
                .filter(|u| indices.contains(&u.index))
                .collect(),
            PageSelector::OutOfRange => {
                bail!(
                    "Selector '{sel}' is out of range for {} (available {}: 1..={}).",
                    summary.filename,
                    kind.unit_kind().plural(),
                    max_index
                );
            }
            PageSelector::NotNumeric => {
                // Match by worksheet / slide title (case-insensitive substring).
                let needle = sel.to_lowercase();
                let matched: Vec<DocumentUnit> = all_units
                    .into_iter()
                    .filter(|u| {
                        u.title
                            .as_deref()
                            .is_some_and(|t| t.to_lowercase().contains(&needle))
                            || u.label.to_lowercase().contains(&needle)
                    })
                    .collect();
                if matched.is_empty() {
                    bail!(
                        "Selector '{sel}' matched no {} in {}. Available count: {}.",
                        kind.unit_kind().plural(),
                        summary.filename,
                        summary.unit_count
                    );
                }
                matched
            }
        },
    };

    let mut out_units = Vec::new();
    let mut used = 0usize;
    let mut truncated = false;
    for mut unit in selected {
        if used >= max_chars {
            truncated = true;
            break;
        }
        let remaining = max_chars - used;
        let text_chars = unit.text.chars().count();
        let notes_chars = unit.notes.as_ref().map(|n| n.chars().count()).unwrap_or(0);
        if text_chars + notes_chars > remaining {
            let notes_budget = notes_chars.min(400).min(remaining / 3);
            if let Some(notes) = unit.notes.take()
                && notes_budget > 0
            {
                unit.notes = Some(truncate_str_chars(&notes, notes_budget));
            }
            let kept_notes_chars = unit.notes.as_ref().map(|n| n.chars().count()).unwrap_or(0);
            unit.text = truncate_str_chars(&unit.text, remaining.saturating_sub(kept_notes_chars));
            unit.char_count = unit.text.chars().count();
            out_units.push(unit);
            truncated = true;
            break;
        }
        used += text_chars + notes_chars;
        out_units.push(unit);
    }

    Ok(DocumentReadResult {
        summary,
        units: out_units,
        truncated,
    })
}

/// Searches every page, slide, or sheet of a document for `query` (case-insensitive) and returns
/// contextual snippets with exact 1-based page/slide/sheet numbers.
pub fn search_document(
    path: &Path,
    query: &str,
    max_hits: usize,
) -> anyhow::Result<(DocumentSummary, Vec<DocumentSearchHit>)> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        bail!("Search query must be non-empty.");
    }
    let (kind, units) = extract_all_units(path)?;
    let summary = build_summary(path, kind, &units);
    let needle = trimmed.to_lowercase();
    let limit = max_hits.clamp(1, 50);

    let mut hits = Vec::new();
    for unit in &units {
        let mut combined = unit.text.clone();
        if let Some(notes) = &unit.notes
            && !notes.is_empty()
        {
            combined.push_str("\n[Notes] ");
            combined.push_str(notes);
        }
        let lower = combined.to_lowercase();
        let match_count = lower.matches(&needle).count();
        if match_count == 0 {
            continue;
        }
        let snippet = extract_snippet(&combined, &needle, 220);
        hits.push(DocumentSearchHit {
            index: unit.index,
            label: unit.label.clone(),
            short_cite: unit.short_cite.clone(),
            title: unit.title.clone(),
            snippet,
            match_count,
        });
    }

    hits.sort_by(|a, b| {
        b.match_count
            .cmp(&a.match_count)
            .then_with(|| a.index.cmp(&b.index))
    });
    hits.truncate(limit);
    Ok((summary, hits))
}

fn extract_all_units(path: &Path) -> anyhow::Result<(DocumentKind, Vec<DocumentUnit>)> {
    if !path.is_file() {
        bail!("Document file not found: {}", path.display());
    }
    let kind = detect_document_kind(path).ok_or_else(|| {
        anyhow::anyhow!(
            "Unsupported document format: {} (supported: {})",
            path.display(),
            SUPPORTED_DOCUMENT_EXTENSIONS.join(", ")
        )
    })?;
    let units = match kind {
        DocumentKind::Pdf => extract_pdf_pages(path)?,
        DocumentKind::Docx => extract_docx_pages(path)?,
        DocumentKind::Pptx => extract_pptx_slides(path)?,
        DocumentKind::Spreadsheet => extract_spreadsheet_sheets(path)?,
        DocumentKind::Csv => extract_csv_sections(path)?,
    };
    Ok((kind, units))
}

fn build_summary(path: &Path, kind: DocumentKind, units: &[DocumentUnit]) -> DocumentSummary {
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("document")
        .to_string();
    let total_chars: usize = units.iter().map(|u| u.char_count).sum();
    let title = units
        .first()
        .and_then(|u| u.title.clone())
        .or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string)
        });
    let outline = units
        .iter()
        .map(|u| {
            let preview_src = u
                .text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .take(2)
                .collect::<Vec<_>>()
                .join(" ");
            DocumentOutlineItem {
                index: u.index,
                label: u.label.clone(),
                short_cite: u.short_cite.clone(),
                title: u.title.clone().unwrap_or_else(|| u.label.clone()),
                preview: truncate_str_chars(&preview_src, 140),
                char_count: u.char_count,
            }
        })
        .collect();

    DocumentSummary {
        path: path.to_path_buf(),
        filename,
        kind,
        unit_kind: kind.unit_kind(),
        unit_count: units.len(),
        title,
        total_chars,
        outline,
    }
}

// ---------------------------------------------------------------------------
// PDF extraction (exact 1-based page numbers via `pdf-extract`)
// ---------------------------------------------------------------------------

fn extract_pdf_pages(path: &Path) -> anyhow::Result<Vec<DocumentUnit>> {
    let pages = pdf_extract::extract_text_by_pages(path)
        .with_context(|| format!("extracting text from PDF {}", path.display()))?;

    let mut units = Vec::with_capacity(pages.len());
    for (idx, raw_page) in pages.into_iter().enumerate() {
        let page_num = idx + 1;
        let cleaned = normalize_extracted_text(&raw_page);
        let text = if cleaned.is_empty() {
            "[No embedded text detected on this page — page may be a scanned image.]".to_string()
        } else {
            cleaned
        };
        let title = first_meaningful_line(&text);
        let char_count = text.chars().count();
        units.push(DocumentUnit {
            index: page_num,
            label: format!("Page {page_num}"),
            short_cite: format!("p. {page_num}"),
            title,
            text,
            notes: None,
            char_count,
        });
    }
    Ok(units)
}

// ---------------------------------------------------------------------------
// DOCX extraction (`zip` + `quick-xml`, preserving page breaks & tables)
// ---------------------------------------------------------------------------

fn extract_docx_pages(path: &Path) -> anyhow::Result<Vec<DocumentUnit>> {
    let file =
        File::open(path).with_context(|| format!("opening DOCX file {}", path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .with_context(|| format!("reading DOCX zip archive {}", path.display()))?;

    let doc_xml = read_zip_entry_string(&mut archive, "word/document.xml")?
        .ok_or_else(|| anyhow::anyhow!("DOCX archive is missing word/document.xml"))?;
    let footnotes = match read_zip_entry_string(&mut archive, "word/footnotes.xml")? {
        Some(xml) => extract_docx_footnotes(&xml)?,
        None => Vec::new(),
    };

    let raw_pages = parse_docx_document_xml(&doc_xml)?;
    let mut units = Vec::with_capacity(raw_pages.len().max(1));
    let total = raw_pages.len();
    for (idx, body) in raw_pages.into_iter().enumerate() {
        let page_num = idx + 1;
        let text = normalize_extracted_text(&body);
        let title = first_meaningful_line(&text);
        let notes = if page_num == total && !footnotes.is_empty() {
            Some(footnotes.join("\n"))
        } else {
            None
        };
        let char_count = text.chars().count();
        units.push(DocumentUnit {
            index: page_num,
            label: format!("Page {page_num}"),
            short_cite: format!("p. {page_num}"),
            title,
            text,
            notes,
            char_count,
        });
    }
    if units.is_empty() {
        units.push(DocumentUnit {
            index: 1,
            label: "Page 1".to_string(),
            short_cite: "p. 1".to_string(),
            title: None,
            text: String::new(),
            notes: None,
            char_count: 0,
        });
    }
    Ok(units)
}

fn parse_docx_document_xml(xml: &str) -> anyhow::Result<Vec<String>> {
    let mut reader = XmlReader::from_str(xml);
    let mut buf = Vec::new();
    let mut pages: Vec<String> = vec![String::new()];

    let mut in_text = false;
    let mut table_depth = 0usize;
    let mut cell_depth = 0usize;
    let mut para_depth = 0usize;
    let mut para_stack: Vec<(String, Option<String>)> = Vec::new();
    let mut cur_para = String::new();
    let mut cur_style: Option<String> = None;
    let mut cur_row: Vec<String> = Vec::new();
    let mut cur_cell = String::new();

    loop {
        let in_cell = cell_depth > 0;
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = local_xml_name(e.name().as_ref());
                match name.as_str() {
                    "t" => in_text = true,
                    "tbl" => {
                        table_depth += 1;
                    }
                    "tr" if table_depth == 1 => {
                        cur_row.clear();
                    }
                    "tc" if table_depth > 0 => {
                        cell_depth += 1;
                        if cell_depth == 1 {
                            cur_cell.clear();
                        } else if !cur_cell.is_empty() && !cur_cell.ends_with(' ') {
                            cur_cell.push(' ');
                        }
                    }
                    "p" => {
                        if para_depth > 0 {
                            para_stack.push((std::mem::take(&mut cur_para), cur_style.take()));
                        } else {
                            cur_para.clear();
                            cur_style = None;
                        }
                        para_depth += 1;
                    }
                    "pStyle" => {
                        for attr in e.attributes().flatten() {
                            if local_xml_name(attr.key.as_ref()) == "val"
                                && let Ok(v) = std::str::from_utf8(&attr.value)
                            {
                                cur_style = Some(v.to_string());
                            }
                        }
                    }
                    "br" => {
                        let is_page = e.attributes().flatten().any(|a| {
                            local_xml_name(a.key.as_ref()) == "type"
                                && std::str::from_utf8(&a.value)
                                    .map(|v| v.eq_ignore_ascii_case("page"))
                                    .unwrap_or(false)
                        });
                        if is_page {
                            if !cur_para.trim().is_empty() {
                                push_docx_paragraph(pages.last_mut().unwrap(), &cur_para, cur_style.as_deref());
                                cur_para.clear();
                            }
                            pages.push(String::new());
                        } else if in_cell {
                            cur_cell.push(' ');
                        } else {
                            cur_para.push('\n');
                        }
                    }
                    "lastRenderedPageBreak" => {
                        if !cur_para.trim().is_empty() {
                            push_docx_paragraph(pages.last_mut().unwrap(), &cur_para, cur_style.as_deref());
                            cur_para.clear();
                        }
                        if !pages.last().unwrap().trim().is_empty() {
                            pages.push(String::new());
                        }
                    }
                    "tab" => {
                        if in_cell {
                            cur_cell.push(' ');
                        } else {
                            cur_para.push('\t');
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let name = local_xml_name(e.name().as_ref());
                match name.as_str() {
                    "pStyle" => {
                        for attr in e.attributes().flatten() {
                            if local_xml_name(attr.key.as_ref()) == "val"
                                && let Ok(v) = std::str::from_utf8(&attr.value)
                            {
                                cur_style = Some(v.to_string());
                            }
                        }
                    }
                    "br" => {
                        let is_page = e.attributes().flatten().any(|a| {
                            local_xml_name(a.key.as_ref()) == "type"
                                && std::str::from_utf8(&a.value)
                                    .map(|v| v.eq_ignore_ascii_case("page"))
                                    .unwrap_or(false)
                        });
                        if is_page {
                            if !cur_para.trim().is_empty() {
                                push_docx_paragraph(pages.last_mut().unwrap(), &cur_para, cur_style.as_deref());
                                cur_para.clear();
                            }
                            pages.push(String::new());
                        } else if in_cell {
                            cur_cell.push(' ');
                        } else {
                            cur_para.push('\n');
                        }
                    }
                    "lastRenderedPageBreak" => {
                        if !cur_para.trim().is_empty() {
                            push_docx_paragraph(pages.last_mut().unwrap(), &cur_para, cur_style.as_deref());
                            cur_para.clear();
                        }
                        if !pages.last().unwrap().trim().is_empty() {
                            pages.push(String::new());
                        }
                    }
                    "tab" => {
                        if in_cell {
                            cur_cell.push(' ');
                        } else {
                            cur_para.push(' ');
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) if in_text => {
                if let Ok(t) = e.decode() {
                    if in_cell {
                        cur_cell.push_str(&t);
                    } else {
                        cur_para.push_str(&t);
                    }
                }
            }
            Ok(Event::GeneralRef(e)) if in_text => {
                let target = if in_cell { &mut cur_cell } else { &mut cur_para };
                append_xml_general_ref(&e, target);
            }
            Ok(Event::CData(e)) if in_text => {
                if let Ok(t) = std::str::from_utf8(e.as_ref()) {
                    if in_cell {
                        cur_cell.push_str(t);
                    } else {
                        cur_para.push_str(t);
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = local_xml_name(e.name().as_ref());
                match name.as_str() {
                    "t" => in_text = false,
                    "p" => {
                        if in_cell {
                            if !cur_cell.is_empty() && !cur_cell.ends_with(' ') {
                                cur_cell.push(' ');
                            }
                        } else if !cur_para.trim().is_empty() {
                            push_docx_paragraph(pages.last_mut().unwrap(), &cur_para, cur_style.as_deref());
                        }
                        para_depth = para_depth.saturating_sub(1);
                        if let Some((prev_para, prev_style)) = para_stack.pop() {
                            cur_para = prev_para;
                            cur_style = prev_style;
                        } else {
                            cur_para.clear();
                            cur_style = None;
                        }
                    }
                    "tc" if cell_depth > 0 => {
                        cell_depth -= 1;
                        if cell_depth == 0 {
                            let cleaned = cur_cell
                                .trim()
                                .replace(['\r', '\n'], " ")
                                .replace('|', "\\|");
                            cur_row.push(cleaned);
                            cur_cell.clear();
                        } else if !cur_cell.is_empty() && !cur_cell.ends_with(' ') {
                            cur_cell.push(' ');
                        }
                    }
                    "tr" if table_depth == 1 => {
                        if !cur_row.is_empty() {
                            let page = pages.last_mut().unwrap();
                            page.push_str("| ");
                            page.push_str(&cur_row.join(" | "));
                            page.push_str(" |\n");
                        }
                        cur_row.clear();
                    }
                    "tbl" if table_depth > 0 => {
                        table_depth -= 1;
                        if table_depth == 0 {
                            pages.last_mut().unwrap().push('\n');
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => bail!("malformed DOCX XML: {e}"),
            _ => {}
        }
        buf.clear();
    }

    // Remove trailing empty page if a trailing page break occurred.
    while pages.len() > 1 && pages.last().is_some_and(|p| p.trim().is_empty()) {
        pages.pop();
    }
    Ok(pages)
}

fn push_docx_paragraph(out: &mut String, text: &str, style: Option<&str>) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Some(st) = style {
        let lower = st.to_ascii_lowercase();
        if lower == "title" || lower == "heading1" || lower == "heading 1" {
            out.push_str("# ");
        } else if lower == "heading2" || lower == "heading 2" {
            out.push_str("## ");
        } else if lower == "heading3" || lower == "heading 3" {
            out.push_str("### ");
        }
    }
    out.push_str(trimmed);
    out.push_str("\n\n");
}

fn extract_docx_footnotes(xml: &str) -> anyhow::Result<Vec<String>> {
    let mut reader = XmlReader::from_str(xml);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    let mut in_fn = false;
    let mut in_t = false;
    let mut cur = String::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = local_xml_name(e.name().as_ref());
                if name == "footnote" {
                    let is_separator = e.attributes().flatten().any(|a| {
                        local_xml_name(a.key.as_ref()) == "type"
                            && std::str::from_utf8(&a.value)
                                .map(|v| v == "separator" || v == "continuationSeparator")
                                .unwrap_or(false)
                    });
                    if !is_separator {
                        in_fn = true;
                        cur.clear();
                    }
                } else if name == "t" && in_fn {
                    in_t = true;
                }
            }
            Ok(Event::Text(e)) if in_fn && in_t => {
                if let Ok(t) = e.decode() {
                    cur.push_str(&t);
                }
            }
            Ok(Event::GeneralRef(e)) if in_fn && in_t => {
                append_xml_general_ref(&e, &mut cur);
            }
            Ok(Event::CData(e)) if in_fn && in_t => {
                if let Ok(t) = std::str::from_utf8(e.as_ref()) {
                    cur.push_str(t);
                }
            }
            Ok(Event::End(e)) => {
                let name = local_xml_name(e.name().as_ref());
                if name == "t" {
                    in_t = false;
                } else if name == "footnote" && in_fn {
                    in_fn = false;
                    let cleaned = cur.trim().to_string();
                    if !cleaned.is_empty() {
                        out.push(cleaned);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => bail!("malformed DOCX footnotes XML: {e}"),
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// PPTX extraction (`zip` + `quick-xml`, exact 1-based slide numbers + notes)
// ---------------------------------------------------------------------------

fn extract_pptx_slides(path: &Path) -> anyhow::Result<Vec<DocumentUnit>> {
    let file =
        File::open(path).with_context(|| format!("opening PPTX file {}", path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .with_context(|| format!("reading PPTX zip archive {}", path.display()))?;

    let mut total_bytes = 0usize;
    let slide_plan = resolve_pptx_slide_plan(&mut archive, &mut total_bytes)?;

    let mut units = Vec::with_capacity(slide_plan.len());
    for (idx, (entry_name, notes_name)) in slide_plan.into_iter().enumerate() {
        let slide_num = idx + 1;
        let xml = read_zip_entry_string(&mut archive, &entry_name)?.unwrap_or_default();
        total_bytes = total_bytes.saturating_add(xml.len());
        if total_bytes > MAX_ARCHIVE_TOTAL_BYTES {
            bail!(
                "PPTX archive decompressed XML exceeded safety limit ({} MiB)",
                MAX_ARCHIVE_TOTAL_BYTES / (1024 * 1024)
            );
        }
        let paragraphs = extract_drawingml_paragraphs(&xml)?;
        let title = paragraphs.first().cloned();
        let text = normalize_extracted_text(&paragraphs.join("\n"));

        let notes = match notes_name {
            Some(ref npath) => match read_zip_entry_string(&mut archive, npath)? {
                Some(nxml) => {
                    total_bytes = total_bytes.saturating_add(nxml.len());
                    if total_bytes > MAX_ARCHIVE_TOTAL_BYTES {
                        bail!(
                            "PPTX archive decompressed XML exceeded safety limit ({} MiB)",
                            MAX_ARCHIVE_TOTAL_BYTES / (1024 * 1024)
                        );
                    }
                    let joined = extract_drawingml_paragraphs(&nxml)?.join("\n");
                    let cleaned = normalize_extracted_text(&joined);
                    (!cleaned.is_empty()).then_some(cleaned)
                }
                None => None,
            },
            None => None,
        };

        let char_count = text.chars().count();
        units.push(DocumentUnit {
            index: slide_num,
            label: format!("Slide {slide_num}"),
            short_cite: format!("slide {slide_num}"),
            title,
            text,
            notes,
            char_count,
        });
    }
    Ok(units)
}

/// Resolves PPTX slides in presentation order (`ppt/presentation.xml` +
/// `ppt/_rels/presentation.xml.rels`) and pairs each slide with its linked speaker notes part
/// (`ppt/slides/_rels/<slide>.rels`), falling back to numeric filename order only when OOXML
/// relationship files are absent.
fn resolve_pptx_slide_plan(
    archive: &mut zip::ZipArchive<File>,
    total_bytes: &mut usize,
) -> anyhow::Result<Vec<(String, Option<String>)>> {
    let mut ordered_slides: Vec<String> = Vec::new();
    let pres_xml = read_zip_entry_string(archive, "ppt/presentation.xml")?;
    if let Some(ref xml) = pres_xml {
        *total_bytes = total_bytes.saturating_add(xml.len());
        if *total_bytes > MAX_ARCHIVE_TOTAL_BYTES {
            bail!(
                "PPTX archive decompressed XML exceeded safety limit ({} MiB)",
                MAX_ARCHIVE_TOTAL_BYTES / (1024 * 1024)
            );
        }
    }
    let pres_rels_xml = read_zip_entry_string(archive, "ppt/_rels/presentation.xml.rels")?;
    if let Some(ref xml) = pres_rels_xml {
        *total_bytes = total_bytes.saturating_add(xml.len());
        if *total_bytes > MAX_ARCHIVE_TOTAL_BYTES {
            bail!(
                "PPTX archive decompressed XML exceeded safety limit ({} MiB)",
                MAX_ARCHIVE_TOTAL_BYTES / (1024 * 1024)
            );
        }
    }
    if let (Some(pres_xml), Some(pres_rels_xml)) = (pres_xml, pres_rels_xml) {
        let rels = parse_ooxml_rels(&pres_rels_xml);
        let rids = parse_pptx_slide_rids(&pres_xml);
        for rid in rids {
            if let Some((_, _, target)) = rels.iter().find(|(id, _, _)| id == &rid) {
                let resolved = resolve_ooxml_target("ppt/presentation.xml", target);
                if archive.by_name(&resolved).is_ok() && !ordered_slides.contains(&resolved) {
                    ordered_slides.push(resolved);
                }
            }
        }
    }

    if ordered_slides.is_empty() {
        let mut fallback: Vec<(usize, String)> = Vec::new();
        for i in 0..archive.len() {
            let Ok(entry) = archive.by_index(i) else {
                continue;
            };
            let Ok(name) = entry.name() else {
                continue;
            };
            let name = name.to_string();
            if let Some(rest) = name.strip_prefix("ppt/slides/slide")
                && let Some(num_str) = rest.strip_suffix(".xml")
                && let Ok(num) = num_str.parse::<usize>()
            {
                fallback.push((num, name));
            }
        }
        fallback.sort_by_key(|(num, _)| *num);
        ordered_slides = fallback.into_iter().map(|(_, name)| name).collect();
    }

    let mut plan = Vec::with_capacity(ordered_slides.len());
    for slide_path in ordered_slides {
        let rels_path = ooxml_rels_path_for(&slide_path);
        let notes_path = match read_zip_entry_string(archive, &rels_path)? {
            Some(rels_xml) => {
                *total_bytes = total_bytes.saturating_add(rels_xml.len());
                if *total_bytes > MAX_ARCHIVE_TOTAL_BYTES {
                    bail!(
                        "PPTX archive decompressed XML exceeded safety limit ({} MiB)",
                        MAX_ARCHIVE_TOTAL_BYTES / (1024 * 1024)
                    );
                }
                parse_ooxml_rels(&rels_xml)
                    .into_iter()
                    .find(|(_, rel_type, _)| rel_type.ends_with("/notesSlide"))
                    .map(|(_, _, target)| resolve_ooxml_target(&slide_path, &target))
            }
            None => slide_path
                .strip_prefix("ppt/slides/slide")
                .and_then(|rest| rest.strip_suffix(".xml"))
                .and_then(|num| num.parse::<usize>().ok())
                .map(|num| format!("ppt/notesSlides/notesSlide{num}.xml")),
        };
        plan.push((slide_path, notes_path));
    }
    Ok(plan)
}

fn ooxml_rels_path_for(part_path: &str) -> String {
    match part_path.rsplit_once('/') {
        Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
        None => format!("_rels/{part_path}.rels"),
    }
}

fn resolve_ooxml_target(base_part: &str, target: &str) -> String {
    let normalized = target.replace('\\', "/");
    let combined = if let Some(abs) = normalized.strip_prefix('/') {
        abs.to_string()
    } else if let Some((dir, _)) = base_part.rsplit_once('/') {
        format!("{dir}/{normalized}")
    } else {
        normalized
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in combined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn parse_ooxml_rels(xml: &str) -> Vec<(String, String, String)> {
    let mut reader = XmlReader::from_str(xml);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e))
                if local_xml_name(e.name().as_ref()) == "Relationship" =>
            {
                let mut id = None;
                let mut rel_type = None;
                let mut target = None;
                let mut external = false;
                for attr in e.attributes().flatten() {
                    let Ok(val) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0) else {
                        continue;
                    };
                    match local_xml_name(attr.key.as_ref()).as_str() {
                        "Id" => id = Some(val.into_owned()),
                        "Type" => rel_type = Some(val.into_owned()),
                        "Target" => target = Some(val.into_owned()),
                        "TargetMode" if val.eq_ignore_ascii_case("External") => external = true,
                        _ => {}
                    }
                }
                if !external
                    && let (Some(id), Some(rel_type), Some(target)) = (id, rel_type, target)
                {
                    out.push((id, rel_type, target));
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn parse_pptx_slide_rids(xml: &str) -> Vec<String> {
    let mut reader = XmlReader::from_str(xml);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    let mut in_sld_id_lst = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let name = local_xml_name(e.name().as_ref());
                if name == "sldIdLst" {
                    in_sld_id_lst = true;
                } else if in_sld_id_lst && name == "sldId" {
                    for attr in e.attributes().flatten() {
                        if local_xml_name(attr.key.as_ref()) == "id"
                            && attr.key.as_ref() != b"id"
                            && let Ok(val) = std::str::from_utf8(&attr.value)
                        {
                            out.push(val.to_string());
                        }
                    }
                }
            }
            Ok(Event::Empty(ref e)) => {
                if in_sld_id_lst && local_xml_name(e.name().as_ref()) == "sldId" {
                    for attr in e.attributes().flatten() {
                        if local_xml_name(attr.key.as_ref()) == "id"
                            && attr.key.as_ref() != b"id"
                            && let Ok(val) = std::str::from_utf8(&attr.value)
                        {
                            out.push(val.to_string());
                        }
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                if local_xml_name(e.name().as_ref()) == "sldIdLst" {
                    in_sld_id_lst = false;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn extract_drawingml_paragraphs(xml: &str) -> anyhow::Result<Vec<String>> {
    let mut reader = XmlReader::from_str(xml);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    let mut in_p = false;
    let mut in_t = false;
    let mut cur = String::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = local_xml_name(e.name().as_ref());
                if name == "p" {
                    in_p = true;
                    cur.clear();
                } else if name == "t" && in_p {
                    in_t = true;
                } else if name == "br" && in_p {
                    cur.push('\n');
                }
            }
            Ok(Event::Empty(e)) => {
                if local_xml_name(e.name().as_ref()) == "br" && in_p {
                    cur.push('\n');
                }
            }
            Ok(Event::Text(e)) if in_p && in_t => {
                if let Ok(t) = e.decode() {
                    cur.push_str(&t);
                }
            }
            Ok(Event::GeneralRef(e)) if in_p && in_t => {
                append_xml_general_ref(&e, &mut cur);
            }
            Ok(Event::CData(e)) if in_p && in_t => {
                if let Ok(t) = std::str::from_utf8(e.as_ref()) {
                    cur.push_str(t);
                }
            }
            Ok(Event::End(e)) => {
                let name = local_xml_name(e.name().as_ref());
                if name == "t" {
                    in_t = false;
                } else if name == "p" && in_p {
                    in_p = false;
                    let trimmed = cur.trim().to_string();
                    if !trimmed.is_empty() {
                        out.push(trimmed);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => bail!("malformed PPTX XML: {e}"),
            _ => {}
        }
        buf.clear();
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Spreadsheet extraction (`calamine`: `.xlsx`, `.xls`, `.xlsb`, `.ods`)
// ---------------------------------------------------------------------------

fn extract_spreadsheet_sheets(path: &Path) -> anyhow::Result<Vec<DocumentUnit>> {
    let mut wb = open_workbook_auto(path)
        .with_context(|| format!("opening spreadsheet {}", path.display()))?;
    let sheet_names = wb.sheet_names().to_vec();
    let mut units = Vec::with_capacity(sheet_names.len());
    const CHUNK_ROWS: usize = 200;
    const MAX_TOTAL_ROWS_PER_SHEET: usize = 50_000;

    for name in sheet_names {
        let Ok(range) = wb.worksheet_range(&name) else {
            continue;
        };
        let (total_rows, total_cols) = range.get_size();
        let row_offset = range.start().map(|(r, _)| r as usize).unwrap_or(0);

        let mut non_empty: Vec<(usize, Vec<String>)> = Vec::new();
        let mut truncated_total = false;
        for (r_idx, row) in range.rows().enumerate() {
            if row.iter().all(|c| matches!(c, Data::Empty)) {
                continue;
            }
            if non_empty.len() >= MAX_TOTAL_ROWS_PER_SHEET {
                truncated_total = true;
                break;
            }
            let cells: Vec<String> = row
                .iter()
                .map(|c| format_calamine_cell(c).replace('|', "\\|"))
                .collect();
            non_empty.push((row_offset + r_idx + 1, cells));
        }

        if non_empty.is_empty() {
            let unit_index = units.len() + 1;
            let out = format!("Sheet `{name}` ({total_rows} rows × {total_cols} cols)\n\n");
            let char_count = out.chars().count();
            units.push(DocumentUnit {
                index: unit_index,
                label: format!("Sheet {unit_index}: {name}"),
                short_cite: format!("sheet \"{name}\""),
                title: Some(name),
                text: out,
                notes: None,
                char_count,
            });
            continue;
        }

        let header = &non_empty[0];
        let data_rows = &non_empty[1..];
        let chunks: Vec<&[(usize, Vec<String>)]> = if data_rows.is_empty() {
            vec![&[]]
        } else {
            data_rows.chunks(CHUNK_ROWS).collect()
        };
        let multi_chunk = chunks.len() > 1;
        let total_chunks = chunks.len();

        for (c_idx, chunk) in chunks.into_iter().enumerate() {
            let unit_index = units.len() + 1;
            let start_row = chunk.first().map(|(r, _)| *r).unwrap_or(header.0);
            let end_row = chunk.last().map(|(r, _)| *r).unwrap_or(header.0);
            let mut out = if multi_chunk {
                format!(
                    "Sheet `{name}` — rows {start_row}–{end_row} (part {}/{total_chunks}; {total_rows} rows × {total_cols} cols)\n\n",
                    c_idx + 1
                )
            } else {
                format!("Sheet `{name}` ({total_rows} rows × {total_cols} cols)\n\n")
            };
            out.push_str(&format!("| {} | {} |\n", header.0, header.1.join(" | ")));
            let seps = vec!["---"; header.1.len() + 1];
            out.push_str(&format!("| {} |\n", seps.join(" | ")));
            for (row_num, cells) in chunk {
                out.push_str(&format!("| {row_num} | {} |\n", cells.join(" | ")));
            }
            if truncated_total && c_idx + 1 == total_chunks {
                out.push_str(&format!(
                    "\n_… additional rows beyond {MAX_TOTAL_ROWS_PER_SHEET} omitted (sheet has {total_rows} total rows)._\n"
                ));
            }
            let char_count = out.chars().count();
            let (label, short_cite, title) = if multi_chunk {
                (
                    format!("Sheet: {name} (rows {start_row}–{end_row})"),
                    format!("sheet \"{name}\" rows {start_row}–{end_row}"),
                    Some(format!("{name} (part {}/{total_chunks})", c_idx + 1)),
                )
            } else {
                (
                    format!("Sheet {unit_index}: {name}"),
                    format!("sheet \"{name}\""),
                    Some(name.clone()),
                )
            };
            units.push(DocumentUnit {
                index: unit_index,
                label,
                short_cite,
                title,
                text: out,
                notes: None,
                char_count,
            });
        }
    }
    Ok(units)
}

fn format_calamine_cell(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        Data::String(s) => s
            .replace("\r\n", " ")
            .replace(['\r', '\n'], " ")
            .trim()
            .to_string(),
        Data::Float(f) => {
            if (f.fract()).abs() < 1e-9 && f.abs() < 1e15 {
                format!("{:.0}", f)
            } else {
                format!("{f}")
            }
        }
        Data::Int(i) => i.to_string(),
        Data::Bool(b) => b.to_string(),
        Data::DateTime(dt) => format!("{dt}"),
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::Error(e) => format!("#ERR({e:?})"),
    }
}

// ---------------------------------------------------------------------------
// CSV / TSV extraction (RFC-4180 aware, chunked into 200-row sections)
// ---------------------------------------------------------------------------

fn extract_csv_sections(path: &Path) -> anyhow::Result<Vec<DocumentUnit>> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("inspecting CSV file {}", path.display()))?;
    if meta.len() > MAX_CSV_FILE_BYTES {
        bail!(
            "CSV file {} exceeds safety limit ({} MiB)",
            path.display(),
            MAX_CSV_FILE_BYTES / (1024 * 1024)
        );
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading CSV file {}", path.display()))?;
    let raw = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    let delim = if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("tsv"))
    {
        '\t'
    } else {
        ','
    };

    let rows: Vec<Vec<String>> = parse_csv_records(raw, delim)
        .into_iter()
        .filter(|row| row.iter().any(|c| !c.trim().is_empty()))
        .collect();
    if rows.is_empty() {
        return Ok(vec![DocumentUnit {
            index: 1,
            label: "Rows 1–0".to_string(),
            short_cite: "rows 1–0".to_string(),
            title: Some("Empty CSV".to_string()),
            text: String::new(),
            notes: None,
            char_count: 0,
        }]);
    }

    let header = &rows[0];
    let data_rows = &rows[1..];
    const CHUNK_ROWS: usize = 200;
    let mut units = Vec::new();
    let chunks: Vec<&[Vec<String>]> = if data_rows.is_empty() {
        vec![&[]]
    } else {
        data_rows.chunks(CHUNK_ROWS).collect()
    };

    for (c_idx, chunk) in chunks.into_iter().enumerate() {
        let start_row = c_idx * CHUNK_ROWS + 1;
        let end_row = if chunk.is_empty() {
            0
        } else {
            start_row + chunk.len() - 1
        };
        let mut md = format!(
            "| Row | {} |\n| --- | {} |\n",
            header
                .iter()
                .map(|c| sanitize_md_table_cell(c))
                .collect::<Vec<_>>()
                .join(" | "),
            vec!["---"; header.len()].join(" | ")
        );
        for (i, r) in chunk.iter().enumerate() {
            let cells: Vec<String> = r.iter().map(|c| sanitize_md_table_cell(c)).collect();
            md.push_str(&format!("| {} | {} |\n", start_row + i, cells.join(" | ")));
        }
        let char_count = md.chars().count();
        units.push(DocumentUnit {
            index: c_idx + 1,
            label: format!("Rows {start_row}–{end_row}"),
            short_cite: format!("rows {start_row}–{end_row}"),
            title: Some(format!("Rows {start_row}–{end_row}")),
            text: md,
            notes: None,
            char_count,
        });
    }
    Ok(units)
}

fn sanitize_md_table_cell(s: &str) -> String {
    s.replace("\r\n", " ")
        .replace(['\r', '\n'], " ")
        .replace('|', "\\|")
}

fn parse_csv_records(raw: &str, delim: char) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            if cur.trim().is_empty() {
                cur.clear();
                in_quotes = true;
            } else {
                cur.push('"');
            }
        } else if c == delim {
            cells.push(cur.trim().to_string());
            cur.clear();
        } else if c == '\r' || c == '\n' {
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            cells.push(cur.trim().to_string());
            cur.clear();
            rows.push(std::mem::take(&mut cells));
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() || !cells.is_empty() {
        cells.push(cur.trim().to_string());
        rows.push(cells);
    }
    rows
}

// ---------------------------------------------------------------------------
// Shared utilities
// ---------------------------------------------------------------------------

const MAX_ZIP_ENTRY_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ARCHIVE_TOTAL_BYTES: usize = 128 * 1024 * 1024;
const MAX_CSV_FILE_BYTES: u64 = 32 * 1024 * 1024;

fn append_xml_general_ref(e: &quick_xml::events::BytesRef<'_>, out: &mut String) {
    if let Ok(Some(ch)) = e.resolve_char_ref() {
        out.push(ch);
    } else if let Ok(name) = e.decode()
        && let Some(resolved) = quick_xml::escape::resolve_predefined_entity(&name)
    {
        out.push_str(resolved);
    }
}

fn read_zip_entry_string(
    archive: &mut zip::ZipArchive<File>,
    name: &str,
) -> anyhow::Result<Option<String>> {
    match archive.by_name(name) {
        Ok(entry) => {
            let mut limited = entry.take(MAX_ZIP_ENTRY_BYTES + 1);
            let mut bytes = Vec::new();
            limited.read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_ZIP_ENTRY_BYTES {
                bail!(
                    "Archive entry '{name}' exceeds safety decompression limit ({} MiB)",
                    MAX_ZIP_ENTRY_BYTES / (1024 * 1024)
                );
            }
            let s = String::from_utf8(bytes)
                .with_context(|| format!("decoding UTF-8 archive entry '{name}'"))?;
            Ok(Some(s))
        }
        Err(zip::result::ZipError::FileNotFound) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn local_xml_name(raw: &[u8]) -> String {
    let s = std::str::from_utf8(raw).unwrap_or("");
    s.rsplit(':').next().unwrap_or(s).to_string()
}

fn normalize_extracted_text(raw: &str) -> String {
    let mut lines = Vec::new();
    let mut prev_blank = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !prev_blank && !lines.is_empty() {
                lines.push(String::new());
            }
            prev_blank = true;
        } else {
            lines.push(trimmed.to_string());
            prev_blank = false;
        }
    }
    lines.join("\n").trim().to_string()
}

fn first_meaningful_line(text: &str) -> Option<String> {
    text.lines()
        .map(|l| l.trim().trim_start_matches('#').trim())
        .find(|l| l.len() >= 2)
        .map(|l| truncate_str_chars(l, 90))
}

fn truncate_str_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PageSelector {
    Indices(Vec<usize>),
    OutOfRange,
    NotNumeric,
}

fn parse_page_selector(spec: &str, max_index: usize) -> PageSelector {
    let mut indices = Vec::new();
    let mut saw_token = false;
    let mut saw_zero = false;
    for part in spec.split([',', ';']) {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        saw_token = true;
        if let Some((a, b)) = token.split_once('-').or_else(|| token.split_once('–')) {
            let Ok(start) = a.trim().parse::<usize>() else {
                return PageSelector::NotNumeric;
            };
            let Ok(end) = b.trim().parse::<usize>() else {
                return PageSelector::NotNumeric;
            };
            if start == 0 || end == 0 {
                saw_zero = true;
                continue;
            }
            let (lo, hi) = if start <= end { (start, end) } else { (end, start) };
            for i in lo..=hi.min(max_index) {
                if !indices.contains(&i) {
                    indices.push(i);
                }
            }
        } else {
            let Ok(single) = token.parse::<usize>() else {
                return PageSelector::NotNumeric;
            };
            if single == 0 {
                saw_zero = true;
                continue;
            }
            if single <= max_index && !indices.contains(&single) {
                indices.push(single);
            }
        }
    }
    if !saw_token {
        return PageSelector::NotNumeric;
    }
    if saw_zero || indices.is_empty() {
        PageSelector::OutOfRange
    } else {
        PageSelector::Indices(indices)
    }
}

fn extract_snippet(text: &str, lower_needle: &str, max_chars: usize) -> String {
    let lower = text.to_lowercase();
    let Some(byte_pos) = lower.find(lower_needle) else {
        return truncate_str_chars(text, max_chars);
    };
    let chars: Vec<char> = text.chars().collect();
    let char_pos = lower[..byte_pos].chars().count().min(chars.len());
    let half = max_chars / 2;
    let start = char_pos.saturating_sub(half);
    let end = (start + max_chars).min(chars.len());
    let mut snippet: String = chars[start..end].iter().collect();
    snippet = snippet.split_whitespace().collect::<Vec<_>>().join(" ");
    if start > 0 {
        snippet = format!("…{snippet}");
    }
    if end < chars.len() {
        snippet.push('…');
    }
    snippet
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docx_export::export_markdown_to_docx;
    use crate::deck::{
        DeckChart, DeckChartKind, DeckDatum, DeckKpi, DeckTable, DeckTableCell, DeckTheme,
        PresentationDeck, SlideLayout, SlideSpec,
    };
    use crate::pdf_export::export_deck_to_pdf;

    #[test]
    fn round_trips_docx_export_and_read_with_search() {
        let dir = std::env::temp_dir().join(format!("superviser-docs-docx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("quarterly.docx");

        let md = "# Q4 Engineering Review\n\n\
                  Revenue reached **42M NOK** in Q4 with zero downtime.\n\n\
                  ## Key Metrics\n\n\
                  - Latency dropped to 18ms\n\
                  - Retention hit 97%\n\n\
                  | Region | Growth |\n\
                  | --- | --- |\n\
                  | Nordics | +28% |\n\
                  | DACH | +19% |\n";
        export_markdown_to_docx(&path, None, md).unwrap();

        let summary = inspect_document(&path).unwrap();
        assert_eq!(summary.kind, DocumentKind::Docx);
        assert_eq!(summary.unit_count, 1);

        let read = read_document(&path, Some("1"), 20_000).unwrap();
        assert_eq!(read.units.len(), 1);
        assert!(read.units[0].text.contains("42M NOK"));
        assert!(read.units[0].text.contains("Nordics"));

        let (_, hits) = search_document(&path, "Nordics", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].short_cite, "p. 1");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn round_trips_deck_to_pdf_and_reads_exact_pages_back() {
        let dir = std::env::temp_dir().join(format!("superviser-docs-pdf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pdf_path = dir.join("board-deck.pdf");

        let deck = PresentationDeck {
            title: "Nordic Growth 2026".to_string(),
            subtitle: Some("Prepared for Board Review — Oslo".to_string()),
            author: Some("Truls Aagedal".to_string()),
            date: Some("2026-12-12".to_string()),
            theme: DeckTheme::Dark,
            slides: vec![
                SlideSpec {
                    layout: SlideLayout::Title,
                    title: "Nordic Growth 2026".to_string(),
                    subtitle: Some("Prepared for Board Review — Oslo".to_string()),
                    ..Default::default()
                },
                SlideSpec {
                    layout: SlideLayout::Visual,
                    kicker: Some("PERFORMANCE".to_string()),
                    title: "Quarterly Revenue Trajectory".to_string(),
                    kpis: vec![
                        DeckKpi {
                            label: "ARR".to_string(),
                            value: "$14.2M".to_string(),
                            detail: Some("+34% YoY".to_string()),
                            tone: Some("good".to_string()),
                        },
                        DeckKpi {
                            label: "Net Retention".to_string(),
                            value: "118%".to_string(),
                            detail: None,
                            tone: Some("accent".to_string()),
                        },
                    ],
                    charts: vec![DeckChart {
                        kind: DeckChartKind::Bar,
                        title: Some("Revenue by Quarter".to_string()),
                        subtitle: None,
                        unit: Some("M".to_string()),
                        items: vec![
                            DeckDatum {
                                label: "Q1".to_string(),
                                value: 2.8,
                                display: None,
                                badge: None,
                                color: None,
                            },
                            DeckDatum {
                                label: "Q2".to_string(),
                                value: 3.3,
                                display: None,
                                badge: None,
                                color: None,
                            },
                            DeckDatum {
                                label: "Q3".to_string(),
                                value: 3.8,
                                display: None,
                                badge: None,
                                color: None,
                            },
                            DeckDatum {
                                label: "Q4".to_string(),
                                value: 4.3,
                                display: None,
                                badge: None,
                                color: None,
                            },
                        ],
                    }],
                    table: Some(DeckTable {
                        title: Some("Regional Split".to_string()),
                        columns: vec!["Region".into(), "Share".into()],
                        rows: vec![vec![
                            DeckTableCell::Text("Norway".into()),
                            DeckTableCell::Text("54%".into()),
                        ]],
                    }),
                    citations: vec!["Q4_Financials.pdf, p. 3".to_string()],
                    ..Default::default()
                },
            ],
        };

        export_deck_to_pdf(&pdf_path, &deck).unwrap();
        assert!(pdf_path.is_file());

        // Read the exported PDF back with our own PDF reader and verify per-page extraction!
        let summary = inspect_document(&pdf_path).unwrap();
        assert_eq!(summary.kind, DocumentKind::Pdf);
        assert_eq!(summary.unit_count, 2);

        let page2 = read_document(&pdf_path, Some("2"), 20_000).unwrap();
        assert_eq!(page2.units.len(), 1);
        assert_eq!(page2.units[0].index, 2);
        assert_eq!(page2.units[0].short_cite, "p. 2");
        assert!(page2.units[0].text.contains("Quarterly Revenue Trajectory"));
        assert!(page2.units[0].text.contains("$14.2M"));

        let (_, hits) = search_document(&pdf_path, "Trajectory", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].index, 2);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parses_csv_with_quotes_and_page_selectors() {
        let dir = std::env::temp_dir().join(format!("superviser-docs-csv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let csv_path = dir.join("sales.csv");
        std::fs::write(
            &csv_path,
            "City,Amount,Note\n\"Oslo, NO\",1250,\"Quoted \"\"VIP\"\"\"\nBergen,980,Standard\n",
        )
        .unwrap();

        let read = read_document(&csv_path, None, 10_000).unwrap();
        assert_eq!(read.units.len(), 1);
        assert!(read.units[0].text.contains("Oslo, NO"));
        assert!(read.units[0].text.contains("Bergen"));
        assert_eq!(
            parse_page_selector("1-3, 5", 10),
            PageSelector::Indices(vec![1, 2, 3, 5])
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn round_trips_docx_xml_entities_italics_and_escaped_table_pipes() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-docs-entities-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("entities.docx");

        let md = "# R&D \"Q4\" Review\n\n\
                  Growth was *strong* where x < 5 & y > 2 in 'Oslo'.\n\n\
                  | Formula | Note |\n\
                  | --- | --- |\n\
                  | A \\| B | OK |\n";
        export_markdown_to_docx(&path, None, md).unwrap();

        let read = read_document(&path, Some("1"), 20_000).unwrap();
        let text = &read.units[0].text;
        assert!(text.contains("R&D \"Q4\" Review"), "got: {text}");
        assert!(text.contains("x < 5 & y > 2 in 'Oslo'"), "got: {text}");
        assert!(text.contains("strong"), "got: {text}");
        assert!(!text.contains("*strong*"), "italic markers should be stripped: {text}");
        assert!(text.contains("A \\| B"), "escaped pipe preserved: {text}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn docx_excludes_del_text_and_handles_nested_tables() {
        let xml = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
            <w:p><w:r><w:t>Budget: </w:t></w:r><w:del><w:r><w:delText>$10M</w:delText></w:r></w:del><w:r><w:t>$12M &amp; growing</w:t></w:r></w:p>
            <w:tbl><w:tr><w:tc><w:p><w:r><w:t>Outer</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>Inner</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:tc><w:tc><w:p><w:r><w:t>Right</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
        </w:body></w:document>"#;
        let pages = parse_docx_document_xml(xml).unwrap();
        assert_eq!(pages.len(), 1);
        assert!(pages[0].contains("Budget: $12M & growing"), "got: {}", pages[0]);
        assert!(!pages[0].contains("$10M"), "delText leaked: {}", pages[0]);
        assert!(pages[0].contains("| Outer Inner | Right |"), "got: {}", pages[0]);
    }

    #[test]
    fn pdf_export_handles_long_unbroken_line_labels_and_rejects_non_finite() {
        let dir = std::env::temp_dir().join(format!("superviser-docs-line-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pdf_path = dir.join("edge.pdf");

        let long_label = "A".repeat(120);
        let deck = PresentationDeck {
            title: "Euro € — Growth ÆØÅ".to_string(),
            subtitle: None,
            author: None,
            date: None,
            theme: DeckTheme::Light,
            slides: vec![SlideSpec {
                layout: SlideLayout::TwoColumn,
                title: "Line Chart Stress".to_string(),
                charts: vec![DeckChart {
                    kind: DeckChartKind::Line,
                    title: Some("Trend".to_string()),
                    subtitle: None,
                    unit: None,
                    items: vec![
                        DeckDatum {
                            label: long_label.clone(),
                            value: 10.0,
                            display: None,
                            badge: None,
                            color: None,
                        },
                        DeckDatum {
                            label: long_label,
                            value: 20.0,
                            display: None,
                            badge: None,
                            color: None,
                        },
                    ],
                }],
                ..Default::default()
            }],
        };
        export_deck_to_pdf(&pdf_path, &deck).unwrap();
        assert!(pdf_path.is_file());

        let mut bad_deck = deck;
        bad_deck.slides[0].charts[0].items[0].value = f64::NAN;
        assert!(export_deck_to_pdf(&pdf_path, &bad_deck).is_err());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn csv_handles_bom_multiline_quotes_and_header_only() {
        let dir = std::env::temp_dir().join(format!("superviser-docs-csv2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let multiline = dir.join("multi.csv");
        std::fs::write(&multiline, "\u{FEFF}Name,Notes\n\"Alice\",\"Line 1\nLine 2\"\n").unwrap();
        let res = read_document(&multiline, None, 10_000).unwrap();
        assert!(res.units[0].text.contains("| Row | Name | Notes |"));
        assert!(res.units[0].text.contains("Line 1 Line 2"));

        let header_only = dir.join("header.csv");
        std::fs::write(&header_only, "ColA,ColB\n").unwrap();
        let res2 = read_document(&header_only, None, 10_000).unwrap();
        assert_eq!(res2.units[0].label, "Rows 1–0");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pptx_follows_presentation_order_and_slide_notes_relationships() {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let dir = std::env::temp_dir().join(format!("superviser-docs-pptx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pptx_path = dir.join("reordered.pptx");

        let file = File::create(&pptx_path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opts = SimpleFileOptions::default();

        // Presentation orders slide2.xml BEFORE slide1.xml.
        zw.start_file("ppt/presentation.xml", opts).unwrap();
        zw.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
            <p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
                            xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
              <p:sldIdLst>
                <p:sldId id="257" r:id="rId2"/>
                <p:sldId id="256" r:id="rId1"/>
              </p:sldIdLst>
            </p:presentation>"#,
        )
        .unwrap();

        zw.start_file("ppt/_rels/presentation.xml.rels", opts).unwrap();
        zw.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?>
            <Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
              <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
              <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide2.xml"/>
            </Relationships>"#,
        )
        .unwrap();

        // slide2.xml is Slide 1 in presentation order and has NO notes.
        zw.start_file("ppt/slides/slide2.xml", opts).unwrap();
        zw.write_all(
            br#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
              <a:p><a:r><a:t>Executive Summary</a:t></a:r></a:p>
            </p:sld>"#,
        )
        .unwrap();
        zw.start_file("ppt/slides/_rels/slide2.xml.rels", opts).unwrap();
        zw.write_all(
            br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"></Relationships>"#,
        )
        .unwrap();

        // slide1.xml is Slide 2 in presentation order and links to notesSlide1.xml.
        zw.start_file("ppt/slides/slide1.xml", opts).unwrap();
        zw.write_all(
            br#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
              <a:p><a:r><a:t>Q4 R&amp;D Financials</a:t></a:r></a:p>
            </p:sld>"#,
        )
        .unwrap();
        zw.start_file("ppt/slides/_rels/slide1.xml.rels", opts).unwrap();
        zw.write_all(
            br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
              <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="../notesSlides/notesSlide1.xml"/>
            </Relationships>"#,
        )
        .unwrap();

        zw.start_file("ppt/notesSlides/notesSlide1.xml", opts).unwrap();
        zw.write_all(
            br#"<p:notes xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
              <a:p><a:r><a:t>Highlight margin &gt; 20% &amp; cash flow</a:t></a:r></a:p>
            </p:notes>"#,
        )
        .unwrap();
        zw.finish().unwrap();

        let read = read_document(&pptx_path, None, 20_000).unwrap();
        assert_eq!(read.units.len(), 2);
        assert_eq!(read.units[0].index, 1);
        assert_eq!(read.units[0].text, "Executive Summary");
        assert_eq!(read.units[0].notes, None);
        assert_eq!(read.units[1].index, 2);
        assert_eq!(read.units[1].text, "Q4 R&D Financials");
        assert_eq!(
            read.units[1].notes.as_deref(),
            Some("Highlight margin > 20% & cash flow")
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn docx_nested_paragraph_preserves_outer_text_and_style() {
        let xml = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
          <w:body>
            <w:p>
              <w:pPr><w:pStyle w:val="Heading1"/></w:pPr>
              <w:r><w:t>Outer start </w:t></w:r>
              <w:r><w:drawing><w:txbxContent><w:p><w:r><w:t>Box text</w:t></w:r></w:p></w:txbxContent></w:drawing></w:r>
              <w:r><w:t>outer end</w:t></w:r>
            </w:p>
          </w:body>
        </w:document>"#;
        let pages = parse_docx_document_xml(xml).unwrap();
        let joined = pages.join("\n");
        assert!(joined.contains("Box text"), "got: {joined}");
        assert!(joined.contains("# Outer start outer end"), "got: {joined}");
    }

    #[test]
    fn pptx_non_empty_br_ooxml_backslashes_and_csv_midfield_quotes() {
        let slide = r#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
          <a:p><a:r><a:t>Line 1</a:t></a:r><a:br><a:rPr lang="en-US"/></a:br><a:r><a:t>Line 2</a:t></a:r></a:p>
        </p:sld>"#;
        let paras = extract_drawingml_paragraphs(slide).unwrap();
        assert_eq!(paras, vec!["Line 1\nLine 2".to_string()]);

        assert_eq!(
            resolve_ooxml_target("ppt/presentation.xml", r"slides\slide1.xml"),
            "ppt/slides/slide1.xml"
        );
        assert_eq!(
            resolve_ooxml_target("ppt/slides/slide1.xml", r"..\notesSlides\notesSlide1.xml"),
            "ppt/notesSlides/notesSlide1.xml"
        );

        let rows = parse_csv_records("24\" Monitor,399\n27\" Monitor,499\n", ',');
        assert_eq!(
            rows,
            vec![
                vec!["24\" Monitor".to_string(), "399".to_string()],
                vec!["27\" Monitor".to_string(), "499".to_string()],
            ]
        );
    }

    #[test]
    fn out_of_range_numeric_selector_does_not_fall_back_to_title_match() {
        assert_eq!(parse_page_selector("10", 5), PageSelector::OutOfRange);
        assert_eq!(parse_page_selector("0", 5), PageSelector::OutOfRange);
        assert_eq!(parse_page_selector("0, 2", 5), PageSelector::OutOfRange);
        assert_eq!(parse_page_selector("2-3", 5), PageSelector::Indices(vec![2, 3]));
        assert_eq!(parse_page_selector("Revenue", 5), PageSelector::NotNumeric);
    }

    #[test]
    fn docx_table_cell_newlines_are_collapsed_to_spaces() {
        let xml = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
          <w:body>
            <w:tbl>
              <w:tr>
                <w:tc><w:p><w:r><w:t>Line A
Line B</w:t></w:r></w:p></w:tc>
                <w:tc><w:p><w:r><w:t>Col 2</w:t></w:r></w:p></w:tc>
              </w:tr>
            </w:tbl>
          </w:body>
        </w:document>"#;
        let pages = parse_docx_document_xml(xml).unwrap();
        assert!(pages[0].contains("| Line A Line B | Col 2 |"), "got: {}", pages[0]);
    }

    #[test]
    fn large_xlsx_sheet_is_chunked_and_searchable_past_row_250() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("superviser-xlsx-chunk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.xlsx");

        let mut rows_xml = String::from(
            r#"<row r="1"><c r="A1" t="inlineStr"><is><t>Item</t></is></c><c r="B1" t="inlineStr"><is><t>Value</t></is></c></row>"#,
        );
        for r in 2..=320 {
            let label = if r == 310 {
                "NeedleAtRow310".to_string()
            } else {
                format!("Row{r}")
            };
            rows_xml.push_str(&format!(
                r#"<row r="{r}"><c r="A{r}" t="inlineStr"><is><t>{label}</t></is></c><c r="B{r}"><v>{r}</v></c></row>"#
            ));
        }
        let sheet_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>{rows_xml}</sheetData></worksheet>"#
        );

        let file = std::fs::File::create(&path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("[Content_Types].xml", opts).unwrap();
        zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#).unwrap();
        zip.start_file("_rels/.rels", opts).unwrap();
        zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#).unwrap();
        zip.start_file("xl/workbook.xml", opts).unwrap();
        zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Ledger" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#).unwrap();
        zip.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
        zip.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#).unwrap();
        zip.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
        zip.write_all(sheet_xml.as_bytes()).unwrap();
        zip.finish().unwrap();

        let summary = inspect_document(&path).unwrap();
        assert_eq!(summary.unit_count, 2, "319 data rows should chunk into 2 selectable units");
        let (_, hits) = search_document(&path, "NeedleAtRow310", 5).unwrap();
        assert_eq!(hits.len(), 1, "search must find rows beyond 250");
        assert!(hits[0].short_cite.contains("Ledger") && hits[0].short_cite.contains("rows 202"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
