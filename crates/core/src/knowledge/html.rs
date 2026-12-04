//! Converts raw HTML articles fetched from `kiwix-serve` into compact, token-frugal Markdown
//! with heading outlines, optional section extraction, and clean truncation.

use html5ever::parse_document;
use html5ever::tendril::TendrilSink;
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use serde::{Deserialize, Serialize};

/// Default character budget for a single article read (~1.5k tokens), keeping 32k–64k local
/// models well within context limits.
pub const DEFAULT_MAX_CHARS: usize = 6_000;

/// Maximum DOM recursion depth while traversing parsed HTML to guard against stack overflow on
/// pathologically deep documents.
const MAX_DOM_DEPTH: usize = 128;

/// Extracted Markdown representation of a ZIM article.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedArticle {
    /// Page title from `<title>` or the first `<h1>`.
    pub title: String,
    /// Ordered list of section headings (`"## History"`, `"### Syntax"`, ...).
    pub headings: Vec<String>,
    /// The section that was matched, if a `section` filter was requested.
    pub matched_section: Option<String>,
    /// Clean Markdown text (capped to `max_chars`).
    pub content: String,
    /// True if `content` was truncated to fit `max_chars`.
    pub truncated: bool,
    /// Total character length before truncation.
    pub total_chars: usize,
}

#[derive(Debug, Clone)]
struct SectionBlock {
    level: u8,
    heading: String,
    start_char_offset: usize,
}

/// Converts raw ZIM HTML into compact Markdown, optionally slicing to a single `section` heading
/// and truncating cleanly at `max_chars`.
pub fn html_to_markdown(
    html: &str,
    section: Option<&str>,
    max_chars: usize,
) -> ExtractedArticle {
    let dom = parse_document(RcDom::default(), Default::default()).one(html);
    let mut ctx = RenderCtx::default();
    ctx.walk(&dom.document, 0);

    let full_markdown = normalize_markdown(&ctx.out);
    let title = if !ctx.page_title.trim().is_empty() {
        ctx.page_title.trim().to_string()
    } else if !ctx.first_h1.trim().is_empty() {
        ctx.first_h1.trim().to_string()
    } else {
        String::new()
    };

    let (headings, blocks) = index_headings(&full_markdown);

    let (selected, matched_section) = match section.map(str::trim).filter(|s| !s.is_empty()) {
        Some(wanted) => match slice_section(&full_markdown, &blocks, wanted) {
            Some((slice, matched)) => (slice, Some(matched)),
            None => (full_markdown, None),
        },
        None => (full_markdown, None),
    };

    let total_chars = selected.chars().count();
    let cap = max_chars.max(256);
    let (content, truncated) = truncate_clean(&selected, cap);

    ExtractedArticle {
        title,
        headings,
        matched_section,
        content,
        truncated,
        total_chars,
    }
}

#[derive(Default)]
struct RenderCtx {
    out: String,
    page_title: String,
    first_h1: String,
    in_pre: bool,
    list_depth: usize,
}

