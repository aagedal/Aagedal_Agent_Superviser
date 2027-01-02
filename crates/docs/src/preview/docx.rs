//! Word (`.docx`/`.dotx`/`.docm`) → HTML: styles (headings, inherited run formatting), numbering
//! (nested bullet/numbered lists), tables with merged cells, inline images, text boxes and
//! footnotes/endnotes.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::Path;

use super::html::{self, Cell, ImageBudget, ListBuilder, RunStyle};
use super::xml::{self, Element, MAX_DEPTH};
use super::{Converted, ooxml_core_title, read_zip_image};
use crate::reader::{
    MAX_SPREADSHEET_FILE_BYTES, check_file_size_limit, open_validated_zip_archive,
    parse_ooxml_rels, read_zip_entry_string, resolve_ooxml_target,
};

/// Tri-state run properties so styles can turn formatting off as well as on.
#[derive(Debug, Clone, Copy, Default)]
struct RunProps {
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strike: Option<bool>,
    caps: Option<bool>,
    small_caps: Option<bool>,
    hidden: Option<bool>,
    /// `Some(1)` superscript, `Some(-1)` subscript, `Some(0)` baseline.
    vert: Option<i8>,
}

impl RunProps {
    fn parse(rpr: &Element) -> Self {
        let mut p = RunProps::default();
        for e in rpr.elements() {
            let on = html::toggle_on(e.attr("val"));
            match e.name.as_str() {
                "b" => p.bold = Some(on),
                "i" => p.italic = Some(on),
                // `<w:u w:val="none"/>` explicitly turns an inherited underline off.
                "u" => p.underline = Some(on),
                "strike" | "dstrike" => p.strike = Some(on),
                "caps" => p.caps = Some(on),
                "smallCaps" => p.small_caps = Some(on),
                "vanish" => p.hidden = Some(on),
                "vertAlign" => {
                    p.vert = Some(match e.attr("val") {
                        Some("superscript") => 1,
                        Some("subscript") => -1,
                        _ => 0,
                    })
                }
                _ => {}
            }
        }
        p
    }

    /// Overlays `top` onto `self` (later wins).
    fn merged(self, top: RunProps) -> Self {
        RunProps {
            bold: top.bold.or(self.bold),
            italic: top.italic.or(self.italic),
            underline: top.underline.or(self.underline),
            strike: top.strike.or(self.strike),
            caps: top.caps.or(self.caps),
            small_caps: top.small_caps.or(self.small_caps),
            hidden: top.hidden.or(self.hidden),
            vert: top.vert.or(self.vert),
        }
    }

