//! RTF → HTML: a small RTF reader covering what documents from Word, TextEdit and WordPad use
//! day to day — character formatting (with explicit off toggles such as `\ulnone`), alignment,
//! headings from the stylesheet, lists (from `\listtext`/`\pntext`), tables, PNG/JPEG pictures,
//! footnotes, Unicode (`\uN` with fallback skipping, surrogate pairs) and code-page text
//! (`\ansicpg`, per-font `\fcharset`, including double-byte Asian code pages).

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, bail};
use encoding_rs::Encoding;

use super::Converted;
use super::html::{self, Cell, ImageBudget, ListBuilder, RunStyle};

const MAX_RTF_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_GROUP_DEPTH: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dest {
    Normal,
    Skip,
    FontTable,
    StyleSheet,
    Pict,
    ListText,
    Footnote,
}

#[derive(Debug, Clone, Copy)]
struct Group {
    style: RunStyle,
    hidden: bool,
    dest: Dest,
    uc: usize,
    font: Option<i32>,
}

#[derive(Debug, Clone, Default)]
struct ParaProps {
    align: Option<&'static str>,
    in_table: bool,
    list_level: Option<u8>,
    style: Option<i32>,
    outline: Option<u8>,
}

#[derive(Debug, Default)]
struct Pict {
    format: Option<&'static str>,
    hex: String,
    bin: Vec<u8>,
    width_twips: Option<i32>,
    scale_x: Option<i32>,
}

/// Output buffers; footnotes render into their own frame.
#[derive(Debug, Default)]
struct Frame {
    out: String,
    para: String,
    lists: ListBuilder,
    table_rows: Vec<Vec<Cell>>,
    row: Vec<Cell>,
    cell: String,
}

struct Rtf<'a> {
    data: &'a [u8],
    pos: usize,
    groups: Vec<Group>,
    frame: Frame,
    /// Main-text state saved while a footnote renders: frame, paragraph props, group depth.
    saved_frames: Vec<(Frame, ParaProps, usize)>,
    notes: Vec<String>,
    para: ParaProps,
    list_text: String,
    default_encoding: &'static Encoding,
    font_charsets: HashMap<i32, &'static Encoding>,
    fonttbl_font: Option<i32>,
    style_names: HashMap<i32, String>,
    stylesheet_cur: Option<i32>,
    stylesheet_name: String,
    pending_bytes: Vec<u8>,
    run_text: String,
    run_style: RunStyle,
    skip_fallback: usize,
    pending_high_surrogate: Option<u16>,
    pict: Option<(Pict, usize)>,
    images: ImageBudget,
    ignorable_next: bool,
}

fn encoding_for_codepage(cp: i32) -> Option<&'static Encoding> {
    let label = match cp {
        65001 => "utf-8",
        932 => "shift_jis",
        936 => "gbk",
        949 => "euc-kr",
        950 => "big5",
        10000 => "macintosh",
        874 => "windows-874",
        1250..=1258 => return Encoding::for_label(format!("windows-{cp}").as_bytes()),
        437 | 850 => "ibm866",
        _ => return None,
    };
    Encoding::for_label(label.as_bytes())
}

fn encoding_for_charset(charset: i32) -> Option<&'static Encoding> {
    let cp = match charset {
        77 => 10000,
        128 => 932,
        129 => 949,
        134 => 936,
        136 => 950,
        161 => 1253,
        162 => 1254,
        163 => 1258,
        177 => 1255,
        178 => 1256,
        186 => 1257,
        204 => 1251,
        222 => 874,
        238 => 1250,
        _ => return None,
    };
    encoding_for_codepage(cp)
}

fn heading_level_from_style_name(name: &str) -> Option<u8> {
    let lower = name.trim().to_ascii_lowercase();
    if lower == "title" {
        return Some(1);
    }
    let n: u8 = lower.strip_prefix("heading")?.trim().parse().ok()?;
    (1..=9).contains(&n).then_some(n.min(6))
}

