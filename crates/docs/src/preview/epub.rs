//! EPUB → HTML: chapters in spine order, each XHTML document re-emitted through a strict tag
//! whitelist (no attributes except table spans and image alt text), with package images inlined
//! as `data:` URIs. Scripts, styles, forms, media, SVG and every link target are dropped.

use std::fs::File;
use std::path::Path;

use super::html::{self, ImageBudget};
use super::xml::{self, Element, MAX_DEPTH, Node};
use super::{Converted, read_zip_image};
use crate::reader::{
    MAX_SPREADSHEET_FILE_BYTES, check_file_size_limit, open_validated_zip_archive,
    read_zip_entry_string, resolve_ooxml_target,
};

const MAX_CHAPTERS: usize = 400;
/// Total XHTML bytes read across chapters.
const MAX_TOTAL_XHTML_BYTES: usize = 48 * 1024 * 1024;

/// Tags copied through unchanged (attributes are never copied).
const KEEP_TAGS: &[&str] = &[
    "p",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "ul",
    "ol",
    "li",
    "dl",
    "dt",
    "dd",
    "blockquote",
    "pre",
    "code",
    "em",
    "strong",
    "u",
    "s",
    "sub",
    "sup",
    "small",
    "cite",
    "q",
    "abbr",
    "mark",
    "del",
    "ins",
    "figure",
    "figcaption",
    "table",
    "thead",
    "tbody",
    "tfoot",
    "tr",
    "caption",
    "hr",
    "br",
];
/// Elements dropped with all their content.
const DROP_TAGS: &[&str] = &[
    "head", "script", "style", "iframe", "object", "embed", "form", "input", "button", "select",
    "textarea", "svg", "math", "video", "audio", "canvas", "noscript", "template", "link", "meta",
    "title", "base", "source", "track", "frame", "frameset", "applet", "param",
];

struct Ctx<'a> {
    archive: &'a mut zip::ZipArchive<File>,
    images: ImageBudget,
    chapter_path: String,
}