    fn style(self) -> RunStyle {
        RunStyle {
            bold: self.bold.unwrap_or(false),
            italic: self.italic.unwrap_or(false),
            underline: self.underline.unwrap_or(false),
            strike: self.strike.unwrap_or(false),
            superscript: self.vert == Some(1),
            subscript: self.vert == Some(-1),
            caps: self.caps.unwrap_or(false),
            small_caps: self.small_caps.unwrap_or(false),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct WStyle {
    based_on: Option<String>,
    /// 1-based heading level.
    heading: Option<u8>,
    title: bool,
    subtitle: bool,
    run: RunProps,
    num: Option<(String, u8)>,
}

fn heading_from_name(name: &str) -> Option<u8> {
    let lower = name.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("heading")?.trim();
    let n: u8 = rest.parse().ok()?;
    (1..=9).contains(&n).then_some(n.min(6))
}

fn parse_styles(xml: &str) -> (HashMap<String, WStyle>, RunProps, Option<String>) {
    let mut styles = HashMap::new();
    let mut defaults = RunProps::default();
    let mut default_para = None;
    let Ok(root) = xml::parse(xml) else {
        return (styles, defaults, default_para);
    };
    if let Some(rpr) = root
        .child("docDefaults")
        .and_then(|d| d.child("rPrDefault"))
        .and_then(|d| d.child("rPr"))
    {
        defaults = RunProps::parse(rpr);
    }
    for s in root.children_named("style") {
        let Some(id) = s.attr("styleId") else {
            continue;
        };
        let name = s.child("name").and_then(|n| n.attr("val")).unwrap_or("");
        let lower = name.to_ascii_lowercase();
        let ppr = s.child("pPr");
        let outline = ppr
            .and_then(|p| p.child("outlineLvl"))
            .and_then(|o| o.attr("val"))
            .and_then(|v| v.parse::<u8>().ok())
            .filter(|v| *v < 6)
            .map(|v| v + 1);
        let num = ppr.and_then(|p| p.child("numPr")).and_then(parse_num_pr);
        let st = WStyle {
            based_on: s
                .child("basedOn")
                .and_then(|b| b.attr("val"))
                .map(str::to_string),
            heading: heading_from_name(name)
                .or_else(|| heading_from_name(id))
                .or(outline),
            title: lower == "title" || id.eq_ignore_ascii_case("title"),
            subtitle: lower == "subtitle" || id.eq_ignore_ascii_case("subtitle"),
            run: s.child("rPr").map(RunProps::parse).unwrap_or_default(),
            num,
        };
        if s.attr("type") == Some("paragraph")
            && html::toggle_on(s.attr("default"))
            && s.attr("default").is_some()
        {
            default_para = Some(id.to_string());
        }
        styles.insert(id.to_string(), st);
    }
    (styles, defaults, default_para)
}

fn parse_num_pr(num_pr: &Element) -> Option<(String, u8)> {
    let num_id = num_pr.child("numId")?.attr("val")?.to_string();
    let ilvl = num_pr
        .child("ilvl")
        .and_then(|i| i.attr("val"))
        .and_then(|v| v.parse::<u8>().ok())
        .unwrap_or(0);
    Some((num_id, ilvl))
}

/// numId → (ilvl → ordered?).
fn parse_numbering(xml: &str) -> HashMap<String, HashMap<u8, bool>> {
    let mut out = HashMap::new();
    let Ok(root) = xml::parse(xml) else {
        return out;
    };
    let mut abstracts: HashMap<String, HashMap<u8, bool>> = HashMap::new();
    for a in root.children_named("abstractNum") {
        let Some(id) = a.attr("abstractNumId") else {
            continue;
        };
        let mut levels = HashMap::new();
        for lvl in a.children_named("lvl") {
            let Some(ilvl) = lvl.attr("ilvl").and_then(|v| v.parse::<u8>().ok()) else {
                continue;
            };
            let fmt = lvl
                .child("numFmt")
                .and_then(|f| f.attr("val"))
                .unwrap_or("decimal");
            levels.insert(ilvl, !matches!(fmt, "bullet" | "none"));
        }
        abstracts.insert(id.to_string(), levels);
    }
    for n in root.children_named("num") {
        let (Some(num_id), Some(abs)) = (
            n.attr("numId"),
            n.child("abstractNumId").and_then(|a| a.attr("val")),
        ) else {
            continue;
        };
        if let Some(levels) = abstracts.get(abs) {
            out.insert(num_id.to_string(), levels.clone());
        }
    }
    out
}

struct Ctx<'a> {
    archive: &'a mut zip::ZipArchive<File>,
    rels: HashMap<String, String>,
    styles: HashMap<String, WStyle>,
    doc_defaults: RunProps,
    default_para: Option<String>,
    numbering: HashMap<String, HashMap<u8, bool>>,
    images: ImageBudget,
    footnotes: HashMap<String, Element>,
    endnotes: HashMap<String, Element>,
    rendered_notes: Vec<String>,
    /// Notes being rendered right now, so a note that references itself can't recurse.
    open_notes: HashSet<(bool, String)>,
}

/// Most foot- and endnotes rendered; notes referencing other notes could otherwise multiply.
const MAX_NOTES: usize = 5_000;

/// Paragraph-level information gathered while rendering inline content.
#[derive(Default)]
struct ParaState {
    page_break_after: bool,
    /// Text boxes and other block content found inside runs, emitted after the paragraph.
    deferred: String,
}

impl Ctx<'_> {
    fn style_chain(&self, id: &str) -> Vec<&WStyle> {
        let mut chain = Vec::new();
        let mut cur = Some(id.to_string());
        while let Some(sid) = cur {
            if chain.len() > 12 {
                break;
            }
            let Some(st) = self.styles.get(&sid) else {
                break;
            };
            chain.push(st);
            cur = st.based_on.clone();
        }
        chain
    }

    fn style_run_props(&self, id: Option<&str>) -> RunProps {
        let Some(id) = id else {
            return RunProps::default();
        };
        self.style_chain(id)
            .into_iter()
            .rev()
            .fold(RunProps::default(), |acc, s| acc.merged(s.run))
    }

    fn image_uri(&mut self, rid: &str) -> Option<String> {
        let part = self.rels.get(rid)?.clone();
        let archive = &mut *self.archive;
        self.images
            .cached_uri(&part, || read_zip_image(archive, &part))
    }

    fn render_blocks(&mut self, container: &Element, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH / 2 {
            return;
        }
        let mut lists = ListBuilder::default();
        self.render_block_children(container, &mut lists, out, depth);
        lists.close_all(out);
    }

    fn render_block_children(
        &mut self,
        container: &Element,
        lists: &mut ListBuilder,
        out: &mut String,
        depth: usize,
    ) {
        for el in container.elements() {
            match el.name.as_str() {
                "p" => self.render_paragraph(el, lists, out, depth),
                "tbl" => {
                    lists.close_all(out);
                    self.render_table(el, out, depth);
                }
                "sdt" => {
                    if let Some(content) = el.child("sdtContent") {
                        self.render_block_children(content, lists, out, depth + 1);
                    }
                }
                "customXml" | "ins" | "moveTo" | "smartTag" => {
                    self.render_block_children(el, lists, out, depth + 1)
                }
                "AlternateContent" => {
                    if let Some(choice) = el.child("Choice") {
                        self.render_block_children(choice, lists, out, depth + 1);
                    }
                }
                _ => {}
            }
        }
    }

    fn render_paragraph(
        &mut self,
        p: &Element,
        lists: &mut ListBuilder,
        out: &mut String,
        depth: usize,
    ) {
        let ppr = p.child("pPr");
        let style_id = ppr
            .and_then(|pp| pp.child("pStyle"))
            .and_then(|s| s.attr("val"))
            .map(str::to_string)
            .or_else(|| self.default_para.clone());
        let chain: Vec<WStyle> = style_id
            .as_deref()
            .map(|id| self.style_chain(id).into_iter().cloned().collect())
            .unwrap_or_default();
        let outline = ppr
            .and_then(|pp| pp.child("outlineLvl"))
            .and_then(|o| o.attr("val"))
            .and_then(|v| v.parse::<u8>().ok())
            .filter(|v| *v < 6)
            .map(|v| v + 1);
        let heading = outline.or_else(|| chain.iter().find_map(|s| s.heading));
        let is_title = chain.first().is_some_and(|s| s.title);
        let is_subtitle = chain.first().is_some_and(|s| s.subtitle);
        let num = ppr
            .and_then(|pp| pp.child("numPr"))
            .and_then(parse_num_pr)
            .or_else(|| chain.iter().find_map(|s| s.num.clone()));
        let align = ppr
            .and_then(|pp| pp.child("jc"))
            .and_then(|j| j.attr("val"))
            .and_then(html::align_class);
        if ppr
            .and_then(|pp| pp.child("pageBreakBefore"))
            .is_some_and(|e| html::toggle_on(e.attr("val")))
        {
            lists.close_all(out);
            out.push_str("<div class=\"page-break\"></div>");
        }

        let base = self
            .doc_defaults
            .merged(self.style_run_props(style_id.as_deref()));
        let mut state = ParaState::default();
        let mut inner = String::new();
        self.render_inline(p, base, false, &mut inner, &mut state, depth + 1);

        let list_info = num.and_then(|(num_id, ilvl)| {
            // numId 0 removes numbering inherited from a style.
            (num_id != "0").then(|| {
                let ordered = self
                    .numbering
                    .get(&num_id)
                    .and_then(|levels| levels.get(&ilvl).copied())
                    .unwrap_or(false);
                (ilvl, ordered)
            })
        });

        match (heading, list_info) {
            (Some(level), _) if !inner.trim().is_empty() => {
                lists.close_all(out);
                let tag = format!("h{level}");
                let class = if is_title { Some("title") } else { align };
                html::push_block(&tag, class, &inner, out);
            }
            (_, Some((ilvl, ordered))) if !inner.trim().is_empty() => {
                lists.push_item(ilvl, ordered, &inner, out);
            }
            _ => {
                lists.close_all(out);
                if is_title && !inner.trim().is_empty() {
                    html::push_block("h1", Some("title"), &inner, out);
                } else if is_subtitle {
                    html::push_block("p", Some("subtitle"), &inner, out);
                } else {
                    html::push_block("p", align, &inner, out);
                }
            }
        }
        if !state.deferred.is_empty() {
            lists.close_all(out);
            out.push_str(&state.deferred);
        }
        if state.page_break_after {
            lists.close_all(out);
            out.push_str("<div class=\"page-break\"></div>");
        }
    }

    fn render_inline(
        &mut self,
        container: &Element,
        base: RunProps,
        link: bool,
        out: &mut String,
        state: &mut ParaState,
        depth: usize,
    ) {
        if depth > MAX_DEPTH / 2 {
            return;
        }
        for el in container.elements() {
            match el.name.as_str() {
                "r" => self.render_run(el, base, link, out, state, depth + 1),
                "hyperlink" => {
                    out.push_str("<span class=\"link\">");
                    self.render_inline(el, base, true, out, state, depth + 1);
                    out.push_str("</span>");
                }
                "ins" | "moveTo" | "smartTag" | "customXml" | "fldSimple" | "bdo" | "dir" => {
                    self.render_inline(el, base, link, out, state, depth + 1)
                }
                "sdt" => {
                    if let Some(content) = el.child("sdtContent") {
                        self.render_inline(content, base, link, out, state, depth + 1);
                    }
                }
                "oMath" | "oMathPara" => {
                    out.push_str("<em>");
                    html::escape_into(&el.text(), out);
                    out.push_str("</em>");
                }
                _ => {}
            }
        }
    }

    fn render_run(
        &mut self,
        r: &Element,
        base: RunProps,
        link: bool,
        out: &mut String,
        state: &mut ParaState,
        depth: usize,
    ) {
        let rpr = r.child("rPr");
        let run_style = rpr
            .and_then(|rp| rp.child("rStyle"))
            .and_then(|s| s.attr("val"));
        let props = base
            .merged(self.style_run_props(run_style))
            .merged(rpr.map(RunProps::parse).unwrap_or_default());
        if props.hidden == Some(true) {
            return;
        }
        let mut style = props.style();
        if link {
            // The surrounding `.link` span already underlines.
            style.underline = false;
        }
        self.render_run_content(r, style, out, state, depth);
    }

    fn render_run_content(
        &mut self,
        r: &Element,
        style: RunStyle,
        out: &mut String,
        state: &mut ParaState,
        depth: usize,
    ) {
        for el in r.elements() {
            match el.name.as_str() {
                "t" => style.push_text(&el.text(), out),
                "tab" | "ptab" => out.push_str("<span class=\"tab\"></span>"),
                "br" | "cr" => match el.attr("type") {
                    Some("page") => state.page_break_after = true,
                    Some("column") => {}
                    _ => out.push_str("<br>"),
                },
                "noBreakHyphen" => style.push_text("\u{2011}", out),
                "sym" => {
                    if let Some(ch) = el
                        .attr("char")
                        .and_then(|c| u32::from_str_radix(c, 16).ok())
                        // Symbol-font code points live in the private-use F0xx block.
                        .map(|c| {
                            if (0xF000..=0xF0FF).contains(&c) {
                                c - 0xF000
                            } else {
                                c
                            }
                        })
                        .and_then(char::from_u32)
                        .filter(|c| !c.is_control())
                    {
                        style.push_text(&ch.to_string(), out);
                    }
                }
                "drawing" | "pict" | "object" => self.render_drawing(el, out, state, depth + 1),
                "AlternateContent" => {
                    if let Some(choice) = el.child("Choice") {
                        self.render_run_content(choice, style, out, state, depth + 1);
                    }
                }
                "footnoteReference" | "endnoteReference" => {
                    let is_foot = el.name == "footnoteReference";
                    if let Some(id) = el.attr("id") {
                        let note = if is_foot {
                            self.footnotes.get(id).cloned()
                        } else {
                            self.endnotes.get(id).cloned()
                        };
                        let key = (is_foot, id.to_string());
                        if let Some(note) = note
                            && self.rendered_notes.len() < MAX_NOTES
                            && !self.open_notes.contains(&key)
                        {
                            let n = self.rendered_notes.len() + 1;
                            // Reserve the slot first so nested references number correctly.
                            self.rendered_notes.push(String::new());
                            self.open_notes.insert(key.clone());
                            let mut body = String::new();
                            self.render_blocks(&note, &mut body, depth + 1);
                            self.open_notes.remove(&key);
                            self.rendered_notes[n - 1] = body;
                            out.push_str(&format!("<sup class=\"fn\">{n}</sup>"));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn render_drawing(
        &mut self,
        el: &Element,
        out: &mut String,
        state: &mut ParaState,
        depth: usize,
    ) {
        // Text boxes: render the outermost box's paragraphs as an aside after this paragraph
        // (nested boxes and pictures inside it render as part of that content).
        if let Some(text_box) = el.find("txbxContent") {
            let mut inner = String::new();
            self.render_blocks(text_box, &mut inner, depth + 1);
            if !inner.is_empty() {
                state.deferred.push_str("<div class=\"textbox\">");
                state.deferred.push_str(&inner);
                state.deferred.push_str("</div>");
            }
            return;
        }
        // One picture per drawing; any further blips are fills or effects.
        let blip = el.find("blip").or_else(|| el.find("imagedata"));
        let Some(rid) = blip.and_then(|b| b.attr("embed").or_else(|| b.attr("id"))) else {
            return;
        };
        let rid = rid.to_string();
        let alt = el
            .find("docPr")
            .and_then(|d| d.attr("descr").or_else(|| d.attr("title")))
            .map(str::to_string);
        let width = el
            .find("extent")
            .and_then(|e| e.attr("cx"))
            .and_then(html::emu_to_px);
        let uri = self.image_uri(&rid);
        if uri.is_none() && !self.rels.contains_key(&rid) {
            self.images.skipped += 1;
        }
        ImageBudget::push_img(uri.as_deref(), alt.as_deref(), width, out);
    }

    fn render_table(&mut self, tbl: &Element, out: &mut String, depth: usize) {
        if depth > MAX_DEPTH / 2 {
            return;
        }
        struct Pending {
            col: usize,
            cell: Cell,
            merge: Option<bool>, // Some(true) restart, Some(false) continue
        }
        let mut grid: Vec<Vec<Pending>> = Vec::new();
        let mut rows: Vec<&Element> = Vec::new();
        for el in tbl.elements() {
            match el.name.as_str() {
                "tr" => rows.push(el),
                "sdt" | "customXml" => {
                    if let Some(content) = el.child("sdtContent").or(Some(el)) {
                        rows.extend(content.children_named("tr"));
                    }
                }
                _ => {}
            }
        }
        for tr in rows.into_iter().take(5_000) {
            let header = tr
                .child("trPr")
                .and_then(|t| t.child("tblHeader"))
                .is_some_and(|h| html::toggle_on(h.attr("val")));
            let mut row = Vec::new();
            let mut col = 0usize;
            let mut cells: Vec<&Element> = Vec::new();
            for el in tr.elements() {
                match el.name.as_str() {
                    "tc" => cells.push(el),
                    "sdt" | "customXml" => {
                        if let Some(content) = el.child("sdtContent").or(Some(el)) {
                            cells.extend(content.children_named("tc"));
                        }
                    }
                    _ => {}
                }
            }
            for tc in cells.into_iter().take(1_000) {
                let tcpr = tc.child("tcPr");
                let span = tcpr
                    .and_then(|t| t.child("gridSpan"))
                    .and_then(|g| g.attr("val"))
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, 1_000);
                let merge = tcpr
                    .and_then(|t| t.child("vMerge"))
                    .map(|m| m.attr("val") == Some("restart"));
                let mut cell_html = String::new();
                if merge != Some(false) {
                    self.render_blocks(tc, &mut cell_html, depth + 1);
                }
                row.push(Pending {
                    col,
                    cell: Cell {
                        html: cell_html,
                        colspan: span as u32,
                        rowspan: 1,
                        header,
                        class: None,
                    },
                    merge,
                });
                col += span;
            }
            grid.push(row);
        }
        // Resolve vertical merges into rowspans.
        for r in 0..grid.len() {
            for i in 0..grid[r].len() {
                if grid[r][i].merge != Some(true) {
                    continue;
                }
                let col = grid[r][i].col;
                let mut span = 1;
                for next in grid.iter().skip(r + 1) {
                    if next.iter().any(|p| p.col == col && p.merge == Some(false)) {
                        span += 1;
                    } else {
                        break;
                    }
                }
                grid[r][i].cell.rowspan = span;
            }
        }
        let rows: Vec<Vec<Cell>> = grid
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .filter(|p| p.merge != Some(false))
                    .map(|p| p.cell)
                    .collect()
            })
            .collect();
        html::push_table(&rows, out);
    }
}

fn parse_notes(xml: Option<String>, item: &str) -> HashMap<String, Element> {
    let mut out = HashMap::new();
    let Some(root) = xml.as_deref().and_then(|x| xml::parse(x).ok()) else {
        return out;
    };
    for n in root.children_named(item) {
        if matches!(
            n.attr("type"),
            Some("separator" | "continuationSeparator" | "continuationNotice")
        ) {
            continue;
        }
        if let Some(id) = n.attr("id") {
            out.insert(id.to_string(), n.clone());
        }
    }
    out
}

pub(super) fn convert(path: &Path) -> anyhow::Result<Converted> {
    check_file_size_limit(path, MAX_SPREADSHEET_FILE_BYTES, "Word")?;
    let mut archive = open_validated_zip_archive(path, "Word")?;
    let doc_xml = read_zip_entry_string(&mut archive, "word/document.xml")?
        .ok_or_else(|| anyhow::anyhow!("Word archive is missing word/document.xml"))?;
    let rels = read_zip_entry_string(&mut archive, "word/_rels/document.xml.rels")?
        .map(|x| {
            parse_ooxml_rels(&x)
                .into_iter()
                .map(|(id, _, target)| (id, resolve_ooxml_target("word/document.xml", &target)))
                .collect()
        })
        .unwrap_or_default();
    let (styles, doc_defaults, default_para) =
        read_zip_entry_string(&mut archive, "word/styles.xml")?
            .map(|x| parse_styles(&x))
            .unwrap_or_default();
    let numbering = read_zip_entry_string(&mut archive, "word/numbering.xml")?
        .map(|x| parse_numbering(&x))
        .unwrap_or_default();
    let footnotes = parse_notes(
        read_zip_entry_string(&mut archive, "word/footnotes.xml")?,
        "footnote",
    );
    let endnotes = parse_notes(
        read_zip_entry_string(&mut archive, "word/endnotes.xml")?,
        "endnote",
    );
    let title = ooxml_core_title(&mut archive);

    let root = xml::parse(&doc_xml)?;
    let body = root
        .child("body")
        .ok_or_else(|| anyhow::anyhow!("Word document has no body"))?;
    let mut ctx = Ctx {
        archive: &mut archive,
        rels,
        styles,
        doc_defaults,
        default_para,
        numbering,
        images: ImageBudget::default(),
        footnotes,
        endnotes,
        rendered_notes: Vec::new(),
        open_notes: HashSet::new(),
    };
    let mut out = String::new();
    ctx.render_blocks(body, &mut out, 0);
    if !ctx.rendered_notes.is_empty() {
        out.push_str("<section class=\"footnotes\"><h2>Notes</h2><ol>");
        for n in &ctx.rendered_notes {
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
    use crate::preview::render_document_preview;
    use crate::preview::test_support::{assert_sanitized, tiny_png, write_zip};

    const RELS: &str = r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/image1.png"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://evil.example/x" TargetMode="External"/></Relationships>"#;

    const STYLES: &str = r#"<w:styles xmlns:w="urn:w"><w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/></w:style><w:style w:type="paragraph" w:styleId="Quote"><w:name w:val="Quote"/><w:rPr><w:i/><w:u w:val="single"/></w:rPr></w:style></w:styles>"#;

    const NUMBERING: &str = r#"<w:numbering xmlns:w="urn:w"><w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/></w:lvl><w:lvl w:ilvl="1"><w:numFmt w:val="decimal"/></w:lvl></w:abstractNum><w:num w:numId="5"><w:abstractNumId w:val="0"/></w:num></w:numbering>"#;

    fn doc(body: &str) -> String {
        format!(
            r#"<?xml version="1.0"?><w:document xmlns:w="urn:w" xmlns:r="urn:r" xmlns:a="urn:a" xmlns:wp="urn:wp" xmlns:pic="urn:pic"><w:body>{body}</w:body></w:document>"#
        )
    }

    fn render(body: &str) -> String {
        let dir = std::env::temp_dir().join(format!(
            "sv-docx-preview-{}-{}",
            std::process::id(),
            body.len()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fixture.docx");
        let png = tiny_png();
        let document = doc(body);
        write_zip(
            &path,
            &[
                ("word/document.xml", document.as_bytes()),
                ("word/_rels/document.xml.rels", RELS.as_bytes()),
                ("word/styles.xml", STYLES.as_bytes()),
                ("word/numbering.xml", NUMBERING.as_bytes()),
                ("word/media/image1.png", &png),
            ],
        );
        let preview = render_document_preview(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_sanitized(&preview.body_html);
        preview.body_html
    }

    #[test]
    fn self_referencing_footnotes_do_not_recurse() {
        let dir = std::env::temp_dir().join(format!("sv-docx-notes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("notes.docx");
        let document = doc(r#"<w:p><w:r><w:t>Body</w:t></w:r><w:r><w:footnoteReference w:id="1"/></w:r></w:p>"#);
        let reference = r#"<w:r><w:footnoteReference w:id="1"/></w:r>"#;
        let footnotes = format!(
            r#"<?xml version="1.0"?><w:footnotes xmlns:w="urn:w"><w:footnote w:id="1"><w:p><w:r><w:t>Note</w:t></w:r>{}</w:p></w:footnote></w:footnotes>"#,
            reference.repeat(4)
        );
        write_zip(
            &path,
            &[("word/document.xml", document.as_bytes()), ("word/footnotes.xml", footnotes.as_bytes())],
        );
        let preview = render_document_preview(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(preview.body_html.contains("Note"), "{}", preview.body_html);
        assert_eq!(preview.body_html.matches("<sup class=\"fn\">").count(), 1, "{}", preview.body_html);
    }

    #[test]
    fn renders_headings_formatting_and_respects_underline_off() {
        let html = render(
            r#"<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Plan</w:t></w:r></w:p>
            <w:p><w:r><w:rPr><w:b/></w:rPr><w:t>bold</w:t></w:r><w:r><w:t xml:space="preserve"> and </w:t></w:r><w:r><w:rPr><w:i/><w:b w:val="0"/></w:rPr><w:t>italic</w:t></w:r></w:p>
            <w:p><w:pPr><w:pStyle w:val="Quote"/></w:pPr><w:r><w:t>quoted</w:t></w:r><w:r><w:rPr><w:u w:val="none"/></w:rPr><w:t>plain</w:t></w:r></w:p>"#,
        );
        assert!(html.contains("<h1>Plan</h1>"), "{html}");
        assert!(
            html.contains("<strong>bold</strong> and <em>italic</em>"),
            "{html}"
        );
        assert!(
            html.contains("<em><u>quoted</u></em><em>plain</em>"),
            "{html}"
        );
    }

    #[test]
    fn renders_nested_lists_from_numbering() {
        let html = render(
            r#"<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="5"/></w:numPr></w:pPr><w:r><w:t>one</w:t></w:r></w:p>
            <w:p><w:pPr><w:numPr><w:ilvl w:val="1"/><w:numId w:val="5"/></w:numPr></w:pPr><w:r><w:t>sub</w:t></w:r></w:p>
            <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="5"/></w:numPr></w:pPr><w:r><w:t>two</w:t></w:r></w:p>
            <w:p><w:r><w:t>after</w:t></w:r></w:p>"#,
        );
        assert!(
            html.contains("<ul><li>one<ol><li>sub</li></ol></li><li>two</li></ul><p>after</p>"),
            "{html}"
        );
    }

    #[test]
    fn renders_tables_with_merges_images_links_and_strips_scripts() {
        let html = render(
            r#"<w:tbl>
              <w:tr><w:trPr><w:tblHeader/></w:trPr><w:tc><w:tcPr><w:gridSpan w:val="2"/></w:tcPr><w:p><w:r><w:t>Head</w:t></w:r></w:p></w:tc></w:tr>
              <w:tr><w:tc><w:tcPr><w:vMerge w:val="restart"/></w:tcPr><w:p><w:r><w:t>A</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>B</w:t></w:r></w:p></w:tc></w:tr>
              <w:tr><w:tc><w:tcPr><w:vMerge/></w:tcPr><w:p/></w:tc><w:tc><w:p><w:r><w:t>C</w:t></w:r></w:p></w:tc></w:tr>
            </w:tbl>
            <w:p><w:r><w:drawing><wp:inline><wp:extent cx="952500" cy="952500"/><wp:docPr id="1" name="Pic" descr="A &quot;chart&quot;"/><a:graphic><a:graphicData><pic:pic><pic:blipFill><a:blip r:embed="rId1"/></pic:blipFill></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p>
            <w:p><w:hyperlink r:id="rId2"><w:r><w:t>&lt;script&gt;alert(1)&lt;/script&gt; onclick=x</w:t></w:r></w:hyperlink></w:p>"#,
        );
        assert!(
            html.contains("<th colspan=\"2\"><p>Head</p></th>"),
            "{html}"
        );
        assert!(
            html.contains(
                "<td rowspan=\"2\"><p>A</p></td><td><p>B</p></td></tr><tr><td><p>C</p></td>"
            ),
            "{html}"
        );
        assert!(html.contains("<img src=\"data:image/png;base64,"), "{html}");
        assert!(
            html.contains("alt=\"A &quot;chart&quot;\" width=\"100\""),
            "{html}"
        );
        assert!(
            html.contains(
                "<span class=\"link\">&lt;script&gt;alert(1)&lt;/script&gt; onclick=x</span>"
            ),
            "{html}"
        );
    }

    #[test]
    fn renders_documents_written_by_the_markdown_exporter() {
        let dir =
            std::env::temp_dir().join(format!("sv-docx-export-preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("exported.docx");
        crate::export_markdown_to_docx(
            &path,
            Some("Plan"),
            "# Quarterly plan\n\nSome **bold** and *italic* text.\n\n- first\n- second\n\n| A | B |\n|---|---|\n| 1 | 2 |\n",
        )
        .unwrap();
        let preview = render_document_preview(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_sanitized(&preview.body_html);
        assert!(
            preview.body_html.contains("Quarterly plan"),
            "{}",
            preview.body_html
        );
        assert!(
            preview.body_html.contains("<strong>bold</strong>"),
            "{}",
            preview.body_html
        );
        // The exporter writes list items as literal "• " paragraphs.
        assert!(
            preview.body_html.contains("<p>• first</p>"),
            "{}",
            preview.body_html
        );
        assert!(
            preview.body_html.contains("<table>"),
            "{}",
            preview.body_html
        );
        assert!(
            preview.plain_text.contains("• first"),
            "{}",
            preview.plain_text
        );
    }
}
