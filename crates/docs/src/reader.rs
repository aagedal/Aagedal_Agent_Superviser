//! Pure-Rust document reader supporting PDF, Word (`.docx`), PowerPoint (`.pptx`),
//! Excel/OpenDocument spreadsheets (`.xlsx`, `.xls`, `.xlsb`, `.ods`), and `.csv`/`.tsv`,
//! preserving exact 1-based page, slide, and worksheet numbers for verifiable citations.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::Path;

use anyhow::{Context, bail};
use calamine::{Data, Reader};
use lopdf::{Document as PdfDocument, Object as PdfObject, ObjectId as PdfObjectId, Stream as PdfStream};
use quick_xml::Reader as XmlReader;
use quick_xml::events::Event;

use crate::image_meta::{detect_image_mime, inspect_image_bytes};
use crate::types::{
    DocumentImageRef, DocumentKind, DocumentOutlineItem, DocumentReadResult, DocumentSearchHit,
    DocumentSummary, DocumentUnit, ExtractedDocumentImage,
};

/// File extensions handled by `superviser-docs`.
pub const SUPPORTED_DOCUMENT_EXTENSIONS: &[&str] = &[
    "pdf", "docx", "dotx", "pptx", "potx", "ppsx", "xlsx", "xls", "xlsb", "ods", "csv", "tsv",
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
        // Word templates and PowerPoint templates/slideshows share the document/presentation
        // package layout, so they read exactly like their editable counterparts.
        "docx" | "dotx" => Some(DocumentKind::Docx),
        "pptx" | "potx" | "ppsx" => Some(DocumentKind::Pptx),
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
        let snippet = extract_snippet(&combined, &lower, &needle, 220);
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

/// Extracts one embedded image by 1-based `unit_index` (page/slide/sheet) and 1-based
/// `image_index` within that unit, returning encoded image bytes (PNG, JPEG, WebP, GIF, BMP, or
/// TIFF) ready for visual inspection or saving to disk.
pub fn extract_document_image(
    path: &Path,
    unit_index: usize,
    image_index: usize,
) -> anyhow::Result<ExtractedDocumentImage> {
    if unit_index == 0 {
        bail!("Page/slide/sheet number must be >= 1.");
    }
    if image_index == 0 {
        bail!("Image index must be >= 1.");
    }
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
    match kind {
        DocumentKind::Pdf => extract_pdf_image(path, unit_index, image_index),
        DocumentKind::Docx => extract_docx_image(path, unit_index, image_index),
        DocumentKind::Pptx => extract_pptx_image(path, unit_index, image_index),
        DocumentKind::Spreadsheet => extract_xlsx_image(path, unit_index, image_index),
        DocumentKind::Csv => bail!("CSV/TSV files do not contain embedded images."),
    }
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
    let total_images: usize = units.iter().map(|u| u.images.len()).sum();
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
                image_count: u.images.len(),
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
        total_images,
        outline,
    }
}

// ---------------------------------------------------------------------------
// PDF extraction (exact 1-based page numbers via `pdf-extract` + images via `lopdf`)
// ---------------------------------------------------------------------------

const MAX_PDF_IMAGE_PIXELS: u64 = 64_000_000;
pub(crate) const MAX_IMAGE_ENTRY_BYTES: u64 = 20 * 1024 * 1024;
const MAX_PDF_FILE_BYTES: u64 = 128 * 1024 * 1024;
pub(crate) const MAX_SPREADSHEET_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ZIP_ARCHIVE_ENTRIES: usize = 10_000;

fn extract_pdf_pages(path: &Path) -> anyhow::Result<Vec<DocumentUnit>> {
    check_file_size_limit(path, MAX_PDF_FILE_BYTES, "PDF")?;
    let pages = pdf_extract::extract_text_by_pages(path)
        .with_context(|| format!("extracting text from PDF {}", path.display()))?;
    let page_images = collect_pdf_page_image_refs(path);

    let mut units = Vec::with_capacity(pages.len());
    for (idx, raw_page) in pages.into_iter().enumerate() {
        let page_num = idx + 1;
        let images = page_images.get(&page_num).cloned().unwrap_or_default();
        let cleaned = normalize_extracted_text(&raw_page);
        let text = if cleaned.is_empty() {
            if images.is_empty() {
                "[No embedded text detected on this page — page may be a scanned image.]".to_string()
            } else {
                format!(
                    "[No embedded text detected on this page — {} embedded image{} found; call `read_document_image` to inspect visually.]",
                    images.len(),
                    if images.len() == 1 { "" } else { "s" }
                )
            }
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
            images,
        });
    }
    Ok(units)
}

fn collect_pdf_page_image_refs(path: &Path) -> BTreeMap<usize, Vec<DocumentImageRef>> {
    let mut map = BTreeMap::new();
    let Ok(doc) = PdfDocument::load(path) else {
        return map;
    };
    for (page_no, page_id) in doc.get_pages() {
        let objs = collect_pdf_page_image_objects(&doc, page_id);
        let mut refs = Vec::new();
        for (idx, (name, obj_id)) in objs.into_iter().enumerate() {
            if let Ok(stream) = doc.get_object(obj_id).and_then(PdfObject::as_stream) {
                let info = pdf_stream_to_image_ref(idx + 1, &name, stream);
                refs.push(info);
            }
        }
        if !refs.is_empty() {
            map.insert(page_no as usize, refs);
        }
    }
    map
}

fn collect_pdf_page_image_objects(
    doc: &PdfDocument,
    page_id: PdfObjectId,
) -> Vec<(String, PdfObjectId)> {
    let mut out = Vec::new();
    let mut seen_images: HashSet<PdfObjectId> = HashSet::new();
    let mut seen_forms: HashSet<PdfObjectId> = HashSet::new();

    if let Ok((direct_res, inherited_ids)) = doc.get_page_resources(page_id) {
        if let Some(res_dict) = direct_res {
            walk_pdf_resources_for_images(
                doc,
                res_dict,
                0,
                &mut seen_images,
                &mut seen_forms,
                &mut out,
            );
        }
        for res_id in inherited_ids {
            if let Ok(res_dict) = doc.get_dictionary(res_id) {
                walk_pdf_resources_for_images(
                    doc,
                    res_dict,
                    0,
                    &mut seen_images,
                    &mut seen_forms,
                    &mut out,
                );
            }
        }
    }
    out
}

