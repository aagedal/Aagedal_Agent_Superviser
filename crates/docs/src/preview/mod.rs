//! Rendered, read-only HTML previews of office documents (Word, OpenDocument text, RTF,
//! PowerPoint, spreadsheets, CSV and EPUB) for the app's document viewer.
//!
//! Everything is pure Rust and runs identically on every platform. Output is a self-contained
//! HTML page: document text is always escaped, only a fixed tag vocabulary is emitted, images are
//! inlined as size-capped `data:` URIs, and the page carries a CSP that forbids scripts and every
//! network fetch (`default-src 'none'; img-src data:; style-src 'unsafe-inline'`). See
//! [`html`] for the construction rules.

mod docx;
mod epub;
mod html;
mod odt;
mod pptx;
mod rtf;
mod sheet;
mod xml;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use anyhow::Context;

/// File extensions [`render_document_preview`] understands.
pub const PREVIEWABLE_DOCUMENT_EXTENSIONS: &[&str] = &[
    "docx", "docm", "dotx", "dotm", "odt", "ott", "rtf", "pptx", "pptm", "potx", "ppsx", "ppsm",
    "xlsx", "xlsm", "xls", "xlsb", "ods", "csv", "tsv", "epub",
];

/// Broad shape of a previewed document, used for labels and layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewFormat {
    Word,
    OpenDocumentText,
    RichText,
    Slides,
    Spreadsheet,
    Csv,
    Epub,
}

impl PreviewFormat {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        Some(match ext.as_str() {
            "docx" | "docm" | "dotx" | "dotm" => Self::Word,
            "odt" | "ott" => Self::OpenDocumentText,
            "rtf" => Self::RichText,
            "pptx" | "pptm" | "potx" | "ppsx" | "ppsm" => Self::Slides,
            "xlsx" | "xlsm" | "xls" | "xlsb" | "ods" => Self::Spreadsheet,
            "csv" | "tsv" => Self::Csv,
            "epub" => Self::Epub,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Word => "Word document",
            Self::OpenDocumentText => "OpenDocument text",
            Self::RichText => "Rich text",
            Self::Slides => "Presentation",
            Self::Spreadsheet => "Spreadsheet",
            Self::Csv => "CSV table",
            Self::Epub => "EPUB book",
        }
    }

    /// Singular/plural noun for [`DocumentPreview::unit_count`], when the format has units.
    pub fn unit_noun(self, count: usize) -> Option<&'static str> {
        let one = count == 1;
        match self {
            Self::Slides => Some(if one { "slide" } else { "slides" }),
            Self::Spreadsheet => Some(if one { "sheet" } else { "sheets" }),
            Self::Csv => Some(if one { "row" } else { "rows" }),
            Self::Epub => Some(if one { "chapter" } else { "chapters" }),
            Self::Word | Self::OpenDocumentText | Self::RichText => None,
        }
    }
}

/// Returns `true` when [`render_document_preview`] can render `path` (by extension).
pub fn is_previewable_document(path: &Path) -> bool {
    PreviewFormat::from_path(path).is_some()
}

/// A rendered document preview.
#[derive(Debug, Clone)]
pub struct DocumentPreview {
    pub format: PreviewFormat,
    /// Title from document metadata, when present.
    pub title: Option<String>,
    /// Sanitized HTML fragment (the page body).
    pub body_html: String,
    /// Slides, sheets, data rows or chapters, depending on `format` (0 for flowing text).
    pub unit_count: usize,
    /// Short user-facing notes about what was left out (row caps, skipped images, …).
    pub notices: Vec<String>,
    /// Readable plain-text rendering for surfaces without a WebView.
    pub plain_text: String,
}

/// Raw converter output before notices and plain text are derived.
#[derive(Debug, Default)]
pub(crate) struct Converted {
    pub title: Option<String>,
    pub body: String,
    pub unit_count: usize,
    pub notices: Vec<String>,
    pub skipped_images: usize,
}

