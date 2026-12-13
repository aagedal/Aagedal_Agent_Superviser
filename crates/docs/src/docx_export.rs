//! Pure-Rust Markdown → `.docx` (Office Open XML) exporter with zero external dependencies.
//!
//! Supports `#`/`##`/`###` headings, paragraphs with `**bold**` / `*italic*` / `` `code` `` inline
//! runs, bullet & numbered lists, and Markdown tables.

use std::fs::File;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, bail};
use zip::CompressionMethod;
use zip::write::SimpleFileOptions;

/// Exports Markdown content to a clean, standards-compliant Word `.docx` document.
pub fn export_markdown_to_docx(
    output_path: &Path,
    title: Option<&str>,
    markdown: &str,
) -> anyhow::Result<()> {
    if markdown.trim().is_empty() {
        bail!("Cannot export an empty Markdown document to DOCX.");
    }
    if let Some(parent) = output_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }

    let document_xml = build_document_xml(title, markdown);
    let parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let file_name = output_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("export.docx");
    let tmp_path = parent.join(format!(".{file_name}.{}.{stamp}.tmp", std::process::id()));

    let write_res = (|| -> anyhow::Result<()> {
        let file = File::create(&tmp_path)
            .with_context(|| format!("creating temp DOCX file {}", tmp_path.display()))?;
        let mut zip = zip::ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        zip.start_file("[Content_Types].xml", opts)?;
        zip.write_all(CONTENT_TYPES_XML.as_bytes())?;

        zip.start_file("_rels/.rels", opts)?;
        zip.write_all(ROOT_RELS_XML.as_bytes())?;

        zip.start_file("word/_rels/document.xml.rels", opts)?;
        zip.write_all(DOCUMENT_RELS_XML.as_bytes())?;

        zip.start_file("word/styles.xml", opts)?;
        zip.write_all(STYLES_XML.as_bytes())?;

        zip.start_file("word/document.xml", opts)?;
        zip.write_all(document_xml.as_bytes())?;

        let mut file = zip.finish()?;
        file.flush()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    #[cfg(target_os = "windows")]
    if output_path.exists() {
        let _ = std::fs::remove_file(output_path);
    }
    if let Err(err) = std::fs::rename(&tmp_path, output_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("committing DOCX file {}", output_path.display()));
    }
    Ok(())
}

fn build_document_xml(title: Option<&str>, markdown: &str) -> String {
    let mut body = String::with_capacity(markdown.len() * 2);

    if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
        let first_is_h1 = markdown
            .lines()
            .find(|l| !l.trim().is_empty())
            .is_some_and(|l| l.trim_start().starts_with("# "));
        if !first_is_h1 {
            append_paragraph(&mut body, Some("Title"), t, false);
        }
    }

    let lines: Vec<&str> = markdown.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block
        if trimmed.starts_with("```") {
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() && !lines[i].trim().starts_with("```") {
                code_lines.push(lines[i]);
                i += 1;
            }
            if i < lines.len() {
                i += 1;
            }
            for cl in code_lines {
                append_code_paragraph(&mut body, cl);
            }
            continue;
        }

        // Markdown table
        if trimmed.starts_with('|')
            && i + 1 < lines.len()
            && is_table_separator(lines[i + 1].trim())
        {
            let header = parse_table_row(trimmed);
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() && lines[i].trim().starts_with('|') {
                rows.push(parse_table_row(lines[i].trim()));
                i += 1;
            }
            append_table(&mut body, &header, &rows);
            continue;
        }

        // Headings (`#` through `######`)
        if let Some(h) = trimmed
            .strip_prefix("###### ")
            .or_else(|| trimmed.strip_prefix("##### "))
            .or_else(|| trimmed.strip_prefix("#### "))
            .or_else(|| trimmed.strip_prefix("### "))
        {
            append_paragraph(&mut body, Some("Heading3"), h.trim(), false);
            i += 1;
            continue;
        }
        if let Some(h) = trimmed.strip_prefix("## ") {
            append_paragraph(&mut body, Some("Heading2"), h.trim(), false);
            i += 1;
            continue;
        }
        if let Some(h) = trimmed.strip_prefix("# ") {
            append_paragraph(&mut body, Some("Heading1"), h.trim(), false);
            i += 1;
            continue;
        }

        // Bullet list item
        if let Some(item) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("• "))
        {
            append_paragraph(&mut body, Some("ListParagraph"), &format!("• {}", item.trim()), false);
            i += 1;
            continue;
        }

        // Numbered list item (e.g. "1. text")
        if is_numbered_list_item(trimmed) {
            append_paragraph(&mut body, Some("ListParagraph"), trimmed, false);
            i += 1;
            continue;
        }

        // Blockquote
        if let Some(q) = trimmed.strip_prefix("> ") {
            append_paragraph(&mut body, Some("Quote"), q.trim(), true);
            i += 1;
            continue;
        }

        // Normal paragraph (coalesce consecutive plain lines)
        let mut para = vec![trimmed];
        i += 1;
        while i < lines.len() {
            let next = lines[i].trim();
            if next.is_empty()
                || next.starts_with('#')
                || next.starts_with("- ")
                || next.starts_with("* ")
                || next.starts_with("• ")
                || is_numbered_list_item(next)
                || next.starts_with("> ")
                || next.starts_with('|')
                || next.starts_with("```")
            {
                break;
            }
            para.push(next);
            i += 1;
        }
        append_paragraph(&mut body, None, &para.join(" "), false);
    }

    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:body>
{body}
<w:sectPr><w:pgSz w:w="12240" w:h="15840"/><w:pgMar w:top="1440" w:right="1440" w:bottom="1440" w:left="1440"/></w:sectPr>
</w:body>
</w:document>"#
    )
}

