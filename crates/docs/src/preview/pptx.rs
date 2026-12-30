//! PowerPoint (`.pptx`/`.potx`/`.ppsx`/`.pptm`) → HTML: one card per slide in presentation order
//! with the title first, then shapes in reading order (top-to-bottom, left-to-right), bullet
//! lists with levels, run formatting, tables, pictures and speaker notes.

use std::collections::HashMap;
use std::fs::File;
use std::path::Path;

use super::html::{self, Cell, ImageBudget, ListBuilder, RunStyle};
use super::xml::{self, Element, MAX_DEPTH};
use super::{Converted, ooxml_core_title, read_zip_image};
use crate::reader::{
    MAX_SPREADSHEET_FILE_BYTES, check_file_size_limit, open_validated_zip_archive,
    read_zip_entry_string, resolve_pptx_slide_plan,
};

/// Slides rendered per deck.
const MAX_PREVIEW_SLIDES: usize = 500;

/// DrawingML run formatting (`<a:rPr b="1" i="1" u="sng" …>`).
fn drawingml_run_style(rpr: Option<&Element>) -> RunStyle {
    let Some(rpr) = rpr else {
        return RunStyle::default();
    };
    let flag = |name: &str| rpr.attr(name).is_some_and(|v| v == "1" || v == "true");
    let baseline = rpr
        .attr("baseline")
        .and_then(|v| v.parse::<i32>().ok())
        .unwrap_or(0);
    RunStyle {
        bold: flag("b"),
        italic: flag("i"),
        underline: rpr.attr("u").is_some_and(|u| u != "none"),
        strike: rpr.attr("strike").is_some_and(|s| s != "noStrike"),
        superscript: baseline > 0,
        subscript: baseline < 0,
        caps: rpr.attr("cap") == Some("all"),
        small_caps: rpr.attr("cap") == Some("small"),
    }
}

/// Inline HTML for one `<a:p>`.
fn paragraph_inline(p: &Element) -> String {
    let mut out = String::new();
    for el in p.elements() {
        match el.name.as_str() {
            "r" | "fld" => {
                let style = drawingml_run_style(el.child("rPr"));
                if let Some(t) = el.child("t") {
                    style.push_text(&t.text(), &mut out);
                }
            }
            "br" => out.push_str("<br>"),
            _ => {}
        }
    }
    out
}

/// Renders a `<p:txBody>`/`<a:txBody>`; `bulleted` is the default for paragraphs without
/// explicit bullet settings (body placeholders show bullets, free text boxes don't).
pub(crate) fn render_text_body(body: &Element, bulleted: bool, out: &mut String) {
    let mut lists = ListBuilder::default();
    for p in body.children_named("p") {
        let inner = paragraph_inline(p);
        if inner.trim().is_empty() {
            continue;
        }
        let ppr = p.child("pPr");
        let level = ppr
            .and_then(|pp| pp.attr("lvl"))
            .and_then(|l| l.parse::<u8>().ok())
            .unwrap_or(0);
        let bu_none = ppr.and_then(|pp| pp.child("buNone")).is_some();
        let bu_auto = ppr.and_then(|pp| pp.child("buAutoNum")).is_some();
        let bu_char = ppr.and_then(|pp| pp.child("buChar")).is_some();
        let is_item = !bu_none && (bulleted || bu_auto || bu_char);
        if is_item {
            lists.push_item(level, bu_auto, &inner, out);
        } else {
            lists.close_all(out);
            let align = ppr
                .and_then(|pp| pp.attr("algn"))
                .and_then(html::align_class);
            html::push_block("p", align, &inner, out);
        }
    }
    lists.close_all(out);
}

fn render_drawingml_table(tbl: &Element, out: &mut String) {
    let mut rows = Vec::new();
    let first_row_header = tbl
        .child("tblPr")
        .is_some_and(|p| p.attr("firstRow").is_some_and(|v| v == "1" || v == "true"));
    for (r, tr) in tbl.children_named("tr").take(2_000).enumerate() {
        let mut row = Vec::new();
        for tc in tr.children_named("tc").take(200) {
            // Cells covered by a merge carry hMerge/vMerge and render nothing.
            if tc.attr("hMerge").is_some() || tc.attr("vMerge").is_some() {
                continue;
            }
            let mut cell_html = String::new();
            if let Some(body) = tc.child("txBody") {
                render_text_body(body, false, &mut cell_html);
            }
            row.push(Cell {
                html: cell_html,
                colspan: tc
                    .attr("gridSpan")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(1),
                rowspan: tc.attr("rowSpan").and_then(|v| v.parse().ok()).unwrap_or(1),
                header: first_row_header && r == 0,
                class: None,
            });
        }
        rows.push(row);
    }
    html::push_table(&rows, out);
}