impl RenderCtx {
    fn walk(&mut self, handle: &Handle, depth: usize) {
        if depth >= MAX_DOM_DEPTH {
            return;
        }
        match &handle.data {
            NodeData::Document => {
                for child in handle.children.borrow().iter() {
                    self.walk(child, depth + 1);
                }
            }
            NodeData::Text { contents } => {
                let text = contents.borrow();
                if self.in_pre {
                    self.out.push_str(&text);
                } else {
                    self.push_inline_text(&text);
                }
            }
            NodeData::Element { name, attrs, .. } => {
                let tag = name.local.as_ref();
                if tag == "title" {
                    if self.page_title.is_empty() {
                        self.page_title = collect_plain_text_depth(handle, depth + 1);
                    }
                    return;
                }
                if should_skip_tag(tag) || should_skip_attrs(&attrs.borrow()) {
                    return;
                }
                match tag {
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        let level = tag.as_bytes()[1].saturating_sub(b'0').clamp(1, 6);
                        let heading = collapse_ws(&collect_plain_text_skipping_boilerplate_depth(handle, depth + 1));
                        if heading.is_empty() {
                            return;
                        }
                        if level == 1 && self.first_h1.is_empty() {
                            self.first_h1 = heading.clone();
                        }
                        self.ensure_blank_line();
                        for _ in 0..level {
                            self.out.push('#');
                        }
                        self.out.push(' ');
                        self.out.push_str(&heading);
                        self.out.push_str("\n\n");
                    }
                    "p" | "blockquote" | "section" | "article" | "main" | "div" | "dl" => {
                        let is_block = matches!(tag, "p" | "blockquote" | "dl");
                        if is_block {
                            self.ensure_blank_line();
                        }
                        if tag == "blockquote" {
                            let inner = self.render_children_to_string(handle, depth + 1);
                            for line in inner.trim().lines() {
                                self.out.push_str("> ");
                                self.out.push_str(line.trim());
                                self.out.push('\n');
                            }
                            self.out.push('\n');
                        } else {
                            self.walk_children(handle, depth + 1);
                            if is_block {
                                self.ensure_blank_line();
                            } else {
                                self.ensure_newline();
                            }
                        }
                    }
                    "dt" => {
                        self.ensure_newline();
                        let text = collapse_ws(&collect_plain_text_skipping_boilerplate_depth(handle, depth + 1));
                        if !text.is_empty() {
                            self.out.push_str("**");
                            self.out.push_str(&text);
                            self.out.push_str("**\n");
                        }
                    }
                    "dd" => {
                        self.ensure_newline();
                        self.out.push_str(": ");
                        self.walk_children(handle, depth + 1);
                        self.ensure_newline();
                    }
                    "ul" | "ol" => {
                        self.ensure_blank_line();
                        self.list_depth += 1;
                        let mut index = 1usize;
                        for child in handle.children.borrow().iter() {
                            if let NodeData::Element { name, .. } = &child.data
                                && name.local.as_ref() == "li"
                            {
                                self.ensure_newline();
                                for _ in 1..self.list_depth {
                                    self.out.push_str("  ");
                                }
                                if tag == "ol" {
                                    self.out.push_str(&format!("{index}. "));
                                    index += 1;
                                } else {
                                    self.out.push_str("- ");
                                }
                                self.walk_children(child, depth + 1);
                                self.ensure_newline();
                            }
                        }
                        self.list_depth = self.list_depth.saturating_sub(1);
                        self.ensure_blank_line();
                    }
                    "pre" => {
                        self.ensure_blank_line();
                        self.out.push_str("```\n");
                        let prev = self.in_pre;
                        self.in_pre = true;
                        let code = collect_raw_text_depth(handle, depth + 1);
                        self.out.push_str(code.trim_matches('\n'));
                        self.in_pre = prev;
                        self.out.push_str("\n```\n\n");
                    }
                    "code" | "kbd" | "samp" => {
                        if self.in_pre {
                            self.walk_children(handle, depth + 1);
                        } else {
                            let text = collapse_ws(&collect_plain_text_depth(handle, depth + 1));
                            if !text.is_empty() {
                                self.out.push('`');
                                self.out.push_str(&text);
                                self.out.push('`');
                            }
                        }
                    }
                    "strong" | "b" => {
                        let inner = collapse_ws(&collect_plain_text_skipping_boilerplate_depth(handle, depth + 1));
                        if !inner.is_empty() {
                            self.out.push_str("**");
                            self.out.push_str(&inner);
                            self.out.push_str("**");
                        }
                    }
                    "em" | "i" => {
                        let inner = collapse_ws(&collect_plain_text_skipping_boilerplate_depth(handle, depth + 1));
                        if !inner.is_empty() {
                            self.out.push('*');
                            self.out.push_str(&inner);
                            self.out.push('*');
                        }
                    }
                    "br" => self.out.push('\n'),
                    "hr" => {
                        self.ensure_blank_line();
                        self.out.push_str("---\n\n");
                    }
                    "table" => {
                        self.render_table(handle, depth + 1);
                    }
                    // Strip footnote/citation superscripts like `[1]` in Wikipedia articles.
                    "sup" => {
                        let attrs = attrs.borrow();
                        let is_ref = attrs.iter().any(|a| {
                            a.name.local.as_ref() == "class"
                                && a.value.split_whitespace().any(|c| c == "reference")
                        });
                        if !is_ref {
                            self.walk_children(handle, depth + 1);
                        }
                    }
                    _ => self.walk_children(handle, depth + 1),
                }
            }
            _ => {}
        }
    }

    fn walk_children(&mut self, handle: &Handle, depth: usize) {
        if depth >= MAX_DOM_DEPTH {
            return;
        }
        for child in handle.children.borrow().iter() {
            self.walk(child, depth);
        }
    }

    fn render_children_to_string(&mut self, handle: &Handle, depth: usize) -> String {
        let mut sub = RenderCtx {
            in_pre: self.in_pre,
            list_depth: self.list_depth,
            ..Default::default()
        };
        sub.walk_children(handle, depth);
        normalize_markdown(&sub.out)
    }

    fn render_table(&mut self, handle: &Handle, depth: usize) {
        let mut rows: Vec<Vec<String>> = Vec::new();
        collect_table_rows(handle, &mut rows, depth);
        rows.retain(|r| r.iter().any(|c| !c.is_empty()));
        if rows.is_empty() {
            return;
        }
        self.ensure_blank_line();
        for (idx, row) in rows.iter().enumerate() {
            self.out.push_str("| ");
            for (c_idx, cell) in row.iter().enumerate() {
                if c_idx > 0 {
                    self.out.push_str(" | ");
                }
                self.out.push_str(&cell.replace('|', "\\|"));
            }
            self.out.push_str(" |\n");
            if idx == 0 && rows.len() > 1 {
                self.out.push('|');
                for _ in row {
                    self.out.push_str(" --- |");
                }
                self.out.push('\n');
            }
        }
        self.out.push('\n');
    }

    fn push_inline_text(&mut self, text: &str) {
        let mut pending_space = false;
        for ch in text.chars() {
            if ch.is_whitespace() {
                pending_space = true;
            } else {
                if pending_space {
                    if let Some(last) = self.out.chars().last()
                        && !last.is_whitespace()
                        && last != '('
                        && last != '['
                    {
                        self.out.push(' ');
                    }
                    pending_space = false;
                }
                self.out.push(ch);
            }
        }
        if pending_space
            && let Some(last) = self.out.chars().last()
            && !last.is_whitespace()
        {
            self.out.push(' ');
        }
    }

    fn ensure_newline(&mut self) {
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
    }

    fn ensure_blank_line(&mut self) {
        if self.out.is_empty() {
            return;
        }
        if self.out.ends_with("\n\n") {
            return;
        }
        if self.out.ends_with('\n') {
            self.out.push('\n');
        } else {
            self.out.push_str("\n\n");
        }
    }
}

