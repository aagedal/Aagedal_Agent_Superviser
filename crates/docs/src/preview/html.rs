//! Safe-by-construction HTML building blocks shared by the preview converters.
//!
//! Converters never copy markup from the source document: every piece of document text goes
//! through [`escape`], tags come from a fixed vocabulary, and the only URLs ever emitted are
//! `data:` image URIs produced by [`ImageBudget::data_uri`]. That is what keeps the output free of
//! scripts, event handlers and remote fetches, independent of the page's CSP.

use base64::Engine as _;

use crate::image_meta::{detect_image_mime, transcode_image_to_png};

/// Escapes text for use in HTML element content and double-quoted attribute values.
#[cfg(test)]
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    escape_into(text, &mut out);
    out
}

pub(crate) fn escape_into(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            // Drop C0 controls other than tab/newline; they have no rendering and can confuse
            // downstream text handling.
            c if (c as u32) < 0x20 && c != '\t' && c != '\n' => {}
            c => out.push(c),
        }
    }
}

/// Character formatting shared by the Word, OpenDocument, RTF and DrawingML converters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RunStyle {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub superscript: bool,
    pub subscript: bool,
    pub caps: bool,
    pub small_caps: bool,
}

impl RunStyle {
    /// Appends `text` (escaped) wrapped in the tags for this style.
    pub(crate) fn push_text(&self, text: &str, out: &mut String) {
        if text.is_empty() {
            return;
        }
        let mut close: Vec<&str> = Vec::new();
        let mut open = |tag: &'static str, closing: &'static str, out: &mut String| {
            out.push_str(tag);
            close.push(closing);
        };
        if self.bold {
            open("<strong>", "</strong>", out);
        }
        if self.italic {
            open("<em>", "</em>", out);
        }
        if self.underline {
            open("<u>", "</u>", out);
        }
        if self.strike {
            open("<s>", "</s>", out);
        }
        if self.superscript {
            open("<sup>", "</sup>", out);
        } else if self.subscript {
            open("<sub>", "</sub>", out);
        }
        if self.caps {
            open("<span class=\"caps\">", "</span>", out);
        } else if self.small_caps {
            open("<span class=\"smallcaps\">", "</span>", out);
        }
        escape_into(text, out);
        for c in close.into_iter().rev() {
            out.push_str(c);
        }
    }
}

/// Paragraph alignment mapped to a CSS class.
pub(crate) fn align_class(raw: &str) -> Option<&'static str> {
    match raw.to_ascii_lowercase().as_str() {
        "center" | "centre" | "ctr" => Some("al-c"),
        "right" | "end" | "r" => Some("al-r"),
        "both" | "justify" | "just" | "distribute" => Some("al-j"),
        _ => None,
    }
}

/// Returns `true` when an OOXML/ODF boolean toggle attribute value means "on".
pub(crate) fn toggle_on(val: Option<&str>) -> bool {
    !matches!(
        val.map(|v| v.trim().to_ascii_lowercase()),
        Some(ref v) if v == "0" || v == "false" || v == "off" || v == "none"
    )
}

/// Upper bound on one embedded image's source bytes.
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// Upper bound on all embedded images in one preview.
const MAX_TOTAL_IMAGE_BYTES: usize = 40 * 1024 * 1024;
/// Most distinct images read per preview, so thousands of tiny images can't cost minutes of
/// reading and transcoding.
const MAX_IMAGES_LOADED: usize = 400;

/// Tracks the image byte budget for one preview and turns raw image bytes into `data:` URIs.
#[derive(Debug, Default)]
pub(crate) struct ImageBudget {
    used: usize,
    loaded: usize,
    pub skipped: usize,
    cache: std::collections::HashMap<String, Option<String>>,
}

