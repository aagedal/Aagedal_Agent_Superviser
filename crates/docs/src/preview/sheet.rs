//! Spreadsheets (XLSX/XLS/XLSB/ODS via `calamine`) and CSV/TSV → HTML sheets with one tab per
//! worksheet (CSS-only tabs: radio inputs + labels, no script), column letters, row numbers,
//! number/boolean/error alignment, and row/column caps.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, bail};
use calamine::{Cell, Data, DataRef, Dimensions, Reader, Sheets, open_workbook_auto};

use super::Converted;
use super::html::escape_into;
use crate::reader::{
    MAX_ARCHIVE_TOTAL_BYTES, MAX_CSV_FILE_BYTES, MAX_SPREADSHEET_FILE_BYTES, check_file_size_limit,
    format_calamine_cell, open_validated_zip_archive, parse_csv_records,
    verify_zip_inflated_bytes_bounded,
};

/// Rows rendered per sheet before the "showing first N rows" note.
pub(crate) const MAX_PREVIEW_ROWS: usize = 1_000;
/// Columns rendered per sheet.
pub(crate) const MAX_PREVIEW_COLS: usize = 60;
/// Worksheets rendered per workbook.
const MAX_PREVIEW_SHEETS: usize = 60;

/// Spreadsheet-style column name: 0 → A, 25 → Z, 26 → AA.
pub(crate) fn column_letters(mut idx: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push(b'A' + (idx % 26) as u8);
        if idx < 26 {
            break;
        }
        idx = idx / 26 - 1;
    }
    out.reverse();
    String::from_utf8(out).expect("ASCII")
}