/// Renders `path` to a [`DocumentPreview`]. Blocking; call off the UI thread.
pub fn render_document_preview(path: &Path) -> anyhow::Result<DocumentPreview> {
    let format = PreviewFormat::from_path(path)
        .ok_or_else(|| anyhow::anyhow!("{} has no preview support", path.display()))?;
    let converted = match format {
        PreviewFormat::Word => docx::convert(path),
        PreviewFormat::OpenDocumentText => odt::convert(path),
        PreviewFormat::RichText => rtf::convert(path),
        PreviewFormat::Slides => pptx::convert(path),
        PreviewFormat::Spreadsheet => sheet::convert_workbook(path),
        PreviewFormat::Csv => sheet::convert_csv(path),
        PreviewFormat::Epub => epub::convert(path),
    }
    .with_context(|| format!("rendering a preview of {}", path.display()))?;
    let mut notices = converted.notices;
    if converted.skipped_images > 0 {
        notices.push(if converted.skipped_images == 1 {
            "1 image couldn't be shown (unsupported format or too large).".to_string()
        } else {
            format!(
                "{} images couldn't be shown (unsupported format or too large).",
                converted.skipped_images
            )
        });
    }
    let plain_text = html_to_plain_text(&converted.body);
    Ok(DocumentPreview {
        format,
        title: converted.title.filter(|t| !t.trim().is_empty()),
        body_html: converted.body,
        unit_count: converted.unit_count,
        notices,
        plain_text,
    })
}

/// Cache key: canonical path plus the file's modification time and size.
type CacheKey = (PathBuf, Option<SystemTime>, u64);

const CACHE_ENTRIES: usize = 6;
const CACHE_MAX_BYTES: usize = 96 * 1024 * 1024;

static PREVIEW_CACHE: Mutex<VecDeque<(CacheKey, Arc<DocumentPreview>)>> =
    Mutex::new(VecDeque::new());

fn cache_key(path: &Path) -> anyhow::Result<CacheKey> {
    let canonical =
        std::fs::canonicalize(path).with_context(|| format!("resolving {}", path.display()))?;
    let meta = std::fs::metadata(&canonical)
        .with_context(|| format!("reading metadata for {}", path.display()))?;
    Ok((canonical, meta.modified().ok(), meta.len()))
}

fn preview_weight(p: &DocumentPreview) -> usize {
    p.body_html.len() + p.plain_text.len()
}

/// Like [`render_document_preview`], but reuses a recent rendering of the same file when its
/// modification time and size are unchanged. Blocking; call off the UI thread.
pub fn render_document_preview_cached(path: &Path) -> anyhow::Result<Arc<DocumentPreview>> {
    let key = cache_key(path)?;
    {
        let mut cache = PREVIEW_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = cache.iter().position(|(k, _)| *k == key) {
            let entry = cache.remove(pos).expect("position is in range");
            let hit = entry.1.clone();
            cache.push_front(entry);
            return Ok(hit);
        }
    }
    let rendered = Arc::new(render_document_preview(path)?);
    let mut cache = PREVIEW_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    // Drop stale renderings of the same file and anything past the caps.
    cache.retain(|(k, _)| k.0 != key.0);
    cache.push_front((key, rendered.clone()));
    while cache.len() > CACHE_ENTRIES
        || (cache.len() > 1
            && cache.iter().map(|(_, p)| preview_weight(p)).sum::<usize>() > CACHE_MAX_BYTES)
    {
        cache.pop_back();
    }
    Ok(rendered)
}

/// The CSP every preview page carries.
pub const PREVIEW_PAGE_CSP: &str = "default-src 'none'; img-src data:; style-src 'unsafe-inline'";