fn should_skip_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script"
            | "style"
            | "noscript"
            | "template"
            | "iframe"
            | "object"
            | "embed"
            | "svg"
            | "canvas"
            | "nav"
            | "footer"
            | "form"
            | "button"
            | "input"
            | "select"
            | "textarea"
            | "audio"
            | "video"
            | "meta"
            | "link"
            | "base"
    )
}

const SKIP_CLASSES: &[&str] = &[
    "navbox",
    "vertical-navbox",
    "navbox-styles",
    "sidebar",
    "mw-editsection",
    "mw-jump-link",
    "mw-indicators",
    "mw-empty-elt",
    "noprint",
    "catlinks",
    "printfooter",
    "sistersitebox",
    "reflist",
    "mw-references-wrap",
    "toc",
    "vector-toc",
    "metadata",
    "ambox",
    "tmbox",
    "ombox",
    "cmbox",
    "fmbox",
    "mbox-small",
    "portal",
    "portalbox",
];

fn should_skip_attrs(attrs: &[html5ever::Attribute]) -> bool {
    for attr in attrs {
        let key = attr.name.local.as_ref();
        let val = attr.value.as_ref();
        if key == "aria-hidden" && val.eq_ignore_ascii_case("true") {
            return true;
        }
        if key == "role" && val.eq_ignore_ascii_case("navigation") {
            return true;
        }
        if key == "style" && val.to_ascii_lowercase().replace(' ', "").contains("display:none") {
            return true;
        }
        if key == "class" {
            for cls in val.split_whitespace() {
                if SKIP_CLASSES.iter().any(|s| s.eq_ignore_ascii_case(cls)) {
                    return true;
                }
            }
        }
    }
    false
}

fn collect_table_rows(handle: &Handle, rows: &mut Vec<Vec<String>>, depth: usize) {
    if depth >= MAX_DOM_DEPTH {
        return;
    }
    if let NodeData::Element { name, attrs, .. } = &handle.data {
        let tag = name.local.as_ref();
        if should_skip_tag(tag) || should_skip_attrs(&attrs.borrow()) {
            return;
        }
        if tag == "tr" {
            let mut cells = Vec::new();
            for child in handle.children.borrow().iter() {
                if let NodeData::Element { name, attrs, .. } = &child.data
                    && matches!(name.local.as_ref(), "td" | "th")
                    && !should_skip_attrs(&attrs.borrow())
                {
                    cells.push(collapse_ws(&collect_plain_text_skipping_boilerplate_depth(
                        child,
                        depth + 1,
                    )));
                }
            }
            if !cells.is_empty() {
                rows.push(cells);
            }
            return;
        }
        // Don't flatten nested tables into outer table rows.
        if tag == "table" && !rows.is_empty() {
            return;
        }
        for child in handle.children.borrow().iter() {
            collect_table_rows(child, rows, depth + 1);
        }
    }
}

