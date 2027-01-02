//! OpenDocument text (`.odt`/`.ott`) → HTML: headings, paragraph and span styles (bold, italic,
//! underline including an explicit "none", strike, caps, super/subscript, alignment) resolved
//! through automatic and named styles with parent inheritance, nested lists, tables with spans,
//! frames with images or text boxes, and footnotes/endnotes.

use std::collections::HashMap;
use std::fs::File;
use std::path::Path;

use super::html::{self, Cell, ImageBudget};
use super::xml::{self, Element, MAX_DEPTH, Node};
use super::{Converted, read_zip_image};
use crate::reader::{
    MAX_SPREADSHEET_FILE_BYTES, check_file_size_limit, open_validated_zip_archive,
    read_zip_entry_string, resolve_ooxml_target,
};

#[derive(Debug, Clone, Default)]
struct OdfStyle {
    parent: Option<String>,
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strike: Option<bool>,
    caps: Option<bool>,
    small_caps: Option<bool>,
    /// `Some(1)` super, `Some(-1)` sub, `Some(0)` normal.
    position: Option<i8>,
    align: Option<&'static str>,
    outline_level: Option<u8>,
    list_style: Option<String>,
}

fn parse_style(s: &Element) -> OdfStyle {
    let mut st = OdfStyle {
        parent: s.attr("parent-style-name").map(str::to_string),
        outline_level: s
            .attr("default-outline-level")
            .and_then(|v| v.parse::<u8>().ok())
            .filter(|v| *v > 0),
        list_style: s.attr("list-style-name").map(str::to_string),
        ..Default::default()
    };
    if let Some(tp) = s.child("text-properties") {
        if let Some(w) = tp.attr("font-weight") {
            st.bold = Some(w == "bold" || w.parse::<u32>().is_ok_and(|n| n >= 600));
        }
        if let Some(fs) = tp.attr("font-style") {
            st.italic = Some(fs == "italic" || fs == "oblique");
        }
        // `style:text-underline-style="none"` explicitly turns an inherited underline off.
        if let Some(u) = tp.attr("text-underline-style") {
            st.underline = Some(u != "none");
        } else if let Some(u) = tp.attr("text-underline-type") {
            st.underline = Some(u != "none");
        }
        if let Some(lt) = tp.attr("text-line-through-style") {
            st.strike = Some(lt != "none");
        }
        if let Some(tt) = tp.attr("text-transform") {
            st.caps = Some(tt == "uppercase");
        }
        if let Some(fv) = tp.attr("font-variant") {
            st.small_caps = Some(fv == "small-caps");
        }
        if let Some(pos) = tp.attr("text-position") {
            let first = pos.split_whitespace().next().unwrap_or("0");
            st.position = Some(if first == "super" {
                1
            } else if first == "sub" {
                -1
            } else {
                match first.trim_end_matches('%').parse::<f32>() {
                    Ok(v) if v > 0.0 => 1,
                    Ok(v) if v < 0.0 => -1,
                    _ => 0,
                }
            });
        }
    }
    if let Some(pp) = s.child("paragraph-properties")
        && let Some(a) = pp.attr("text-align")
    {
        st.align = html::align_class(a);
    }
    st
}

/// list-style name → level (1-based) → ordered?
type ListStyles = HashMap<String, HashMap<u8, bool>>;