/// Wraps a preview in a complete, self-contained HTML page styled for the light or dark theme.
pub fn preview_page_html(preview: &DocumentPreview, dark: bool) -> String {
    let mut out = String::with_capacity(preview.body_html.len() + 8 * 1024);
    out.push_str("<!DOCTYPE html><html lang=\"\" class=\"");
    out.push_str(if dark { "dark" } else { "light" });
    out.push_str(
        "\"><head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"",
    );
    out.push_str(PREVIEW_PAGE_CSP);
    out.push_str(
        "\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>",
    );
    html::escape_into(
        preview.title.as_deref().unwrap_or("Document preview"),
        &mut out,
    );
    out.push_str("</title><style>");
    out.push_str(PAGE_CSS);
    out.push_str("</style></head><body class=\"fmt-");
    out.push_str(match preview.format {
        PreviewFormat::Word | PreviewFormat::OpenDocumentText | PreviewFormat::RichText => "text",
        PreviewFormat::Slides => "slides",
        PreviewFormat::Spreadsheet | PreviewFormat::Csv => "sheet",
        PreviewFormat::Epub => "book",
    });
    out.push_str("\">");
    if !preview.notices.is_empty() {
        out.push_str("<div class=\"notices\">");
        for n in &preview.notices {
            out.push_str("<p>");
            html::escape_into(n, &mut out);
            out.push_str("</p>");
        }
        out.push_str("</div>");
    }
    out.push_str("<main>");
    out.push_str(&preview.body_html);
    out.push_str("</main></body></html>");
    out
}