impl<'a> Rtf<'a> {
    fn new(data: &'a [u8]) -> Self {
        Rtf {
            data,
            pos: 0,
            groups: vec![Group {
                style: RunStyle::default(),
                hidden: false,
                dest: Dest::Normal,
                uc: 1,
                font: None,
            }],
            frame: Frame::default(),
            saved_frames: Vec::new(),
            notes: Vec::new(),
            para: ParaProps::default(),
            list_text: String::new(),
            default_encoding: encoding_rs::WINDOWS_1252,
            font_charsets: HashMap::new(),
            fonttbl_font: None,
            style_names: HashMap::new(),
            stylesheet_cur: None,
            stylesheet_name: String::new(),
            pending_bytes: Vec::new(),
            run_text: String::new(),
            run_style: RunStyle::default(),
            skip_fallback: 0,
            pending_high_surrogate: None,
            pict: None,
            images: ImageBudget::default(),
            ignorable_next: false,
        }
    }

    fn g(&self) -> Group {
        *self.groups.last().expect("root group")
    }

    fn g_mut(&mut self) -> &mut Group {
        self.groups.last_mut().expect("root group")
    }

    fn current_encoding(&self) -> &'static Encoding {
        self.g()
            .font
            .and_then(|f| self.font_charsets.get(&f).copied())
            .unwrap_or(self.default_encoding)
    }

    /// Emits text into whatever the current destination collects.
    fn emit_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let g = self.g();
        match g.dest {
            Dest::Normal | Dest::Footnote => {
                if !g.hidden {
                    // Buffer same-style text so a run renders as one element, not per byte.
                    if g.style != self.run_style {
                        self.flush_run();
                        self.run_style = g.style;
                    }
                    self.run_text.push_str(text);
                }
            }
            Dest::ListText => self.list_text.push_str(text),
            Dest::StyleSheet => self.stylesheet_name.push_str(text),
            Dest::Pict => {
                if let Some((pict, _)) = self.pict.as_mut() {
                    pict.hex
                        .extend(text.chars().filter(char::is_ascii_hexdigit));
                }
            }
            Dest::FontTable | Dest::Skip => {}
        }
    }

    /// Decodes pending code-page bytes and writes the buffered text run into the paragraph.
    /// Called before anything else touches the paragraph buffer.
    fn flush_bytes(&mut self) {
        if !self.pending_bytes.is_empty() {
            let bytes = std::mem::take(&mut self.pending_bytes);
            let (text, _, _) = self.current_encoding().decode(&bytes);
            let text = text.into_owned();
            self.emit_text(&text);
        }
        self.flush_run();
    }

    fn flush_run(&mut self) {
        if !self.run_text.is_empty() {
            let text = std::mem::take(&mut self.run_text);
            self.run_style.push_text(&text, &mut self.frame.para);
        }
    }

    /// One fallback character after `\uN`: swallowed instead of emitted.
    fn consume_fallback(&mut self) -> bool {
        if self.skip_fallback > 0 {
            self.skip_fallback -= 1;
            true
        } else {
            false
        }
    }

    fn push_unicode(&mut self, n: i32) {
        self.flush_bytes();
        let unit = if n < 0 { (n + 65_536) as u32 } else { n as u32 };
        let ch = if (0xD800..0xDC00).contains(&unit) {
            self.pending_high_surrogate = Some(unit as u16);
            None
        } else if (0xDC00..0xE000).contains(&unit) {
            self.pending_high_surrogate.take().and_then(|hi| {
                char::from_u32(0x10000 + ((u32::from(hi) - 0xD800) << 10) + (unit - 0xDC00))
            })
        } else {
            char::from_u32(unit)
        };
        if let Some(ch) = ch {
            self.emit_text(&ch.to_string());
        }
        self.skip_fallback = self.g().uc;
    }

    fn end_paragraph(&mut self, page_break: bool) {
        self.flush_bytes();
        let inner = std::mem::take(&mut self.frame.para);
        let list_text = std::mem::take(&mut self.list_text);
        let props = self.para.clone();
        if props.in_table {
            if !inner.trim().is_empty() {
                html::push_block("p", props.align, &inner, &mut self.frame.cell);
            }
            return;
        }
        self.flush_table();
        let heading = props.outline.or_else(|| {
            props
                .style
                .and_then(|s| self.style_names.get(&s))
                .and_then(|n| heading_level_from_style_name(n))
        });
        let is_list = props.list_level.is_some() || !list_text.trim().is_empty();
        let out = &mut self.frame.out;
        match heading {
            Some(level) if !inner.trim().is_empty() => {
                self.frame.lists.close_all(out);
                html::push_block(&format!("h{level}"), props.align, &inner, out);
            }
            _ if is_list && !inner.trim().is_empty() => {
                let marker = list_text.trim();
                let ordered = marker
                    .trim_end_matches(['.', ')', '\t'])
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric());
                self.frame
                    .lists
                    .push_item(props.list_level.unwrap_or(0), ordered, &inner, out);
            }
            _ => {
                self.frame.lists.close_all(out);
                html::push_block("p", props.align, &inner, out);
            }
        }
        if page_break {
            self.frame.lists.close_all(&mut self.frame.out);
            self.frame.out.push_str("<div class=\"page-break\"></div>");
        }
    }

    fn end_cell(&mut self) {
        self.flush_bytes();
        if !self.frame.para.trim().is_empty() {
            let inner = std::mem::take(&mut self.frame.para);
            html::push_block("p", self.para.align, &inner, &mut self.frame.cell);
        }
        self.frame.para.clear();
        self.list_text.clear();
        let cell_html = std::mem::take(&mut self.frame.cell);
        self.frame.row.push(Cell {
            html: cell_html,
            colspan: 1,
            rowspan: 1,
            header: false,
            class: None,
        });
    }

    fn end_row(&mut self) {
        self.flush_bytes();
        if !self.frame.para.trim().is_empty() || !self.frame.cell.is_empty() {
            self.end_cell();
        }
        let row = std::mem::take(&mut self.frame.row);
        if !row.is_empty() {
            self.frame.table_rows.push(row);
        }
    }

    fn flush_table(&mut self) {
        if !self.frame.row.is_empty() {
            let row = std::mem::take(&mut self.frame.row);
            self.frame.table_rows.push(row);
        }
        if self.frame.table_rows.is_empty() {
            return;
        }
        self.frame.lists.close_all(&mut self.frame.out);
        let rows = std::mem::take(&mut self.frame.table_rows);
        html::push_table(&rows, &mut self.frame.out);
    }

    fn finish_frame(&mut self) -> String {
        self.flush_bytes();
        if !self.frame.para.trim().is_empty() {
            self.end_paragraph(false);
        }
        self.para.in_table = false;
        self.flush_table();
        self.frame.lists.close_all(&mut self.frame.out);
        std::mem::take(&mut self.frame.out)
    }

    fn open_group(&mut self) -> anyhow::Result<()> {
        self.flush_bytes();
        if self.groups.len() >= MAX_GROUP_DEPTH {
            bail!("RTF groups are nested too deeply to preview");
        }
        let g = self.g();
        self.groups.push(g);
        Ok(())
    }

    fn close_group(&mut self) {
        self.flush_bytes();
        let depth = self.groups.len();
        if depth <= 1 {
            return;
        }
        let closing = self.g();
        match closing.dest {
            Dest::StyleSheet => {
                if let Some(idx) = self.stylesheet_cur.take() {
                    let name = self
                        .stylesheet_name
                        .trim()
                        .trim_end_matches(';')
                        .trim()
                        .to_string();
                    if !name.is_empty() {
                        self.style_names.insert(idx, name);
                    }
                }
                self.stylesheet_name.clear();
            }
            Dest::FontTable => self.fonttbl_font = None,
            _ => {}
        }
        if let Some((_, pict_depth)) = &self.pict
            && *pict_depth == depth
        {
            let (pict, _) = self.pict.take().expect("checked");
            self.finish_pict(pict);
        }
        if let Some((_, _, note_depth)) = self.saved_frames.last()
            && *note_depth == depth
        {
            let html_note = self.finish_frame();
            let (frame, para, _) = self.saved_frames.pop().expect("checked");
            self.frame = frame;
            self.para = para;
            self.notes.push(html_note);
            let n = self.notes.len();
            self.frame
                .para
                .push_str(&format!("<sup class=\"fn\">{n}</sup>"));
        }
        self.groups.pop();
    }

    fn finish_pict(&mut self, pict: Pict) {
        let Some(_format) = pict.format else {
            self.images.skipped += 1;
            return;
        };
        let bytes = if !pict.bin.is_empty() {
            pict.bin
        } else {
            let hex = pict.hex.as_bytes();
            let mut bytes = Vec::with_capacity(hex.len() / 2);
            for pair in hex.as_chunks::<2>().0 {
                let s = std::str::from_utf8(pair).unwrap_or("00");
                bytes.push(u8::from_str_radix(s, 16).unwrap_or(0));
            }
            bytes
        };
        let uri = self.images.data_uri(&bytes);
        let width = pict.width_twips.filter(|w| *w > 0).map(|w| {
            let scale = pict.scale_x.filter(|s| *s > 0).unwrap_or(100);
            (w as i64 * scale as i64 / 100 / 15) as u32
        });
        ImageBudget::push_img(uri.as_deref(), None, width, &mut self.frame.para);
    }

    fn set_dest(&mut self, dest: Dest) {
        self.g_mut().dest = dest;
    }

    fn control_word(&mut self, word: &str, param: Option<i32>) {
        let ignorable = std::mem::take(&mut self.ignorable_next);
        let dest = self.g().dest;
        // Destination-defining words.
        match word {
            "fonttbl" => return self.set_dest(Dest::FontTable),
            "stylesheet" => return self.set_dest(Dest::StyleSheet),
            "pict" => {
                if dest != Dest::Skip {
                    self.set_dest(Dest::Pict);
                    self.pict = Some((Pict::default(), self.groups.len()));
                }
                return;
            }
            "listtext" | "pntext" => return self.set_dest(Dest::ListText),
            "footnote" => {
                if dest == Dest::Normal {
                    self.flush_bytes();
                    let saved = std::mem::take(&mut self.frame);
                    let para = std::mem::take(&mut self.para);
                    self.saved_frames.push((saved, para, self.groups.len()));
                    self.set_dest(Dest::Footnote);
                } else {
                    self.set_dest(Dest::Skip);
                }
                return;
            }
            "colortbl" | "info" | "header" | "headerl" | "headerr" | "headerf" | "footer"
            | "footerl" | "footerr" | "footerf" | "object" | "fldinst" | "listtable"
            | "listoverridetable" | "rsidtbl" | "generator" | "xmlnstbl" | "themedata"
            | "colorschememapping" | "latentstyles" | "datastore" | "filetbl" | "revtbl"
            | "pgdsctbl" | "mmathPr" | "userprops" | "docvar" | "ftnsep" | "ftnsepc"
            | "aftnsep" | "aftnsepc" | "nonshppict" | "shpinst" | "bkmkstart" | "bkmkend"
            | "xe" | "tc" | "txe" | "template" | "pn" | "atnid" | "atnauthor" | "annotation"
            | "atrfstart" | "atrfend" | "pgptbl" | "protusertbl" | "wgrffmtfilter" | "fchars"
            | "lchars" | "operator" | "company" | "title" | "author" | "comment" | "doccomm"
            | "keywords" | "subject" | "category" | "falt" | "panose" | "fontemb" | "fontfile"
            | "sp" | "picprop" | "blipuid" | "ud" => {
                return self.set_dest(Dest::Skip);
            }
            // Known destinations whose content renders normally.
            // `\upr` holds an ANSI copy plus a `\ud` Unicode copy of the same text; render one.
            "shppict" | "fldrslt" | "field" | "shprslt" | "upr" => return,
            _ => {}
        }
        if ignorable && !matches!(word, "u") {
            // `{\*\unknown …}`: skip the whole group.
            return self.set_dest(Dest::Skip);
        }
        // `\binN` is followed by N raw bytes in any destination; they must never be read as
        // RTF (stray braces would unbalance the groups). Pictures keep theirs below.
        if word == "bin" && dest != Dest::Pict {
            let n = param.unwrap_or(0).max(0) as usize;
            self.pos = self.pos.saturating_add(n).min(self.data.len());
            return;
        }
        match dest {
            Dest::Skip => return,
            Dest::FontTable => {
                match word {
                    "f" => self.fonttbl_font = param,
                    "fcharset" => {
                        if let (Some(font), Some(enc)) =
                            (self.fonttbl_font, param.and_then(encoding_for_charset))
                        {
                            self.font_charsets.insert(font, enc);
                        }
                    }
                    _ => {}
                }
                return;
            }
            Dest::StyleSheet => {
                if word == "s" {
                    self.stylesheet_cur = param;
                }
                return;
            }
            Dest::Pict => {
                if let Some((pict, _)) = self.pict.as_mut() {
                    match word {
                        "pngblip" => pict.format = Some("png"),
                        "jpegblip" => pict.format = Some("jpeg"),
                        "picwgoal" => pict.width_twips = param,
                        "picscalex" => pict.scale_x = param,
                        "bin" => {
                            let n = param.unwrap_or(0).max(0) as usize;
                            let end = (self.pos + n).min(self.data.len());
                            pict.bin.extend_from_slice(&self.data[self.pos..end]);
                            self.pos = end;
                        }
                        _ => {}
                    }
                }
                return;
            }
            _ => {}
        }

        let on = param != Some(0);
        match word {
            "ansicpg" => {
                if let Some(enc) = param.and_then(encoding_for_codepage) {
                    self.default_encoding = enc;
                }
            }
            "mac" => self.default_encoding = encoding_rs::MACINTOSH,
            "f" => {
                self.flush_bytes();
                self.g_mut().font = param;
            }
            "uc" => self.g_mut().uc = param.unwrap_or(1).clamp(0, 10) as usize,
            "u" => {
                if let Some(n) = param {
                    self.push_unicode(n);
                }
            }
            "par" | "sect" => self.end_paragraph(false),
            "page" => self.end_paragraph(true),
            "line" | "softline" => {
                self.flush_bytes();
                self.frame.para.push_str("<br>");
            }
            "tab" => {
                self.flush_bytes();
                if self.g().dest == Dest::ListText {
                    self.list_text.push('\t');
                } else {
                    self.frame.para.push_str("<span class=\"tab\"></span>");
                }
            }
            "cell" | "nestcell" => self.end_cell(),
            "row" | "nestrow" => self.end_row(),
            "intbl" => self.para.in_table = true,
            "pard" => {
                self.flush_bytes();
                self.para = ParaProps::default();
            }
            "plain" => {
                self.flush_bytes();
                let g = self.g_mut();
                g.style = RunStyle::default();
                g.hidden = false;
            }
            "b" => self.set_style(|s| s.bold = on),
            "i" => self.set_style(|s| s.italic = on),
            "strike" | "striked" => self.set_style(|s| s.strike = on),
            "caps" => self.set_style(|s| s.caps = on),
            "scaps" => self.set_style(|s| s.small_caps = on),
            "super" => self.set_style(|s| {
                s.superscript = on;
                s.subscript = false;
            }),
            "sub" => self.set_style(|s| {
                s.subscript = on;
                s.superscript = false;
            }),
            "nosupersub" => self.set_style(|s| {
                s.superscript = false;
                s.subscript = false;
            }),
            "v" => {
                self.flush_bytes();
                self.g_mut().hidden = on;
            }
            "ulnone" => self.set_style(|s| s.underline = false),
            w if w.starts_with("ul") && !w.starts_with("ulc") => {
                self.set_style(|s| s.underline = on)
            }
            "ql" => self.para.align = None,
            "qc" => self.para.align = Some("al-c"),
            "qr" => self.para.align = Some("al-r"),
            "qj" | "qd" => self.para.align = Some("al-j"),
            "s" => self.para.style = param,
            "ilvl" => self.para.list_level = Some(param.unwrap_or(0).clamp(0, 8) as u8),
            "ls" => {
                if self.para.list_level.is_none() {
                    self.para.list_level = Some(0);
                }
            }
            "outlinelevel" => {
                self.para.outline = param.filter(|l| (0..6).contains(l)).map(|l| l as u8 + 1)
            }
            "emdash" => self.special("—"),
            "endash" => self.special("–"),
            "bullet" => self.special("•"),
            "lquote" => self.special("‘"),
            "rquote" => self.special("’"),
            "ldblquote" => self.special("“"),
            "rdblquote" => self.special("”"),
            "emspace" => self.special("\u{2003}"),
            "enspace" => self.special("\u{2002}"),
            "qmspace" => self.special("\u{2005}"),
            "zwj" => self.special("\u{200d}"),
            "zwnj" => self.special("\u{200c}"),
            "chftn" => {}
            "bin" => {
                // Binary data outside a picture: skip it.
                let n = param.unwrap_or(0).max(0) as usize;
                self.pos = (self.pos + n).min(self.data.len());
            }
            _ => {}
        }
    }

    fn special(&mut self, text: &str) {
        self.flush_bytes();
        if !self.consume_fallback() {
            self.emit_text(text);
        }
    }

    fn set_style(&mut self, f: impl FnOnce(&mut RunStyle)) {
        self.flush_bytes();
        f(&mut self.g_mut().style);
    }

    fn run(&mut self) -> anyhow::Result<()> {
        while self.pos < self.data.len() {
            let b = self.data[self.pos];
            match b {
                b'{' => {
                    self.pos += 1;
                    self.open_group()?;
                }
                b'}' => {
                    self.pos += 1;
                    self.close_group();
                }
                b'\\' => {
                    self.pos += 1;
                    self.read_control()?;
                }
                b'\r' | b'\n' => self.pos += 1,
                _ => {
                    self.pos += 1;
                    if self.consume_fallback() {
                        continue;
                    }
                    if b.is_ascii() && self.pending_bytes.is_empty() {
                        if self.g().dest == Dest::Pict {
                            if let Some((pict, _)) = self.pict.as_mut()
                                && b.is_ascii_hexdigit()
                            {
                                pict.hex.push(b as char);
                            }
                        } else {
                            let ch = [b];
                            self.emit_text(std::str::from_utf8(&ch).unwrap_or(""));
                        }
                    } else {
                        self.pending_bytes.push(b);
                    }
                }
            }
        }
        Ok(())
    }

    fn read_control(&mut self) -> anyhow::Result<()> {
        let Some(&c) = self.data.get(self.pos) else {
            return Ok(());
        };
        if c.is_ascii_alphabetic() {
            let start = self.pos;
            while self.pos < self.data.len()
                && self.data[self.pos].is_ascii_alphabetic()
                && self.pos - start < 32
            {
                self.pos += 1;
            }
            let word = std::str::from_utf8(&self.data[start..self.pos])
                .unwrap_or("")
                .to_string();
            let num_start = self.pos;
            if self.data.get(self.pos) == Some(&b'-') {
                self.pos += 1;
            }
            while self.pos < self.data.len()
                && self.data[self.pos].is_ascii_digit()
                && self.pos - num_start < 11
            {
                self.pos += 1;
            }
            let param = std::str::from_utf8(&self.data[num_start..self.pos])
                .ok()
                .and_then(|s| s.parse::<i64>().ok())
                .map(|v| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
            if self.data.get(self.pos) == Some(&b' ') {
                self.pos += 1;
            }
            if word != "u" {
                self.flush_bytes();
            }
            self.control_word(&word, param);
            return Ok(());
        }
        self.pos += 1;
        match c {
            b'\'' => {
                let hex = self.data.get(self.pos..self.pos + 2).unwrap_or(b"");
                self.pos = (self.pos + 2).min(self.data.len());
                if let Some(byte) = std::str::from_utf8(hex)
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                    && !self.consume_fallback()
                {
                    self.pending_bytes.push(byte);
                }
            }
            b'*' => self.ignorable_next = true,
            b'~' => self.special("\u{a0}"),
            b'_' => self.special("\u{2011}"),
            b'-' => {}
            b'\r' | b'\n' => self.end_paragraph(false),
            b'\\' | b'{' | b'}' => {
                self.flush_bytes();
                if !self.consume_fallback() {
                    let ch = [c];
                    self.emit_text(std::str::from_utf8(&ch).unwrap_or(""));
                }
            }
            b'|' | b':' => {}
            _ => {}
        }
        Ok(())
    }
}