fn collect_styles(root: &Element, styles: &mut HashMap<String, OdfStyle>, lists: &mut ListStyles) {
    for section in ["styles", "automatic-styles"] {
        let Some(sec) = root.child(section) else {
            continue;
        };
        for s in sec.elements() {
            match s.name.as_str() {
                "style" => {
                    if let Some(name) = s.attr("name") {
                        styles.insert(name.to_string(), parse_style(s));
                    }
                }
                "list-style" => {
                    if let Some(name) = s.attr("name") {
                        let mut levels = HashMap::new();
                        for lvl in s.elements() {
                            let level = lvl
                                .attr("level")
                                .and_then(|v| v.parse::<u8>().ok())
                                .unwrap_or(1);
                            levels.insert(level, lvl.name == "list-level-style-number");
                        }
                        lists.insert(name.to_string(), levels);
                    }
                }
                _ => {}
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Fmt {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    caps: bool,
    small_caps: bool,
    position: i8,
}

impl Fmt {
    fn run_style(self) -> html::RunStyle {
        html::RunStyle {
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            strike: self.strike,
            superscript: self.position > 0,
            subscript: self.position < 0,
            caps: self.caps,
            small_caps: self.small_caps,
        }
    }
}

struct Ctx<'a> {
    archive: &'a mut zip::ZipArchive<File>,
    styles: HashMap<String, OdfStyle>,
    lists: ListStyles,
    images: ImageBudget,
    notes: Vec<String>,
    /// Table cells still allowed in the preview, counting each repeated copy (and the cells of
    /// nested tables it carries), so repeats can't multiply into a huge page.
    table_cells_left: usize,
}

const MAX_TABLE_CELLS: usize = 200_000;

impl Ctx<'_> {
    fn chain(&self, name: Option<&str>) -> Vec<&OdfStyle> {
        let mut out = Vec::new();
        let mut cur = name.map(str::to_string);
        while let Some(n) = cur {
            if out.len() > 12 {
                break;
            }
            let Some(st) = self.styles.get(&n) else { break };
            out.push(st);
            cur = st.parent.clone();
        }
        out
    }

    /// Applies a style (and its parents) on top of `base`.
    fn apply(&self, base: Fmt, name: Option<&str>) -> Fmt {
        let chain = self.chain(name);
        let mut f = base;
        for st in chain.iter().rev() {
            if let Some(v) = st.bold {
                f.bold = v;
            }
            if let Some(v) = st.italic {
                f.italic = v;
            }
            if let Some(v) = st.underline {
                f.underline = v;
            }
            if let Some(v) = st.strike {
                f.strike = v;
            }
            if let Some(v) = st.caps {
                f.caps = v;
            }
            if let Some(v) = st.small_caps {
                f.small_caps = v;
            }
            if let Some(v) = st.position {
                f.position = v;
            }
        }
        f
    }

    fn render_blocks(
        &mut self,
        container: &Element,
        list_style: Option<&str>,
        out: &mut String,
        depth: usize,
    ) {
        if depth > MAX_DEPTH / 2 {
            return;
        }
        for el in container.elements() {
            match el.name.as_str() {
                "p" | "h" => self.render_paragraph(el, out, depth + 1),
                "list" => self.render_list(el, list_style, 1, out, depth + 1),
                "table" => self.render_table(el, out, depth + 1),
                "section" | "index-body" | "table-of-content" | "alphabetical-index"
                | "illustration-index" | "bibliography" | "user-index" | "object-index"
                | "table-index" | "change" | "inserted" => {
                    self.render_blocks(el, list_style, out, depth + 1)
                }
                "frame" => {
                    let mut inner = String::new();
                    self.render_frame(el, &mut inner, depth + 1);
                    if !inner.is_empty() {
                        out.push_str("<p>");
                        out.push_str(&inner);
                        out.push_str("</p>");
                    }
                }
                _ => {}
            }
        }
    }

    fn render_list(
        &mut self,
        list: &Element,
        inherited: Option<&str>,
        level: u8,
        out: &mut String,
        depth: usize,
    ) {
        if depth > MAX_DEPTH / 2 {
            return;
        }
        // A nested list without its own style continues the outer list's style.
        // Otherwise a paragraph style may name the list style its paragraphs use.
        let style =
            list.attr("style-name")
                .map(str::to_string)
                .or_else(|| inherited.map(str::to_string))
                .or_else(|| {
                    let first_para = list.children_named("list-item").next().and_then(|item| {
                        item.elements().find(|c| c.name == "p" || c.name == "h")
                    })?;
                    self.chain(first_para.attr("style-name"))
                        .into_iter()
                        .find_map(|s| s.list_style.clone())
                });
        let ordered = style
            .as_deref()
            .and_then(|s| self.lists.get(s))
            .and_then(|levels| levels.get(&level).copied())
            .unwrap_or(false);
        out.push_str(if ordered { "<ol>" } else { "<ul>" });
        for item in list.elements() {
            if item.name != "list-item" && item.name != "list-header" {
                continue;
            }
            out.push_str(if item.name == "list-header" {
                "<li class=\"nolabel\">"
            } else {
                "<li>"
            });
            // A single paragraph renders inline; several keep their own blocks.
            let multi = item
                .elements()
                .filter(|c| c.name == "p" || c.name == "h")
                .count()
                > 1;
            for child in item.elements() {
                match child.name.as_str() {
                    "list" => self.render_list(child, style.as_deref(), level + 1, out, depth + 1),
                    "p" | "h" => {
                        let mut inner = String::new();
                        let fmt = self.apply(Fmt::default(), child.attr("style-name"));
                        self.render_inline(child, fmt, &mut inner, depth + 1);
                        if multi {
                            html::push_block("p", None, &inner, out);
                        } else {
                            out.push_str(&inner);
                        }
                    }
                    _ => {
                        let mut wrapper = Element::default();
                        wrapper.children.push(Node::Element(child.clone()));
                        self.render_blocks(&wrapper, style.as_deref(), out, depth + 1);
                    }
                }
            }
            out.push_str("</li>");
        }
        out.push_str(if ordered { "</ol>" } else { "</ul>" });
    }

    fn render_paragraph(&mut self, p: &Element, out: &mut String, depth: usize) {
        let style_name = p.attr("style-name");
        let chain = self.chain(style_name);
        let align = chain.iter().find_map(|s| s.align);
        let level = if p.name == "h" {
            p.attr("outline-level")
                .and_then(|v| v.parse::<u8>().ok())
                .or_else(|| chain.iter().find_map(|s| s.outline_level))
                .or(Some(1))
        } else {
            None
        };
        let fmt = self.apply(Fmt::default(), style_name);
        let mut inner = String::new();
        let mut blocks = String::new();
        self.render_inline_with_blocks(p, fmt, &mut inner, &mut blocks, depth + 1);
        match level {
            Some(l) if !inner.trim().is_empty() => {
                html::push_block(&format!("h{}", l.clamp(1, 6)), align, &inner, out)
            }
            _ => html::push_block("p", align, &inner, out),
        }
        out.push_str(&blocks);
    }

    fn render_inline(&mut self, container: &Element, fmt: Fmt, out: &mut String, depth: usize) {
        let mut blocks = String::new();
        self.render_inline_with_blocks(container, fmt, out, &mut blocks, depth);
        out.push_str(&blocks);
    }

    fn render_inline_with_blocks(
        &mut self,
        container: &Element,
        fmt: Fmt,
        out: &mut String,
        blocks: &mut String,
        depth: usize,
    ) {
        if depth > MAX_DEPTH / 2 {
            return;
        }
        for node in &container.children {
            let el = match node {
                Node::Text(t) => {
                    fmt.run_style().push_text(t, out);
                    continue;
                }
                Node::Element(e) => e,
            };
            match el.name.as_str() {
                "span" => {
                    let f = self.apply(fmt, el.attr("style-name"));
                    self.render_inline_with_blocks(el, f, out, blocks, depth + 1);
                }
                "a" => {
                    out.push_str("<span class=\"link\">");
                    let mut f = self.apply(fmt, el.attr("style-name"));
                    f.underline = false;
                    self.render_inline_with_blocks(el, f, out, blocks, depth + 1);
                    out.push_str("</span>");
                }
                "s" => {
                    let n = el
                        .attr("c")
                        .and_then(|c| c.parse::<usize>().ok())
                        .unwrap_or(1)
                        .min(200);
                    out.push_str(&"\u{a0}".repeat(n));
                }
                "tab" => out.push_str("<span class=\"tab\"></span>"),
                "line-break" => out.push_str("<br>"),
                "note" => {
                    if let Some(body) = el.child("note-body") {
                        let n = self.notes.len() + 1;
                        self.notes.push(String::new());
                        let mut note_html = String::new();
                        self.render_blocks(body, None, &mut note_html, depth + 1);
                        self.notes[n - 1] = note_html;
                        out.push_str(&format!("<sup class=\"fn\">{n}</sup>"));
                    }
                }
                "frame" => self.render_frame_inline(el, out, blocks, depth + 1),
                "annotation" | "annotation-end" | "bookmark" | "bookmark-start"
                | "bookmark-end" | "reference-mark" | "soft-page-break" | "tracked-changes"
                | "deletion" => {}
                // Fields, sequences, meta and other text containers: keep their text.
                _ => self.render_inline_with_blocks(el, fmt, out, blocks, depth + 1),
            }
        }
    }

    /// Images inline; text boxes after the paragraph.
    fn render_frame_inline(
        &mut self,
        frame: &Element,
        out: &mut String,
        blocks: &mut String,
        depth: usize,
    ) {
        if let Some(tb) = frame.child("text-box") {
            let mut inner = String::new();
            self.render_blocks(tb, None, &mut inner, depth + 1);
            if !inner.is_empty() {
                blocks.push_str("<div class=\"textbox\">");
                blocks.push_str(&inner);
                blocks.push_str("</div>");
            }
            return;
        }
        self.render_frame(frame, out, depth);
    }

    fn render_frame(&mut self, frame: &Element, out: &mut String, depth: usize) {
        if let Some(tb) = frame.child("text-box") {
            let mut inner = String::new();
            self.render_blocks(tb, None, &mut inner, depth + 1);
            if !inner.is_empty() {
                out.push_str("<span class=\"textbox\">");
                out.push_str(&inner);
                out.push_str("</span>");
            }
            return;
        }
        // Prefer a raster picture over an embedded object's replacement image.
        let Some(img) = frame.children_named("image").next() else {
            return;
        };
        let alt = frame
            .child("desc")
            .or_else(|| frame.child("title"))
            .map(|d| d.text())
            .or_else(|| frame.attr("name").map(str::to_string));
        let width = frame.attr("width").and_then(odf_length_to_px);
        let uri = match img.attr("href") {
            // Only package-internal pictures; external links would be remote fetches.
            Some(href) if !href.contains(':') && !href.starts_with("//") => {
                let part = resolve_ooxml_target("content.xml", href.trim_start_matches("./"));
                let archive = &mut *self.archive;
                self.images
                    .cached_uri(&part, || read_zip_image(archive, &part))
            }
            _ => {
                self.images.skipped += 1;
                None
            }
        };
        ImageBudget::push_img(uri.as_deref(), alt.as_deref(), width, out);
    }

    fn render_table(&mut self, table: &Element, out: &mut String, depth: usize) {
        let mut rows = Vec::new();
        let mut row_elems: Vec<(&Element, bool)> = Vec::new();
        for el in table.elements() {
            match el.name.as_str() {
                "table-row" => row_elems.push((el, false)),
                "table-header-rows" => {
                    row_elems.extend(el.children_named("table-row").map(|r| (r, true)))
                }
                "table-rows" | "table-row-group" => {
                    row_elems.extend(el.children_named("table-row").map(|r| (r, false)))
                }
                _ => {}
            }
        }
        for (tr, header) in row_elems.into_iter().take(5_000) {
            let repeat = tr
                .attr("number-rows-repeated")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1)
                .clamp(1, 50);
            let mut row = Vec::new();
            let row_start = self.table_cells_left;
            for tc in tr.elements().take(1_000) {
                if tc.name != "table-cell" {
                    // Covered cells belong to a spanning neighbour.
                    continue;
                }
                if self.table_cells_left == 0 {
                    break;
                }
                let cell_start = self.table_cells_left;
                let mut cell_html = String::new();
                self.render_blocks(tc, None, &mut cell_html, depth + 1);
                self.table_cells_left = self.table_cells_left.saturating_sub(1);
                // What one copy of this cell costs, nested tables included.
                let weight = (cell_start - self.table_cells_left).max(1);
                let repeat_cols = tc
                    .attr("number-columns-repeated")
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, 50);
                for i in 0..repeat_cols {
                    if i > 0 {
                        if self.table_cells_left < weight {
                            break;
                        }
                        self.table_cells_left -= weight;
                    }
                    row.push(Cell {
                        html: cell_html.clone(),
                        colspan: tc
                            .attr("number-columns-spanned")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(1),
                        rowspan: tc
                            .attr("number-rows-spanned")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(1),
                        header,
                        class: None,
                    });
                }
            }
            let row_weight = (row_start - self.table_cells_left).max(1);
            for i in 0..repeat {
                if i > 0 {
                    if self.table_cells_left < row_weight {
                        break;
                    }
                    self.table_cells_left -= row_weight;
                }
                rows.push(row.clone());
            }
        }
        html::push_table(&rows, out);
    }
}