const PAGE_CSS: &str = r#"
:root { color-scheme: light; --bg:#f4f4f5; --paper:#ffffff; --text:#1f2328; --muted:#6b7280; --line:#d8dbe0; --accent:#2563eb; --head:#f3f4f6; --note:#fef9c3; --note-text:#713f12; }
html.dark { color-scheme: dark; --bg:#18181b; --paper:#232326; --text:#e6e6e9; --muted:#9ca3af; --line:#3a3a40; --accent:#7aa2ff; --head:#2c2c31; --note:#3b3413; --note-text:#fde68a; }
* { box-sizing: border-box; }
html, body { margin:0; background:var(--bg); color:var(--text); }
body { font: 15px/1.55 -apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif; padding: 20px 16px 48px; -webkit-font-smoothing: antialiased; }
main { max-width: 860px; margin: 0 auto; }
body.fmt-text main, body.fmt-book main { background:var(--paper); border:1px solid var(--line); border-radius:8px; padding: 40px 48px; }
body.fmt-sheet main { max-width:none; }
body.fmt-slides main { max-width: 960px; }
.notices { max-width:860px; margin:0 auto 12px; background:var(--note); color:var(--note-text); border-radius:6px; padding:6px 12px; font-size:13px; }
.notices p { margin:2px 0; }
h1,h2,h3,h4,h5,h6 { line-height:1.25; margin:1.1em 0 .45em; }
h1 { font-size:1.75em; } h2 { font-size:1.4em; } h3 { font-size:1.2em; } h4,h5,h6 { font-size:1.05em; }
h1.title { font-size:2.1em; margin-top:.2em; }
p { margin:.45em 0; }
p.subtitle { color:var(--muted); font-size:1.2em; }
.al-c { text-align:center; } .al-r { text-align:right; } .al-j { text-align:justify; }
ul, ol { margin:.35em 0; padding-left:1.6em; }
li > p { margin:.15em 0; }
img { max-width:100%; height:auto; vertical-align:middle; }
.img-missing { display:inline-block; padding:2px 8px; border:1px dashed var(--line); border-radius:4px; color:var(--muted); font-size:12px; }
.caps { text-transform:uppercase; } .smallcaps { font-variant:small-caps; }
.link { color:var(--accent); text-decoration:underline; }
.tab { display:inline-block; width:2em; }
.page-break { border-top:1px dashed var(--line); margin:24px -48px; }
.textbox { border-left:3px solid var(--line); padding:2px 12px; margin:.6em 0; }
blockquote { border-left:3px solid var(--line); margin:.6em 0; padding:0 12px; color:var(--muted); }
pre, code { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size:.9em; }
pre { white-space:pre-wrap; background:var(--head); padding:8px 10px; border-radius:6px; }
hr { border:0; border-top:1px solid var(--line); margin:1em 0; }
.table-wrap { overflow-x:auto; margin:.6em 0; }
table { border-collapse:collapse; }
td, th { border:1px solid var(--line); padding:4px 8px; vertical-align:top; text-align:left; }
th { background:var(--head); font-weight:600; }
td > p:first-child, th > p:first-child { margin-top:0; } td > p:last-child, th > p:last-child { margin-bottom:0; }
.footnotes { margin-top:2em; border-top:1px solid var(--line); font-size:.9em; color:var(--muted); }
.footnotes h2 { font-size:1em; }
sup.fn { color:var(--accent); font-size:.75em; }
.slide { background:var(--paper); border:1px solid var(--line); border-radius:10px; margin:0 0 20px; padding:28px 40px 24px; min-height:240px; position:relative; box-shadow:0 1px 2px rgba(0,0,0,.06); }
.slide-num { position:absolute; top:10px; right:14px; font-size:12px; color:var(--muted); }
.slide h2.slide-title { margin-top:0; font-size:1.6em; }
.slide .shape { margin:.4em 0; }
.slide .images { display:flex; flex-wrap:wrap; gap:12px; align-items:flex-start; margin:.6em 0; }
.slide .images img { max-height:360px; }
.slide details { margin-top:14px; border-top:1px solid var(--line); padding-top:8px; color:var(--muted); font-size:.9em; }
.slide summary { cursor:pointer; }
.sheet-tabs { position:sticky; top:-20px; z-index:3; display:flex; flex-wrap:wrap; gap:4px; background:var(--bg); padding:6px 0 8px; }
.sheet-tabs label { padding:4px 12px; border:1px solid var(--line); border-radius:6px; cursor:pointer; font-size:13px; background:var(--paper); }
.sheet-radio { position:absolute; opacity:0; pointer-events:none; }
.sheet { display:none; }
.sheet-note { color:var(--muted); font-size:13px; margin:4px 0 8px; }
.sheet .table-wrap { background:var(--paper); border:1px solid var(--line); border-radius:6px; max-height:calc(100vh - 120px); overflow:auto; margin:0; }
.sheet table { font: 13px/1.35 -apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif; }
.sheet td, .sheet th { white-space:nowrap; max-width:420px; overflow:hidden; text-overflow:ellipsis; border-color:var(--line); }
.sheet thead th { position:sticky; top:0; z-index:2; text-align:center; color:var(--muted); font-weight:500; }
.sheet th.rh { position:sticky; left:0; z-index:1; color:var(--muted); font-weight:500; text-align:right; }
.sheet td.num { text-align:right; font-variant-numeric:tabular-nums; }
.sheet td.bool { text-align:center; }
.sheet td.err { color:#dc2626; }
.sheet tr.hdr td { font-weight:600; background:var(--head); }
.chapter + .chapter { border-top:1px solid var(--line); margin-top:2em; padding-top:1em; }
.empty { color:var(--muted); font-style:italic; }
"#;

/// Readable plain text from preview HTML (for non-WebView fallbacks). Only understands the
/// markup this module emits.
pub(crate) fn html_to_plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut rest = html;
    let mut skip_depth = 0usize;
    while let Some(lt) = rest.find('<') {
        if skip_depth == 0 {
            push_decoded(&rest[..lt], &mut out);
        }
        let Some(gt) = rest[lt..].find('>') else {
            break;
        };
        let tag = &rest[lt + 1..lt + gt];
        rest = &rest[lt + gt + 1..];
        let closing = tag.starts_with('/');
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        // Sheet tab labels and radio inputs are navigation chrome, not content.
        if name == "nav" {
            if closing {
                skip_depth = skip_depth.saturating_sub(1);
            } else {
                skip_depth += 1;
            }
            continue;
        }
        if skip_depth > 0 {
            continue;
        }
        match (name.as_str(), closing) {
            ("br", _) => out.push('\n'),
            ("li", false) => {
                ensure_newline(&mut out);
                out.push_str("• ");
            }
            ("td" | "th", false) => {
                if !out.ends_with('\n') && !out.is_empty() {
                    out.push_str(" | ");
                }
            }
            ("img", _) => out.push_str("[image]"),
            (
                "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "tr" | "section" | "table"
                | "ul" | "ol" | "blockquote" | "pre" | "hr" | "summary" | "details",
                _,
            ) => ensure_newline(&mut out),
            _ => {}
        }
        if !closing && name.starts_with('h') && name.len() == 2 {
            ensure_blank_line(&mut out);
        }
    }
    if skip_depth == 0 {
        push_decoded(rest, &mut out);
    }
    // Collapse runs of blank lines.
    let mut collapsed = String::with_capacity(out.len());
    let mut blank = 0;
    for line in out.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        collapsed.push_str(line);
        collapsed.push('\n');
    }
    collapsed.trim().to_string()
}

fn ensure_newline(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn ensure_blank_line(out: &mut String) {
    ensure_newline(out);
    if !out.is_empty() && !out.ends_with("\n\n") {
        out.push('\n');
    }
}

fn push_decoded(text: &str, out: &mut String) {
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        let (rep, len) = if after.starts_with("&amp;") {
            ("&", 5)
        } else if after.starts_with("&lt;") {
            ("<", 4)
        } else if after.starts_with("&gt;") {
            (">", 4)
        } else if after.starts_with("&quot;") {
            ("\"", 6)
        } else if after.starts_with("&#39;") {
            ("'", 5)
        } else {
            ("&", 1)
        };
        out.push_str(rep);
        rest = &after[len..];
    }
    out.push_str(rest);
}

/// Reads `docProps/core.xml`'s `dc:title` from an OOXML package.
pub(crate) fn ooxml_core_title(archive: &mut zip::ZipArchive<std::fs::File>) -> Option<String> {
    let xml = crate::reader::read_zip_entry_string(archive, "docProps/core.xml").ok()??;
    let root = xml::parse(&xml).ok()?;
    let title = root.child("title")?.text();
    let title = title.trim();
    (!title.is_empty()).then(|| title.to_string())
}

/// Reads an image part from a zip archive with the reader's per-entry cap.
pub(crate) fn read_zip_image(
    archive: &mut zip::ZipArchive<std::fs::File>,
    part: &str,
) -> Option<Vec<u8>> {
    crate::reader::read_zip_entry_bytes(archive, part, crate::reader::MAX_IMAGE_ENTRY_BYTES)
        .ok()
        .flatten()
}

#[cfg(test)]
pub(crate) mod test_support {
    /// Asserts the sanitizing guarantees every preview must keep.
    pub(crate) fn assert_sanitized(html: &str) {
        let lower = html.to_ascii_lowercase();
        assert!(
            !lower.contains("<script"),
            "preview contains a script tag:\n{html}"
        );
        assert!(
            !lower.contains("<iframe"),
            "preview contains an iframe:\n{html}"
        );
        assert!(
            !lower.contains("<object"),
            "preview contains an object tag:\n{html}"
        );
        assert!(
            !lower.contains("javascript:"),
            "preview contains a javascript: URL:\n{html}"
        );
        assert!(
            !lower.contains("http://"),
            "preview contains a remote URL:\n{html}"
        );
        assert!(
            !lower.contains("https://"),
            "preview contains a remote URL:\n{html}"
        );
        assert!(
            !lower.contains("href="),
            "preview contains a link target:\n{html}"
        );
        assert!(
            !lower.contains("style=\""),
            "preview contains an inline style:\n{html}"
        );
        // No event-handler attributes: ` on…=` inside any tag.
        let mut rest = lower.as_str();
        while let Some(lt) = rest.find('<') {
            let Some(gt) = rest[lt..].find('>') else {
                break;
            };
            let tag = &rest[lt..lt + gt];
            for (i, _) in tag.match_indices(" on") {
                let attr: String = tag[i + 1..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .collect();
                assert!(
                    !tag[i + 1 + attr.len()..].trim_start().starts_with('='),
                    "preview contains an event handler attribute in {tag}"
                );
            }
            for (i, _) in tag.match_indices("src=\"") {
                assert!(
                    tag[i + 5..].starts_with("data:image/"),
                    "preview loads a non-data image in {tag}"
                );
            }
            rest = &rest[lt + gt..];
        }
    }

    pub(crate) fn tiny_png() -> Vec<u8> {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(3, 2, image::Rgba([200, 30, 30, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        png
    }

    /// Writes a zip archive from `(name, bytes)` entries.
    pub(crate) fn write_zip(path: &std::path::Path, entries: &[(&str, &[u8])]) {
        use std::io::Write;
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in entries {
            zip.start_file(*name, opts).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_formats_by_extension() {
        assert_eq!(
            PreviewFormat::from_path(Path::new("a/B.DOTX")),
            Some(PreviewFormat::Word)
        );
        assert_eq!(
            PreviewFormat::from_path(Path::new("deck.ppsx")),
            Some(PreviewFormat::Slides)
        );
        assert_eq!(
            PreviewFormat::from_path(Path::new("x.ods")),
            Some(PreviewFormat::Spreadsheet)
        );
        assert_eq!(
            PreviewFormat::from_path(Path::new("book.epub")),
            Some(PreviewFormat::Epub)
        );
        assert_eq!(PreviewFormat::from_path(Path::new("x.pdf")), None);
        assert!(!is_previewable_document(Path::new("noext")));
        // Templates and slideshows also open in the Desk document inspector.
        assert_eq!(
            crate::detect_document_kind(Path::new("t.dotx")),
            Some(crate::DocumentKind::Docx)
        );
        assert_eq!(
            crate::detect_document_kind(Path::new("t.potx")),
            Some(crate::DocumentKind::Pptx)
        );
        assert_eq!(
            crate::detect_document_kind(Path::new("t.ppsx")),
            Some(crate::DocumentKind::Pptx)
        );
    }

    #[test]
    fn page_wrapper_carries_csp_theme_and_escaped_title() {
        let preview = DocumentPreview {
            format: PreviewFormat::Word,
            title: Some("<Plan>".into()),
            body_html: "<p>Hi</p>".into(),
            unit_count: 0,
            notices: vec!["Showing <some> rows".into()],
            plain_text: "Hi".into(),
        };
        let page = preview_page_html(&preview, true);
        assert!(page.contains(PREVIEW_PAGE_CSP));
        assert!(page.contains("class=\"dark\""));
        assert!(page.contains("<title>&lt;Plan&gt;</title>"));
        assert!(page.contains("Showing &lt;some&gt; rows"));
        test_support::assert_sanitized(&page);
        assert!(preview_page_html(&preview, false).contains("class=\"light\""));
    }

    #[test]
    fn plain_text_keeps_structure() {
        let text = html_to_plain_text(
            "<h1>Title</h1><p>One &amp; two</p><ul><li>a</li><li>b</li></ul><div class=\"table-wrap\"><table><tr><td>x</td><td>y</td></tr></table></div><nav><label>Tab</label></nav>",
        );
        assert_eq!(text, "Title\nOne & two\n• a\n• b\nx | y");
    }

    #[test]
    fn cache_reuses_until_file_changes() {
        let dir = std::env::temp_dir().join(format!("sv-preview-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.csv");
        std::fs::write(&path, "a,b\n1,2\n").unwrap();
        let first = render_document_preview_cached(&path).unwrap();
        let second = render_document_preview_cached(&path).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        std::fs::write(&path, "a,b,c\n1,2,3\n4,5,6\n").unwrap();
        let third = render_document_preview_cached(&path).unwrap();
        assert!(
            !Arc::ptr_eq(&first, &third),
            "size change invalidates the cache"
        );
        assert!(third.body_html.contains("<td class=\"num\">6</td>"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