/// `YYYY-MM-DD` (plus ` HH:MM[:SS]` when there's a time part) from an Excel 1900-system serial.
fn excel_serial_to_string(serial: f64) -> String {
    if !serial.is_finite() || !(0.0..3_000_000.0).contains(&serial) {
        return format!("{serial}");
    }
    let mut days = serial.floor() as i64;
    let mut secs = ((serial - serial.floor()) * 86_400.0).round() as i64;
    if secs >= 86_400 {
        days += 1;
        secs -= 86_400;
    }
    // Days since 1970-01-01 (Excel's day 25569), then the civil-from-days algorithm.
    let z = days - 25_569 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let date = format!("{y:04}-{m:02}-{d:02}");
    if secs == 0 {
        return if serial < 1.0 {
            "00:00".to_string()
        } else {
            date
        };
    }
    let (h, mi, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    let time = if s == 0 {
        format!("{h:02}:{mi:02}")
    } else {
        format!("{h:02}:{mi:02}:{s:02}")
    };
    if serial < 1.0 {
        time
    } else {
        format!("{date} {time}")
    }
}

fn duration_to_string(days: f64) -> String {
    let total = (days * 86_400.0).round() as i64;
    let sign = if total < 0 { "-" } else { "" };
    let total = total.abs();
    format!(
        "{sign}{}:{:02}:{:02}",
        total / 3600,
        (total % 3600) / 60,
        total % 60
    )
}

/// Cell text and CSS class for one calamine value.
fn cell_display(cell: &Data) -> (String, Option<&'static str>) {
    match cell {
        Data::Float(_) | Data::Int(_) => (format_calamine_cell(cell), Some("num")),
        Data::Bool(b) => (
            (if *b { "TRUE" } else { "FALSE" }).to_string(),
            Some("bool"),
        ),
        Data::Error(e) => (e.to_string(), Some("err")),
        Data::DateTime(dt) if dt.is_duration() => (duration_to_string(dt.as_f64()), Some("num")),
        Data::DateTime(dt) => (excel_serial_to_string(dt.as_f64()), Some("num")),
        Data::String(s) => (s.clone(), None),
        other => (format_calamine_cell(other), None),
    }
}

/// One worksheet ready to render.
struct SheetTable {
    name: String,
    /// 0-based index of the first row / column shown (for row numbers and letters).
    first_row: usize,
    first_col: usize,
    /// Rendered rows; for CSV the first one is the header.
    rows: Vec<Vec<(String, Option<&'static str>)>>,
    /// Data rows in the source (excluding a CSV header).
    total_rows: usize,
    total_cols: usize,
    /// Whether to label columns A, B, C (workbooks) instead of using the first row as a header (CSV).
    letters: bool,
}

fn push_sheet_table(sheet: &SheetTable, out: &mut String) {
    let shown_cols = sheet.total_cols.min(MAX_PREVIEW_COLS);
    let shown_rows = if sheet.letters {
        sheet.rows.len()
    } else {
        sheet.rows.len().saturating_sub(1)
    };
    let mut notes = Vec::new();
    if sheet.total_rows > shown_rows {
        notes.push(format!(
            "Showing the first {shown_rows} of {} rows.",
            sheet.total_rows
        ));
    }
    if sheet.total_cols > shown_cols {
        notes.push(format!(
            "Showing the first {shown_cols} of {} columns.",
            sheet.total_cols
        ));
    }
    if !notes.is_empty() {
        out.push_str("<p class=\"sheet-note\">");
        escape_into(&notes.join(" "), out);
        out.push_str("</p>");
    }
    if sheet.rows.is_empty() {
        out.push_str("<p class=\"empty\">This sheet is empty.</p>");
        return;
    }
    out.push_str("<div class=\"table-wrap\"><table>");
    let mut body_rows = sheet.rows.as_slice();
    if sheet.letters {
        out.push_str("<thead><tr><th class=\"rh\"></th>");
        for c in 0..shown_cols {
            out.push_str("<th>");
            out.push_str(&column_letters(sheet.first_col + c));
            out.push_str("</th>");
        }
        out.push_str("</tr></thead>");
    } else if let Some((header, rest)) = sheet.rows.split_first() {
        out.push_str("<thead><tr><th class=\"rh\"></th>");
        for c in 0..shown_cols {
            out.push_str("<th>");
            if let Some((text, _)) = header.get(c) {
                escape_into(text, out);
            }
            out.push_str("</th>");
        }
        out.push_str("</tr></thead>");
        body_rows = rest;
    }
    out.push_str("<tbody>");
    for (i, row) in body_rows.iter().enumerate() {
        let number = if sheet.letters {
            sheet.first_row + i + 1
        } else {
            i + 1
        };
        out.push_str(&format!("<tr><th class=\"rh\">{number}</th>"));
        for c in 0..shown_cols {
            match row.get(c) {
                Some((text, class)) if !text.is_empty() => {
                    match class {
                        Some(cls) => {
                            out.push_str("<td class=\"");
                            out.push_str(cls);
                            out.push_str("\">");
                        }
                        None => out.push_str("<td>"),
                    }
                    escape_into(text, out);
                    out.push_str("</td>");
                }
                _ => out.push_str("<td></td>"),
            }
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table></div>");
}

/// Renders sheets, adding CSS-only tabs when there's more than one.
fn push_sheets(sheets: &[SheetTable], out: &mut String) {
    if sheets.len() <= 1 {
        if let Some(sheet) = sheets.first() {
            out.push_str("<section class=\"sheet\">");
            push_sheet_table(sheet, out);
            out.push_str("</section><style>.sheet{display:block}</style>");
        }
        return;
    }
    for i in 0..sheets.len() {
        out.push_str(&format!(
            "<input type=\"radio\" class=\"sheet-radio\" name=\"sheet\" id=\"sr-{i}\"{}>",
            if i == 0 { " checked" } else { "" }
        ));
    }
    out.push_str("<nav class=\"sheet-tabs\">");
    for (i, sheet) in sheets.iter().enumerate() {
        out.push_str(&format!("<label for=\"sr-{i}\">"));
        escape_into(&sheet.name, out);
        out.push_str("</label>");
    }
    out.push_str("</nav><div class=\"sheets\">");
    for (i, sheet) in sheets.iter().enumerate() {
        out.push_str(&format!("<section class=\"sheet\" id=\"sh-{i}\">"));
        push_sheet_table(sheet, out);
        out.push_str("</section>");
    }
    out.push_str("</div><style>");
    for i in 0..sheets.len() {
        out.push_str(&format!(
            "#sr-{i}:checked ~ .sheets #sh-{i}{{display:block}}#sr-{i}:checked ~ .sheet-tabs label[for=\"sr-{i}\"]{{background:var(--accent);border-color:var(--accent);color:#fff}}"
        ));
    }
    out.push_str("</style>");
}

pub(super) fn convert_workbook(path: &Path) -> anyhow::Result<Converted> {
    check_file_size_limit(path, MAX_SPREADSHEET_FILE_BYTES, "Spreadsheet")?;
    let is_zip = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "xlsx" | "xlsm" | "xlsb" | "ods"
        )
    });
    if is_zip {
        let mut archive = open_validated_zip_archive(path, "Spreadsheet")?;
        verify_zip_inflated_bytes_bounded(
            &mut archive,
            "Spreadsheet",
            MAX_ARCHIVE_TOTAL_BYTES as u64,
        )?;
    }
    let mut wb = open_workbook_auto(path)
        .with_context(|| format!("opening spreadsheet {}", path.display()))?;
    let names = wb.sheet_names().to_vec();
    let mut sheets = Vec::new();
    let mut notices = Vec::new();
    if names.len() > MAX_PREVIEW_SHEETS {
        notices.push(format!(
            "Showing the first {MAX_PREVIEW_SHEETS} of {} sheets.",
            names.len()
        ));
    }
    for name in names.into_iter().take(MAX_PREVIEW_SHEETS) {
        // XLSX/XLSB stream their cells: `worksheet_range` builds a dense grid sized by the
        // sheet's extent, so a few-KB file with cells at A1 and ALL100000 would allocate GBs.
        let streamed = match &mut wb {
            Sheets::Xlsx(x) => Some(
                x.worksheet_cells_reader(&name)
                    .map_err(anyhow::Error::from)
                    .and_then(|mut r| {
                        let dims = r.dimensions();
                        stream_sheet(dims, || r.next_cell().map_err(anyhow::Error::from))
                    }),
            ),
            Sheets::Xlsb(x) => Some(
                x.worksheet_cells_reader(&name)
                    .map_err(anyhow::Error::from)
                    .and_then(|mut r| {
                        let dims = r.dimensions();
                        stream_sheet(dims, || r.next_cell().map_err(anyhow::Error::from))
                    }),
            ),
            _ => None,
        };
        if let Some(result) = streamed {
            let Ok(grid) = result else {
                continue;
            };
            sheets.push(SheetTable {
                name,
                first_row: grid.first_row,
                first_col: grid.first_col,
                rows: grid.rows,
                total_rows: grid.total_rows,
                total_cols: grid.total_cols,
                letters: true,
            });
            continue;
        }
        let Ok(range) = wb.worksheet_range(&name) else {
            continue;
        };
        let (total_rows, total_cols) = range.get_size();
        let (first_row, first_col) = range
            .start()
            .map(|(r, c)| (r as usize, c as usize))
            .unwrap_or((0, 0));
        let rows = range
            .rows()
            .take(MAX_PREVIEW_ROWS)
            .map(|row| {
                row.iter()
                    .take(MAX_PREVIEW_COLS)
                    .map(cell_display)
                    .collect()
            })
            .collect();
        sheets.push(SheetTable {
            name,
            first_row,
            first_col,
            rows,
            total_rows,
            total_cols,
            letters: true,
        });
    }
    let mut body = String::new();
    if sheets.is_empty() {
        body.push_str("<p class=\"empty\">This workbook has no readable sheets.</p>");
    } else {
        push_sheets(&sheets, &mut body);
    }
    Ok(Converted {
        title: None,
        body,
        unit_count: sheets.len(),
        notices,
        skipped_images: 0,
    })
}

/// Upper bound on cells read from one streamed sheet, so a sheet of millions of cells outside the
/// shown window still finishes quickly.
const MAX_STREAMED_CELLS: usize = 2_000_000;

/// A cell's display text and optional CSS class.
type RenderedCell = (String, Option<&'static str>);

/// The shown window of a streamed sheet plus its full extent.
struct StreamedGrid {
    first_row: usize,
    first_col: usize,
    rows: Vec<Vec<(String, Option<&'static str>)>>,
    total_rows: usize,
    total_cols: usize,
}

/// Fills at most `MAX_PREVIEW_ROWS` × `MAX_PREVIEW_COLS` cells from a row-ordered cell stream,
/// allocating only the shown window however large the sheet is. The window starts at the first
/// used row and column (like `Range::start`); a declared `<dimension>` only widens the totals,
/// since it may be missing or wrong.
fn stream_sheet<'a>(
    dims: Dimensions,
    mut next: impl FnMut() -> anyhow::Result<Option<Cell<DataRef<'a>>>>,
) -> anyhow::Result<StreamedGrid> {
    let blank = || cell_display(&Data::Empty);
    // (row, col, value) for cells that may fall inside the window; rows arrive in order, so the
    // first cell's row is the top row, while the leftmost column is only known at the end.
    let mut kept: Vec<(usize, usize, RenderedCell)> = Vec::new();
    let mut top: Option<usize> = None;
    let mut left = usize::MAX;
    let (mut bottom, mut right) = (0usize, 0usize);
    let mut visited = 0usize;
    while let Some(cell) = next()? {
        visited += 1;
        if visited > MAX_STREAMED_CELLS {
            break;
        }
        let (r, c) = cell.get_position();
        let (r, c) = (r as usize, c as usize);
        let first = *top.get_or_insert(r);
        bottom = bottom.max(r);
        right = right.max(c);
        // Below the window: keep counting for the "of N rows" total, but store nothing.
        if r >= first + MAX_PREVIEW_ROWS {
            continue;
        }
        if c < left {
            left = c;
            kept.retain(|&(_, kc, _)| kc < left + MAX_PREVIEW_COLS);
        }
        if c < left + MAX_PREVIEW_COLS {
            kept.push((r, c, cell_display(&Data::from(cell.get_value().clone()))));
        }
    }
    let Some(top) = top else {
        return Ok(StreamedGrid {
            first_row: 0,
            first_col: 0,
            rows: Vec::new(),
            total_rows: 0,
            total_cols: 0,
        });
    };
    let declared_end = (dims.end.0 as usize, dims.end.1 as usize);
    let total_rows = bottom.max(declared_end.0).saturating_sub(top) + 1;
    let total_cols = right.max(declared_end.1).saturating_sub(left) + 1;
    let height = (bottom - top + 1).min(MAX_PREVIEW_ROWS);
    let width = total_cols.min(MAX_PREVIEW_COLS);
    let mut rows: Vec<Vec<(String, Option<&'static str>)>> =
        (0..height).map(|_| (0..width).map(|_| blank()).collect()).collect();
    for (r, c, value) in kept {
        if let Some(slot) = rows.get_mut(r - top).and_then(|row| row.get_mut(c - left)) {
            *slot = value;
        }
    }
    Ok(StreamedGrid {
        first_row: top,
        first_col: left,
        rows,
        total_rows,
        total_cols,
    })
}

/// Picks `,`, `;` or tab for a CSV by counting candidates on the first lines (outside quotes).
fn sniff_delimiter(raw: &str, tsv: bool) -> char {
    if tsv {
        return '\t';
    }
    let sample: Vec<&str> = raw.lines().take(10).collect();
    let score = |d: char| -> usize {
        let counts: Vec<usize> = sample
            .iter()
            .map(|l| {
                let mut in_q = false;
                l.chars()
                    .filter(|&c| {
                        if c == '"' {
                            in_q = !in_q;
                        }
                        c == d && !in_q
                    })
                    .count()
            })
            .collect();
        // Prefer delimiters that appear consistently on every sampled line.
        let min = counts.iter().copied().min().unwrap_or(0);
        min * 1000 + counts.iter().sum::<usize>()
    };
    [',', ';', '\t']
        .into_iter()
        .max_by_key(|d| (score(*d), *d == ','))
        .filter(|d| score(*d) > 0)
        .unwrap_or(',')
}

fn looks_numeric(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.len() < 40
        && t.trim_start_matches(['-', '+'])
            .trim_end_matches('%')
            .replace([',', '_'], "")
            .parse::<f64>()
            .is_ok()
}

pub(super) fn convert_csv(path: &Path) -> anyhow::Result<Converted> {
    let file = File::open(path).with_context(|| format!("opening CSV file {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_CSV_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading CSV file {}", path.display()))?;
    if bytes.len() as u64 > MAX_CSV_FILE_BYTES {
        bail!(
            "CSV file exceeds safety limit ({} MiB)",
            MAX_CSV_FILE_BYTES / (1024 * 1024)
        );
    }
    // Tolerate Windows-1252 exports instead of failing on the first non-UTF-8 byte.
    let raw = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => encoding_rs::WINDOWS_1252
            .decode(e.as_bytes())
            .0
            .into_owned(),
    };
    let raw = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    let tsv = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("tsv"));
    let delim = sniff_delimiter(raw, tsv);
    let records: Vec<Vec<String>> = parse_csv_records(raw, delim)
        .into_iter()
        .filter(|row| row.iter().any(|c| !c.trim().is_empty()))
        .collect();
    let total_rows = records.len();
    let total_cols = records.iter().map(Vec::len).max().unwrap_or(0);
    // +1 keeps the header row on top of the row cap.
    let rows = records
        .into_iter()
        .take(MAX_PREVIEW_ROWS + 1)
        .map(|row| {
            row.into_iter()
                .take(MAX_PREVIEW_COLS)
                .map(|c| {
                    let class = looks_numeric(&c).then_some("num");
                    (c, class)
                })
                .collect()
        })
        .collect::<Vec<Vec<_>>>();
    let data_rows = total_rows.saturating_sub(1);
    let sheet = SheetTable {
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        first_row: 0,
        first_col: 0,
        rows,
        total_rows: data_rows,
        total_cols,
        letters: false,
    };
    let mut body = String::new();
    if total_rows == 0 {
        body.push_str("<p class=\"empty\">This file is empty.</p>");
    } else {
        push_sheets(std::slice::from_ref(&sheet), &mut body);
    }
    Ok(Converted {
        title: None,
        body,
        unit_count: data_rows,
        notices: Vec::new(),
        skipped_images: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::render_document_preview;
    use crate::preview::test_support::assert_sanitized;

    #[test]
    fn column_letters_roll_over() {
        assert_eq!(column_letters(0), "A");
        assert_eq!(column_letters(25), "Z");
        assert_eq!(column_letters(26), "AA");
        assert_eq!(column_letters(27), "AB");
        assert_eq!(column_letters(701), "ZZ");
        assert_eq!(column_letters(702), "AAA");
    }

    #[test]
    fn excel_serials_become_dates_and_times() {
        assert_eq!(excel_serial_to_string(45_658.0), "2025-01-01");
        assert_eq!(excel_serial_to_string(45_658.5), "2025-01-01 12:00");
        assert_eq!(excel_serial_to_string(0.25), "06:00");
        assert_eq!(duration_to_string(1.5), "36:00:00");
    }

    #[test]
    fn sniffs_semicolon_delimiters() {
        assert_eq!(sniff_delimiter("a;b;c\n1;2;3\n", false), ';');
        assert_eq!(sniff_delimiter("a,b\n\"x;y\",2\n", false), ',');
        assert_eq!(sniff_delimiter("a b\n", false), ',');
        assert_eq!(sniff_delimiter("anything", true), '\t');
    }

    #[test]
    fn csv_preview_caps_rows_escapes_and_aligns_numbers() {
        let dir = std::env::temp_dir().join(format!("sv-csv-preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.csv");
        let mut csv = String::from("name,amount\n");
        csv.push_str("\"<script>alert(1)</script>\",\"1,5\"\n");
        for i in 0..(MAX_PREVIEW_ROWS + 10) {
            csv.push_str(&format!("row{i},{i}\n"));
        }
        std::fs::write(&path, csv).unwrap();
        let preview = render_document_preview(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let html = &preview.body_html;
        assert_sanitized(html);
        assert!(html.contains("<th>name</th><th>amount</th>"), "{html}");
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("<td class=\"num\">7</td>"));
        assert!(
            html.contains(&format!(
                "Showing the first {MAX_PREVIEW_ROWS} of {} rows.",
                MAX_PREVIEW_ROWS + 11
            )),
            "{}",
            &html[..400.min(html.len())]
        );
        assert_eq!(preview.unit_count, MAX_PREVIEW_ROWS + 11);
    }

    #[test]
    fn workbook_tabs_are_css_only() {
        let mut out = String::new();
        let sheet = |name: &str| SheetTable {
            name: name.into(),
            first_row: 0,
            first_col: 0,
            rows: vec![vec![("1".into(), Some("num")), ("x".into(), None)]],
            total_rows: 1,
            total_cols: 2,
            letters: true,
        };
        push_sheets(&[sheet("Revenue"), sheet("Costs <Q1>")], &mut out);
        assert_sanitized(&out);
        assert!(out.contains("<label for=\"sr-1\">Costs &lt;Q1&gt;</label>"));
        assert!(out.contains("#sr-1:checked ~ .sheets #sh-1{display:block}"));
        assert!(out.contains("<th class=\"rh\">1</th><td class=\"num\">1</td><td>x</td>"));
        assert!(out.contains("<th>A</th><th>B</th>"));
    }

    #[test]
    fn streamed_sparse_sheet_allocates_only_the_window() {
        // A1 and ALL100000: a dense grid would be 10^8 cells (GBs); the window is 1000×60.
        let cells = vec![
            Cell::new((0, 0), DataRef::Float(1.0)),
            Cell::new((0, 999), DataRef::Float(2.0)),
            Cell::new((99_999, 999), DataRef::Float(3.0)),
        ];
        let mut it = cells.into_iter();
        let dims = Dimensions { start: (0, 0), end: (0, 0) };
        let grid = stream_sheet(dims, || Ok(it.next())).unwrap();
        assert_eq!((grid.total_rows, grid.total_cols), (100_000, 1000));
        assert_eq!((grid.first_row, grid.first_col), (0, 0));
        assert_eq!(grid.rows.len(), MAX_PREVIEW_ROWS);
        assert_eq!(grid.rows[0].len(), MAX_PREVIEW_COLS);
        assert_eq!(grid.rows[0][0].0, "1");
    }

    #[test]
    fn streamed_sheet_window_starts_at_leftmost_used_column() {
        let cells = vec![
            Cell::new((2, 70), DataRef::Float(1.0)),
            Cell::new((3, 5), DataRef::Float(2.0)),
            Cell::new((4, 6), DataRef::Float(3.0)),
        ];
        let mut it = cells.into_iter();
        let dims = Dimensions { start: (0, 0), end: (0, 0) };
        let grid = stream_sheet(dims, || Ok(it.next())).unwrap();
        assert_eq!((grid.first_row, grid.first_col), (2, 5));
        assert_eq!((grid.total_rows, grid.total_cols), (3, 66));
        // Column 70 is past the 60-column window that now starts at column 5.
        assert!(grid.rows[0].iter().all(|(v, _)| v.is_empty()));
        assert_eq!(grid.rows[1][0].0, "2");
        assert_eq!(grid.rows[2][1].0, "3");
    }

    #[test]
    fn xlsx_workbook_renders_tabs_letters_types_and_caps_rows() {
        use crate::preview::test_support::write_zip;
        let mut big_rows = String::new();
        for r in 1..=(MAX_PREVIEW_ROWS + 5) {
            big_rows.push_str(&format!(r#"<row r="{r}"><c r="B{r}"><v>{r}</v></c></row>"#));
        }
        let sheet = |rows: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>{rows}</sheetData></worksheet>"#
            )
        };
        let small = sheet(
            r#"<row r="1"><c r="A1" t="inlineStr"><is><t>Name &lt;b&gt;</t></is></c><c r="B1" t="b"><v>1</v></c><c r="C1" t="e"><v>#DIV/0!</v></c><c r="D1"><v>2.5</v></c></row>"#,
        );
        let big = sheet(&big_rows);
        let workbook = r#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Summary" sheetId="1" r:id="rId1"/><sheet name="Data" sheetId="2" r:id="rId2"/></sheets></workbook>"#;
        let wb_rels = r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/></Relationships>"#;
        let types = r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#;
        let rels = r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#;
        let dir = std::env::temp_dir().join(format!("sv-xlsx-preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("book.xlsx");
        write_zip(
            &path,
            &[
                ("[Content_Types].xml", types.as_bytes()),
                ("_rels/.rels", rels.as_bytes()),
                ("xl/workbook.xml", workbook.as_bytes()),
                ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
                ("xl/worksheets/sheet1.xml", small.as_bytes()),
                ("xl/worksheets/sheet2.xml", big.as_bytes()),
            ],
        );
        let preview = render_document_preview(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let html = &preview.body_html;
        assert_sanitized(html);
        assert_eq!(preview.unit_count, 2);
        assert!(
            html.contains("<label for=\"sr-0\">Summary</label><label for=\"sr-1\">Data</label>"),
            "{html:.600}"
        );
        assert!(
            html.contains("<td>Name &lt;b&gt;</td><td class=\"bool\">TRUE</td><td class=\"err\">#DIV/0!</td><td class=\"num\">2.5</td>"),
            "{html:.1200}"
        );
        // The data sheet starts at column B, so its letters start there too.
        assert!(
            html.contains("<thead><tr><th class=\"rh\"></th><th>B</th></tr></thead>"),
            "{html:.2000}"
        );
        assert!(
            html.contains(&format!(
                "Showing the first {MAX_PREVIEW_ROWS} of {} rows.",
                MAX_PREVIEW_ROWS + 5
            )),
            "row cap note"
        );
    }
}