fn collect_plain_text_depth(handle: &Handle, depth: usize) -> String {
    let mut buf = String::new();
    collect_text_inner(handle, &mut buf, false, depth);
    buf
}

fn collect_plain_text_skipping_boilerplate_depth(handle: &Handle, depth: usize) -> String {
    let mut buf = String::new();
    collect_text_inner(handle, &mut buf, true, depth);
    buf
}

fn collect_raw_text_depth(handle: &Handle, depth: usize) -> String {
    let mut buf = String::new();
    fn rec(handle: &Handle, buf: &mut String, depth: usize) {
        if depth >= MAX_DOM_DEPTH {
            return;
        }
        match &handle.data {
            NodeData::Text { contents } => buf.push_str(&contents.borrow()),
            NodeData::Element { name, .. } => {
                if should_skip_tag(name.local.as_ref()) {
                    return;
                }
                for c in handle.children.borrow().iter() {
                    rec(c, buf, depth + 1);
                }
            }
            _ => {}
        }
    }
    rec(handle, &mut buf, depth);
    buf
}

fn collect_text_inner(handle: &Handle, buf: &mut String, skip_boilerplate: bool, depth: usize) {
    if depth >= MAX_DOM_DEPTH {
        return;
    }
    match &handle.data {
        NodeData::Text { contents } => {
            buf.push_str(&contents.borrow());
        }
        NodeData::Element { name, attrs, .. } => {
            let tag = name.local.as_ref();
            if should_skip_tag(tag) {
                return;
            }
            if skip_boilerplate {
                let attrs = attrs.borrow();
                if should_skip_attrs(&attrs) {
                    return;
                }
                if tag == "sup"
                    && attrs.iter().any(|a| {
                        a.name.local.as_ref() == "class"
                            && a.value.split_whitespace().any(|c| c == "reference")
                    })
                {
                    return;
                }
            }
            for c in handle.children.borrow().iter() {
                collect_text_inner(c, buf, skip_boilerplate, depth + 1);
            }
        }
        _ => {}
    }
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim().to_string()
}

fn normalize_markdown(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut blank_run = 0usize;
    let mut in_fence = false;
    for line in raw.lines() {
        let trimmed_end = line.trim_end();
        if trimmed_end.trim_start().starts_with("```") {
            in_fence = !in_fence;
            blank_run = 0;
            out.push_str(trimmed_end);
            out.push('\n');
            continue;
        }
        if in_fence {
            out.push_str(trimmed_end);
            out.push('\n');
            continue;
        }
        let cleaned = trimmed_end;
        if cleaned.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            out.push_str(cleaned);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

fn index_headings(md: &str) -> (Vec<String>, Vec<SectionBlock>) {
    let mut headings = Vec::new();
    let mut blocks = Vec::new();
    let mut in_fence = false;
    let mut char_offset = 0usize;

    for line in md.split_inclusive('\n') {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
        } else if !in_fence && trimmed.starts_with('#') {
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
                let title = trimmed[hashes + 1..].trim().to_string();
                if !title.is_empty() {
                    headings.push(trimmed.to_string());
                    blocks.push(SectionBlock {
                        level: hashes as u8,
                        heading: title,
                        start_char_offset: char_offset,
                    });
                }
            }
        }
        char_offset += line.chars().count();
    }

    (headings, blocks)
}

fn slice_section(
    md: &str,
    blocks: &[SectionBlock],
    wanted: &str,
) -> Option<(String, String)> {
    let needle = wanted.trim().trim_start_matches('#').trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }

    // Prefer exact heading match, then substring match.
    let idx = blocks
        .iter()
        .position(|b| b.heading.to_ascii_lowercase() == needle)
        .or_else(|| {
            blocks
                .iter()
                .position(|b| b.heading.to_ascii_lowercase().contains(&needle))
        })?;

    let target = &blocks[idx];
    let end_char = blocks[idx + 1..]
        .iter()
        .find(|b| b.level <= target.level)
        .map(|b| b.start_char_offset);

    let start_byte = char_to_byte_offset(md, target.start_char_offset);
    let end_byte = end_char.map_or(md.len(), |c| char_to_byte_offset(md, c));
    let slice = md[start_byte..end_byte].trim().to_string();
    Some((slice, target.heading.clone()))
}

fn char_to_byte_offset(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(byte_idx, _)| byte_idx)
}

