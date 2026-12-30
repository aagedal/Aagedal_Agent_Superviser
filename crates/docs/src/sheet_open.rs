//! Opens spreadsheets with `calamine` without letting a tiny crafted file allocate gigabytes.
//!
//! `calamine` reads every ODS and XLS sheet into a dense grid as soon as the workbook is opened
//! (sized by the distance between the outermost cells, up to 10^8 cells), so the bound has to
//! apply before [`calamine::open_workbook`]: XLS gets [`XlsOptions::max_cells`], and ODS
//! `content.xml` is scanned first for the extent `calamine` would build. XLSX/XLSB open lazily;
//! callers read them through `worksheet_cells_reader`, which streams cells.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use anyhow::{Context, bail};
use calamine::{Ods, Sheets, Xls, XlsError, XlsOptions, Xlsb, Xlsx, open_workbook};
use quick_xml::events::{BytesStart, Event};

use crate::reader::{
    MAX_ARCHIVE_TOTAL_BYTES, MAX_SPREADSHEET_FILE_BYTES, check_file_size_limit,
    open_validated_zip_archive, verify_zip_inflated_bytes_bounded,
};

/// Most cells (empty ones included) an eagerly parsed workbook may hold across all its sheets:
/// with the formula grid `calamine` keeps beside the values, about 110 MB at worst.
pub(crate) const MAX_DENSE_SHEET_CELLS: usize = 2_000_000;

/// Upper bound on cells read from one streamed (XLSX/XLSB) sheet, so a sheet of millions of
/// cells still finishes quickly.
pub(crate) const MAX_STREAMED_CELLS: usize = 2_000_000;

/// `calamine`'s own ODS limits, mirrored so the scan sees the same extent.
const ODS_MAX_ROWS: usize = 1_048_576;
const ODS_MAX_COLUMNS: usize = 16_384;

fn too_large(rows: usize, cols: usize) -> anyhow::Error {
    anyhow::anyhow!(
        "Spreadsheet is too large to open ({rows} rows × {cols} columns, more than \
         {MAX_DENSE_SHEET_CELLS} cells). Save it as XLSX or CSV to read it."
    )
}

/// Opens a spreadsheet by extension after size and zip-bomb checks, bounding the memory that
/// eagerly parsed formats (ODS, XLS) can take.
pub(crate) fn open_spreadsheet(path: &Path) -> anyhow::Result<Sheets<BufReader<File>>> {
    check_file_size_limit(path, MAX_SPREADSHEET_FILE_BYTES, "Spreadsheet")?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let opening = || format!("opening spreadsheet {}", path.display());
    if matches!(ext.as_str(), "xlsx" | "xlsm" | "xlam" | "xlsb" | "ods") {
        let mut archive = open_validated_zip_archive(path, "Spreadsheet")?;
        verify_zip_inflated_bytes_bounded(
            &mut archive,
            "Spreadsheet",
            MAX_ARCHIVE_TOTAL_BYTES as u64,
        )?;
        if ext == "ods" {
            let content = archive
                .by_name("content.xml")
                .context("reading ODS content.xml")?;
            check_ods_extent(BufReader::new(content), MAX_DENSE_SHEET_CELLS)?;
        }
    }
    Ok(match ext.as_str() {
        "xls" | "xla" => {
            let file = File::open(path).with_context(opening)?;
            let mut options = XlsOptions::default();
            options.max_cells = MAX_DENSE_SHEET_CELLS;
            match Xls::new_with_options(BufReader::new(file), options) {
                Ok(xls) => Sheets::Xls(xls),
                Err(XlsError::CellLimitExceeded { .. }) => bail!(
                    "Spreadsheet is too large to open (more than {MAX_DENSE_SHEET_CELLS} cells). \
                     Save it as XLSX or CSV to read it."
                ),
                Err(e) => return Err(anyhow::Error::from(e).context(opening())),
            }
        }
        "xlsx" | "xlsm" | "xlam" => {
            Sheets::Xlsx(open_workbook::<Xlsx<_>, _>(path).with_context(opening)?)
        }
        "xlsb" => Sheets::Xlsb(open_workbook::<Xlsb<_>, _>(path).with_context(opening)?),
        "ods" => Sheets::Ods(open_workbook::<Ods<_>, _>(path).with_context(opening)?),
        other => bail!("unsupported spreadsheet type .{other}"),
    })
}

fn repeat_attr(e: &BytesStart<'_>, name: &str) -> usize {
    e.try_get_attribute(name)
        .ok()
        .flatten()
        .and_then(|a| a.value.trim().parse().ok())
        .unwrap_or(1)
}

fn has_attr(e: &BytesStart<'_>, name: &str) -> bool {
    e.try_get_attribute(name).ok().flatten().is_some()
}