impl Ctx<'_> {
    fn emit_children(&mut self, el: &Element, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH / 2 {
            return;
        }
        for c in &el.children {
            match c {
                Node::Text(t) => html::escape_into(t, out),
                Node::Element(e) => self.emit(e, out, depth + 1),
            }
        }
    }

    fn emit(&mut self, el: &Element, out: &mut String, depth: usize) {
        let name = el.name.to_ascii_lowercase();
        let name = name.as_str();
        if DROP_TAGS.contains(&name) {
            return;
        }
        // Page-break markers carry only a page number.
        if el.attr("type").is_some_and(|t| t.contains("pagebreak")) {
            return;
        }
        match name {
            "img" | "image" => {
                let src = el.attr("src").or_else(|| el.attr("href"));
                let uri = match src {
                    Some(src) if !src.contains(':') && !src.starts_with("//") => {
                        let clean = src.split(['#', '?']).next().unwrap_or(src);
                        let part = resolve_ooxml_target(&self.chapter_path, &percent_decode(clean));
                        let archive = &mut *self.archive;
                        self.images
                            .cached_uri(&part, || read_zip_image(archive, &part))
                    }
                    _ => {
                        self.images.skipped += 1;
                        None
                    }
                };
                ImageBudget::push_img(uri.as_deref(), el.attr("alt"), None, out);
            }
            "b" => self.wrap("strong", el, out, depth),
            "i" | "var" | "dfn" => self.wrap("em", el, out, depth),
            "strike" => self.wrap("s", el, out, depth),
            "tt" | "kbd" | "samp" => self.wrap("code", el, out, depth),
            "a" => {
                out.push_str("<span class=\"link\">");
                self.emit_children(el, out, depth);
                out.push_str("</span>");
            }
            "td" | "th" => {
                out.push('<');
                out.push_str(name);
                for span in ["colspan", "rowspan"] {
                    if let Some(n) = el
                        .attr(span)
                        .and_then(|v| v.trim().parse::<u32>().ok())
                        .filter(|n| *n > 1)
                    {
                        out.push_str(&format!(" {span}=\"{}\"", n.min(1000)));
                    }
                }
                out.push('>');
                self.emit_children(el, out, depth);
                out.push_str("</");
                out.push_str(name);
                out.push('>');
            }
            "table" => {
                out.push_str("<div class=\"table-wrap\">");
                self.wrap("table", el, out, depth);
                out.push_str("</div>");
            }
            "section" | "article" | "aside" | "nav" | "header" | "footer" | "main" | "div"
            | "body" | "center" => self.wrap("div", el, out, depth),
            "span" | "font" | "big" | "html" | "label" | "time" | "bdi" | "bdo" | "ruby" | "rb" => {
                self.emit_children(el, out, depth)
            }
            "rt" | "rp" => {}
            _ if KEEP_TAGS.contains(&name) => {
                if name == "br" || name == "hr" {
                    out.push('<');
                    out.push_str(name);
                    out.push('>');
                } else {
                    self.wrap(name, el, out, depth);
                }
            }
            // Unknown elements are transparent: keep their text.
            _ => self.emit_children(el, out, depth),
        }
    }

    fn wrap(&mut self, tag: &str, el: &Element, out: &mut String, depth: usize) {
        out.push('<');
        out.push_str(tag);
        out.push('>');
        self.emit_children(el, out, depth);
        out.push_str("</");
        out.push_str(tag);
        out.push('>');
    }
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = raw.get(i + 1..i + 3)
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(super) fn convert(path: &Path) -> anyhow::Result<Converted> {
    check_file_size_limit(path, MAX_SPREADSHEET_FILE_BYTES, "EPUB")?;
    let mut archive = open_validated_zip_archive(path, "EPUB")?;
    let container = read_zip_entry_string(&mut archive, "META-INF/container.xml")?
        .ok_or_else(|| anyhow::anyhow!("EPUB is missing META-INF/container.xml"))?;
    let container = xml::parse(&container)?;
    let opf_path = container
        .find("rootfile")
        .and_then(|r| r.attr("full-path"))
        .map(|p| percent_decode(p).trim_start_matches('/').to_string())
        .ok_or_else(|| anyhow::anyhow!("EPUB container names no package file"))?;
    let opf = read_zip_entry_string(&mut archive, &opf_path)?
        .ok_or_else(|| anyhow::anyhow!("EPUB package file {opf_path} is missing"))?;
    let opf = xml::parse(&opf)?;
    let title = opf
        .child("metadata")
        .and_then(|m| m.child("title"))
        .map(|t| t.text().trim().to_string())
        .filter(|t| !t.is_empty());
    let manifest: Vec<(String, String, String)> = opf
        .child("manifest")
        .map(|m| {
            m.children_named("item")
                .filter_map(|i| {
                    Some((
                        i.attr("id")?.to_string(),
                        i.attr("href")?.to_string(),
                        i.attr("media-type").unwrap_or("").to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let spine: Vec<String> = opf
        .child("spine")
        .map(|s| {
            s.children_named("itemref")
                .filter_map(|r| r.attr("idref").map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut notices = Vec::new();
    if spine.len() > MAX_CHAPTERS {
        notices.push(format!(
            "Showing the first {MAX_CHAPTERS} of {} chapters.",
            spine.len()
        ));
    }
    let mut ctx = Ctx {
        archive: &mut archive,
        images: ImageBudget::default(),
        chapter_path: String::new(),
    };
    let mut out = String::new();
    let mut read_bytes = 0usize;
    let mut chapters = 0usize;
    for idref in spine.iter().take(MAX_CHAPTERS) {
        let Some((_, href, media)) = manifest.iter().find(|(id, _, _)| id == idref) else {
            continue;
        };
        if !(media.contains("html") || media.is_empty()) {
            continue;
        }
        let part = resolve_ooxml_target(&opf_path, &percent_decode(href));
        let Ok(Some(xhtml)) = read_zip_entry_string(ctx.archive, &part) else {
            continue;
        };
        read_bytes += xhtml.len();
        if read_bytes > MAX_TOTAL_XHTML_BYTES {
            notices.push("The rest of this book is too large to preview.".to_string());
            break;
        }
        chapters += 1;
        out.push_str("<section class=\"chapter\">");
        match xml::parse(&xhtml) {
            Ok(root) => {
                ctx.chapter_path = part;
                match root.child("body") {
                    Some(body) => ctx.emit_children(body, &mut out, 0),
                    None => ctx.emit_children(&root, &mut out, 0),
                }
            }
            Err(_) => out.push_str("<p class=\"empty\">This chapter couldn't be read.</p>"),
        }
        out.push_str("</section>");
    }
    if chapters == 0 {
        out.push_str("<p class=\"empty\">This book has no readable chapters.</p>");
    }
    Ok(Converted {
        title,
        body: out,
        unit_count: chapters,
        notices,
        skipped_images: ctx.images.skipped,
    })
}

#[cfg(test)]
mod tests {
    use crate::preview::render_document_preview;
    use crate::preview::test_support::{assert_sanitized, tiny_png, write_zip};

    #[test]
    fn renders_spine_order_and_strips_active_content() {
        let container = r#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
        let opf = r#"<package xmlns="http://www.idpf.org/2007/opf" xmlns:dc="http://purl.org/dc/elements/1.1/"><metadata><dc:title>Tiny Book</dc:title></metadata>
          <manifest><item id="c1" href="text/one.xhtml" media-type="application/xhtml+xml"/><item id="c2" href="text/two.xhtml" media-type="application/xhtml+xml"/><item id="img" href="images/pic%201.png" media-type="image/png"/></manifest>
          <spine><itemref idref="c2"/><itemref idref="c1"/></spine></package>"#;
        let one = r#"<html xmlns="http://www.w3.org/1999/xhtml"><head><title>x</title><style>body{color:red}</style><script>alert(1)</script></head><body><h1 class="c" style="color:red">Chapter One</h1><p onclick="steal()">Hello&nbsp;<b>world</b> <a href="https://evil.example/">link</a></p><img src="../images/pic%201.png" alt="Pic"/><img src="https://evil.example/t.png"/><svg><text>svg text</text></svg><table><tr><td colspan="2" onmouseover="x()">Cell</td></tr></table></body></html>"#;
        let two = r#"<html xmlns="http://www.w3.org/1999/xhtml"><body><p>Second file first</p></body></html>"#;
        let png = tiny_png();
        let dir = std::env::temp_dir().join(format!("sv-epub-preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("book.epub");
        write_zip(
            &path,
            &[
                ("mimetype", b"application/epub+zip"),
                ("META-INF/container.xml", container.as_bytes()),
                ("OEBPS/content.opf", opf.as_bytes()),
                ("OEBPS/text/one.xhtml", one.as_bytes()),
                ("OEBPS/text/two.xhtml", two.as_bytes()),
                ("OEBPS/images/pic 1.png", &png),
            ],
        );
        let preview = render_document_preview(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let html = &preview.body_html;
        assert_sanitized(html);
        assert_eq!(preview.title.as_deref(), Some("Tiny Book"));
        assert_eq!(preview.unit_count, 2);
        assert!(html.find("Second file first").unwrap() < html.find("Chapter One").unwrap());
        assert!(html.contains("<h1>Chapter One</h1><p>Hello\u{a0}<strong>world</strong> <span class=\"link\">link</span></p>"), "{html}");
        assert!(html.contains("alt=\"Pic\""), "{html}");
        assert_eq!(html.matches("<img").count(), 1, "{html}");
        assert!(
            !html.contains("svg text") && !html.contains("alert") && !html.contains("color:red"),
            "{html}"
        );
        assert!(html.contains("<td colspan=\"2\">Cell</td>"), "{html}");
    }
}