/// Converts RTF bytes to an HTML body fragment.
pub(crate) fn rtf_to_html(data: &[u8]) -> anyhow::Result<Converted> {
    let head = &data[..data.len().min(16)];
    if !head.trim_ascii_start().starts_with(b"{\\rtf") {
        bail!("this file isn't RTF");
    }
    let mut rtf = Rtf::new(data);
    rtf.run()?;
    // Unbalanced documents: close open footnotes so their text isn't lost.
    while let Some((frame, para, _)) = rtf.saved_frames.pop() {
        let note = rtf.finish_frame();
        rtf.frame = frame;
        rtf.para = para;
        rtf.notes.push(note);
    }
    let mut out = rtf.finish_frame();
    if !rtf.notes.is_empty() {
        out.push_str("<section class=\"footnotes\"><h2>Notes</h2><ol>");
        for n in &rtf.notes {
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
        title: None,
        body: out,
        unit_count: 0,
        notices: Vec::new(),
        skipped_images: rtf.images.skipped,
    })
}

pub(super) fn convert(path: &Path) -> anyhow::Result<Converted> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("opening RTF file {}", path.display()))?;
    let mut data = Vec::new();
    file.take(MAX_RTF_FILE_BYTES + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_RTF_FILE_BYTES {
        bail!(
            "RTF file exceeds safety limit ({} MiB)",
            MAX_RTF_FILE_BYTES / (1024 * 1024)
        );
    }
    rtf_to_html(&data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::test_support::{assert_sanitized, tiny_png};

    fn body(rtf: &str) -> String {
        let html = rtf_to_html(rtf.as_bytes()).unwrap().body;
        assert_sanitized(&html);
        html
    }

    #[test]
    fn renders_formatting_with_explicit_off_toggles() {
        let html = body(
            r"{\rtf1\ansi\ansicpg1252{\fonttbl{\f0 Helvetica;}}{\colortbl;\red0\green0\blue0;}
\pard\qc\b Bold\b0  \i italic\i0  \ul under\ulnone  plain\par
\pard {\ul\ul0 notunder} {\super 2} caf\'e9 \u8364?\par}",
        );
        assert!(
            html.contains(
                "<p class=\"al-c\"><strong>Bold</strong> <em>italic</em> <u>under</u> plain</p>"
            ),
            "{html}"
        );
        assert!(
            html.contains("<p>notunder <sup>2</sup> café €</p>"),
            "{html}"
        );
    }

    #[test]
    fn renders_headings_lists_tables_and_footnotes() {
        let html = body(
            r"{\rtf1\ansi{\stylesheet{\s0 Normal;}{\s1\b heading 1;}}
\pard\s1 Overview\par
\pard\ls1\ilvl0{\listtext\'95\tab}apple\par
\pard\ls1\ilvl1{\listtext 1.\tab}seed\par
\pard\ls1\ilvl0{\listtext\'95\tab}pear\par
\pard Body{\super\chftn{\footnote\pard\plain {\super\chftn} A note.}} text\par
\trowd\cellx1000\cellx2000\pard\intbl a\cell b\cell\row
\pard after\par}",
        );
        assert!(html.contains("<h1>Overview</h1>"), "{html}");
        assert!(
            html.contains("<ul><li>apple<ol><li>seed</li></ol></li><li>pear</li></ul>"),
            "{html}"
        );
        assert!(
            html.contains("<p>Body<sup class=\"fn\">1</sup> text</p>"),
            "{html}"
        );
        assert!(
            html.contains("<section class=\"footnotes\"><h2>Notes</h2><ol><li><p> A note.</p></li></ol></section>"),
            "{html}"
        );
        assert!(
            html.contains(
                "<table><tr><td><p>a</p></td><td><p>b</p></td></tr></table></div><p>after</p>"
            ),
            "{html}"
        );
    }

    #[test]
    fn decodes_unicode_surrogates_and_double_byte_code_pages() {
        let html = body(
            r"{\rtf1\ansi\ansicpg1252\uc1{\fonttbl{\f0\fcharset0 Arial;}{\f1\fcharset128 MS Mincho;}}
\pard\f0 \u-10179?\u-8704? and {\f1 \'93\'fa\'96\'7b}\par}",
        );
        assert!(html.contains("😀 and 日本"), "{html}");
    }

    #[test]
    fn skips_hidden_text_unknown_destinations_and_embeds_pictures() {
        let png = tiny_png();
        let hex: String = png.iter().map(|b| format!("{b:02x}")).collect();
        let rtf = format!(
            "{{\\rtf1\\ansi{{\\*\\generator Evil<script>;}}{{\\*\\unknowndest <script>alert(1)</script>}}\\pard visible{{\\v hidden}} {{\\*\\shppict{{\\pict\\pngblip\\picwgoal1500 {hex}}}}}{{\\nonshppict{{\\pict\\wmetafile8 0102}}}}\\par}}"
        );
        let html = body(&rtf);
        assert!(
            html.contains("<p>visible <img src=\"data:image/png;base64,"),
            "{html}"
        );
        assert!(html.contains("width=\"100\""), "{html}");
        assert!(
            !html.contains("hidden") && !html.contains("alert"),
            "{html}"
        );
        assert_eq!(html.matches("<img").count(), 1, "{html}");
    }

    #[test]
    fn skips_binary_data_in_skipped_destinations() {
        let html = body(r"{\rtf1 {\*\blipuid \bin4 {{{{}Hello\par}");
        assert!(html.contains("Hello"), "{html}");
    }

    #[test]
    fn rejects_non_rtf() {
        assert!(rtf_to_html(b"hello").is_err());
    }
}