/// Whether the rest of an open element (after its `Start` event) holds text, consuming it.
fn element_has_text<R: BufRead>(
    reader: &mut quick_xml::Reader<R>,
    buf: &mut Vec<u8>,
) -> anyhow::Result<bool> {
    let mut depth = 1usize;
    let mut text = false;
    loop {
        buf.clear();
        match reader.read_event_into(buf)? {
            Event::Start(_) => depth += 1,
            Event::End(_) => {
                depth -= 1;
                if depth == 0 {
                    return Ok(text);
                }
            }
            Event::Text(t) => text |= t.chars().any(|c| !c.is_whitespace()),
            Event::CData(_) | Event::GeneralRef(_) => text = true,
            Event::Eof => bail!("ODS content.xml ended inside a cell"),
            _ => {}
        }
    }
}

/// Extent of one table as `calamine` would build it.
#[derive(Default)]
struct TableExtent {
    /// Expanded row position of the next row element.
    next_row: usize,
    first_row: Option<usize>,
    last_row: usize,
    first_col: usize,
    last_col: usize,
    /// Cells `calamine` pushes for the distinct row elements before expanding repeats.
    raw_cells: usize,
}

impl TableExtent {
    fn dense(&self) -> (usize, usize) {
        match self.first_row {
            Some(first) => (
                self.last_row - first + 1,
                self.last_col.saturating_sub(self.first_col) + 1,
            ),
            None => (0, 0),
        }
    }
}

/// Reads one `table:table-row` (after its `Start`), updating the table's extent.
fn scan_row<R: BufRead>(
    reader: &mut quick_xml::Reader<R>,
    buf: &mut Vec<u8>,
    table: &mut TableExtent,
    row_repeats: usize,
) -> anyhow::Result<()> {
    let row_repeats = row_repeats.min(ODS_MAX_ROWS.saturating_sub(table.next_row));
    let mut col = 0usize;
    let mut pushed = 0usize;
    let mut first: Option<usize> = None;
    let mut last = 0usize;
    loop {
        buf.clear();
        let (start, closed) = match reader.read_event_into(buf)? {
            Event::Start(e) => (e.into_owned(), false),
            Event::Empty(e) => (e.into_owned(), true),
            Event::End(e) if e.name().as_ref() == "table:table-row" => break,
            Event::Eof => bail!("ODS content.xml ended inside a row"),
            _ => continue,
        };
        let name = start.name();
        let is_cell = matches!(
            name.as_ref(),
            "table:table-cell" | "table:covered-table-cell"
        );
        if !is_cell {
            if !closed {
                element_has_text(reader, buf)?;
            }
            continue;
        }
        let repeats =
            repeat_attr(&start, "table:number-columns-repeated").min(ODS_MAX_COLUMNS - col.min(ODS_MAX_COLUMNS));
        let mut content =
            has_attr(&start, "office:value-type") || has_attr(&start, "table:formula");
        if !closed {
            content |= element_has_text(reader, buf)?;
        }
        if content && repeats > 0 {
            first.get_or_insert(col);
            last = col + repeats - 1;
            pushed = col + repeats;
        }
        col = (col + repeats).min(ODS_MAX_COLUMNS);
    }
    table.raw_cells = table.raw_cells.saturating_add(pushed);
    if let Some(first) = first {
        if table.first_row.is_none() {
            table.first_row = Some(table.next_row);
            table.first_col = first;
            table.last_col = last;
        }
        table.first_col = table.first_col.min(first);
        table.last_col = table.last_col.max(last);
        table.last_row = table.next_row + row_repeats.max(1) - 1;
    }
    table.next_row = table.next_row.saturating_add(row_repeats);
    Ok(())
}