fn append_paragraph(out: &mut String, style: Option<&str>, text: &str, italic_default: bool) {
    out.push_str("<w:p>");
    if let Some(st) = style {
        out.push_str(&format!(r#"<w:pPr><w:pStyle w:val="{st}"/></w:pPr>"#));
    }
    append_inline_runs(out, text, italic_default);
    out.push_str("</w:p>\n");
}

fn append_code_paragraph(out: &mut String, line: &str) {
    let escaped = xml_escape(line);
    out.push_str(&format!(
        r#"<w:p><w:pPr><w:spacing w:before="20" w:after="20"/><w:ind w:left="360"/></w:pPr><w:r><w:rPr><w:rFonts w:ascii="Courier New" w:hAnsi="Courier New"/><w:sz w:val="19"/></w:rPr><w:t xml:space="preserve">{escaped}</w:t></w:r></w:p>"#
    ));
    out.push('\n');
}

fn append_inline_runs(out: &mut String, text: &str, italic_default: bool) {
    append_inline_runs_styled(out, text, false, italic_default);
}

fn append_inline_runs_styled(
    out: &mut String,
    text: &str,
    bold_default: bool,
    italic_default: bool,
) {
    // Simple tokenizer for **bold**, *italic*, `code`, and plain runs.
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    let mut buf = String::new();
    let flush = |out: &mut String, buf: &mut String, bold: bool, italic: bool, code: bool| {
        if buf.is_empty() {
            return;
        }
        let escaped = xml_escape(buf);
        buf.clear();
        out.push_str("<w:r>");
        if bold || italic || code {
            out.push_str("<w:rPr>");
            if bold {
                out.push_str("<w:b/>");
            }
            if italic {
                out.push_str("<w:i/>");
            }
            if code {
                out.push_str(
                    r#"<w:rFonts w:ascii="Courier New" w:hAnsi="Courier New"/><w:sz w:val="20"/>"#,
                );
            }
            out.push_str("</w:rPr>");
        }
        out.push_str(&format!(r#"<w:t xml:space="preserve">{escaped}</w:t></w:r>"#));
    };

    while i < chars.len() {
        if i + 1 < chars.len()
            && chars[i] == '*'
            && chars[i + 1] == '*'
            && let Some(end) = find_double_star(&chars, i + 2)
        {
            flush(out, &mut buf, bold_default, italic_default, false);
            let inner: String = chars[i + 2..end].iter().collect();
            buf.push_str(&inner);
            flush(out, &mut buf, true, italic_default, false);
            i = end + 2;
            continue;
        }
        if chars[i] == '*'
            && i + 1 < chars.len()
            && chars[i + 1] != '*'
            && !chars[i + 1].is_whitespace()
            && let Some(end) = find_single_star(&chars, i + 1)
        {
            flush(out, &mut buf, bold_default, italic_default, false);
            let inner: String = chars[i + 1..end].iter().collect();
            buf.push_str(&inner);
            flush(out, &mut buf, bold_default, true, false);
            i = end + 1;
            continue;
        }
        if chars[i] == '`'
            && let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '`')
        {
            flush(out, &mut buf, bold_default, italic_default, false);
            let end = i + 1 + rel_end;
            let inner: String = chars[i + 1..end].iter().collect();
            buf.push_str(&inner);
            flush(out, &mut buf, bold_default, false, true);
            i = end + 1;
            continue;
        }
        buf.push(chars[i]);
        i += 1;
    }
    flush(out, &mut buf, bold_default, italic_default, false);
}

fn find_double_star(chars: &[char], start: usize) -> Option<usize> {
    let mut j = start;
    while j + 1 < chars.len() {
        if chars[j] == '*' && chars[j + 1] == '*' {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn find_single_star(chars: &[char], start: usize) -> Option<usize> {
    let mut j = start;
    while j < chars.len() {
        if j > start && chars[j] == '*' && !chars[j.saturating_sub(1)].is_whitespace() {
            return Some(j);
        }
        j += 1;
    }
    None
}

fn is_numbered_list_item(trimmed: &str) -> bool {
    if let Some(dot) = trimmed.find(". ") {
        dot > 0 && dot <= 3 && trimmed[..dot].chars().all(|c| c.is_ascii_digit())
    } else {
        false
    }
}

fn is_table_separator(line: &str) -> bool {
    line.starts_with('|')
        && line
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
        && line.contains('-')
}

fn parse_table_row(line: &str) -> Vec<String> {
    let mut s = line.trim();
    if let Some(stripped) = s.strip_prefix('|') {
        s = stripped;
    }
    if s.ends_with('|') && !s.ends_with("\\|") {
        s = &s[..s.len() - 1];
    }
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'|') {
            chars.next();
            cur.push('|');
        } else if c == '|' {
            cells.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    cells.push(cur.trim().to_string());
    cells
}

fn append_table(out: &mut String, header: &[String], rows: &[Vec<String>]) {
    let col_count = header
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0))
        .max(1);
    let col_w = (9360 / col_count).max(600);
    out.push_str(
        r#"<w:tbl><w:tblPr><w:tblW w:w="9360" w:type="dxa"/><w:tblBorders><w:top w:val="single" w:sz="4" w:color="CCCCCC"/><w:bottom w:val="single" w:sz="4" w:color="CCCCCC"/><w:insideH w:val="single" w:sz="4" w:color="E5E7EB"/></w:tblBorders></w:tblPr><w:tblGrid>"#,
    );
    for _ in 0..col_count {
        out.push_str(&format!(r#"<w:gridCol w:w="{col_w}"/>"#));
    }
    out.push_str("</w:tblGrid>");
    // Header row
    out.push_str("<w:tr>");
    for c_idx in 0..col_count {
        let cell = header.get(c_idx).map(String::as_str).unwrap_or("");
        out.push_str(r#"<w:tc><w:tcPr><w:shd w:val="clear" w:fill="F3F4F6"/></w:tcPr><w:p>"#);
        append_inline_runs_styled(out, cell, true, false);
        out.push_str("</w:p></w:tc>");
    }
    out.push_str("</w:tr>\n");
    for row in rows {
        out.push_str("<w:tr>");
        for c_idx in 0..col_count {
            let text = row.get(c_idx).map(String::as_str).unwrap_or("");
            out.push_str("<w:tc><w:p>");
            append_inline_runs(out, text, false);
            out.push_str("</w:p></w:tc>");
        }
        out.push_str("</w:tr>\n");
    }
    out.push_str("</w:tbl>\n");
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\u{FFFE}' | '\u{FFFF}' => {}
            c if c.is_control() && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}

const CONTENT_TYPES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
  <Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>
</Types>"#;

const ROOT_RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;

const DOCUMENT_RELS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
</Relationships>"#;

const STYLES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:docDefaults>
    <w:rPrDefault><w:rPr><w:rFonts w:ascii="Calibri" w:hAnsi="Calibri"/><w:sz w:val="22"/></w:rPr></w:rPrDefault>
    <w:pPrDefault><w:pPr><w:spacing w:after="140" w:line="276" w:lineRule="auto"/></w:pPr></w:pPrDefault>
  </w:docDefaults>
  <w:style w:type="paragraph" w:styleId="Title"><w:name w:val="Title"/><w:pPr><w:spacing w:after="240"/></w:pPr><w:rPr><w:b/><w:sz w:val="44"/><w:color w:val="111827"/></w:rPr></w:style>
  <w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/><w:pPr><w:spacing w:before="280" w:after="120"/></w:pPr><w:rPr><w:b/><w:sz w:val="32"/><w:color w:val="111827"/></w:rPr></w:style>
  <w:style w:type="paragraph" w:styleId="Heading2"><w:name w:val="heading 2"/><w:pPr><w:spacing w:before="220" w:after="100"/></w:pPr><w:rPr><w:b/><w:sz w:val="26"/><w:color w:val="1F2937"/></w:rPr></w:style>
  <w:style w:type="paragraph" w:styleId="Heading3"><w:name w:val="heading 3"/><w:pPr><w:spacing w:before="160" w:after="80"/></w:pPr><w:rPr><w:b/><w:sz w:val="23"/><w:color w:val="374151"/></w:rPr></w:style>
  <w:style w:type="paragraph" w:styleId="ListParagraph"><w:name w:val="List Paragraph"/><w:pPr><w:ind w:left="360"/><w:spacing w:after="80"/></w:pPr></w:style>
  <w:style w:type="paragraph" w:styleId="Quote"><w:name w:val="Quote"/><w:pPr><w:ind w:left="480"/><w:spacing w:before="120" w:after="120"/></w:pPr><w:rPr><w:i/><w:color w:val="4B5563"/></w:rPr></w:style>
</w:styles>"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unclosed_double_star_is_preserved_literally() {
        let mut out = String::new();
        append_inline_runs(&mut out, "**Note: check value", false);
        assert!(out.contains("**Note: check value"), "got: {out}");
    }

    #[test]
    fn table_headers_render_inline_markdown_without_raw_delimiters() {
        let xml = build_document_xml(None, "| **Metric** | `status` |\n| --- | --- |\n| Revenue | ok |\n");
        assert!(xml.contains(">Metric<"), "expected Metric header text: {xml}");
        assert!(!xml.contains("**Metric**"), "raw ** delimiters leaked into header: {xml}");
        assert!(xml.contains("Courier New") && xml.contains(">status<"), "expected inline code formatting in header: {xml}");
    }
}