fn truncate_clean(text: &str, max_chars: usize) -> (String, bool) {
    let total = text.chars().count();
    if total <= max_chars {
        return (text.to_string(), false);
    }
    let hard_byte = char_to_byte_offset(text, max_chars);
    let prefix = &text[..hard_byte];
    let min_keep = hard_byte.saturating_mul(4) / 5;

    let cut = prefix
        .rfind("\n\n")
        .filter(|&p| p >= min_keep)
        .or_else(|| prefix.rfind('\n').filter(|&p| p >= min_keep))
        .unwrap_or(hard_byte);

    (text[..cut].trim_end().to_string(), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_WIKI_HTML: &str = r#"
    <!DOCTYPE html>
    <html>
      <head>
        <title>Rust (programming language) - Wikipedia</title>
        <style>.foo { color: red; }</style>
        <script>console.log("ignore me");</script>
      </head>
      <body>
        <nav role="navigation">Jump to content</nav>
        <h1>Rust (programming language)<span class="mw-editsection">[edit]</span></h1>
        <p><b>Rust</b> is a general-purpose programming language emphasizing <i>performance</i> and memory safety.<sup class="reference">[1]</sup></p>
        <h2>History<span class="mw-editsection">[edit]</span></h2>
        <p>Graydon Hoare began working on Rust in 2006.</p>
        <h3>Early years</h3>
        <p>Mozilla sponsored the project in 2009.</p>
        <h2>Syntax</h2>
        <pre><code>fn main() {
    println!("Hello, world!");
}</code></pre>
        <div class="navbox">Hidden navigation box</div>
        <div class="reflist"><ol><li>Citation noise</li></ol></div>
      </body>
    </html>
    "#;

    #[test]
    fn strips_boilerplate_and_converts_to_markdown() {
        let article = html_to_markdown(SAMPLE_WIKI_HTML, None, DEFAULT_MAX_CHARS);
        assert_eq!(article.title, "Rust (programming language) - Wikipedia");
        assert!(!article.truncated);
        assert!(article.content.contains("# Rust (programming language)"));
        assert!(article.content.contains("**Rust** is a general-purpose programming language"));
        assert!(article.content.contains("```\nfn main()"));
        assert!(!article.content.contains("[edit]"));
        assert!(!article.content.contains("[1]"));
        assert!(!article.content.contains("ignore me"));
        assert!(!article.content.contains("Hidden navigation box"));
        assert!(!article.content.contains("Citation noise"));
        assert_eq!(
            article.headings,
            vec![
                "# Rust (programming language)",
                "## History",
                "### Early years",
                "## Syntax",
            ]
        );
    }

    #[test]
    fn slices_requested_section_including_subsections() {
        let article = html_to_markdown(SAMPLE_WIKI_HTML, Some("history"), DEFAULT_MAX_CHARS);
        assert_eq!(article.matched_section.as_deref(), Some("History"));
        assert!(article.content.contains("## History"));
        assert!(article.content.contains("Graydon Hoare"));
        assert!(article.content.contains("### Early years"));
        assert!(article.content.contains("Mozilla sponsored"));
        assert!(!article.content.contains("## Syntax"));
    }

    #[test]
    fn truncates_cleanly_at_budget() {
        let long_html = format!(
            "<html><body><h1>Big</h1>{}</body></html>",
            "<p>Paragraph with some interesting factual text about science and computing.</p>".repeat(50)
        );
        let article = html_to_markdown(&long_html, None, 400);
        assert!(article.truncated);
        assert!(article.content.chars().count() <= 400);
        assert!(article.total_chars > 400);
    }

    #[test]
    fn deeply_nested_html_respects_recursion_limit_without_stack_overflow() {
        let depth = 500;
        let deep_divs = format!(
            "<html><body><h1>Deep</h1>{}leaf{}</body></html>",
            "<div>".repeat(depth),
            "</div>".repeat(depth)
        );
        let article = html_to_markdown(&deep_divs, None, DEFAULT_MAX_CHARS);
        assert!(article.content.contains("# Deep"));

        let deep_quotes = format!(
            "<html><body>{}quoted{}</body></html>",
            "<blockquote>".repeat(depth),
            "</blockquote>".repeat(depth)
        );
        let _ = html_to_markdown(&deep_quotes, None, DEFAULT_MAX_CHARS);

        let deep_pre = format!(
            "<html><body><pre>{}code{}</pre></body></html>",
            "<span>".repeat(depth),
            "</span>".repeat(depth)
        );
        let _ = html_to_markdown(&deep_pre, None, DEFAULT_MAX_CHARS);
    }
}