impl ImageBudget {
    /// Returns a `data:` URI for `bytes`, transcoding formats WebViews can't show (TIFF, BMP,
    /// AVIF, JPEG XL) to PNG. Returns `None` (and counts the image as skipped) when the image is
    /// unrecognized, a vector metafile (EMF/WMF), or over budget.
    pub(crate) fn data_uri(&mut self, bytes: &[u8]) -> Option<String> {
        if bytes.is_empty() {
            return None;
        }
        let (mime, payload): (&str, std::borrow::Cow<'_, [u8]>) = match detect_image_mime(bytes) {
            Some(m @ ("image/png" | "image/jpeg" | "image/gif" | "image/webp")) => {
                (m, std::borrow::Cow::Borrowed(bytes))
            }
            Some(_) if bytes.len() <= MAX_IMAGE_BYTES => match transcode_image_to_png(bytes) {
                Ok(png) => ("image/png", std::borrow::Cow::Owned(png)),
                Err(_) => {
                    self.skipped += 1;
                    return None;
                }
            },
            None if looks_like_svg(bytes) => ("image/svg+xml", std::borrow::Cow::Borrowed(bytes)),
            _ => {
                self.skipped += 1;
                return None;
            }
        };
        if payload.len() > MAX_IMAGE_BYTES
            || self.used.saturating_add(payload.len()) > MAX_TOTAL_IMAGE_BYTES
        {
            self.skipped += 1;
            return None;
        }
        self.used += payload.len();
        let mut uri = format!("data:{mime};base64,");
        base64::engine::general_purpose::STANDARD.encode_string(payload.as_ref(), &mut uri);
        Some(uri)
    }

    /// Like [`Self::data_uri`], memoized by `key` (e.g. the archive part path) so an image used
    /// many times (a logo on every slide) is encoded and counted once.
    pub(crate) fn cached_uri(
        &mut self,
        key: &str,
        load: impl FnOnce() -> Option<Vec<u8>>,
    ) -> Option<String> {
        if let Some(hit) = self.cache.get(key) {
            return hit.clone();
        }
        // Check the budget before reading: `load` may inflate and transcode up to 20 MB.
        if self.used >= MAX_TOTAL_IMAGE_BYTES || self.loaded >= MAX_IMAGES_LOADED {
            self.skipped += 1;
            return None;
        }
        self.loaded += 1;
        let uri = match load() {
            Some(bytes) => self.data_uri(&bytes),
            None => {
                self.skipped += 1;
                None
            }
        };
        self.cache.insert(key.to_string(), uri.clone());
        uri
    }

    /// Appends an `<img>` for `uri`, or a labelled placeholder when the image couldn't be embedded.
    pub(crate) fn push_img(
        uri: Option<&str>,
        alt: Option<&str>,
        width_px: Option<u32>,
        out: &mut String,
    ) {
        let alt = alt.map(str::trim).filter(|a| !a.is_empty());
        match uri {
            Some(uri) if uri.starts_with("data:image/") => {
                out.push_str("<img src=\"");
                escape_into(uri, out);
                out.push_str("\" alt=\"");
                escape_into(alt.unwrap_or(""), out);
                out.push('"');
                if let Some(w) = width_px.filter(|w| (8..=4000).contains(w)) {
                    out.push_str(&format!(" width=\"{w}\""));
                }
                out.push('>');
            }
            _ => {
                out.push_str("<span class=\"img-missing\">");
                escape_into(
                    &match alt {
                        Some(a) => format!("Image: {a}"),
                        None => "Image".to_string(),
                    },
                    out,
                );
                out.push_str("</span>");
            }
        }
    }
}

/// SVG is safe inside `<img>` (no scripts run there), so it may be embedded as-is.
fn looks_like_svg(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(1024)];
    let head = String::from_utf8_lossy(head);
    let trimmed = head.trim_start_matches('\u{feff}').trim_start();
    (trimmed.starts_with("<svg") || trimmed.starts_with("<?xml")) && head.contains("<svg")
}

/// Builds nested `<ul>`/`<ol>` markup from a flat sequence of list paragraphs carrying a level,
/// the way Word, RTF and PowerPoint store lists.
#[derive(Debug, Default)]
pub(crate) struct ListBuilder {
    /// `(level, ordered, li_open)` for each open list.
    stack: Vec<(u8, bool, bool)>,
}

impl ListBuilder {
    /// Appends one list item whose inner HTML is `item_html` at `level` (0-based).
    pub(crate) fn push_item(
        &mut self,
        level: u8,
        ordered: bool,
        item_html: &str,
        out: &mut String,
    ) {
        let level = level.min(8);
        // Close deeper lists.
        while let Some(&(l, o, li_open)) = self.stack.last() {
            if l > level || (l == level && o != ordered) {
                if li_open {
                    out.push_str("</li>");
                }
                out.push_str(if o { "</ol>" } else { "</ul>" });
                self.stack.pop();
            } else {
                break;
            }
        }
        match self.stack.last_mut() {
            Some((l, _, li_open)) if *l == level => {
                if *li_open {
                    out.push_str("</li>");
                }
                *li_open = true;
            }
            _ => {
                // Either no list is open or the open one is shallower: nest a new list (inside
                // the parent's still-open `<li>` when there is one).
                out.push_str(if ordered { "<ol>" } else { "<ul>" });
                self.stack.push((level, ordered, true));
            }
        }
        out.push_str("<li>");
        out.push_str(item_html);
    }