struct ShapeOut {
    title: bool,
    pos: (i64, i64),
    html: String,
}

fn shape_pos(el: &Element) -> (i64, i64) {
    el.find("off")
        .map(|off| {
            let n = |k: &str| off.attr(k).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
            (n("y"), n("x"))
        })
        .unwrap_or((i64::MAX / 2, 0))
}

struct SlideCtx<'a> {
    archive: &'a mut zip::ZipArchive<File>,
    images: &'a mut ImageBudget,
    rels: &'a HashMap<String, String>,
}

impl SlideCtx<'_> {
    fn collect_shapes(&mut self, tree: &Element, out: &mut Vec<ShapeOut>, depth: usize) {
        if depth > MAX_DEPTH / 4 {
            return;
        }
        for el in tree.elements() {
            match el.name.as_str() {
                "sp" => {
                    let ph = el.find("nvPr").and_then(|n| n.child("ph"));
                    let ph_type = ph.map(|p| p.attr("type").unwrap_or("body"));
                    if matches!(ph_type, Some("dt" | "ftr" | "sldNum" | "hdr")) {
                        continue;
                    }
                    let Some(body) = el.child("txBody") else {
                        continue;
                    };
                    let title = matches!(ph_type, Some("title" | "ctrTitle"));
                    let mut inner = String::new();
                    if title {
                        let text: Vec<String> = body
                            .children_named("p")
                            .map(paragraph_inline)
                            .filter(|t| !t.trim().is_empty())
                            .collect();
                        if !text.is_empty() {
                            inner = format!("<h2 class=\"slide-title\">{}</h2>", text.join("<br>"));
                        }
                    } else {
                        let bulleted = matches!(ph_type, Some("body" | "obj"));
                        render_text_body(body, bulleted, &mut inner);
                        if ph_type == Some("subTitle") && !inner.is_empty() {
                            inner = format!("<div class=\"subtitle\">{inner}</div>");
                        }
                    }
                    if !inner.is_empty() {
                        out.push(ShapeOut {
                            title,
                            pos: shape_pos(el),
                            html: inner,
                        });
                    }
                }
                "pic" => {
                    let Some(rid) = el.find("blip").and_then(|b| b.attr("embed")) else {
                        continue;
                    };
                    let alt = el
                        .find("cNvPr")
                        .and_then(|c| c.attr("descr").or_else(|| c.attr("title")))
                        .map(str::to_string);
                    let width = el
                        .find("ext")
                        .and_then(|e| e.attr("cx"))
                        .and_then(html::emu_to_px);
                    let uri = match self.rels.get(rid) {
                        Some(part) => {
                            let part = part.clone();
                            let archive = &mut *self.archive;
                            self.images
                                .cached_uri(&part, || read_zip_image(archive, &part))
                        }
                        None => {
                            self.images.skipped += 1;
                            None
                        }
                    };
                    let mut inner = String::from("<div class=\"images\">");
                    ImageBudget::push_img(uri.as_deref(), alt.as_deref(), width, &mut inner);
                    inner.push_str("</div>");
                    out.push(ShapeOut {
                        title: false,
                        pos: shape_pos(el),
                        html: inner,
                    });
                }
                "graphicFrame" => {
                    let mut inner = String::new();
                    if let Some(tbl) = el.find("tbl") {
                        render_drawingml_table(tbl, &mut inner);
                    } else if el.find("chart").is_some() {
                        inner.push_str("<span class=\"img-missing\">Chart</span>");
                    } else if el.find("relIds").is_some() {
                        inner.push_str("<span class=\"img-missing\">Diagram</span>");
                    }
                    if !inner.is_empty() {
                        out.push(ShapeOut {
                            title: false,
                            pos: shape_pos(el),
                            html: inner,
                        });
                    }
                }
                "grpSp" => self.collect_shapes(el, out, depth + 1),
                "AlternateContent" => {
                    if let Some(choice) = el.child("Choice") {
                        self.collect_shapes(choice, out, depth + 1);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Speaker-notes text from a notes slide (its body placeholder).
fn notes_html(xml: &str) -> String {
    let Ok(root) = xml::parse(xml) else {
        return String::new();
    };
    let mut shapes = Vec::new();
    root.find_all("sp", &mut shapes);
    let mut out = String::new();
    for sp in shapes {
        let is_body = sp
            .find("nvPr")
            .and_then(|n| n.child("ph"))
            .is_some_and(|ph| ph.attr("type") == Some("body"));
        if is_body && let Some(body) = sp.child("txBody") {
            render_text_body(body, false, &mut out);
        }
    }
    out
}

pub(super) fn convert(path: &Path) -> anyhow::Result<Converted> {
    check_file_size_limit(path, MAX_SPREADSHEET_FILE_BYTES, "PowerPoint")?;
    let mut archive = open_validated_zip_archive(path, "PowerPoint")?;
    let mut total_bytes = 0usize;
    let plan = resolve_pptx_slide_plan(&mut archive, &mut total_bytes)?;
    let title = ooxml_core_title(&mut archive);
    let mut images = ImageBudget::default();
    let mut out = String::new();
    let mut notices = Vec::new();
    let slide_count = plan.len();
    if slide_count > MAX_PREVIEW_SLIDES {
        notices.push(format!(
            "Showing the first {MAX_PREVIEW_SLIDES} of {slide_count} slides."
        ));
    }
    for (idx, (slide_path, notes_path, rels)) in
        plan.into_iter().take(MAX_PREVIEW_SLIDES).enumerate()
    {
        let Some(slide_xml) = read_zip_entry_string(&mut archive, &slide_path)? else {
            continue;
        };
        let Ok(root) = xml::parse(&slide_xml) else {
            continue;
        };
        let hidden = root.attr("show") == Some("0");
        let mut shapes = Vec::new();
        if let Some(tree) = root.child("cSld").and_then(|c| c.child("spTree")) {
            let mut ctx = SlideCtx {
                archive: &mut archive,
                images: &mut images,
                rels: &rels,
            };
            ctx.collect_shapes(tree, &mut shapes, 0);
        }
        shapes.sort_by_key(|s| (!s.title, s.pos));
        out.push_str("<section class=\"slide\"><span class=\"slide-num\">");
        out.push_str(&format!("{}", idx + 1));
        if hidden {
            out.push_str(" · hidden");
        }
        out.push_str("</span>");
        if shapes.is_empty() {
            out.push_str("<p class=\"empty\">No text on this slide.</p>");
        }
        for s in &shapes {
            if s.title {
                out.push_str(&s.html);
            } else {
                out.push_str("<div class=\"shape\">");
                out.push_str(&s.html);
                out.push_str("</div>");
            }
        }
        if let Some(notes_path) = notes_path
            && let Ok(Some(notes_xml)) = read_zip_entry_string(&mut archive, &notes_path)
        {
            let notes = notes_html(&notes_xml);
            if !notes.is_empty() {
                out.push_str("<details><summary>Speaker notes</summary>");
                out.push_str(&notes);
                out.push_str("</details>");
            }
        }
        out.push_str("</section>");
    }
    if slide_count == 0 {
        out.push_str("<p class=\"empty\">This presentation has no slides.</p>");
    }
    Ok(Converted {
        title,
        body: out,
        unit_count: slide_count,
        notices,
        skipped_images: images.skipped,
    })
}

#[cfg(test)]
mod tests {
    use crate::preview::render_document_preview;
    use crate::preview::test_support::{assert_sanitized, tiny_png, write_zip};

    const PRES: &str = r#"<p:presentation xmlns:p="urn:p" xmlns:r="urn:r"><p:sldIdLst><p:sldId id="257" r:id="rId3"/><p:sldId id="256" r:id="rId2"/></p:sldIdLst></p:presentation>"#;
    const PRES_RELS: &str = r#"<Relationships><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide2.xml"/></Relationships>"#;
    const SLIDE2_RELS: &str = r#"<Relationships><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="../notesSlides/notesSlide2.xml"/></Relationships>"#;

    fn slide(shapes: &str) -> String {
        format!(
            r#"<p:sld xmlns:p="urn:p" xmlns:a="urn:a" xmlns:r="urn:r"><p:cSld><p:spTree>{shapes}</p:spTree></p:cSld></p:sld>"#
        )
    }

    #[test]
    fn renders_slides_in_presentation_order_with_titles_bullets_images_and_notes() {
        let slide2 = slide(
            r#"<p:sp><p:nvSpPr><p:nvPr><p:ph type="body" idx="1"/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x="0" y="2000"/></a:xfrm></p:spPr><p:txBody><a:p><a:r><a:rPr b="1"/><a:t>Point A</a:t></a:r></a:p><a:p><a:pPr lvl="1"/><a:r><a:rPr u="none"/><a:t>Detail</a:t></a:r></a:p><a:p><a:pPr><a:buNone/></a:pPr><a:r><a:t>Plain</a:t></a:r></a:p></p:txBody></p:sp>
               <p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x="0" y="9000"/></a:xfrm></p:spPr><p:txBody><a:p><a:r><a:t>First &lt;slide&gt;</a:t></a:r></a:p></p:txBody></p:sp>
               <p:sp><p:nvSpPr><p:nvPr><p:ph type="sldNum"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>99</a:t></a:r></a:p></p:txBody></p:sp>
               <p:pic><p:nvPicPr><p:cNvPr id="4" name="Picture" descr="Logo"/></p:nvPicPr><p:blipFill><a:blip r:embed="rId1"/></p:blipFill></p:pic>"#,
        );
        let slide1 = slide(
            r#"<p:sp><p:nvSpPr><p:nvPr/></p:nvSpPr><p:txBody><a:p><a:r><a:t>Second slide text</a:t></a:r></a:p></p:txBody></p:sp>
               <p:graphicFrame><a:graphic><a:graphicData><a:tbl><a:tblPr firstRow="1"/><a:tr><a:tc><a:txBody><a:p><a:r><a:t>H</a:t></a:r></a:p></a:txBody></a:tc></a:tr><a:tr><a:tc><a:txBody><a:p><a:r><a:t>V</a:t></a:r></a:p></a:txBody></a:tc></a:tr></a:tbl></a:graphicData></a:graphic></p:graphicFrame>"#,
        );
        let notes = r#"<p:notes xmlns:p="urn:p" xmlns:a="urn:a"><p:cSld><p:spTree><p:sp><p:nvSpPr><p:nvPr><p:ph type="body" idx="1"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Say hello</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:notes>"#;
        let png = tiny_png();
        let dir = std::env::temp_dir().join(format!("sv-pptx-preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("deck.ppsx");
        write_zip(
            &path,
            &[
                ("ppt/presentation.xml", PRES.as_bytes()),
                ("ppt/_rels/presentation.xml.rels", PRES_RELS.as_bytes()),
                ("ppt/slides/slide1.xml", slide1.as_bytes()),
                ("ppt/slides/slide2.xml", slide2.as_bytes()),
                ("ppt/slides/_rels/slide2.xml.rels", SLIDE2_RELS.as_bytes()),
                ("ppt/notesSlides/notesSlide2.xml", notes.as_bytes()),
                ("ppt/media/image1.png", &png),
            ],
        );
        let preview = render_document_preview(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let html = &preview.body_html;
        assert_sanitized(html);
        assert_eq!(preview.unit_count, 2);
        let first = html.find("First &lt;slide&gt;").expect("slide 2 title");
        let second = html.find("Second slide text").expect("slide 1 text");
        assert!(first < second, "slides follow sldIdLst order: {html}");
        assert!(
            html.contains("<h2 class=\"slide-title\">First &lt;slide&gt;</h2><div class=\"shape\"><ul><li><strong>Point A</strong><ul><li>Detail</li></ul></li></ul><p>Plain</p></div>"),
            "{html}"
        );
        assert!(
            !html.contains(">99<"),
            "slide number placeholder skipped: {html}"
        );
        assert!(html.contains("alt=\"Logo\""), "{html}");
        assert!(
            html.contains("<summary>Speaker notes</summary><p>Say hello</p>"),
            "{html}"
        );
        assert!(
            html.contains("<th><p>H</p></th>") && html.contains("<td><p>V</p></td>"),
            "{html}"
        );
    }
}