/// `"6.5in"`, `"16.51cm"`, `"120mm"`, `"300pt"` → CSS pixels.
fn odf_length_to_px(raw: &str) -> Option<u32> {
    let raw = raw.trim();
    let split = raw.find(|c: char| c.is_ascii_alphabetic())?;
    let (num, unit) = raw.split_at(split);
    let v: f64 = num.parse().ok()?;
    let px = match unit {
        "in" => v * 96.0,
        "cm" => v * 96.0 / 2.54,
        "mm" => v * 96.0 / 25.4,
        "pt" => v * 96.0 / 72.0,
        "pc" => v * 16.0,
        "px" => v,
        _ => return None,
    };
    (px > 0.0).then(|| px.round() as u32)
}

pub(super) fn convert(path: &Path) -> anyhow::Result<Converted> {
    check_file_size_limit(path, MAX_SPREADSHEET_FILE_BYTES, "OpenDocument")?;
    let mut archive = open_validated_zip_archive(path, "OpenDocument")?;
    let content = read_zip_entry_string(&mut archive, "content.xml")?
        .ok_or_else(|| anyhow::anyhow!("OpenDocument archive is missing content.xml"))?;
    let mut styles = HashMap::new();
    let mut lists = ListStyles::new();
    if let Some(styles_xml) = read_zip_entry_string(&mut archive, "styles.xml")?
        && let Ok(root) = xml::parse(&styles_xml)
    {
        collect_styles(&root, &mut styles, &mut lists);
    }
    let root = xml::parse(&content)?;
    // Automatic styles in content.xml win over same-named ones in styles.xml.
    collect_styles(&root, &mut styles, &mut lists);
    let title = read_zip_entry_string(&mut archive, "meta.xml")
        .ok()
        .flatten()
        .and_then(|m| xml::parse(&m).ok())
        .and_then(|m| m.find("title").map(Element::text))
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let text = root
        .child("body")
        .and_then(|b| b.child("text"))
        .ok_or_else(|| anyhow::anyhow!("this OpenDocument file has no text body"))?;
    let mut ctx = Ctx {
        archive: &mut archive,
        styles,
        lists,
        images: ImageBudget::default(),
        notes: Vec::new(),
        table_cells_left: MAX_TABLE_CELLS,
    };
    let mut out = String::new();
    ctx.render_blocks(text, None, &mut out, 0);
    if !ctx.notes.is_empty() {
        out.push_str("<section class=\"footnotes\"><h2>Notes</h2><ol>");
        for n in &ctx.notes {
            out.push_str("<li>");
            out.push_str(n);
            out.push_str("</li>");
        }
        out.push_str("</ol></section>");
    }
    if out.replace("<p><br></p>", "").trim().is_empty() {
        out = "<p class=\"empty\">This document is empty.</p>".to_string();
    }
    Ok(Converted {
        title,
        body: out,
        unit_count: 0,
        notices: Vec::new(),
        skipped_images: ctx.images.skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::render_document_preview;
    use crate::preview::test_support::{assert_sanitized, tiny_png, write_zip};

    #[test]
    fn repeated_cells_in_nested_tables_stay_bounded() {
        let mut inner = "<text:p>x</text:p>".to_string();
        for _ in 0..4 {
            inner = format!(
                r#"<table:table><table:table-row table:number-rows-repeated="50"><table:table-cell table:number-columns-repeated="50">{inner}</table:table-cell></table:table-row></table:table>"#
            );
        }
        let content = format!(
            r#"<office:document-content xmlns:office="o" xmlns:text="t" xmlns:table="tb"><office:body><office:text>{inner}</office:text></office:body></office:document-content>"#
        );
        let dir = std::env::temp_dir().join(format!("sv-odt-bomb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bomb.odt");
        write_zip(
            &path,
            &[("mimetype", b"application/vnd.oasis.opendocument.text"), ("content.xml", content.as_bytes())],
        );
        let preview = render_document_preview(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let cells = preview.body_html.matches("<td").count();
        assert!(cells > 0 && cells <= MAX_TABLE_CELLS, "{cells}");
    }

    #[test]
    fn parses_odf_lengths() {
        assert_eq!(odf_length_to_px("1in"), Some(96));
        assert_eq!(odf_length_to_px("2.54cm"), Some(96));
        assert_eq!(odf_length_to_px("72pt"), Some(96));
        assert_eq!(odf_length_to_px("abc"), None);
    }

    #[test]
    fn renders_odt_styles_lists_tables_images_and_notes() {
        let styles = r#"<office:document-styles xmlns:office="o" xmlns:style="s" xmlns:fo="f" xmlns:text="t"><office:styles>
            <style:style style:name="Emph" style:family="text"><style:text-properties fo:font-style="italic" style:text-underline-style="solid"/></style:style>
            <text:list-style style:name="Numbered"><text:list-level-style-number text:level="1"/><text:list-level-style-bullet text:level="2"/></text:list-style>
          </office:styles></office:document-styles>"#;
        let content = r#"<office:document-content xmlns:office="o" xmlns:style="s" xmlns:fo="f" xmlns:text="t" xmlns:table="tb" xmlns:draw="d" xmlns:xlink="x"><office:automatic-styles>
            <style:style style:name="T1" style:family="text"><style:text-properties fo:font-weight="bold"/></style:style>
            <style:style style:name="T2" style:family="text" style:parent-style-name="Emph"><style:text-properties style:text-underline-style="none"/></style:style>
            <style:style style:name="P1" style:family="paragraph"><style:paragraph-properties fo:text-align="center"/></style:style>
          </office:automatic-styles><office:body><office:text>
            <text:h text:outline-level="2">Intro &amp; scope</text:h>
            <text:p text:style-name="P1">A <text:span text:style-name="T1">bold</text:span> and <text:span text:style-name="T2">not underlined</text:span><text:s text:c="2"/>end<text:note><text:note-citation>1</text:note-citation><text:note-body><text:p>Footnote text</text:p></text:note-body></text:note></text:p>
            <text:list text:style-name="Numbered"><text:list-item><text:p>First</text:p><text:list><text:list-item><text:p>Nested</text:p></text:list-item></text:list></text:list-item><text:list-item><text:p>Second</text:p></text:list-item></text:list>
            <table:table><table:table-header-rows><table:table-row><table:table-cell table:number-columns-spanned="2"><text:p>Head</text:p></table:table-cell><table:covered-table-cell/></table:table-row></table:table-header-rows><table:table-row><table:table-cell><text:p>a</text:p></table:table-cell><table:table-cell><text:p>b</text:p></table:table-cell></table:table-row></table:table>
            <text:p><draw:frame draw:name="Photo" svg:width="1in" xmlns:svg="v"><draw:image xlink:href="Pictures/p.png"/></draw:frame><draw:frame><draw:image xlink:href="https://evil.example/x.png"/></draw:frame></text:p>
          </office:text></office:body></office:document-content>"#;
        let meta = r#"<office:document-meta xmlns:office="o" xmlns:dc="dc"><office:meta><dc:title>My ODT</dc:title></office:meta></office:document-meta>"#;
        let png = tiny_png();
        let dir = std::env::temp_dir().join(format!("sv-odt-preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("doc.odt");
        write_zip(
            &path,
            &[
                ("mimetype", b"application/vnd.oasis.opendocument.text"),
                ("content.xml", content.as_bytes()),
                ("styles.xml", styles.as_bytes()),
                ("meta.xml", meta.as_bytes()),
                ("Pictures/p.png", &png),
            ],
        );
        let preview = render_document_preview(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let html = &preview.body_html;
        assert_sanitized(html);
        assert_eq!(preview.title.as_deref(), Some("My ODT"));
        assert!(html.contains("<h2>Intro &amp; scope</h2>"), "{html}");
        assert!(html.contains("<p class=\"al-c\">A <strong>bold</strong> and <em>not underlined</em>\u{a0}\u{a0}end<sup class=\"fn\">1</sup></p>"), "{html}");
        assert!(
            html.contains("<ol><li>First<ul><li>Nested</li></ul></li><li>Second</li></ol>"),
            "{html}"
        );
        assert!(
            html.contains(
                "<th colspan=\"2\"><p>Head</p></th></tr><tr><td><p>a</p></td><td><p>b</p></td>"
            ),
            "{html}"
        );
        assert!(html.contains("alt=\"Photo\" width=\"96\""), "{html}");
        assert!(html.contains("<li><p>Footnote text</p></li>"), "{html}");
        assert_eq!(
            html.matches("<img").count(),
            1,
            "remote image dropped: {html}"
        );
    }
}