    /// Closes every open list.
    pub(crate) fn close_all(&mut self, out: &mut String) {
        while let Some((_, o, li_open)) = self.stack.pop() {
            if li_open {
                out.push_str("</li>");
            }
            out.push_str(if o { "</ol>" } else { "</ul>" });
        }
    }
}

/// One cell of a table being assembled.
#[derive(Debug, Clone, Default)]
pub(crate) struct Cell {
    pub html: String,
    pub colspan: u32,
    pub rowspan: u32,
    pub header: bool,
    pub class: Option<&'static str>,
}

/// Appends a `<table>` for `rows`.
pub(crate) fn push_table(rows: &[Vec<Cell>], out: &mut String) {
    if rows.is_empty() {
        return;
    }
    out.push_str("<div class=\"table-wrap\"><table>");
    for row in rows {
        out.push_str("<tr>");
        for cell in row {
            let tag = if cell.header { "th" } else { "td" };
            out.push('<');
            out.push_str(tag);
            if cell.colspan > 1 {
                out.push_str(&format!(" colspan=\"{}\"", cell.colspan.min(1000)));
            }
            if cell.rowspan > 1 {
                out.push_str(&format!(" rowspan=\"{}\"", cell.rowspan.min(65_535)));
            }
            if let Some(class) = cell.class {
                out.push_str(" class=\"");
                out.push_str(class);
                out.push('"');
            }
            out.push('>');
            out.push_str(&cell.html);
            out.push_str("</");
            out.push_str(tag);
            out.push('>');
        }
        out.push_str("</tr>");
    }
    out.push_str("</table></div>");
}

/// Wraps already-built inline HTML in a paragraph or heading block.
pub(crate) fn push_block(tag: &str, class: Option<&str>, inner: &str, out: &mut String) {
    out.push('<');
    out.push_str(tag);
    if let Some(class) = class {
        out.push_str(" class=\"");
        out.push_str(class);
        out.push('"');
    }
    out.push('>');
    if inner.trim().is_empty() {
        // Keep empty paragraphs as vertical space, like word processors do.
        out.push_str("<br>");
    } else {
        out.push_str(inner);
    }
    out.push_str("</");
    out.push_str(tag);
    out.push('>');
}

/// Pixels from English Metric Units (DrawingML sizes).
pub(crate) fn emu_to_px(emu: &str) -> Option<u32> {
    let v: i64 = emu.trim().parse().ok()?;
    (v > 0).then_some((v / 9525) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_markup_and_quotes() {
        assert_eq!(
            escape("<script>alert(\"x\")</script> & 'y'"),
            "&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt; &amp; &#39;y&#39;"
        );
    }

    #[test]
    fn run_style_wraps_in_stable_order() {
        let mut out = String::new();
        RunStyle {
            bold: true,
            italic: true,
            underline: true,
            ..Default::default()
        }
        .push_text("a<b", &mut out);
        assert_eq!(out, "<strong><em><u>a&lt;b</u></em></strong>");
    }

    #[test]
    fn list_builder_nests_and_switches_kinds() {
        let mut out = String::new();
        let mut lb = ListBuilder::default();
        lb.push_item(0, false, "a", &mut out);
        lb.push_item(1, true, "a.1", &mut out);
        lb.push_item(1, true, "a.2", &mut out);
        lb.push_item(0, false, "b", &mut out);
        lb.push_item(0, true, "1", &mut out);
        lb.close_all(&mut out);
        assert_eq!(
            out,
            "<ul><li>a<ol><li>a.1</li><li>a.2</li></ol></li><li>b</li></ul><ol><li>1</li></ol>"
        );
    }

    #[test]
    fn toggles_respect_explicit_off_values() {
        assert!(toggle_on(None));
        assert!(toggle_on(Some("true")));
        assert!(toggle_on(Some("single")));
        assert!(!toggle_on(Some("0")));
        assert!(!toggle_on(Some("false")));
        assert!(!toggle_on(Some("none")));
    }

    #[test]
    fn image_budget_rejects_unknown_bytes_and_embeds_png() {
        let mut budget = ImageBudget::default();
        assert!(budget.data_uri(b"not an image").is_none());
        assert_eq!(budget.skipped, 1);
        let mut png = Vec::new();
        image::RgbaImage::new(2, 2)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let uri = budget.data_uri(&png).unwrap();
        assert!(uri.starts_with("data:image/png;base64,"));
    }
}