fn walk_pdf_resources_for_images(
    doc: &PdfDocument,
    resources: &lopdf::Dictionary,
    depth: usize,
    seen_images: &mut HashSet<PdfObjectId>,
    seen_forms: &mut HashSet<PdfObjectId>,
    out: &mut Vec<(String, PdfObjectId)>,
) {
    if depth > 6 || out.len() >= 64 {
        return;
    }
    let Ok(xobj_entry) = resources.get(b"XObject") else {
        return;
    };
    let xobj_dict = match xobj_entry {
        PdfObject::Dictionary(d) => d,
        PdfObject::Reference(id) => match doc.get_dictionary(*id) {
            Ok(d) => d,
            Err(_) => return,
        },
        _ => return,
    };

    for (name_bytes, val) in xobj_dict.iter() {
        if out.len() >= 64 {
            break;
        }
        let Ok(obj_id) = val.as_reference() else {
            continue;
        };
        let Ok(stream) = doc.get_object(obj_id).and_then(PdfObject::as_stream) else {
            continue;
        };
        let subtype = stream
            .dict
            .get(b"Subtype")
            .ok()
            .and_then(|o| o.as_name().ok());
        match subtype {
            Some(b"Image") => {
                // Skip soft-mask-only image masks without actual image payload if zero-sized
                let w = stream
                    .dict
                    .get(b"Width")
                    .ok()
                    .and_then(|o| o.as_i64().ok())
                    .unwrap_or(0);
                let h = stream
                    .dict
                    .get(b"Height")
                    .ok()
                    .and_then(|o| o.as_i64().ok())
                    .unwrap_or(0);
                if w > 0 && h > 0 && seen_images.insert(obj_id) {
                    let name = String::from_utf8_lossy(name_bytes).into_owned();
                    out.push((name, obj_id));
                }
            }
            Some(b"Form") => {
                if seen_forms.insert(obj_id)
                    && let Ok(sub_res) = stream.dict.get(b"Resources")
                {
                    let sub_dict = match sub_res {
                        PdfObject::Dictionary(d) => Some(d),
                        PdfObject::Reference(id) => doc.get_dictionary(*id).ok(),
                        _ => None,
                    };
                    if let Some(d) = sub_dict {
                        walk_pdf_resources_for_images(
                            doc,
                            d,
                            depth + 1,
                            seen_images,
                            seen_forms,
                            out,
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

fn pdf_stream_filters(stream: &PdfStream) -> Vec<String> {
    let mut filters = Vec::new();
    if let Ok(f) = stream.dict.get(b"Filter") {
        match f {
            PdfObject::Name(n) => filters.push(String::from_utf8_lossy(n).into_owned()),
            PdfObject::Array(arr) => {
                for item in arr {
                    if let Ok(n) = item.as_name() {
                        filters.push(String::from_utf8_lossy(n).into_owned());
                    }
                }
            }
            _ => {}
        }
    }
    filters
}

fn pdf_stream_to_image_ref(index: usize, name: &str, stream: &PdfStream) -> DocumentImageRef {
    let width = stream
        .dict
        .get(b"Width")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .and_then(|v| u32::try_from(v).ok());
    let height = stream
        .dict
        .get(b"Height")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .and_then(|v| u32::try_from(v).ok());
    let filters = pdf_stream_filters(stream);
    let is_jpeg = filters.last().is_some_and(|f| f == "DCTDecode");
    let mime_type = if is_jpeg {
        "image/jpeg".to_string()
    } else {
        "image/png".to_string()
    };
    let ext = if is_jpeg { "jpg" } else { "png" };
    let display_name = if name.contains('.') {
        name.to_string()
    } else {
        format!("{name}.{ext}")
    };
    DocumentImageRef {
        index,
        name: display_name,
        mime_type,
        width,
        height,
        size_bytes: Some(stream.content.len()),
        alt: None,
    }
}

fn extract_pdf_image(
    path: &Path,
    page_num: usize,
    image_index: usize,
) -> anyhow::Result<ExtractedDocumentImage> {
    check_file_size_limit(path, MAX_PDF_FILE_BYTES, "PDF")?;
    let doc = PdfDocument::load(path)
        .with_context(|| format!("opening PDF {} for image extraction", path.display()))?;
    let pages = doc.get_pages();
    let total_pages = pages.len();
    let Some(&page_id) = u32::try_from(page_num).ok().and_then(|p| pages.get(&p)) else {
        bail!(
            "Page {page_num} is out of range for {} (available pages: 1..={total_pages}).",
            path.display()
        );
    };
    let objs = collect_pdf_page_image_objects(&doc, page_id);
    if objs.is_empty() {
        bail!("Page {page_num} of {} contains no embedded images.", path.display());
    }
    let Some((name, obj_id)) = objs.get(image_index - 1) else {
        bail!(
            "Image {image_index} is out of range on Page {page_num} (available images: 1..={}).",
            objs.len()
        );
    };
    let stream = doc
        .get_object(*obj_id)
        .and_then(PdfObject::as_stream)
        .context("reading PDF image XObject stream")?;

    let (bytes, mime_type, w, h) = decode_pdf_image_xobject(&doc, stream)?;
    let ext = match mime_type.as_str() {
        "image/jpeg" => "jpg",
        _ => "png",
    };
    let display_name = if name.contains('.') {
        name.clone()
    } else {
        format!("{name}.{ext}")
    };
    Ok(ExtractedDocumentImage {
        unit_index: page_num,
        unit_label: format!("Page {page_num}"),
        unit_short_cite: format!("p. {page_num}"),
        info: DocumentImageRef {
            index: image_index,
            name: display_name,
            mime_type,
            width: Some(w),
            height: Some(h),
            size_bytes: Some(bytes.len()),
            alt: None,
        },
        bytes,
    })
}

fn decode_pdf_image_xobject(
    doc: &PdfDocument,
    stream: &PdfStream,
) -> anyhow::Result<(Vec<u8>, String, u32, u32)> {
    let width = stream
        .dict
        .get(b"Width")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0)
        .ok_or_else(|| anyhow::anyhow!("PDF image XObject has invalid /Width."))?;
    let height = stream
        .dict
        .get(b"Height")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v > 0)
        .ok_or_else(|| anyhow::anyhow!("PDF image XObject has invalid /Height."))?;
    if u64::from(width) * u64::from(height) > MAX_PDF_IMAGE_PIXELS {
        bail!("PDF image ({width}x{height}) exceeds safety pixel limit.");
    }

    let filters = pdf_stream_filters(stream);
    // Direct JPEG pass-through when encoded with DCTDecode (and no SMask requiring alpha compositing).
    let has_smask = stream.dict.get(b"SMask").is_ok();
    if filters.len() == 1 && filters[0] == "DCTDecode" && !has_smask {
        if stream.content.len() as u64 > MAX_IMAGE_ENTRY_BYTES {
            bail!("PDF JPEG image exceeds 20 MiB safety limit.");
        }
        if detect_image_mime(&stream.content) == Some("image/jpeg") {
            return Ok((stream.content.clone(), "image/jpeg".to_string(), width, height));
        }
    }

    // If DCTDecode + SMask, decode JPEG via bounded image decoder and composite SMask into RGBA PNG.
    if filters.last().is_some_and(|f| f == "DCTDecode") {
        let jpeg_bytes = if filters.len() == 1 {
            if stream.content.len() as u64 > MAX_IMAGE_ENTRY_BYTES {
                bail!("PDF JPEG image exceeds 20 MiB safety limit.");
            }
            stream.content.clone()
        } else if filters.len() == 2 && filters[0] == "FlateDecode" && stream.dict.get(b"DecodeParms").is_err() {
            let max_bytes = MAX_IMAGE_ENTRY_BYTES as usize;
            let mut decoder = flate2::read::ZlibDecoder::new(stream.content.as_slice());
            let mut out = Vec::new();
            decoder
                .by_ref()
                .take(max_bytes as u64 + 1)
                .read_to_end(&mut out)
                .context("decompressing FlateDecode+DCTDecode PDF image stream")?;
            if out.len() > max_bytes {
                bail!("PDF FlateDecode+DCTDecode image exceeded 20 MiB safety limit.");
            }
            out
        } else {
            bail!(
                "PDF DCTDecode image uses unsupported filter chain ({})",
                filters.join(", ")
            );
        };
        let dyn_img = crate::image_meta::decode_image_to_dynamic(&jpeg_bytes)
            .context("decoding DCTDecode PDF image stream")?;
        let mut rgba = dyn_img.to_rgba8();
        if let Some(alpha) = extract_pdf_smask_bytes(doc, stream, rgba.width(), rgba.height()) {
            for (px, a) in rgba.pixels_mut().zip(alpha) {
                px.0[3] = a;
            }
        }
        let png = encode_rgba_png(&rgba)?;
        return Ok((png, "image/png".to_string(), rgba.width(), rgba.height()));
    }

    let bpc = stream
        .dict
        .get(b"BitsPerComponent")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .unwrap_or(8);
    if bpc != 8 {
        bail!(
            "PDF image uses {bpc}-bit samples (only 8-bit Flate/raw and JPEG PDF images are currently supported)."
        );
    }

    let pixel_count = (width as usize).saturating_mul(height as usize);
    let max_raw_bytes = pixel_count
        .saturating_mul(4)
        .saturating_add(height as usize)
        .min((MAX_PDF_IMAGE_PIXELS as usize).saturating_mul(4));
    let raw = if filters.is_empty() {
        if stream.content.len() > max_raw_bytes {
            bail!("PDF image stream exceeds safety size limit.");
        }
        stream.content.clone()
    } else {
        decompress_pdf_stream_bounded(stream, max_raw_bytes)
            .context("decompressing PDF image stream")?
    };

    let (channels, is_cmyk, palette) = resolve_pdf_colorspace(doc, stream);
    let smask = extract_pdf_smask_bytes(doc, stream, width, height);

    let mut rgba_buf = Vec::with_capacity(pixel_count * 4);
    if let Some(pal) = palette {
        if raw.len() < pixel_count {
            bail!("Truncated indexed PDF image stream.");
        }
        for (i, &byte) in raw.iter().enumerate().take(pixel_count) {
            let idx = byte as usize;
            let (r, g, b) = if idx * 3 + 2 < pal.len() {
                (pal[idx * 3], pal[idx * 3 + 1], pal[idx * 3 + 2])
            } else {
                (0, 0, 0)
            };
            let a = smask.as_ref().and_then(|m| m.get(i).copied()).unwrap_or(255);
            rgba_buf.extend_from_slice(&[r, g, b, a]);
        }
    } else {
        let expected = pixel_count.saturating_mul(channels);
        if raw.len() < expected {
            bail!(
                "Truncated PDF image stream (got {} bytes, expected at least {expected} for {width}x{height}x{channels}).",
                raw.len()
            );
        }
        match channels {
            1 => {
                for (i, &v) in raw.iter().enumerate().take(pixel_count) {
                    let a = smask.as_ref().and_then(|m| m.get(i).copied()).unwrap_or(255);
                    rgba_buf.extend_from_slice(&[v, v, v, a]);
                }
            }
            3 => {
                for i in 0..pixel_count {
                    let base = i * 3;
                    let a = smask.as_ref().and_then(|m| m.get(i).copied()).unwrap_or(255);
                    rgba_buf.extend_from_slice(&[raw[base], raw[base + 1], raw[base + 2], a]);
                }
            }
            4 if is_cmyk => {
                for i in 0..pixel_count {
                    let base = i * 4;
                    let c = raw[base] as f32 / 255.0;
                    let m = raw[base + 1] as f32 / 255.0;
                    let y = raw[base + 2] as f32 / 255.0;
                    let k = raw[base + 3] as f32 / 255.0;
                    let r = ((1.0 - c) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8;
                    let g = ((1.0 - m) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8;
                    let b = ((1.0 - y) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8;
                    let a = smask.as_ref().and_then(|m| m.get(i).copied()).unwrap_or(255);
                    rgba_buf.extend_from_slice(&[r, g, b, a]);
                }
            }
            4 => {
                rgba_buf.extend_from_slice(&raw[..pixel_count * 4]);
            }
            other => bail!("Unsupported PDF image channel count: {other}."),
        }
    }

    let png_bytes = if smask.is_some() {
        let img = image::RgbaImage::from_raw(width, height, rgba_buf)
            .ok_or_else(|| anyhow::anyhow!("failed constructing RGBA image buffer"))?;
        encode_rgba_png(&img)?
    } else {
        let mut rgb = Vec::with_capacity(pixel_count * 3);
        for chunk in rgba_buf.as_chunks::<4>().0 {
            rgb.extend_from_slice(&chunk[0..3]);
        }
        let img = image::RgbImage::from_raw(width, height, rgb)
            .ok_or_else(|| anyhow::anyhow!("failed constructing RGB image buffer"))?;
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .context("encoding extracted PDF image to PNG")?;
        out
    };

    Ok((png_bytes, "image/png".to_string(), width, height))
}

fn encode_rgba_png(img: &image::RgbaImage) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .context("encoding RGBA PNG")?;
    Ok(out)
}

fn extract_pdf_smask_bytes(
    doc: &PdfDocument,
    stream: &PdfStream,
    expected_w: u32,
    expected_h: u32,
) -> Option<Vec<u8>> {
    let smask_id = stream.dict.get(b"SMask").ok()?.as_reference().ok()?;
    let smask_stream = doc.get_object(smask_id).ok()?.as_stream().ok()?;
    let sw = u32::try_from(smask_stream.dict.get(b"Width").ok()?.as_i64().ok()?).ok()?;
    let sh = u32::try_from(smask_stream.dict.get(b"Height").ok()?.as_i64().ok()?).ok()?;
    if sw != expected_w || sh != expected_h {
        return None;
    }
    let bpc = smask_stream
        .dict
        .get(b"BitsPerComponent")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .unwrap_or(8);
    if !matches!(bpc, 8 | 16) {
        return None;
    }
    let bytes_per_sample = if bpc == 16 { 2usize } else { 1usize };
    let filters = pdf_stream_filters(smask_stream);
    let expected_pixels = (expected_w as usize).checked_mul(expected_h as usize)?;
    let expected_bytes = expected_pixels.checked_mul(bytes_per_sample)?;
    let max_smask_bytes = expected_bytes
        .saturating_add(expected_h as usize)
        .min((MAX_PDF_IMAGE_PIXELS as usize).saturating_mul(bytes_per_sample));
    let data = if filters.is_empty() {
        if smask_stream.content.len() > max_smask_bytes {
            return None;
        }
        smask_stream.content.clone()
    } else {
        decompress_pdf_stream_bounded(smask_stream, max_smask_bytes)
            .ok()?
    };
    if data.len() < expected_bytes {
        return None;
    }
    if bpc == 16 {
        // Downsample 16-bit big-endian alpha samples to 8-bit using the MSB.
        let downsampled: Vec<u8> = data[..expected_bytes]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| pair[0])
            .collect();
        Some(downsampled)
    } else {
        Some(data)
    }
}

fn decompress_pdf_stream_bounded(stream: &PdfStream, max_bytes: usize) -> anyhow::Result<Vec<u8>> {
    let filters = pdf_stream_filters(stream);
    let has_decode_parms = stream.dict.get(b"DecodeParms").is_ok();
    if filters.len() == 1 && filters[0] == "FlateDecode" {
        // Always bound raw zlib expansion first, even when `/DecodeParms` (such as PNG/TIFF
        // predictors) is present, so a crafted Flate stream cannot OOM `lopdf::decompressed_content`.
        let preflight_cap = if has_decode_parms {
            max_bytes.saturating_mul(2)
        } else {
            max_bytes
        };
        let mut decoder = flate2::read::ZlibDecoder::new(stream.content.as_slice());
        let mut out = Vec::new();
        decoder
            .by_ref()
            .take(preflight_cap as u64 + 1)
            .read_to_end(&mut out)?;
        if out.len() > preflight_cap {
            bail!("PDF FlateDecode stream exceeded safety decompression limit ({max_bytes} bytes)");
        }
        if !has_decode_parms {
            return Ok(out);
        }
        let decoded = stream.decompressed_content()?;
        if decoded.len() > max_bytes {
            bail!("PDF stream exceeded safety decompression limit ({max_bytes} bytes)");
        }
        return Ok(decoded);
    }
    if filters.iter().all(|f| matches!(f.as_str(), "ASCIIHexDecode" | "ASCII85Decode")) {
        // ASCII hex/base85 decoding only shrinks payloads; bounding input size bounds output size.
        if stream.content.len() > max_bytes.saturating_mul(2) {
            bail!("PDF ASCII-encoded stream exceeded safety size limit ({max_bytes} bytes)");
        }
        let out = stream.decompressed_content()?;
        if out.len() > max_bytes {
            bail!("PDF stream exceeded safety decompression limit ({max_bytes} bytes)");
        }
        return Ok(out);
    }
    bail!(
        "PDF image stream uses unsupported filter chain ({}) for bounded decompression",
        filters.join(", ")
    );
}

fn resolve_pdf_colorspace(
    doc: &PdfDocument,
    stream: &PdfStream,
) -> (usize, bool, Option<Vec<u8>>) {
    let Ok(cs_obj) = stream.dict.get(b"ColorSpace") else {
        return (3, false, None);
    };
    let cs_resolved = match cs_obj {
        PdfObject::Reference(id) => doc.get_object(*id).ok().unwrap_or(cs_obj),
        other => other,
    };
    match cs_resolved {
        PdfObject::Name(n) => match n.as_slice() {
            b"DeviceGray" | b"CalGray" => (1, false, None),
            b"DeviceCMYK" => (4, true, None),
            _ => (3, false, None),
        },
        PdfObject::Array(arr) if !arr.is_empty() => {
            let tag = arr[0].as_name().ok();
            match tag {
                Some(b"ICCBased") if arr.len() >= 2 => {
                    if let Ok(icc_id) = arr[1].as_reference()
                        && let Ok(icc_stream) = doc.get_object(icc_id).and_then(PdfObject::as_stream)
                        && let Ok(n) = icc_stream.dict.get(b"N").and_then(PdfObject::as_i64)
                    {
                        return match n {
                            1 => (1, false, None),
                            4 => (4, true, None),
                            _ => (3, false, None),
                        };
                    }
                    (3, false, None)
                }
                Some(b"Indexed") if arr.len() >= 4 => {
                    let lookup = match &arr[3] {
                        PdfObject::String(bytes, _) => Some(bytes.clone()),
                        PdfObject::Reference(id) => doc
                            .get_object(*id)
                            .ok()
                            .and_then(|o| match o {
                                PdfObject::String(bytes, _) => Some(bytes.clone()),
                                PdfObject::Stream(st) => {
                                    if pdf_stream_filters(st).is_empty() {
                                        (st.content.len() <= 64 * 1024).then(|| st.content.clone())
                                    } else {
                                        decompress_pdf_stream_bounded(st, 64 * 1024).ok()
                                    }
                                }
                                _ => None,
                            }),
                        _ => None,
                    };
                    (1, false, lookup)
                }
                Some(b"CalGray") => (1, false, None),
                Some(b"DeviceCMYK") => (4, true, None),
                _ => (3, false, None),
            }
        }
        _ => (3, false, None),
    }
}

// ---------------------------------------------------------------------------
// DOCX extraction (`zip` + `quick-xml`, preserving page breaks & tables)
// ---------------------------------------------------------------------------

fn extract_docx_pages(path: &Path) -> anyhow::Result<Vec<DocumentUnit>> {
    check_file_size_limit(path, MAX_SPREADSHEET_FILE_BYTES, "DOCX")?;
    let mut archive = open_validated_zip_archive(path, "DOCX")?;

    let doc_xml = read_zip_entry_string(&mut archive, "word/document.xml")?
        .ok_or_else(|| anyhow::anyhow!("DOCX archive is missing word/document.xml"))?;
    let footnotes = match read_zip_entry_string(&mut archive, "word/footnotes.xml")? {
        Some(xml) => extract_docx_footnotes(&xml)?,
        None => Vec::new(),
    };
    let doc_rels = read_zip_entry_string(&mut archive, "word/_rels/document.xml.rels")?
        .map(|xml| build_ooxml_image_rels_map("word/document.xml", &xml))
        .unwrap_or_default();

    let (raw_pages, page_img_refs) = parse_docx_document_xml_with_images(&doc_xml)?;
    let mut units = Vec::with_capacity(raw_pages.len().max(1));
    let mut img_cache: HashMap<String, Option<DocumentImageRef>> = HashMap::new();
    let mut img_budget = MAX_ARCHIVE_TOTAL_BYTES;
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
        let images = resolve_zip_image_refs(
            &mut archive,
            &doc_rels,
            page_img_refs.get(idx).map(Vec::as_slice).unwrap_or(&[]),
            &mut img_cache,
            &mut img_budget,
        );
        units.push(DocumentUnit {
            index: page_num,
            label: format!("Page {page_num}"),
            short_cite: format!("p. {page_num}"),
            title,
            text,
            notes,
            char_count,
            images,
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
            images: Vec::new(),
        });
    }
    Ok(units)
}

fn extract_docx_image(
    path: &Path,
    page_num: usize,
    image_index: usize,
) -> anyhow::Result<ExtractedDocumentImage> {
    check_file_size_limit(path, MAX_SPREADSHEET_FILE_BYTES, "DOCX")?;
    let mut archive = open_validated_zip_archive(path, "DOCX")?;

    let doc_xml = read_zip_entry_string(&mut archive, "word/document.xml")?
        .ok_or_else(|| anyhow::anyhow!("DOCX archive is missing word/document.xml"))?;
    let doc_rels = read_zip_entry_string(&mut archive, "word/_rels/document.xml.rels")?
        .map(|xml| build_ooxml_image_rels_map("word/document.xml", &xml))
        .unwrap_or_default();

    let (raw_pages, page_img_refs) = parse_docx_document_xml_with_images(&doc_xml)?;
    let total_pages = raw_pages.len().max(1);
    if page_num > total_pages {
        bail!(
            "Page {page_num} is out of range for {} (available pages: 1..={total_pages}).",
            path.display()
        );
    }
    let refs = page_img_refs
        .get(page_num - 1)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    extract_zip_image_at(
        &mut archive,
        &doc_rels,
        refs,
        page_num,
        format!("Page {page_num}"),
        format!("p. {page_num}"),
        image_index,
    )
}

#[cfg(test)]
fn parse_docx_document_xml(xml: &str) -> anyhow::Result<Vec<String>> {
    Ok(parse_docx_document_xml_with_images(xml)?.0)
}

type OoxmlImageRef = (String, Option<String>);
pub(crate) type PptxSlidePlanEntry = (String, Option<String>, HashMap<String, String>);

fn parse_docx_document_xml_with_images(
    xml: &str,
) -> anyhow::Result<(Vec<String>, Vec<Vec<OoxmlImageRef>>)> {
    let mut reader = XmlReader::from_str(xml);
    let mut buf = Vec::new();
    let mut pages: Vec<String> = vec![String::new()];
    let mut page_images: Vec<Vec<(String, Option<String>)>> = vec![Vec::new()];

    let mut in_text = false;
    let mut table_depth = 0usize;
    let mut cell_depth = 0usize;
    let mut para_depth = 0usize;
    let mut para_stack: Vec<(String, Option<String>)> = Vec::new();
    let mut cur_para = String::new();
    let mut cur_style: Option<String> = None;
    let mut cur_row: Vec<String> = Vec::new();
    let mut cur_cell = String::new();
    let mut pending_alt: Option<String> = None;

    loop {
        let in_cell = cell_depth > 0;
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = local_xml_name(e.name().as_ref());
                match name.as_str() {
                    "t" => in_text = true,
                    "docPr" | "cNvPr" => {
                        if let Some(alt) = extract_ooxml_alt_attr(&e) {
                            pending_alt = Some(alt);
                        }
                    }
                    "blip" | "imagedata" => {
                        if let Some(rid) = extract_ooxml_embed_rid(&e) {
                            page_images
                                .last_mut()
                                .unwrap()
                                .push((rid, pending_alt.take()));
                        }
                    }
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
                            if local_xml_name(attr.key.as_ref()) == "val" {
                                cur_style = Some(attr.value.into_owned());
                            }
                        }
                    }
                    "br" => {
                        let is_page = e.attributes().flatten().any(|a| {
                            local_xml_name(a.key.as_ref()) == "type"
                                && a.value.eq_ignore_ascii_case("page")
                        });
                        if is_page {
                            if !cur_para.trim().is_empty() {
                                push_docx_paragraph(pages.last_mut().unwrap(), &cur_para, cur_style.as_deref());
                                cur_para.clear();
                            }
                            pages.push(String::new());
                            page_images.push(Vec::new());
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
                        if !pages.last().unwrap().trim().is_empty()
                            || !page_images.last().unwrap().is_empty()
                        {
                            pages.push(String::new());
                            page_images.push(Vec::new());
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
                    "docPr" | "cNvPr" => {
                        if let Some(alt) = extract_ooxml_alt_attr(&e) {
                            pending_alt = Some(alt);
                        }
                    }
                    "blip" | "imagedata" => {
                        if let Some(rid) = extract_ooxml_embed_rid(&e) {
                            page_images
                                .last_mut()
                                .unwrap()
                                .push((rid, pending_alt.take()));
                        }
                    }
                    "pStyle" => {
                        for attr in e.attributes().flatten() {
                            if local_xml_name(attr.key.as_ref()) == "val" {
                                cur_style = Some(attr.value.into_owned());
                            }
                        }
                    }
                    "br" => {
                        let is_page = e.attributes().flatten().any(|a| {
                            local_xml_name(a.key.as_ref()) == "type"
                                && a.value.eq_ignore_ascii_case("page")
                        });
                        if is_page {
                            if !cur_para.trim().is_empty() {
                                push_docx_paragraph(pages.last_mut().unwrap(), &cur_para, cur_style.as_deref());
                                cur_para.clear();
                            }
                            pages.push(String::new());
                            page_images.push(Vec::new());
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
                        if !pages.last().unwrap().trim().is_empty()
                            || !page_images.last().unwrap().is_empty()
                        {
                            pages.push(String::new());
                            page_images.push(Vec::new());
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
                let t = e.xml_content(quick_xml::XmlVersion::Implicit1_0);
                if in_cell {
                    cur_cell.push_str(&t);
                } else {
                    cur_para.push_str(&t);
                }
            }
            Ok(Event::GeneralRef(e)) if in_text => {
                let target = if in_cell { &mut cur_cell } else { &mut cur_para };
                append_xml_general_ref(&e, target);
            }
            Ok(Event::CData(e)) if in_text => {
                let t = e.xml_content(quick_xml::XmlVersion::Implicit1_0);
                if in_cell {
                    cur_cell.push_str(&t);
                } else {
                    cur_para.push_str(&t);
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

    // Remove trailing empty page if a trailing page break occurred (with no text or images).
    while pages.len() > 1
        && pages.last().is_some_and(|p| p.trim().is_empty())
        && page_images.last().is_some_and(Vec::is_empty)
    {
        pages.pop();
        page_images.pop();
    }
    Ok((pages, page_images))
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
                            && (a.value.as_ref() == "separator"
                                || a.value.as_ref() == "continuationSeparator")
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
                cur.push_str(&e.xml_content(quick_xml::XmlVersion::Implicit1_0));
            }
            Ok(Event::GeneralRef(e)) if in_fn && in_t => {
                append_xml_general_ref(&e, &mut cur);
            }
            Ok(Event::CData(e)) if in_fn && in_t => {
                cur.push_str(&e.xml_content(quick_xml::XmlVersion::Implicit1_0));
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
    check_file_size_limit(path, MAX_SPREADSHEET_FILE_BYTES, "PPTX")?;
    let mut archive = open_validated_zip_archive(path, "PPTX")?;

    let mut total_bytes = 0usize;
    let slide_plan = resolve_pptx_slide_plan(&mut archive, &mut total_bytes)?;

    let mut units = Vec::with_capacity(slide_plan.len());
    let mut img_cache: HashMap<String, Option<DocumentImageRef>> = HashMap::new();
    let mut img_budget = MAX_ARCHIVE_TOTAL_BYTES;
    for (idx, (entry_name, notes_name, slide_img_rels)) in slide_plan.into_iter().enumerate() {
        let slide_num = idx + 1;
        let xml = read_zip_entry_string(&mut archive, &entry_name)?.unwrap_or_default();
        total_bytes = total_bytes.saturating_add(xml.len());
        if total_bytes > MAX_ARCHIVE_TOTAL_BYTES {
            bail!(
                "PPTX archive decompressed XML exceeded safety limit ({} MiB)",
                MAX_ARCHIVE_TOTAL_BYTES / (1024 * 1024)
            );
        }
        let (paragraphs, slide_blips) = extract_drawingml_content(&xml)?;
        let title = paragraphs.first().cloned();
        let text = normalize_extracted_text(&paragraphs.join("\n"));
        let images = resolve_zip_image_refs(
            &mut archive,
            &slide_img_rels,
            &slide_blips,
            &mut img_cache,
            &mut img_budget,
        );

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
            images,
        });
    }
    Ok(units)
}

fn extract_pptx_image(
    path: &Path,
    slide_num: usize,
    image_index: usize,
) -> anyhow::Result<ExtractedDocumentImage> {
    check_file_size_limit(path, MAX_SPREADSHEET_FILE_BYTES, "PPTX")?;
    let mut archive = open_validated_zip_archive(path, "PPTX")?;

    let mut total_bytes = 0usize;
    let slide_plan = resolve_pptx_slide_plan(&mut archive, &mut total_bytes)?;
    let Some((entry_name, _, slide_img_rels)) = slide_plan.get(slide_num - 1) else {
        bail!(
            "Slide {slide_num} is out of range for {} (available slides: 1..={}).",
            path.display(),
            slide_plan.len()
        );
    };
    let xml = read_zip_entry_string(&mut archive, entry_name)?.unwrap_or_default();
    let (_, slide_blips) = extract_drawingml_content(&xml)?;
    extract_zip_image_at(
        &mut archive,
        slide_img_rels,
        &slide_blips,
        slide_num,
        format!("Slide {slide_num}"),
        format!("slide {slide_num}"),
        image_index,
    )
}

/// Resolves PPTX slides in presentation order (`ppt/presentation.xml` +
/// `ppt/_rels/presentation.xml.rels`) and pairs each slide with its linked speaker notes part
/// (`ppt/slides/_rels/<slide>.rels`) and image relationships, falling back to numeric filename
/// order only when OOXML relationship files are absent.
pub(crate) fn resolve_pptx_slide_plan(
    archive: &mut zip::ZipArchive<File>,
    total_bytes: &mut usize,
) -> anyhow::Result<Vec<PptxSlidePlanEntry>> {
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
        let (notes_path, img_rels) = match read_zip_entry_string(archive, &rels_path)? {
            Some(rels_xml) => {
                *total_bytes = total_bytes.saturating_add(rels_xml.len());
                if *total_bytes > MAX_ARCHIVE_TOTAL_BYTES {
                    bail!(
                        "PPTX archive decompressed XML exceeded safety limit ({} MiB)",
                        MAX_ARCHIVE_TOTAL_BYTES / (1024 * 1024)
                    );
                }
                let img_map = build_ooxml_image_rels_map(&slide_path, &rels_xml);
                let notes = parse_ooxml_rels(&rels_xml)
                    .into_iter()
                    .find(|(_, rel_type, _)| rel_type.ends_with("/notesSlide"))
                    .map(|(_, _, target)| resolve_ooxml_target(&slide_path, &target));
                (notes, img_map)
            }
            None => (
                slide_path
                    .strip_prefix("ppt/slides/slide")
                    .and_then(|rest| rest.strip_suffix(".xml"))
                    .and_then(|num| num.parse::<usize>().ok())
                    .map(|num| format!("ppt/notesSlides/notesSlide{num}.xml")),
                HashMap::new(),
            ),
        };
        plan.push((slide_path, notes_path, img_rels));
    }
    Ok(plan)
}

pub(crate) fn ooxml_rels_path_for(part_path: &str) -> String {
    match part_path.rsplit_once('/') {
        Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
        None => format!("_rels/{part_path}.rels"),
    }
}

pub(crate) fn resolve_ooxml_target(base_part: &str, target: &str) -> String {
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

pub(crate) fn parse_ooxml_rels(xml: &str) -> Vec<(String, String, String)> {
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
                            && attr.key.as_ref() != "id"
                        {
                            out.push(attr.value.into_owned());
                        }
                    }
                }
            }
            Ok(Event::Empty(ref e)) => {
                if in_sld_id_lst && local_xml_name(e.name().as_ref()) == "sldId" {
                    for attr in e.attributes().flatten() {
                        if local_xml_name(attr.key.as_ref()) == "id"
                            && attr.key.as_ref() != "id"
                        {
                            out.push(attr.value.into_owned());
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
    Ok(extract_drawingml_content(xml)?.0)
}

fn extract_drawingml_content(
    xml: &str,
) -> anyhow::Result<(Vec<String>, Vec<OoxmlImageRef>)> {
    let mut reader = XmlReader::from_str(xml);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    let mut blips: Vec<(String, Option<String>)> = Vec::new();
    let mut in_p = false;
    let mut in_t = false;
    let mut cur = String::new();
    let mut pending_alt: Option<String> = None;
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
                } else if name == "cNvPr" || name == "docPr" {
                    if let Some(alt) = extract_ooxml_alt_attr(&e) {
                        pending_alt = Some(alt);
                    }
                } else if name == "blip"
                    && let Some(rid) = extract_ooxml_embed_rid(&e)
                {
                    blips.push((rid, pending_alt.take()));
                }
            }
            Ok(Event::Empty(e)) => {
                let name = local_xml_name(e.name().as_ref());
                if name == "br" && in_p {
                    cur.push('\n');
                } else if name == "cNvPr" || name == "docPr" {
                    if let Some(alt) = extract_ooxml_alt_attr(&e) {
                        pending_alt = Some(alt);
                    }
                } else if name == "blip"
                    && let Some(rid) = extract_ooxml_embed_rid(&e)
                {
                    blips.push((rid, pending_alt.take()));
                }
            }
            Ok(Event::Text(e)) if in_p && in_t => {
                cur.push_str(&e.xml_content(quick_xml::XmlVersion::Implicit1_0));
            }
            Ok(Event::GeneralRef(e)) if in_p && in_t => {
                append_xml_general_ref(&e, &mut cur);
            }
            Ok(Event::CData(e)) if in_p && in_t => {
                cur.push_str(&e.xml_content(quick_xml::XmlVersion::Implicit1_0));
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
    Ok((out, blips))
}

// ---------------------------------------------------------------------------
// Spreadsheet extraction (`calamine`: `.xlsx`, `.xls`, `.xlsb`, `.ods`)
// ---------------------------------------------------------------------------

/// Columns of one sheet the document reader prints per row.
const MAX_READER_COLS: usize = 512;
/// Non-empty rows of one sheet the document reader prints.
const MAX_TOTAL_ROWS_PER_SHEET: usize = 50_000;

/// The rows of one sheet the document reader prints, with the sheet's full extent.
#[derive(Debug, Default)]
struct SheetText {
    total_rows: usize,
    total_cols: usize,
    /// (1-based row number, cell texts) for non-empty rows.
    rows: Vec<(usize, Vec<String>)>,
    truncated_rows: bool,
    truncated_cols: bool,
}

fn reader_cell_text(cell: &Data) -> String {
    format_calamine_cell(cell).replace('|', "\\|")
}

/// Rows of an already parsed (and size-bounded) sheet.
fn sheet_text_from_range(range: &calamine::Range<Data>) -> SheetText {
    let (total_rows, total_cols) = range.get_size();
    let row_offset = range.start().map(|(r, _)| r as usize).unwrap_or(0);
    let mut out = SheetText {
        total_rows,
        total_cols,
        truncated_cols: total_cols > MAX_READER_COLS,
        ..SheetText::default()
    };
    for (r_idx, row) in range.rows().enumerate() {
        if row.iter().all(|c| matches!(c, Data::Empty)) {
            continue;
        }
        if out.rows.len() >= MAX_TOTAL_ROWS_PER_SHEET {
            out.truncated_rows = true;
            break;
        }
        let cells = row.iter().take(MAX_READER_COLS).map(reader_cell_text).collect();
        out.rows.push((row_offset + r_idx + 1, cells));
    }
    out
}

/// Rows of a sheet from a row-ordered cell stream (XLSX/XLSB), keeping only the printed cells:
/// a few-KB file with cells at A1 and XFD1048576 must not allocate the grid between them.
fn sheet_text_from_stream<'a>(
    mut next: impl FnMut() -> anyhow::Result<Option<calamine::Cell<calamine::DataRef<'a>>>>,
) -> anyhow::Result<SheetText> {
    use crate::sheet_open::MAX_STREAMED_CELLS;
    // (row, col, text) for cells that may be printed; the leftmost column is only known at the end.
    let mut kept: Vec<(usize, usize, String)> = Vec::new();
    let mut kept_rows = 0usize;
    let mut last_kept_row: Option<usize> = None;
    let mut top: Option<usize> = None;
    let mut left = usize::MAX;
    let (mut bottom, mut right) = (0usize, 0usize);
    let mut truncated_rows = false;
    let mut visited = 0usize;
    while let Some(cell) = next()? {
        visited += 1;
        if visited > MAX_STREAMED_CELLS {
            truncated_rows = true;
            break;
        }
        let value = Data::from(cell.get_value().clone());
        if matches!(value, Data::Empty) {
            continue;
        }
        let (r, c) = cell.get_position();
        let (r, c) = (r as usize, c as usize);
        top.get_or_insert(r);
        bottom = bottom.max(r);
        right = right.max(c);
        if last_kept_row != Some(r) {
            if kept_rows >= MAX_TOTAL_ROWS_PER_SHEET {
                truncated_rows = true;
                continue;
            }
            kept_rows += 1;
            last_kept_row = Some(r);
        }
        if c < left {
            left = c;
            kept.retain(|&(_, kc, _)| kc < left + MAX_READER_COLS);
        }
        if c < left + MAX_READER_COLS {
            kept.push((r, c, reader_cell_text(&value)));
        }
    }
    let Some(top) = top else {
        return Ok(SheetText::default());
    };
    let total_cols = right - left + 1;
    let width = total_cols.min(MAX_READER_COLS);
    let mut rows: Vec<(usize, Vec<String>)> = Vec::with_capacity(kept_rows);
    for (r, c, text) in kept {
        if rows.last().is_none_or(|(n, _)| *n != r + 1) {
            rows.push((r + 1, vec![String::new(); width]));
        }
        if let Some(slot) = rows.last_mut().and_then(|(_, cells)| cells.get_mut(c - left)) {
            *slot = text;
        }
    }
    Ok(SheetText {
        total_rows: bottom - top + 1,
        total_cols,
        rows,
        truncated_rows,
        truncated_cols: total_cols > MAX_READER_COLS,
    })
}

fn extract_spreadsheet_sheets(path: &Path) -> anyhow::Result<Vec<DocumentUnit>> {
    let mut wb = crate::sheet_open::open_spreadsheet(path)?;
    let sheet_names = wb.sheet_names().to_vec();
    let xlsx_sheet_images = collect_xlsx_sheet_image_refs(path)?;
    let mut units = Vec::with_capacity(sheet_names.len());
    const CHUNK_ROWS: usize = 200;

    for name in sheet_names {
        let sheet = match &mut wb {
            calamine::Sheets::Xlsx(x) => x
                .worksheet_cells_reader(&name)
                .map_err(anyhow::Error::from)
                .and_then(|mut r| sheet_text_from_stream(|| r.next_cell().map_err(anyhow::Error::from))),
            calamine::Sheets::Xlsb(x) => x
                .worksheet_cells_reader(&name)
                .map_err(anyhow::Error::from)
                .and_then(|mut r| sheet_text_from_stream(|| r.next_cell().map_err(anyhow::Error::from))),
            _ => wb
                .worksheet_range(&name)
                .map(|range| sheet_text_from_range(&range))
                .map_err(anyhow::Error::from),
        };
        let Ok(sheet) = sheet else {
            continue;
        };
        let sheet_images = xlsx_sheet_images.get(&name).cloned().unwrap_or_default();
        let SheetText {
            total_rows,
            total_cols,
            rows: non_empty,
            truncated_rows: truncated_total,
            truncated_cols,
        } = sheet;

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
                images: sheet_images,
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
            if truncated_cols && c_idx + 1 == total_chunks {
                out.push_str(&format!(
                    "\n_… columns beyond the first {MAX_READER_COLS} omitted (sheet has {total_cols} columns)._\n"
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
            let chunk_images = if c_idx == 0 {
                sheet_images.clone()
            } else {
                Vec::new()
            };
            units.push(DocumentUnit {
                index: unit_index,
                label,
                short_cite,
                title,
                text: out,
                notes: None,
                char_count,
                images: chunk_images,
            });
        }
    }
    Ok(units)
}

type XlsxSheetMediaMap = HashMap<String, Vec<(String, Option<String>)>>;

fn collect_xlsx_sheet_media_entries(
    archive: &mut zip::ZipArchive<File>,
) -> anyhow::Result<XlsxSheetMediaMap> {
    collect_xlsx_sheet_media_entries_with_budget(archive, MAX_ARCHIVE_TOTAL_BYTES)
}

fn collect_xlsx_sheet_media_entries_with_budget(
    archive: &mut zip::ZipArchive<File>,
    max_total_bytes: usize,
) -> anyhow::Result<XlsxSheetMediaMap> {
    let mut out: XlsxSheetMediaMap = HashMap::new();
    let mut total_bytes = 0usize;
    let Some(wb_xml) =
        read_zip_entry_string_budgeted(archive, "xl/workbook.xml", &mut total_bytes, max_total_bytes)?
    else {
        return Ok(out);
    };
    let Some(wb_rels_xml) = read_zip_entry_string_budgeted(
        archive,
        "xl/_rels/workbook.xml.rels",
        &mut total_bytes,
        max_total_bytes,
    )?
    else {
        return Ok(out);
    };
    let wb_rels = parse_ooxml_rels(&wb_rels_xml);
    let sheets = parse_xlsx_workbook_sheets(&wb_xml);

    for (sheet_name, sheet_rid) in sheets {
        let Some((_, _, target)) = wb_rels.iter().find(|(id, _, _)| id == &sheet_rid) else {
            continue;
        };
        let sheet_path = resolve_ooxml_target("xl/workbook.xml", target);
        let sheet_rels_path = ooxml_rels_path_for(&sheet_path);
        let Some(sheet_rels_xml) = read_zip_entry_string_budgeted(
            archive,
            &sheet_rels_path,
            &mut total_bytes,
            max_total_bytes,
        )?
        else {
            continue;
        };
        let drawing_targets: Vec<String> = parse_ooxml_rels(&sheet_rels_xml)
            .into_iter()
            .filter(|(_, rel_type, _)| rel_type.ends_with("/drawing"))
            .map(|(_, _, t)| resolve_ooxml_target(&sheet_path, &t))
            .collect();

        let mut entries = Vec::new();
        for drawing_path in drawing_targets {
            let draw_rels_path = ooxml_rels_path_for(&drawing_path);
            let Some(draw_rels_xml) = read_zip_entry_string_budgeted(
                archive,
                &draw_rels_path,
                &mut total_bytes,
                max_total_bytes,
            )?
            else {
                continue;
            };
            let img_rels = build_ooxml_image_rels_map(&drawing_path, &draw_rels_xml);
            let Some(draw_xml) = read_zip_entry_string_budgeted(
                archive,
                &drawing_path,
                &mut total_bytes,
                max_total_bytes,
            )?
            else {
                continue;
            };
            if let Ok((_, blips)) = extract_drawingml_content(&draw_xml) {
                for (rid, alt) in blips {
                    if let Some(media_path) = img_rels.get(&rid) {
                        entries.push((media_path.clone(), alt));
                    }
                }
            }
        }
        if !entries.is_empty() {
            out.insert(sheet_name, entries);
        }
    }
    Ok(out)
}

fn parse_xlsx_workbook_sheets(xml: &str) -> Vec<(String, String)> {
    let mut reader = XmlReader::from_str(xml);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e))
                if local_xml_name(e.name().as_ref()) == "sheet" =>
            {
                let mut name = None;
                let mut rid = None;
                for attr in e.attributes().flatten() {
                    let key_local = local_xml_name(attr.key.as_ref());
                    let Ok(val) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0) else {
                        continue;
                    };
                    if key_local == "name" {
                        name = Some(val.into_owned());
                    } else if key_local == "id" && attr.key.as_ref() != "id" {
                        rid = Some(val.into_owned());
                    }
                }
                if let (Some(n), Some(r)) = (name, rid) {
                    out.push((n, r));
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn collect_xlsx_sheet_image_refs(
    path: &Path,
) -> anyhow::Result<HashMap<String, Vec<DocumentImageRef>>> {
    let is_xlsx = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("xlsx"));
    if !is_xlsx {
        return Ok(HashMap::new());
    }
    let Ok(file) = File::open(path) else {
        return Ok(HashMap::new());
    };
    let Ok(mut archive) = zip::ZipArchive::new(file) else {
        return Ok(HashMap::new());
    };
    let media_map = collect_xlsx_sheet_media_entries(&mut archive)?;
    let mut img_cache: HashMap<String, Option<DocumentImageRef>> = HashMap::new();
    let mut img_budget = MAX_ARCHIVE_TOTAL_BYTES;
    let mut out = HashMap::new();
    for (sheet_name, media_list) in media_map {
        let mut refs = Vec::new();
        for (media_path, alt) in media_list {
            if let Some(img_ref) = probe_zip_image_ref_cached(
                &mut archive,
                refs.len() + 1,
                &media_path,
                alt,
                &mut img_cache,
                &mut img_budget,
            ) {
                refs.push(img_ref);
            }
        }
        if !refs.is_empty() {
            out.insert(sheet_name, refs);
        }
    }
    Ok(out)
}

fn extract_xlsx_image(
    path: &Path,
    unit_index: usize,
    image_index: usize,
) -> anyhow::Result<ExtractedDocumentImage> {
    let is_xlsx = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("xlsx"));
    if !is_xlsx {
        bail!("Embedded image extraction for spreadsheets is currently supported for `.xlsx` files.");
    }
    let units = extract_spreadsheet_sheets(path)?;
    let Some(unit) = units.iter().find(|u| u.index == unit_index) else {
        bail!(
            "Sheet unit {unit_index} is out of range for {} (available units: 1..={}).",
            path.display(),
            units.len()
        );
    };
    if unit.images.is_empty() {
        bail!("{} contains no embedded images.", unit.label);
    }
    let sheet_name = unit
        .short_cite
        .strip_prefix("sheet \"")
        .map(|rest| match rest.rsplit_once("\" rows ") {
            Some((name, _)) => name,
            None => rest.strip_suffix('"').unwrap_or(rest),
        })
        .unwrap_or("");
    let file =
        File::open(path).with_context(|| format!("opening XLSX file {}", path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .with_context(|| format!("reading XLSX zip archive {}", path.display()))?;
    let media_map = collect_xlsx_sheet_media_entries(&mut archive)?;
    let entries = media_map
        .get(sheet_name)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut valid_entries = Vec::new();
    let mut remaining_budget = MAX_ARCHIVE_TOTAL_BYTES;
    let mut probe_cache = HashMap::new();
    for (media_path, alt) in entries {
        if remaining_budget == 0 && !probe_cache.contains_key(media_path.as_str()) {
            break;
        }
        if let Some(info) = probe_zip_image_ref_cached(
            &mut archive,
            valid_entries.len() + 1,
            media_path,
            alt.clone(),
            &mut probe_cache,
            &mut remaining_budget,
        ) {
            valid_entries.push((media_path.clone(), info));
        }
    }
    if valid_entries.is_empty() {
        bail!("{} contains no embedded images.", unit.label);
    }
    let Some((media_path, info)) = valid_entries.get(image_index - 1) else {
        bail!(
            "Image {image_index} is out of range on {} (available images: 1..={}).",
            unit.label,
            valid_entries.len()
        );
    };
    let bytes = read_zip_entry_bytes(&mut archive, media_path, MAX_IMAGE_ENTRY_BYTES)?
        .ok_or_else(|| anyhow::anyhow!("XLSX image entry '{media_path}' was not found."))?;
    Ok(ExtractedDocumentImage {
        unit_index,
        unit_label: unit.label.clone(),
        unit_short_cite: unit.short_cite.clone(),
        info: info.clone(),
        bytes,
    })
}

pub(crate) fn format_calamine_cell(cell: &Data) -> String {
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
    let file =
        File::open(path).with_context(|| format!("opening CSV file {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_CSV_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading CSV file {}", path.display()))?;
    if bytes.len() as u64 > MAX_CSV_FILE_BYTES {
        bail!(
            "CSV file {} exceeds safety limit ({} MiB)",
            path.display(),
            MAX_CSV_FILE_BYTES / (1024 * 1024)
        );
    }
    let raw = String::from_utf8(bytes)
        .with_context(|| format!("decoding CSV file {} as UTF-8", path.display()))?;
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
            images: Vec::new(),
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
            images: Vec::new(),
        });
    }
    Ok(units)
}

fn sanitize_md_table_cell(s: &str) -> String {
    s.replace("\r\n", " ")
        .replace(['\r', '\n'], " ")
        .replace('|', "\\|")
}

pub(crate) fn parse_csv_records(raw: &str, delim: char) -> Vec<Vec<String>> {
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

pub(crate) const MAX_ZIP_ENTRY_BYTES: u64 = 32 * 1024 * 1024;
pub(crate) const MAX_ARCHIVE_TOTAL_BYTES: usize = 128 * 1024 * 1024;
pub(crate) const MAX_CSV_FILE_BYTES: u64 = 32 * 1024 * 1024;

pub(crate) fn check_file_size_limit(path: &Path, max_bytes: u64, label: &str) -> anyhow::Result<()> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("reading metadata for {label} file {}", path.display()))?;
    if meta.len() > max_bytes {
        bail!(
            "{label} file {} exceeds safety limit ({} MiB)",
            path.display(),
            max_bytes / (1024 * 1024)
        );
    }
    Ok(())
}

pub(crate) fn open_validated_zip_archive(path: &Path, label: &str) -> anyhow::Result<zip::ZipArchive<File>> {
    let file = File::open(path)
        .with_context(|| format!("opening {label} archive {}", path.display()))?;
    let archive = zip::ZipArchive::new(file)
        .with_context(|| format!("reading {label} zip archive {}", path.display()))?;
    let entry_count = archive.len();
    if entry_count > MAX_ZIP_ARCHIVE_ENTRIES {
        bail!(
            "{label} archive contains too many entries ({entry_count} > {MAX_ZIP_ARCHIVE_ENTRIES})"
        );
    }
    let mut total_uncompressed: u64 = 0;
    for i in 0..entry_count {
        let entry = archive
            .by_index_data(i)
            .with_context(|| format!("inspecting {label} archive central directory entry {i}"))?;
        total_uncompressed = total_uncompressed.saturating_add(entry.size());
        if total_uncompressed > MAX_ARCHIVE_TOTAL_BYTES as u64 {
            bail!(
                "{label} archive declared uncompressed size exceeds safety limit ({} MiB)",
                MAX_ARCHIVE_TOTAL_BYTES / (1024 * 1024)
            );
        }
    }
    Ok(archive)
}

/// Streams every entry in a ZIP archive into `std::io::sink()` while enforcing a hard cap on
/// actual decompressed bytes, defeating ZIP bombs whose central directory headers lie about
/// `uncompressed_size` before handing the file to a third-party parser like `calamine`.
pub(crate) fn verify_zip_inflated_bytes_bounded(
    archive: &mut zip::ZipArchive<File>,
    label: &str,
    max_total_bytes: u64,
) -> anyhow::Result<()> {
    let mut total_inflated: u64 = 0;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .with_context(|| format!("reading {label} archive entry {i}"))?;
        if entry.is_dir() {
            continue;
        }
        let remaining = max_total_bytes.saturating_sub(total_inflated);
        let mut limited = entry.take(remaining.saturating_add(1));
        let copied = std::io::copy(&mut limited, &mut std::io::sink())
            .with_context(|| format!("verifying inflated size of {label} entry {i}"))?;
        total_inflated = total_inflated.saturating_add(copied);
        if total_inflated > max_total_bytes {
            bail!(
                "{label} archive actual decompressed size exceeds safety limit ({} MiB)",
                max_total_bytes / (1024 * 1024)
            );
        }
    }
    Ok(())
}

fn read_zip_entry_string_budgeted(
    archive: &mut zip::ZipArchive<File>,
    name: &str,
    total_bytes: &mut usize,
    max_total_bytes: usize,
) -> anyhow::Result<Option<String>> {
    let remaining = max_total_bytes.saturating_sub(*total_bytes);
    let cap = (remaining as u64).min(MAX_ZIP_ENTRY_BYTES);
    match archive.by_name(name) {
        Ok(entry) => {
            let mut limited = entry.take(cap + 1);
            let mut bytes = Vec::new();
            limited.read_to_end(&mut bytes)?;
            if bytes.len() as u64 > cap {
                bail!(
                    "Archive entry '{name}' exceeds safety decompression limit ({} MiB total / {} MiB entry)",
                    max_total_bytes / (1024 * 1024),
                    MAX_ZIP_ENTRY_BYTES / (1024 * 1024)
                );
            }
            *total_bytes = total_bytes.saturating_add(bytes.len());
            let s = String::from_utf8(bytes)
                .with_context(|| format!("decoding UTF-8 archive entry '{name}'"))?;
            Ok(Some(s))
        }
        Err(zip::result::ZipError::FileNotFound) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn append_xml_general_ref(e: &quick_xml::events::BytesRef<'_>, out: &mut String) {
    if let Ok(Some(ch)) = e.resolve_char_ref() {
        out.push(ch);
    } else if let Some(resolved) =
        quick_xml::escape::resolve_predefined_entity(&e.xml_content(quick_xml::XmlVersion::Implicit1_0))
    {
        out.push_str(resolved);
    }
}

pub(crate) fn read_zip_entry_bytes(
    archive: &mut zip::ZipArchive<File>,
    name: &str,
    max_bytes: u64,
) -> anyhow::Result<Option<Vec<u8>>> {
    match archive.by_name(name) {
        Ok(entry) => {
            let mut limited = entry.take(max_bytes + 1);
            let mut bytes = Vec::new();
            limited.read_to_end(&mut bytes)?;
            if bytes.len() as u64 > max_bytes {
                bail!(
                    "Archive entry '{name}' exceeds safety decompression limit ({} MiB)",
                    max_bytes / (1024 * 1024)
                );
            }
            Ok(Some(bytes))
        }
        Err(zip::result::ZipError::FileNotFound) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn build_ooxml_image_rels_map(base_part: &str, rels_xml: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (id, rel_type, target) in parse_ooxml_rels(rels_xml) {
        if rel_type.ends_with("/image") || target.contains("media/") {
            map.insert(id, resolve_ooxml_target(base_part, &target));
        }
    }
    map
}

fn extract_ooxml_embed_rid(e: &quick_xml::events::BytesStart<'_>) -> Option<String> {
    for attr in e.attributes().flatten() {
        let local = local_xml_name(attr.key.as_ref());
        if (local == "embed" || local == "id")
            && let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
        {
            let s = v.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn extract_ooxml_alt_attr(e: &quick_xml::events::BytesStart<'_>) -> Option<String> {
    let mut descr = None;
    let mut title = None;
    let mut name = None;
    for attr in e.attributes().flatten() {
        let local = local_xml_name(attr.key.as_ref());
        let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0) else {
            continue;
        };
        let trimmed = v.trim();
        if trimmed.is_empty() {
            continue;
        }
        match local.as_str() {
            "descr" => descr = Some(trimmed.to_string()),
            "title" => title = Some(trimmed.to_string()),
            "name" => name = Some(trimmed.to_string()),
            _ => {}
        }
    }
    descr.or(title).or(name)
}

fn probe_zip_image_ref(
    archive: &mut zip::ZipArchive<File>,
    index: usize,
    media_path: &str,
    alt: Option<String>,
    max_bytes: u64,
) -> (Option<DocumentImageRef>, usize) {
    let Ok(entry) = archive.by_name(media_path) else {
        return (None, 0);
    };
    let mut limited = entry.take(max_bytes.saturating_add(1));
    let mut bytes = Vec::new();
    if limited.read_to_end(&mut bytes).is_err() {
        return (None, bytes.len());
    }
    let consumed = bytes.len();
    if consumed as u64 > max_bytes {
        return (None, consumed);
    }
    let Some(mime) = detect_image_mime(&bytes) else {
        return (None, consumed);
    };
    let (width, height) = inspect_image_bytes(&bytes)
        .ok()
        .map(|m| {
            (
                (m.technical.width > 0).then_some(m.technical.width),
                (m.technical.height > 0).then_some(m.technical.height),
            )
        })
        .unwrap_or((None, None));
    let name = media_path
        .rsplit('/')
        .next()
        .unwrap_or(media_path)
        .to_string();
    (
        Some(DocumentImageRef {
            index,
            name,
            mime_type: mime.to_string(),
            width,
            height,
            size_bytes: Some(bytes.len()),
            alt,
        }),
        consumed,
    )
}

fn probe_zip_image_ref_cached(
    archive: &mut zip::ZipArchive<File>,
    index: usize,
    media_path: &str,
    alt: Option<String>,
    cache: &mut HashMap<String, Option<DocumentImageRef>>,
    remaining_budget: &mut usize,
) -> Option<DocumentImageRef> {
    let cached = if let Some(entry) = cache.get(media_path) {
        entry.clone()
    } else {
        if *remaining_budget == 0 {
            return None;
        }
        let cap = (*remaining_budget as u64).min(MAX_IMAGE_ENTRY_BYTES);
        let (probed, consumed) = probe_zip_image_ref(archive, 0, media_path, None, cap);
        *remaining_budget = remaining_budget.saturating_sub(consumed);
        cache.insert(media_path.to_string(), probed.clone());
        probed
    };
    cached.map(|mut info| {
        info.index = index;
        info.alt = alt;
        info
    })
}

fn resolve_zip_image_refs(
    archive: &mut zip::ZipArchive<File>,
    rels_map: &HashMap<String, String>,
    blips: &[(String, Option<String>)],
    cache: &mut HashMap<String, Option<DocumentImageRef>>,
    remaining_budget: &mut usize,
) -> Vec<DocumentImageRef> {
    let mut out = Vec::new();
    for (rid, alt) in blips {
        if out.len() >= 32 {
            break;
        }
        let Some(media_path) = rels_map.get(rid) else {
            continue;
        };
        if let Some(img_ref) = probe_zip_image_ref_cached(
            archive,
            out.len() + 1,
            media_path,
            alt.clone(),
            cache,
            remaining_budget,
        ) {
            out.push(img_ref);
        }
    }
    out
}

fn extract_zip_image_at(
    archive: &mut zip::ZipArchive<File>,
    rels_map: &HashMap<String, String>,
    blips: &[(String, Option<String>)],
    unit_index: usize,
    unit_label: String,
    unit_short_cite: String,
    image_index: usize,
) -> anyhow::Result<ExtractedDocumentImage> {
    let mut resolved: Vec<(String, DocumentImageRef)> = Vec::new();
    let mut remaining_budget = MAX_ARCHIVE_TOTAL_BYTES;
    let mut probe_cache = HashMap::new();
    for (rid, alt) in blips {
        if resolved.len() >= 32 {
            break;
        }
        let Some(media_path) = rels_map.get(rid) else {
            continue;
        };
        if remaining_budget == 0 && !probe_cache.contains_key(media_path.as_str()) {
            continue;
        }
        if let Some(info) = probe_zip_image_ref_cached(
            archive,
            resolved.len() + 1,
            media_path,
            alt.clone(),
            &mut probe_cache,
            &mut remaining_budget,
        ) {
            resolved.push((media_path.clone(), info));
        }
    }
    if resolved.is_empty() {
        bail!("{unit_label} contains no supported embedded raster images.");
    }
    let Some((media_path, info)) = resolved.get(image_index - 1) else {
        bail!(
            "Image {image_index} is out of range on {unit_label} (available images: 1..={}).",
            resolved.len()
        );
    };
    let bytes = read_zip_entry_bytes(archive, media_path, MAX_IMAGE_ENTRY_BYTES)?
        .ok_or_else(|| anyhow::anyhow!("Archive image entry '{media_path}' was not found."))?;
    Ok(ExtractedDocumentImage {
        unit_index,
        unit_label,
        unit_short_cite,
        info: info.clone(),
        bytes,
    })
}

pub(crate) fn read_zip_entry_string(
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

fn local_xml_name(raw: &str) -> String {
    raw.rsplit(':').next().unwrap_or(raw).to_string()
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
    let mut seen = HashSet::new();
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
                if seen.insert(i) {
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
            if single <= max_index && seen.insert(single) {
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

fn extract_snippet(text: &str, lower: &str, lower_needle: &str, max_chars: usize) -> String {
    let Some(byte_pos) = lower.find(lower_needle) else {
        return truncate_str_chars(text, max_chars);
    };
    let half = max_chars / 2;
    let char_pos = lower[..byte_pos].chars().count();
    let start = char_pos.saturating_sub(half);
    let mut iter = text.chars().skip(start);
    let raw: String = iter.by_ref().take(max_chars).collect();
    if raw.is_empty() && !text.is_empty() {
        return truncate_str_chars(text, max_chars);
    }
    let has_more = iter.next().is_some();
    let mut snippet = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if start > 0 {
        snippet = format!("…{snippet}");
    }
    if has_more {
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

    #[test]
    fn round_trips_deck_images_to_pdf_and_extracts_them_back() {
        use crate::deck::{DeckImage, DeckImageFit, validate_deck};
        use crate::pdf_export::export_deck_to_pdf_with_base;

        let dir = std::env::temp_dir().join(format!("superviser-docs-pdf-img-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let assets = dir.join("assets");
        std::fs::create_dir_all(&assets).unwrap();

        // Create a real RGBA PNG (with transparency so SMask is exercised) and a real RGB JPEG.
        let png_path = assets.join("chart.png");
        let rgba = image::RgbaImage::from_fn(40, 24, |x, y| {
            image::Rgba([(x * 6) as u8, (y * 10) as u8, 200, if x < 20 { 128 } else { 255 }])
        });
        image::DynamicImage::ImageRgba8(rgba)
            .save_with_format(&png_path, image::ImageFormat::Png)
            .unwrap();

        let jpg_path = assets.join("hero.jpg");
        let rgb = image::RgbImage::from_pixel(48, 32, image::Rgb([30, 140, 90]));
        image::DynamicImage::ImageRgb8(rgb)
            .save_with_format(&jpg_path, image::ImageFormat::Jpeg)
            .unwrap();

        let deck = PresentationDeck {
            title: "Visual Showcase".to_string(),
            subtitle: Some("With embedded images".to_string()),
            author: Some("Team".to_string()),
            date: Some("2026-12-13".to_string()),
            theme: DeckTheme::Dark,
            slides: vec![
                SlideSpec {
                    layout: SlideLayout::Image,
                    title: "Architecture Diagram".to_string(),
                    image: Some(DeckImage {
                        path: "assets/chart.png".to_string(),
                        alt: Some("System chart".to_string()),
                        caption: Some("Figure 1: Architecture".to_string()),
                        fit: DeckImageFit::Contain,
                        rect: None,
                    }),
                    ..Default::default()
                },
                SlideSpec {
                    layout: SlideLayout::TwoColumn,
                    title: "Field Photo".to_string(),
                    left_bullets: vec!["Measured on site".to_string()],
                    image: Some(DeckImage {
                        path: "assets/hero.jpg".to_string(),
                        alt: Some("Site photo".to_string()),
                        caption: Some("Oslo site".to_string()),
                        fit: DeckImageFit::Cover,
                        rect: None,
                    }),
                    ..Default::default()
                },
            ],
        };

        let pdf_path = dir.join("presentations").join("visual-showcase.pdf");
        export_deck_to_pdf_with_base(&pdf_path, &deck, Some(&dir)).unwrap();
        assert!(pdf_path.is_file());

        let summary = inspect_document(&pdf_path).unwrap();
        assert_eq!(summary.unit_count, 2);
        assert_eq!(summary.total_images, 2);
        assert_eq!(summary.outline[0].image_count, 1);
        assert_eq!(summary.outline[1].image_count, 1);

        // Extract Flate + SMask PNG image from Page 1
        let img1 = extract_document_image(&pdf_path, 1, 1).unwrap();
        assert_eq!(img1.info.mime_type, "image/png");
        assert_eq!(img1.info.width, Some(40));
        assert_eq!(img1.info.height, Some(24));
        let meta1 = inspect_image_bytes(&img1.bytes).unwrap();
        assert!(meta1.technical.has_alpha, "SMask alpha should round-trip to RGBA PNG");

        // Extract DCTDecode JPEG image from Page 2
        let img2 = extract_document_image(&pdf_path, 2, 1).unwrap();
        assert_eq!(img2.info.mime_type, "image/jpeg");
        assert_eq!(img2.info.width, Some(48));
        assert_eq!(img2.info.height, Some(32));
        let meta2 = inspect_image_bytes(&img2.bytes).unwrap();
        assert_eq!(meta2.technical.format, "JPEG");

        // Path traversal in DeckImage must be rejected by validate_deck
        let mut bad_deck = deck;
        bad_deck.slides[0].image.as_mut().unwrap().path = "../secret.png".to_string();
        assert!(validate_deck(&bad_deck).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_embedded_images_from_docx_pptx_and_xlsx() {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let dir = std::env::temp_dir().join(format!("superviser-docs-ooxml-img-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(16, 12, image::Rgb([10, 20, 30])))
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();

        // 1. DOCX with an embedded PNG on page 2
        let docx_path = dir.join("with_img.docx");
        {
            let mut zw = zip::ZipWriter::new(File::create(&docx_path).unwrap());
            let opts = SimpleFileOptions::default();
            zw.start_file("word/document.xml", opts).unwrap();
            zw.write_all(
                br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
                                xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
                                xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
                                xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
                  <w:body>
                    <w:p><w:r><w:t>Intro Page</w:t></w:r></w:p>
                    <w:p><w:r><w:br w:type="page"/></w:r></w:p>
                    <w:p><w:r><w:t>Figure Page</w:t></w:r></w:p>
                    <w:p><w:r><w:drawing><wp:inline><wp:docPr id="1" name="Fig1" descr="Revenue chart"/><a:blip r:embed="rId5"/></wp:inline></w:drawing></w:r></w:p>
                  </w:body>
                </w:document>"#,
            )
            .unwrap();
            zw.start_file("word/_rels/document.xml.rels", opts).unwrap();
            zw.write_all(
                br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
                  <Relationship Id="rId5" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/fig1.png"/>
                </Relationships>"#,
            )
            .unwrap();
            zw.start_file("word/media/fig1.png", opts).unwrap();
            zw.write_all(&png_bytes).unwrap();
            zw.finish().unwrap();
        }
        let docx_summary = inspect_document(&docx_path).unwrap();
        assert_eq!(docx_summary.unit_count, 2);
        assert_eq!(docx_summary.total_images, 1);
        assert_eq!(docx_summary.outline[0].image_count, 0);
        assert_eq!(docx_summary.outline[1].image_count, 1);
        let docx_img = extract_document_image(&docx_path, 2, 1).unwrap();
        assert_eq!(docx_img.info.name, "fig1.png");
        assert_eq!(docx_img.info.alt.as_deref(), Some("Revenue chart"));
        assert_eq!(docx_img.info.width, Some(16));
        assert_eq!(docx_img.info.height, Some(12));
        assert_eq!(docx_img.bytes, png_bytes);

        // 2. PPTX with an embedded PNG on Slide 1
        let pptx_path = dir.join("deck_img.pptx");
        {
            let mut zw = zip::ZipWriter::new(File::create(&pptx_path).unwrap());
            let opts = SimpleFileOptions::default();
            zw.start_file("ppt/slides/slide1.xml", opts).unwrap();
            zw.write_all(
                br#"<p:sld xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
                           xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
                           xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
                  <p:cSld><p:spTree>
                    <p:sp><a:p><a:r><a:t>Visual Slide</a:t></a:r></a:p></p:sp>
                    <p:pic><p:nvPicPr><p:cNvPr id="2" name="Picture 1" descr="Product mockup"/></p:nvPicPr><p:blipFill><a:blip r:embed="rId2"/></p:blipFill></p:pic>
                  </p:spTree></p:cSld>
                </p:sld>"#,
            )
            .unwrap();
            zw.start_file("ppt/slides/_rels/slide1.xml.rels", opts).unwrap();
            zw.write_all(
                br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
                  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/mockup.png"/>
                </Relationships>"#,
            )
            .unwrap();
            zw.start_file("ppt/media/mockup.png", opts).unwrap();
            zw.write_all(&png_bytes).unwrap();
            zw.finish().unwrap();
        }
        let pptx_summary = inspect_document(&pptx_path).unwrap();
        assert_eq!(pptx_summary.total_images, 1);
        let pptx_img = extract_document_image(&pptx_path, 1, 1).unwrap();
        assert_eq!(pptx_img.info.name, "mockup.png");
        assert_eq!(pptx_img.info.alt.as_deref(), Some("Product mockup"));
        assert_eq!(pptx_img.bytes, png_bytes);

        // 3. XLSX with an embedded drawing + PNG on Sheet 1
        let xlsx_path = dir.join("sheet_img.xlsx");
        {
            let mut zw = zip::ZipWriter::new(File::create(&xlsx_path).unwrap());
            let opts = SimpleFileOptions::default();
            zw.start_file("[Content_Types].xml", opts).unwrap();
            zw.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Default Extension="png" ContentType="image/png"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#).unwrap();
            zw.start_file("_rels/.rels", opts).unwrap();
            zw.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#).unwrap();
            zw.start_file("xl/workbook.xml", opts).unwrap();
            zw.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Overview" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#).unwrap();
            zw.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
            zw.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#).unwrap();
            zw.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            zw.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>KPI</t></is></c></row></sheetData></worksheet>"#).unwrap();
            zw.start_file("xl/worksheets/_rels/sheet1.xml.rels", opts).unwrap();
            zw.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing" Target="../drawings/drawing1.xml"/>
</Relationships>"#).unwrap();
            zw.start_file("xl/drawings/drawing1.xml", opts).unwrap();
            zw.write_all(br#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
              <xdr:pic><xdr:nvPicPr><xdr:cNvPr id="1" name="Chart1" descr="Margin plot"/></xdr:nvPicPr><xdr:blipFill><a:blip r:embed="rId1"/></xdr:blipFill></xdr:pic>
            </xdr:wsDr>"#).unwrap();
            zw.start_file("xl/drawings/_rels/drawing1.xml.rels", opts).unwrap();
            zw.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/margin.png"/>
</Relationships>"#).unwrap();
            zw.start_file("xl/media/margin.png", opts).unwrap();
            zw.write_all(&png_bytes).unwrap();
            zw.finish().unwrap();
        }
        let xlsx_summary = inspect_document(&xlsx_path).unwrap();
        assert_eq!(xlsx_summary.total_images, 1);
        let xlsx_img = extract_document_image(&xlsx_path, 1, 1).unwrap();
        assert_eq!(xlsx_img.info.name, "margin.png");
        assert_eq!(xlsx_img.info.alt.as_deref(), Some("Margin plot"));
        assert_eq!(xlsx_img.bytes, png_bytes);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trips_avif_and_jxl_slides_into_pdf_and_extracts_them_back() {
        use crate::deck::{DeckImage, DeckImageFit};
        use crate::pdf_export::export_deck_to_pdf_with_base;

        const TINY_JXL: &[u8] = &[
            0xff, 0x0a, 0x30, 0x54, 0x10, 0x09, 0x08, 0x06, 0x01, 0x00, 0x78, 0x00, 0x4b, 0x38,
            0x41, 0x3c, 0xb6, 0x3a, 0x51, 0xfe, 0x00, 0x47, 0x1e, 0xa0, 0x85, 0xb8, 0x27, 0x1a,
            0x48, 0x45, 0x84, 0x1b, 0x71, 0x4f, 0xa8, 0x3e, 0x8e, 0x30, 0x03, 0x92, 0x84, 0x01,
        ];

        let dir =
            std::env::temp_dir().join(format!("superviser-docs-avif-jxl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let assets = dir.join("assets");
        std::fs::create_dir_all(&assets).unwrap();

        let avif_path = assets.join("render.avif");
        let rgba = image::RgbaImage::from_pixel(32, 24, image::Rgba([40, 180, 120, 255]));
        image::DynamicImage::ImageRgba8(rgba)
            .save_with_format(&avif_path, image::ImageFormat::Avif)
            .unwrap();

        let jxl_path = assets.join("tiny.jxl");
        std::fs::write(&jxl_path, TINY_JXL).unwrap();

        let deck = PresentationDeck {
            title: "Next-Gen Codecs".to_string(),
            subtitle: None,
            author: None,
            date: None,
            theme: DeckTheme::Dark,
            slides: vec![
                SlideSpec {
                    layout: SlideLayout::Image,
                    title: "AVIF Slide".to_string(),
                    image: Some(DeckImage {
                        path: "assets/render.avif".to_string(),
                        alt: Some("AVIF render".to_string()),
                        caption: Some("Pure-Rust AVIF decode".to_string()),
                        fit: DeckImageFit::Contain,
                        rect: None,
                    }),
                    ..Default::default()
                },
                SlideSpec {
                    layout: SlideLayout::Image,
                    title: "JPEG XL Slide".to_string(),
                    image: Some(DeckImage {
                        path: "assets/tiny.jxl".to_string(),
                        alt: Some("JXL sample".to_string()),
                        caption: Some("Pure-Rust JPEG XL decode".to_string()),
                        fit: DeckImageFit::Contain,
                        rect: None,
                    }),
                    ..Default::default()
                },
            ],
        };

        let pdf_path = dir.join("presentations").join("codecs.pdf");
        export_deck_to_pdf_with_base(&pdf_path, &deck, Some(&dir)).unwrap();
        assert!(pdf_path.is_file());

        let summary = inspect_document(&pdf_path).unwrap();
        assert_eq!(summary.unit_count, 2);
        assert_eq!(summary.total_images, 2);

        let img1 = extract_document_image(&pdf_path, 1, 1).unwrap();
        assert_eq!(img1.info.width, Some(32));
        assert_eq!(img1.info.height, Some(24));

        let img2 = extract_document_image(&pdf_path, 2, 1).unwrap();
        assert!(img2.info.width.unwrap_or(0) > 0);
        assert!(img2.info.height.unwrap_or(0) > 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decompress_pdf_stream_bounded_caps_flate_even_with_decode_parms() {
        use flate2::Compression;
        use flate2::write::ZlibEncoder;
        use std::io::Write as _;

        // Compress 64 KiB of zeros (tiny compressed payload) and attach an empty `/DecodeParms`
        // dictionary to verify pre-flight zlib bounding still blocks decompression bombs.
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
        enc.write_all(&vec![0u8; 64 * 1024]).unwrap();
        let compressed = enc.finish().unwrap();

        let mut dict = lopdf::Dictionary::new();
        dict.set("Filter", PdfObject::Name(b"FlateDecode".to_vec()));
        dict.set("DecodeParms", PdfObject::Dictionary(lopdf::Dictionary::new()));
        let stream = PdfStream::new(dict, compressed);

        let err = decompress_pdf_stream_bounded(&stream, 4096)
            .expect_err("oversized FlateDecode + DecodeParms stream must be rejected");
        assert!(
            err.to_string().contains("safety decompression limit"),
            "{err:#}"
        );
    }

    #[test]
    fn streamed_sheet_text_keeps_only_printed_cells() {
        use calamine::{Cell, DataRef};
        // A1, a far-away cell and a row past the column cap: no dense grid is built.
        let cells = vec![
            Cell::new((0, 0), DataRef::String("name|x".into())),
            Cell::new((0, 1), DataRef::Empty),
            Cell::new((5, 2), DataRef::Float(2.5)),
            Cell::new((1_048_575, 16_383), DataRef::Float(9.0)),
        ];
        let mut it = cells.into_iter();
        let sheet = sheet_text_from_stream(|| Ok(it.next())).unwrap();
        assert_eq!((sheet.total_rows, sheet.total_cols), (1_048_576, 16_384));
        assert!(sheet.truncated_cols && !sheet.truncated_rows);
        // The far cell is past the printed columns, so its row prints nothing and is left out.
        assert_eq!(sheet.rows.len(), 2);
        assert_eq!(sheet.rows[0].0, 1);
        assert_eq!(sheet.rows[0].1.len(), MAX_READER_COLS);
        assert_eq!(sheet.rows[0].1[0], "name\\|x");
        assert_eq!((sheet.rows[1].0, sheet.rows[1].1[2].as_str()), (6, "2.5"));
    }

    #[test]
    fn rejects_oversized_pdf_and_spreadsheet_files() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-docs-size-caps-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let big_pdf = dir.join("huge.pdf");
        let pdf_file = File::create(&big_pdf).unwrap();
        pdf_file.set_len(MAX_PDF_FILE_BYTES + 1).unwrap();
        drop(pdf_file);
        let pdf_err = inspect_document(&big_pdf).expect_err("oversized PDF must be rejected");
        assert!(pdf_err.to_string().contains("exceeds safety limit"), "{pdf_err:#}");

        let big_xlsx = dir.join("huge.xlsx");
        let xlsx_file = File::create(&big_xlsx).unwrap();
        xlsx_file.set_len(MAX_SPREADSHEET_FILE_BYTES + 1).unwrap();
        drop(xlsx_file);
        let xlsx_err =
            inspect_document(&big_xlsx).expect_err("oversized spreadsheet must be rejected");
        assert!(xlsx_err.to_string().contains("exceeds safety limit"), "{xlsx_err:#}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_spreadsheet_zip_bombs_and_enforces_xlsx_media_budget() {
        use std::io::Write as _;
        use zip::write::SimpleFileOptions;

        let dir = std::env::temp_dir().join(format!(
            "superviser-docs-zip-bomb-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Declared central-directory uncompressed size > MAX_ARCHIVE_TOTAL_BYTES (.xlsx and .ods).
        for ext in ["xlsx", "ods"] {
            let bomb_path = dir.join(format!("declared-bomb.{ext}"));
            {
                let mut zw = zip::ZipWriter::new(File::create(&bomb_path).unwrap());
                zw.start_file("content.xml", SimpleFileOptions::default()).unwrap();
                zw.write_all(b"tiny").unwrap();
                zw.finish().unwrap();
            }
            let mut raw = std::fs::read(&bomb_path).unwrap();
            let cd_pos = raw
                .windows(4)
                .position(|w| w == [0x50, 0x4B, 0x01, 0x02])
                .expect("ZIP central directory signature");
            let bomb_size = (MAX_ARCHIVE_TOTAL_BYTES as u32) + 1;
            raw[cd_pos + 24..cd_pos + 28].copy_from_slice(&bomb_size.to_le_bytes());
            std::fs::write(&bomb_path, raw).unwrap();

            let err = inspect_document(&bomb_path)
                .expect_err("ZIP bomb declared uncompressed size must be rejected");
            assert!(
                err.to_string().contains("declared uncompressed size exceeds safety limit"),
                "{ext}: {err:#}"
            );
        }

        // 2. Excess central-directory entry count > MAX_ZIP_ARCHIVE_ENTRIES.
        let many_entries = dir.join("many-entries.xlsx");
        {
            let mut zw = zip::ZipWriter::new(File::create(&many_entries).unwrap());
            let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            for i in 0..=MAX_ZIP_ARCHIVE_ENTRIES {
                zw.start_file(format!("e{i}"), opts).unwrap();
            }
            zw.finish().unwrap();
        }
        let entries_err = inspect_document(&many_entries)
            .expect_err("ZIP with too many entries must be rejected");
        assert!(
            entries_err.to_string().contains("too many entries"),
            "{entries_err:#}"
        );

        // 3. Shared cumulative byte budget in `collect_xlsx_sheet_media_entries_with_budget`.
        let budget_xlsx = dir.join("budget.xlsx");
        {
            let mut zw = zip::ZipWriter::new(File::create(&budget_xlsx).unwrap());
            let opts = SimpleFileOptions::default();
            zw.start_file("xl/workbook.xml", opts).unwrap();
            zw.write_all(
                br#"<workbook xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="S1" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
            )
            .unwrap();
            zw.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
            zw.write_all(
                br#"<Relationships><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
            )
            .unwrap();
            zw.finish().unwrap();
        }
        let mut archive = zip::ZipArchive::new(File::open(&budget_xlsx).unwrap()).unwrap();
        // Combined XML size is ~310 bytes, so a 200-byte cumulative budget must reject it.
        let budget_err = collect_xlsx_sheet_media_entries_with_budget(&mut archive, 200)
            .expect_err("cumulative media XML budget exceeded must fail");
        assert!(
            budget_err.to_string().contains("exceeds safety decompression limit"),
            "{budget_err:#}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zip_image_budget_accounts_for_non_images_and_serves_cache_at_zero() {
        use std::io::Write;
        use zip::write::SimpleFileOptions;

        let dir = std::env::temp_dir().join(format!(
            "superviser-docs-img-budget-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 0, 0, 255]));
        let png = encode_rgba_png(&img).unwrap();
        let zip_path = dir.join("imgs.zip");
        {
            let mut zw = zip::ZipWriter::new(File::create(&zip_path).unwrap());
            let opts = SimpleFileOptions::default();
            zw.start_file("media/logo.png", opts).unwrap();
            zw.write_all(&png).unwrap();
            zw.start_file("media/junk.bin", opts).unwrap();
            zw.write_all(&vec![0x42u8; 512]).unwrap();
            zw.finish().unwrap();
        }

        let mut archive = zip::ZipArchive::new(File::open(&zip_path).unwrap()).unwrap();
        let mut cache = HashMap::new();
        let mut rels = HashMap::new();
        rels.insert("rLogo".to_string(), "media/logo.png".to_string());
        rels.insert("rJunk".to_string(), "media/junk.bin".to_string());

        // Enough budget for the 1x1 PNG + partial junk read; junk must exhaust remaining budget.
        let mut budget = png.len() + 100;
        let first = resolve_zip_image_refs(
            &mut archive,
            &rels,
            &[("rLogo".into(), None), ("rJunk".into(), None)],
            &mut cache,
            &mut budget,
        );
        assert_eq!(first.len(), 1);
        assert_eq!(budget, 0, "non-image/oversized entry must consume budget");

        // Subsequent page referencing the cached logo must still return it at budget == 0.
        let second = resolve_zip_image_refs(
            &mut archive,
            &rels,
            &[("rLogo".into(), Some("alt".into()))],
            &mut cache,
            &mut budget,
        );
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].alt.as_deref(), Some("alt"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