/// Refuses an ODS `content.xml` whose sheets would expand to more than `max_cells` cells in
/// `calamine`, before `calamine` allocates them.
pub(crate) fn check_ods_extent<R: BufRead>(xml: R, max_cells: usize) -> anyhow::Result<()> {
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut buf = Vec::with_capacity(1024);
    let mut row_buf = Vec::with_capacity(1024);
    let mut table: Option<TableExtent> = None;
    let mut total = 0usize;
    loop {
        buf.clear();
        match reader.read_event_into(&mut buf)? {
            Event::Start(e) if e.name().as_ref() == "table:table" => {
                table = Some(TableExtent::default());
            }
            Event::Start(e) if e.name().as_ref() == "table:table-row" => {
                if let Some(t) = table.as_mut() {
                    let repeats = repeat_attr(&e, "table:number-rows-repeated");
                    scan_row(&mut reader, &mut row_buf, t, repeats)?;
                    if t.raw_cells > max_cells {
                        return Err(too_large(t.next_row, t.raw_cells / t.next_row.max(1)));
                    }
                }
            }
            Event::End(e) if e.name().as_ref() == "table:table" => {
                if let Some(t) = table.take() {
                    let (rows, cols) = t.dense();
                    total = total.saturating_add(rows.saturating_mul(cols));
                    if total > max_cells {
                        return Err(too_large(rows, cols));
                    }
                }
            }
            Event::Eof => return Ok(()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(body: &str) -> String {
        format!(
            r#"<?xml version="1.0"?><office:document-content xmlns:office="o" xmlns:table="t" xmlns:text="x"><office:body><office:spreadsheet>{body}</office:spreadsheet></office:body></office:document-content>"#
        )
    }

    fn check(body: &str) -> anyhow::Result<()> {
        check_ods_extent(doc(body).as_bytes(), MAX_DENSE_SHEET_CELLS)
    }

    #[test]
    fn small_sheets_pass() {
        let body = r#"<table:table table:name="A"><table:table-row><table:table-cell office:value-type="float" office:value="1"><text:p>1</text:p></table:table-cell><table:table-cell table:number-columns-repeated="16382"/></table:table-row><table:table-row table:number-rows-repeated="1048575"><table:table-cell table:number-columns-repeated="16384"/></table:table-row></table:table>"#;
        check(body).unwrap();
    }

    #[test]
    fn far_apart_cells_are_refused() {
        // A1 and a cell near the last column on a row repeated far down: tiny file, huge grid.
        let body = r#"<table:table table:name="A"><table:table-row><table:table-cell><text:p>a</text:p></table:table-cell></table:table-row><table:table-row table:number-rows-repeated="100000"><table:table-cell table:number-columns-repeated="16000"/><table:table-cell><text:p>b</text:p></table:table-cell></table:table-row></table:table>"#;
        let err = check(body).unwrap_err().to_string();
        assert!(err.contains("too large"), "{err}");
    }

    #[test]
    fn repeated_content_cells_count() {
        let body = r#"<table:table table:name="A"><table:table-row table:number-rows-repeated="1000"><table:table-cell table:number-columns-repeated="16384" office:value-type="float" office:value="1"/></table:table-row></table:table>"#;
        assert!(check(body).is_err());
    }

    #[test]
    fn many_distinct_wide_rows_are_refused_before_expansion() {
        let row = r#"<table:table-row><table:table-cell table:number-columns-repeated="16383"/><table:table-cell><text:p>x</text:p></table:table-cell></table:table-row>"#;
        let body = format!(r#"<table:table table:name="A">{}</table:table>"#, row.repeat(200));
        assert!(check(&body).is_err());
    }

    #[test]
    fn sheets_add_up() {
        let sheet = r#"<table:table table:name="S"><table:table-row><table:table-cell><text:p>a</text:p></table:table-cell></table:table-row><table:table-row table:number-rows-repeated="1000"><table:table-cell table:number-columns-repeated="1499"/><table:table-cell><text:p>b</text:p></table:table-cell></table:table-row></table:table>"#;
        check(sheet).unwrap();
        assert!(check(&sheet.repeat(2)).is_err(), "1.5M + 1.5M cells exceed the cap");
    }

    #[test]
    fn crafted_ods_file_is_refused_before_calamine_parses_it() {
        use calamine::Reader;
        use crate::preview::test_support::write_zip;
        let dir = std::env::temp_dir().join(format!("sv-ods-guard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, body: &str| {
            let path = dir.join(name);
            write_zip(
                &path,
                &[
                    ("mimetype", b"application/vnd.oasis.opendocument.spreadsheet".as_slice()),
                    ("META-INF/manifest.xml", br#"<?xml version="1.0"?><manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"><manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.spreadsheet"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/></manifest:manifest>"#.as_slice()),
                    ("content.xml", doc(body).as_bytes()),
                ],
            );
            path
        };
        let huge = write(
            "huge.ods",
            r#"<table:table table:name="A"><table:table-row><table:table-cell><text:p>a</text:p></table:table-cell></table:table-row><table:table-row table:number-rows-repeated="1000000"><table:table-cell table:number-columns-repeated="16000"/><table:table-cell><text:p>b</text:p></table:table-cell></table:table-row></table:table>"#,
        );
        let small = write(
            "small.ods",
            r#"<table:table table:name="A"><table:table-row><table:table-cell office:value-type="string"><text:p>hello</text:p></table:table-cell></table:table-row></table:table>"#,
        );
        let err = open_spreadsheet(&huge).err().map(|e| e.to_string());
        let mut wb = open_spreadsheet(&small).unwrap();
        let range = wb.worksheet_range("A").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(err.is_some_and(|e| e.contains("too large")));
        assert_eq!(range.get_size(), (1, 1));
    }
}
