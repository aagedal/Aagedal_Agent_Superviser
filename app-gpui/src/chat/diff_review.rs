//! Advanced diff review helpers: off-thread precomputation of parsed patches, intraline
//! word-level diffing, side-by-side split pairing, syntax-highlighted `StyledText` runs,
//! expandable context gaps, batched line-level review comments, and a virtualized `uniform_list`
//! child view (`DiffListView`) so scrolling never re-renders `ChatWindow`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::{
    Context, Entity, HighlightStyle, IntoElement, Render, StyledText, Subscription,
    UniformListScrollHandle, WeakEntity, Window, component::menu::ContextMenuExt, uniform_list,
};

use super::file_viewer::{SyntaxKind, SyntaxLang, detect_syntax_lang, highlight_code_line, syntax_color};
use super::workspace::{ParsedDiffRow, PatchLineKind, infer_diff_file_kind, parse_file_patch};
use super::*;

/// Maximum lines shown per file before the user clicks "Show all lines".
pub(super) const MAX_PATCH_LINES_PER_FILE: usize = 400;

/// Uniform height for every virtualized diff row in `DiffListView`.
const DIFF_ROW_HEIGHT: f32 = 24.0;

/// Thresholds below which `refresh_diff_drawer` eagerly precomputes both Unified and Split modes
/// in a single `spawn_blocking` pass so toggling Split/Unified is instantaneous.
const EAGER_DUAL_MODE_MAX_FILES: usize = 60;
const EAGER_DUAL_MODE_MAX_PATCH_BYTES: usize = 512 * 1024;

/// A queued line-level review comment attached to a specific file, side, & line in the Diff Review tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DiffReviewComment {
    pub(super) id: usize,
    pub(super) path: String,
    pub(super) line_no: usize,
    /// `true` for a removed (old-file) line; `false` for an added or context (new-file) line.
    pub(super) is_old: bool,
    pub(super) line_preview: String,
    pub(super) comment: String,
}

/// One precomputed byte-range span inside a diff code line, carrying syntax kind and intraline
/// change emphasis so `render()` builds a single `StyledText` instead of per-token `div()`s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PrecomputedCodeSpan {
    pub(super) range: Range<usize>,
    pub(super) kind: SyntaxKind,
    pub(super) changed: bool,
}

/// Precomputed code line text and syntax/intraline highlight runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PrecomputedDiffLine {
    pub(super) text: SharedString,
    pub(super) spans: Vec<PrecomputedCodeSpan>,
}

/// Precomputed unified diff row ready for zero-lexing rendering.
#[derive(Clone, Debug)]
pub(super) enum PrecomputedUnifiedRow {
    HunkSeparator {
        hunk_index: usize,
        skipped_lines: Option<usize>,
        gap_start_new: Option<usize>,
        gap_end_new: Option<usize>,
        is_first: bool,
        context: Option<String>,
        header: String,
    },
    Line {
        kind: PatchLineKind,
        old_line_no: Option<usize>,
        new_line_no: Option<usize>,
        text: String,
        styled: PrecomputedDiffLine,
    },
    Meta(String),
}

/// One side of a precomputed side-by-side split diff row.
#[derive(Clone, Debug)]
pub(super) struct PrecomputedSplitHalf {
    pub(super) line_no: Option<usize>,
    pub(super) kind: PatchLineKind,
    pub(super) text: String,
    pub(super) styled: PrecomputedDiffLine,
}

/// Precomputed side-by-side split diff row ready for zero-lexing rendering.
#[derive(Clone, Debug)]
pub(super) enum PrecomputedSplitRow {
    HunkSeparator {
        hunk_index: usize,
        skipped_lines: Option<usize>,
        gap_start_new: Option<usize>,
        gap_end_new: Option<usize>,
        is_first: bool,
        context: Option<String>,
        header: String,
    },
    Pair {
        left: Option<PrecomputedSplitHalf>,
        right: Option<PrecomputedSplitHalf>,
    },
    Meta(String),
}

/// Cached precomputed diff representation for a single `(diff_gen, file_idx, diff_split_view)` key.
#[derive(Clone, Debug)]
pub(super) enum PrecomputedDiffMode {
    Unified(Vec<PrecomputedUnifiedRow>),
    Split(Vec<PrecomputedSplitRow>),
}

/// One visual row in side-by-side (split) diff mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SplitDiffRow {
    HunkSeparator {
        hunk_index: usize,
        skipped_lines: Option<usize>,
        gap_start_new: Option<usize>,
        gap_end_new: Option<usize>,
        is_first: bool,
        context: Option<String>,
        header: String,
    },
    Pair {
        left: Option<(Option<usize>, PatchLineKind, String)>,
        right: Option<(Option<usize>, PatchLineKind, String)>,
    },
    Meta(String),
}

/// Splits a code line into word / whitespace / punctuation tokens for intraline diffing.
fn tokenize_intraline(s: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let start = i;
        if bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' {
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
        } else if bytes[i].is_ascii_whitespace() {
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
        } else {
            let ch_len = s[i..].chars().next().map_or(1, char::len_utf8);
            i += ch_len;
        }
        tokens.push(&s[start..i]);
    }
    tokens
}

/// Sequence of `(text, is_changed)` spans for intraline diff highlighting.
pub(super) type IntralineSpans = Vec<(String, bool)>;

/// Paired `(removed_spans, added_spans)` returned by [`compute_intraline_diff`].
pub(super) type IntralineDiffPair = (IntralineSpans, IntralineSpans);

/// Computes intraline changed spans `(text, is_changed)` for a paired removed (`old`) and
/// added (`new`) line using an $O(N \cdot M)$ token LCS (falling back cleanly on huge lines).
pub(super) fn compute_intraline_diff(old: &str, new: &str) -> IntralineDiffPair {
    let a = tokenize_intraline(old);
    let b = tokenize_intraline(new);
    if a.is_empty() && b.is_empty() {
        return (Vec::new(), Vec::new());
    }
    if a.is_empty() {
        return (Vec::new(), vec![(new.to_string(), true)]);
    }
    if b.is_empty() {
        return (vec![(old.to_string(), true)], Vec::new());
    }
    // Guard against quadratic blowup or huge DP allocations on minified single-line bundles.
    if a.len().max(b.len()) > 400 || a.len().saturating_mul(b.len()) > 20_000 {
        return (
            vec![(old.to_string(), false)],
            vec![(new.to_string(), false)],
        );
    }
    let m = a.len();
    let n = b.len();
    let mut dp = vec![vec![0u32; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            if a[i] == b[j] {
                dp[i][j] = dp[i + 1][j + 1] + 1;
            } else {
                dp[i][j] = dp[i + 1][j].max(dp[i][j + 1]);
            }
        }
    }
    let mut old_spans: Vec<(String, bool)> = Vec::new();
    let mut new_spans: Vec<(String, bool)> = Vec::new();
    let push = |out: &mut Vec<(String, bool)>, tok: &str, changed: bool| {
        if let Some((last_t, last_c)) = out.last_mut()
            && *last_c == changed
        {
            last_t.push_str(tok);
            return;
        }
        out.push((tok.to_string(), changed));
    };

    let (mut i, mut j) = (0usize, 0usize);
    while i < m && j < n {
        if a[i] == b[j] {
            push(&mut old_spans, a[i], false);
            push(&mut new_spans, b[j], false);
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            push(&mut old_spans, a[i], true);
            i += 1;
        } else {
            push(&mut new_spans, b[j], true);
            j += 1;
        }
    }
    while i < m {
        push(&mut old_spans, a[i], true);
        i += 1;
    }
    while j < n {
        push(&mut new_spans, b[j], true);
        j += 1;
    }
    (old_spans, new_spans)
}

/// Converts unified [`ParsedDiffRow`]s into paired side-by-side [`SplitDiffRow`]s.
pub(super) fn build_split_diff_rows(rows: &[ParsedDiffRow]) -> Vec<SplitDiffRow> {
    let mut out = Vec::with_capacity(rows.len());
    let mut i = 0usize;
    let mut hunk_counter = 0usize;
    while i < rows.len() {
        match &rows[i] {
            ParsedDiffRow::HunkSeparator {
                skipped_lines,
                is_first,
                context,
                header,
                gap_start_new,
                gap_end_new,
            } => {
                out.push(SplitDiffRow::HunkSeparator {
                    hunk_index: hunk_counter,
                    skipped_lines: *skipped_lines,
                    gap_start_new: *gap_start_new,
                    gap_end_new: *gap_end_new,
                    is_first: *is_first,
                    context: context.clone(),
                    header: header.clone(),
                });
                hunk_counter += 1;
                i += 1;
            }
            ParsedDiffRow::Meta(note) => {
                out.push(SplitDiffRow::Meta(note.clone()));
                i += 1;
            }
            ParsedDiffRow::Line {
                kind: PatchLineKind::Context,
                old_line_no,
                new_line_no,
                text,
            } => {
                out.push(SplitDiffRow::Pair {
                    left: Some((*old_line_no, PatchLineKind::Context, text.clone())),
                    right: Some((*new_line_no, PatchLineKind::Context, text.clone())),
                });
                i += 1;
            }
            ParsedDiffRow::Line {
                kind: PatchLineKind::Removed | PatchLineKind::Added,
                ..
            } => {
                let mut removed = Vec::new();
                let mut added = Vec::new();
                while i < rows.len() {
                    match &rows[i] {
                        ParsedDiffRow::Line {
                            kind: PatchLineKind::Removed,
                            old_line_no,
                            text,
                            ..
                        } => {
                            removed.push((*old_line_no, PatchLineKind::Removed, text.clone()));
                            i += 1;
                        }
                        ParsedDiffRow::Line {
                            kind: PatchLineKind::Added,
                            new_line_no,
                            text,
                            ..
                        } => {
                            added.push((*new_line_no, PatchLineKind::Added, text.clone()));
                            i += 1;
                        }
                        _ => break,
                    }
                }
                let pair_len = removed.len().max(added.len());
                for k in 0..pair_len {
                    out.push(SplitDiffRow::Pair {
                        left: removed.get(k).cloned(),
                        right: added.get(k).cloned(),
                    });
                }
            }
        }
    }
    out
}

/// Computes per-row intraline spans for unified view by pairing consecutive `Removed` and `Added`
/// runs of equal position inside each hunk.
pub(super) fn compute_unified_intraline_map(
    rows: &[ParsedDiffRow],
) -> Vec<Option<Vec<(String, bool)>>> {
    let mut map: Vec<Option<Vec<(String, bool)>>> = vec![None; rows.len()];
    let mut i = 0usize;
    while i < rows.len() {
        if matches!(
            rows[i],
            ParsedDiffRow::Line {
                kind: PatchLineKind::Removed,
                ..
            }
        ) {
            let rem_start = i;
            while i < rows.len()
                && matches!(
                    rows[i],
                    ParsedDiffRow::Line {
                        kind: PatchLineKind::Removed,
                        ..
                    }
                )
            {
                i += 1;
            }
            let add_start = i;
            while i < rows.len()
                && matches!(
                    rows[i],
                    ParsedDiffRow::Line {
                        kind: PatchLineKind::Added,
                        ..
                    }
                )
            {
                i += 1;
            }
            let pairs = (add_start - rem_start).min(i - add_start);
            for k in 0..pairs {
                if let (
                    ParsedDiffRow::Line { text: old, .. },
                    ParsedDiffRow::Line { text: new, .. },
                ) = (&rows[rem_start + k], &rows[add_start + k])
                {
                    let (old_s, new_s) = compute_intraline_diff(old, new);
                    map[rem_start + k] = Some(old_s);
                    map[add_start + k] = Some(new_s);
                }
            }
        } else {
            i += 1;
        }
    }
    map
}

/// Precomputes syntax-highlighted byte-range spans intersected with optional intraline emphasis
/// runs off-thread so `render()` emits a single `StyledText` element per code line.
pub(super) fn precompute_diff_line(
    text: &str,
    intraline: Option<&[(String, bool)]>,
    lang: SyntaxLang,
) -> PrecomputedDiffLine {
    if text.is_empty() {
        return PrecomputedDiffLine {
            text: SharedString::from(" "),
            spans: Vec::new(),
        };
    }
    let full_tokens = highlight_code_line(text, lang);
    let mut spans: Vec<PrecomputedCodeSpan> = Vec::with_capacity(full_tokens.len());
    let push_span = |out: &mut Vec<PrecomputedCodeSpan>, lo: usize, hi: usize, kind: SyntaxKind, changed: bool| {
        if lo >= hi || hi > text.len() || !text.is_char_boundary(lo) || !text.is_char_boundary(hi) {
            return;
        }
        if let Some(last) = out.last_mut()
            && last.range.end == lo
            && last.kind == kind
            && last.changed == changed
        {
            last.range.end = hi;
            return;
        }
        out.push(PrecomputedCodeSpan {
            range: lo..hi,
            kind,
            changed,
        });
    };

    match intraline {
        Some(intra) => {
            let mut tok_ranges: Vec<(usize, usize, SyntaxKind)> =
                Vec::with_capacity(full_tokens.len());
            let mut offset = 0usize;
            for (tok, kind) in &full_tokens {
                let end = offset + tok.len();
                tok_ranges.push((offset, end, *kind));
                offset = end;
            }
            let mut seg_start = 0usize;
            let mut tok_idx = 0usize;
            for (seg, changed) in intra {
                let seg_end = seg_start + seg.len();
                while tok_idx < tok_ranges.len() && tok_ranges[tok_idx].1 <= seg_start {
                    tok_idx += 1;
                }
                let mut cur_tok = tok_idx;
                let mut pushed_any = false;
                while cur_tok < tok_ranges.len() && tok_ranges[cur_tok].0 < seg_end {
                    let (ts, te, kind) = tok_ranges[cur_tok];
                    let lo = ts.max(seg_start);
                    let hi = te.min(seg_end);
                    if lo < hi {
                        push_span(&mut spans, lo, hi, kind, *changed);
                        pushed_any = true;
                    }
                    if te <= seg_end {
                        cur_tok += 1;
                    } else {
                        break;
                    }
                }
                if !pushed_any && seg_start < seg_end {
                    push_span(&mut spans, seg_start, seg_end, SyntaxKind::Plain, *changed);
                }
                seg_start = seg_end;
            }
        }
        None => {
            let mut offset = 0usize;
            for (tok, kind) in &full_tokens {
                let end = offset + tok.len();
                push_span(&mut spans, offset, end, *kind, false);
                offset = end;
            }
        }
    }

    PrecomputedDiffLine {
        text: SharedString::from(text.to_string()),
        spans,
    }
}

/// Renders a precomputed diff line as a single `StyledText` element with color + optional
/// intraline background highlight runs (zero per-token `div()`s).
pub(super) fn render_precomputed_diff_line(
    line: &PrecomputedDiffLine,
    emph_bg: Hsla,
    p: crate::theme::Palette,
    is_dark: bool,
) -> StyledText {
    if line.spans.is_empty() {
        return StyledText::new(line.text.clone());
    }
    let highlights = line.spans.iter().map(|sp| {
        let style = HighlightStyle {
            color: Some(syntax_color(sp.kind, p, is_dark)),
            background_color: sp.changed.then_some(emph_bg),
            ..Default::default()
        };
        (sp.range.clone(), style)
    });
    StyledText::new(line.text.clone()).with_highlights(highlights)
}

/// Precomputes unified or split rows (including intraline LCS and syntax highlight spans) from
/// already-parsed patch rows for a single file.
pub(super) fn precompute_diff_rows_for_mode(
    parsed_rows: &[ParsedDiffRow],
    lang: SyntaxLang,
    split_view: bool,
) -> PrecomputedDiffMode {
    if split_view {
        let split_rows = build_split_diff_rows(parsed_rows);
        let mut out = Vec::with_capacity(split_rows.len());
        for srow in split_rows {
            match srow {
                SplitDiffRow::HunkSeparator {
                    hunk_index,
                    skipped_lines,
                    gap_start_new,
                    gap_end_new,
                    is_first,
                    context,
                    header,
                } => out.push(PrecomputedSplitRow::HunkSeparator {
                    hunk_index,
                    skipped_lines,
                    gap_start_new,
                    gap_end_new,
                    is_first,
                    context,
                    header,
                }),
                SplitDiffRow::Pair { left, right } => {
                    let intraline = match (&left, &right) {
                        (
                            Some((_, PatchLineKind::Removed, old_t)),
                            Some((_, PatchLineKind::Added, new_t)),
                        ) => Some(compute_intraline_diff(old_t, new_t)),
                        _ => None,
                    };
                    let left_half = left.map(|(line_no, kind, text)| {
                        let styled = precompute_diff_line(
                            &text,
                            intraline.as_ref().map(|(o, _)| o.as_slice()),
                            lang,
                        );
                        PrecomputedSplitHalf {
                            line_no,
                            kind,
                            text,
                            styled,
                        }
                    });
                    let right_half = right.map(|(line_no, kind, text)| {
                        let styled = precompute_diff_line(
                            &text,
                            intraline.as_ref().map(|(_, n)| n.as_slice()),
                            lang,
                        );
                        PrecomputedSplitHalf {
                            line_no,
                            kind,
                            text,
                            styled,
                        }
                    });
                    out.push(PrecomputedSplitRow::Pair {
                        left: left_half,
                        right: right_half,
                    });
                }
                SplitDiffRow::Meta(note) => out.push(PrecomputedSplitRow::Meta(note)),
            }
        }
        PrecomputedDiffMode::Split(out)
    } else {
        let intraline_map = compute_unified_intraline_map(parsed_rows);
        let mut out = Vec::with_capacity(parsed_rows.len());
        let mut hunk_counter = 0usize;
        for (ri, row) in parsed_rows.iter().enumerate() {
            match row {
                ParsedDiffRow::HunkSeparator {
                    skipped_lines,
                    gap_start_new,
                    gap_end_new,
                    is_first,
                    context,
                    header,
                } => {
                    let hunk_index = hunk_counter;
                    hunk_counter += 1;
                    out.push(PrecomputedUnifiedRow::HunkSeparator {
                        hunk_index,
                        skipped_lines: *skipped_lines,
                        gap_start_new: *gap_start_new,
                        gap_end_new: *gap_end_new,
                        is_first: *is_first,
                        context: context.clone(),
                        header: header.clone(),
                    });
                }
                ParsedDiffRow::Line {
                    kind,
                    old_line_no,
                    new_line_no,
                    text,
                } => {
                    let spans = intraline_map.get(ri).and_then(|o| o.as_deref());
                    let styled = precompute_diff_line(text, spans, lang);
                    out.push(PrecomputedUnifiedRow::Line {
                        kind: *kind,
                        old_line_no: *old_line_no,
                        new_line_no: *new_line_no,
                        text: text.clone(),
                        styled,
                    });
                }
                ParsedDiffRow::Meta(note) => out.push(PrecomputedUnifiedRow::Meta(note.clone())),
            }
        }
        PrecomputedDiffMode::Unified(out)
    }
}

/// Precomputes cached diff views for every file in `report` off-thread inside `spawn_blocking`.
/// For normal-sized diffs, precomputes both unified and split modes in a single pass so toggling
/// Split/Unified has zero latency; for huge diffs, precomputes the active mode first.
pub(super) fn precompute_report_cache(
    diff_gen: u64,
    report: &DiffReport,
    split_view: bool,
) -> HashMap<(u64, usize, bool), Arc<PrecomputedDiffMode>> {
    let total_patch_bytes: usize = report.files.iter().map(|f| f.patch.len()).sum();
    let compute_both = report.files.len() <= EAGER_DUAL_MODE_MAX_FILES
        && total_patch_bytes <= EAGER_DUAL_MODE_MAX_PATCH_BYTES;
    let capacity = if compute_both {
        report.files.len() * 2
    } else {
        report.files.len()
    };
    let mut cache = HashMap::with_capacity(capacity);
    for (file_idx, file) in report.files.iter().enumerate() {
        let lang = detect_syntax_lang(&file.path);
        let parsed = parse_file_patch(&file.patch);
        let primary = Arc::new(precompute_diff_rows_for_mode(&parsed, lang, split_view));
        cache.insert((diff_gen, file_idx, split_view), primary);
        if compute_both {
            let secondary = Arc::new(precompute_diff_rows_for_mode(&parsed, lang, !split_view));
            cache.insert((diff_gen, file_idx, !split_view), secondary);
        }
    }
    cache
}

/// Formats queued line-level diff review comments into a single structured code review prompt.
pub(super) fn format_batched_review_prompt(comments: &[DiffReviewComment]) -> String {
    if comments.is_empty() {
        return String::new();
    }
    let mut out = String::from("Please address the following inline diff review comments:\n");
    for (idx, c) in comments.iter().enumerate() {
        let side = if c.is_old { " (removed line)" } else { "" };
        out.push_str(&format!("\n{}. @{}:{}{}", idx + 1, c.path, c.line_no, side));
        let snippet = c.line_preview.trim();
        if !snippet.is_empty() {
            let clamped: String = snippet.chars().take(90).collect();
            out.push_str(&format!(" (`{clamped}`)"));
        }
        out.push_str(&format!("\n   {}\n", c.comment.trim()));
    }
    out
}

/// Flattened virtual row rendered inside [`DiffListView`]'s `uniform_list`.
#[derive(Clone)]
pub(super) enum DiffVirtualRow {
    FileHeader {
        file_idx: usize,
        path: SharedString,
        added: usize,
        removed: usize,
        kind: super::workspace::DiffFileKind,
        expanded: bool,
    },
    FileActions {
        file_idx: usize,
        path: SharedString,
        runs_code: bool,
    },
    ComputingMode {
        file_idx: usize,
    },
    HunkSeparator {
        file_idx: usize,
        row_idx: usize,
        path: SharedString,
        hunk_index: usize,
        skipped_lines: Option<usize>,
        gap_start_new: Option<usize>,
        gap_end_new: Option<usize>,
        is_first: bool,
        context: Option<String>,
        header: String,
        is_split: bool,
    },
    ExpandedContextMore {
        file_idx: usize,
        row_idx: usize,
        path: SharedString,
        hunk_index: usize,
        gap_start_new: usize,
        first_lno: usize,
    },
    ExpandedContextLine {
        line_no: usize,
        styled: PrecomputedDiffLine,
        is_split: bool,
    },
    UnifiedLine {
        file_idx: usize,
        row_idx: usize,
        path: SharedString,
        precomputed: Arc<PrecomputedDiffMode>,
    },
    SplitPair {
        file_idx: usize,
        row_idx: usize,
        path: SharedString,
        precomputed: Arc<PrecomputedDiffMode>,
    },
    MetaLine {
        text: SharedString,
    },
    InlineComment {
        comment_id: usize,
        line_no: usize,
        is_old: bool,
        comment: SharedString,
    },
    ShowAllLines {
        file_idx: usize,
        path: SharedString,
        total_rows: usize,
        remaining: usize,
        show_all: bool,
    },
}

/// Snapshot of flattened virtual diff rows shared between `ChatWindow` and `DiffListView`.
#[derive(Default)]
pub(super) struct DiffListSnapshot {
    pub(super) rows: Vec<DiffVirtualRow>,
    pub(super) palette: Option<crate::theme::Palette>,
    pub(super) is_dark: bool,
    pub(super) ed_lbl: Option<String>,
    pub(super) diff_scope: DiffScope,
    pub(super) diff_copied_path: Option<String>,
    pub(super) diff_confirm_discard: Option<String>,
}

/// Dedicated child GPUI view hosting the virtualized `uniform_list` for Diff Review.
/// Isolates trackpad scroll repaints so scrolling a huge diff never re-renders `ChatWindow`.
pub(super) struct DiffListView {
    chat: WeakEntity<ChatWindow>,
    snapshot: Rc<RefCell<DiffListSnapshot>>,
    scroll_handle: UniformListScrollHandle,
    _chat_obs: Subscription,
}

impl DiffListView {
    pub(super) fn new(
        chat: Entity<ChatWindow>,
        snapshot: Rc<RefCell<DiffListSnapshot>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let obs = cx.observe(&chat, |_, _, cx| cx.notify());
        Self {
            chat: chat.downgrade(),
            snapshot,
            scroll_handle: UniformListScrollHandle::new(),
            _chat_obs: obs,
        }
    }

    pub(super) fn scroll_handle(&self) -> &UniformListScrollHandle {
        &self.scroll_handle
    }

    fn render_virtual_diff_row(
        &self,
        row: &DiffVirtualRow,
        chat_ent: &Entity<ChatWindow>,
        snap: &DiffListSnapshot,
        p: crate::theme::Palette,
    ) -> gpui_kit::AnyElement {
        let is_dark = snap.is_dark;
        let mono_font = crate::design::font::mono();
        let added_bg = p.good.opacity(if is_dark { 0.13 } else { 0.11 });
        let removed_bg = p.bad.opacity(if is_dark { 0.14 } else { 0.11 });
        let added_emph = p.good.opacity(if is_dark { 0.30 } else { 0.24 });
        let removed_emph = p.bad.opacity(if is_dark { 0.32 } else { 0.24 });
        let hunk_bg = p.bg.opacity(if is_dark { 0.65 } else { 0.7 });
        let allow_context_expand = !matches!(snap.diff_scope, DiffScope::Turn(_));
        let row_h = px(DIFF_ROW_HEIGHT);

        match row {
            DiffVirtualRow::FileHeader {
                file_idx,
                path,
                added,
                removed,
                kind,
                expanded,
            } => {
                let fi = *file_idx;
                let (status_icon, status_color, status_tip) = match kind {
                    super::workspace::DiffFileKind::Added => {
                        (IconName::SquarePlus, p.good, "Added file")
                    }
                    super::workspace::DiffFileKind::Deleted => {
                        (IconName::SquareMinus, p.bad, "Deleted file")
                    }
                    super::workspace::DiffFileKind::Renamed => {
                        (IconName::FilePen, p.warn, "Renamed file")
                    }
                    super::workspace::DiffFileKind::Modified => {
                        (IconName::CircleDot, p.info, "Modified file")
                    }
                };
                let path_toggle = path.to_string();
                let path_copy = path.to_string();
                let path_tip = path.clone();
                let copied = snap.diff_copied_path.as_deref() == Some(path.as_ref());
                let chat_toggle = chat_ent.clone();
                let chat_copy = chat_ent.clone();
                h_flex()
                    .id(("diff-file-row", fi))
                    .w_full()
                    .h(row_h)
                    .cursor_pointer()
                    .px_2p5()
                    .gap_1p5()
                    .items_center()
                    .bg(if *expanded { p.surface_subtle } else { p.panel })
                    .border_b_1()
                    .border_color(p.line.opacity(if *expanded { 0.7 } else { 0.45 }))
                    .hover(move |d| d.bg(p.hover))
                    .on_click(move |_, _, cx| {
                        chat_toggle.update(cx, |this, cx| {
                            if !this.diff_expanded_files.remove(&path_toggle) {
                                this.diff_expanded_files.insert(path_toggle.clone());
                            }
                            cx.notify();
                        });
                    })
                    .child(
                        Icon::new(if *expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(px(12.0))
                        .flex_shrink_0()
                        .text_color(p.muted),
                    )
                    .child(
                        div()
                            .id(("diff-file-status", fi))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .tooltip(move |w, cx| Tooltip::new(status_tip).build(w, cx))
                            .child(Icon::new(status_icon).size(px(13.0)).text_color(status_color)),
                    )
                    .child(
                        div()
                            .id(("diff-file-path", fi))
                            .flex_1()
                            .min_w_0()
                            .font_family(mono_font)
                            .text_size(px(11.5))
                            .font_weight(if *expanded {
                                gpui_kit::FontWeight::MEDIUM
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .text_color(p.text)
                            .truncate()
                            .tooltip(move |w, cx| Tooltip::new(path_tip.clone()).build(w, cx))
                            .child(path.clone()),
                    )
                    .when(*expanded, |r| {
                        r.child(
                            Button::new(("diff-copy-path", fi))
                                .xsmall()
                                .ghost()
                                .icon(if copied {
                                    IconName::Check
                                } else {
                                    IconName::Copy
                                })
                                .tooltip(if copied {
                                    "Copied path"
                                } else {
                                    "Copy file path"
                                })
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        path_copy.clone(),
                                    ));
                                    let expected = path_copy.clone();
                                    chat_copy.update(cx, |this, cx| {
                                        this.diff_copied_path = Some(expected.clone());
                                        cx.notify();
                                        cx.spawn(async move |this, cx| {
                                            cx.background_executor()
                                                .timer(Duration::from_secs(2))
                                                .await;
                                            let _ = this.update(cx, |this, cx| {
                                                if this.diff_copied_path.as_deref()
                                                    == Some(expected.as_str())
                                                {
                                                    this.diff_copied_path = None;
                                                    cx.notify();
                                                }
                                            });
                                        })
                                        .detach();
                                    });
                                }),
                        )
                    })
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1p5()
                            .items_center()
                            .font_family(mono_font)
                            .text_size(px(11.0))
                            .child(
                                div()
                                    .text_color(if *added > 0 {
                                        p.good
                                    } else {
                                        p.muted.opacity(0.6)
                                    })
                                    .child(format!("+{added}")),
                            )
                            .child(
                                div()
                                    .text_color(if *removed > 0 {
                                        p.bad
                                    } else {
                                        p.muted.opacity(0.6)
                                    })
                                    .child(format!("-{removed}")),
                            ),
                    )
                    .context_menu({
                        let chat_menu = chat_ent.clone();
                        let menu_path = path.to_string();
                        move |menu, _, cx| {
                            super::workspace::build_file_context_menu(
                                menu,
                                chat_menu.clone(),
                                menu_path.clone(),
                                cx,
                            )
                        }
                    })
                    .into_any_element()
            }
            DiffVirtualRow::FileActions {
                file_idx,
                path,
                runs_code,
            } => {
                let fi = *file_idx;
                let path_str = path.to_string();
                let is_confirming_discard =
                    snap.diff_confirm_discard.as_deref() == Some(path.as_ref());
                let can_discard = snap.diff_scope == DiffScope::WorkingTree;
                let p_ask = path_str.clone();
                let p_discard = path_str.clone();
                let p_discard_confirm = path_str.clone();
                let p_view = path_str.clone();
                let p_open = path_str.clone();
                let p_ed = path_str.clone();
                let p_finder = path_str;
                let chat_ask = chat_ent.clone();
                let chat_rev = chat_ent.clone();
                let chat_rev_yes = chat_ent.clone();
                let chat_rev_no = chat_ent.clone();
                let chat_view = chat_ent.clone();
                let chat_open = chat_ent.clone();
                let chat_ed = chat_ent.clone();
                let chat_finder = chat_ent.clone();
                let ed_lbl = snap.ed_lbl.clone();

                h_flex()
                    .w_full()
                    .h(row_h)
                    .px_2p5()
                    .gap_1()
                    .items_center()
                    .justify_between()
                    .bg(p.bg.opacity(0.55))
                    .border_b_1()
                    .border_color(p.line.opacity(0.45))
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                Button::new(("diff-file-ask", fi))
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::MessageSquareDiff)
                                    .label("Ask")
                                    .tooltip("Reference this file in the composer to ask or request changes")
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        let mention = format!("@{p_ask} ");
                                        chat_ask.update(cx, |this, cx| {
                                            let cur = this.composer.read(cx).value().to_string();
                                            let next = if cur.trim().is_empty() {
                                                mention.clone()
                                            } else if cur.ends_with(char::is_whitespace) {
                                                format!("{cur}{mention}")
                                            } else {
                                                format!("{cur} {mention}")
                                            };
                                            this.composer.update(cx, |s, cx| {
                                                s.set_value(next, window, cx);
                                                s.focus(window, cx);
                                            });
                                            cx.notify();
                                        });
                                    }),
                            )
                            .when(can_discard && !is_confirming_discard, |r| {
                                r.child(
                                    Button::new(("diff-file-revert", fi))
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::RotateCcw)
                                        .label("Revert")
                                        .tooltip("Discard uncommitted changes to this file")
                                        .on_click(move |_, _, cx| {
                                            cx.stop_propagation();
                                            chat_rev.update(cx, |this, cx| {
                                                this.diff_confirm_discard =
                                                    Some(p_discard.clone());
                                                cx.notify();
                                            });
                                        }),
                                )
                            })
                            .when(can_discard && is_confirming_discard, |r| {
                                r.child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .child(
                                            Button::new(("diff-file-revert-yes", fi))
                                                .xsmall()
                                                .danger()
                                                .label("Discard file?")
                                                .on_click(move |_, _, cx| {
                                                    cx.stop_propagation();
                                                    chat_rev_yes.update(cx, |this, cx| {
                                                        this.diff_confirm_discard = None;
                                                        this.discard_diff_drawer_file(
                                                            p_discard_confirm.clone(),
                                                            cx,
                                                        );
                                                    });
                                                }),
                                        )
                                        .child(
                                            Button::new(("diff-file-revert-no", fi))
                                                .xsmall()
                                                .ghost()
                                                .label("Cancel")
                                                .on_click(move |_, _, cx| {
                                                    cx.stop_propagation();
                                                    chat_rev_no.update(cx, |this, cx| {
                                                        this.diff_confirm_discard = None;
                                                        cx.notify();
                                                    });
                                                }),
                                        ),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .when(*runs_code, |r| {
                                r.child(
                                    Button::new(("diff-file-view", fi))
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::FileCode)
                                        .label("View")
                                        .tooltip("Open file in built-in Files viewer")
                                        .on_click(move |_, _, cx| {
                                            cx.stop_propagation();
                                            chat_view.update(cx, |this, cx| {
                                                this.open_file_in_viewer(p_view.clone(), None, cx);
                                            });
                                        }),
                                )
                            })
                            .child(
                                Button::new(("diff-file-open-btn", fi))
                                    .xsmall()
                                    .ghost()
                                    .label("Open")
                                    .tooltip("Open file in built-in dialog or default app")
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        chat_open.update(cx, |this, cx| {
                                            this.open_file_in_modal(
                                                p_open.clone(),
                                                None,
                                                window,
                                                cx,
                                            );
                                        });
                                    }),
                            )
                            .when_some(ed_lbl, |r, ed| {
                                r.child(
                                    Button::new(("diff-file-ed", fi))
                                        .xsmall()
                                        .ghost()
                                        .label(ed.clone())
                                        .tooltip(format!("Open in default code editor ({ed})"))
                                        .on_click(move |_, _, cx| {
                                            cx.stop_propagation();
                                            chat_ed.update(cx, |this, cx| {
                                                this.open_project_file(p_ed.clone(), "editor", cx);
                                            });
                                        }),
                                )
                            })
                            .child(
                                Button::new(("diff-file-finder", fi))
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::FolderOpen)
                                    .tooltip(super::workspace::REVEAL_IN_FILE_MANAGER_LABEL)
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        chat_finder.update(cx, |this, cx| {
                                            this.open_project_file(p_finder.clone(), "finder", cx);
                                        });
                                    }),
                            ),
                    )
                    .into_any_element()
            }
            DiffVirtualRow::ComputingMode { file_idx } => h_flex()
                .id(("diff-computing-mode", *file_idx))
                .w_full()
                .h(row_h)
                .px_3()
                .items_center()
                .bg(p.panel)
                .text_xs()
                .text_color(p.muted)
                .child("Preparing diff lines…")
                .into_any_element(),
            DiffVirtualRow::HunkSeparator {
                file_idx,
                row_idx,
                path,
                hunk_index,
                skipped_lines,
                gap_start_new,
                gap_end_new,
                is_first,
                context,
                header,
                is_split,
            } => {
                let fi = *file_idx;
                let ri = *row_idx;
                let hi = *hunk_index;
                let can_expand = allow_context_expand
                    && matches!((gap_start_new, gap_end_new), (Some(s), Some(e)) if e > s);
                let label = match skipped_lines {
                    Some(n) if *n > 0 => format!(
                        "{} {n} unmodified line{}",
                        if *is_first { "⌃" } else { "↕" },
                        if *n == 1 { "" } else { "s" }
                    ),
                    _ => header.clone(),
                };
                let p_exp = path.to_string();
                let p_comment = path.to_string();
                let hdr_comment = header.clone();
                let chat_exp = chat_ent.clone();
                let chat_cmt = chat_ent.clone();

                h_flex()
                    .w_full()
                    .h(row_h)
                    .px_2p5()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .bg(hunk_bg)
                    .border_t_1()
                    .border_b_1()
                    .border_color(p.line.opacity(0.45))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(mono_font)
                                    .text_size(px(10.5))
                                    .text_color(p.muted)
                                    .child(label),
                            )
                            .when_some(context.clone(), |bar, ctx| {
                                bar.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .font_family(mono_font)
                                        .text_size(px(10.5))
                                        .text_color(p.muted.opacity(0.75))
                                        .truncate()
                                        .child(ctx),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1()
                            .items_center()
                            .when(can_expand, |bar| {
                                let gs = gap_start_new.unwrap_or(1);
                                let ge = gap_end_new.unwrap_or(1);
                                bar.child(
                                    Button::new(SharedString::from(format!(
                                        "diff-hunk-expand-{fi}-{ri}"
                                    )))
                                    .xsmall()
                                    .ghost()
                                    .label("Expand")
                                    .tooltip("Expand unmodified context lines")
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        chat_exp.update(cx, |this, cx| {
                                            this.expand_diff_hunk_context(
                                                p_exp.clone(),
                                                hi,
                                                gs,
                                                ge,
                                                cx,
                                            );
                                        });
                                    }),
                                )
                            })
                            .when(!*is_split, |bar| {
                                bar.child(
                                    Button::new(SharedString::from(format!(
                                        "diff-hunk-comment-{fi}-{ri}"
                                    )))
                                    .xsmall()
                                    .ghost()
                                    .label("Comment")
                                    .tooltip("Comment on this hunk in chat")
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        let snippet = format!(
                                            "Regarding @{p_comment} (`{hdr_comment}`): "
                                        );
                                        chat_cmt.update(cx, |this, cx| {
                                            let cur =
                                                this.composer.read(cx).value().to_string();
                                            let next = if cur.trim().is_empty() {
                                                snippet.clone()
                                            } else {
                                                format!("{cur}\n{snippet}")
                                            };
                                            this.composer.update(cx, |s, cx| {
                                                s.set_value(next, window, cx);
                                                s.focus(window, cx);
                                            });
                                            cx.notify();
                                        });
                                    }),
                                )
                            }),
                    )
                    .into_any_element()
            }
            DiffVirtualRow::ExpandedContextMore {
                file_idx,
                row_idx,
                path,
                hunk_index,
                gap_start_new,
                first_lno,
                ..
            } => {
                let rem_n = first_lno.saturating_sub(*gap_start_new);
                let p_exp = path.to_string();
                let hi = *hunk_index;
                let gs = *gap_start_new;
                let fl = *first_lno;
                let chat_exp = chat_ent.clone();
                h_flex()
                    .w_full()
                    .h(row_h)
                    .px_2p5()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .bg(hunk_bg)
                    .border_t_1()
                    .border_b_1()
                    .border_color(p.line.opacity(0.45))
                    .child(
                        div()
                            .font_family(mono_font)
                            .text_size(px(10.5))
                            .text_color(p.muted)
                            .child(format!(
                                "⌃ {rem_n} earlier unmodified line{}",
                                if rem_n == 1 { "" } else { "s" }
                            )),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "diff-expand-more-{file_idx}-{row_idx}"
                        )))
                        .xsmall()
                        .ghost()
                        .label("Expand")
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            chat_exp.update(cx, |this, cx| {
                                this.expand_diff_hunk_context(p_exp.clone(), hi, gs, fl, cx);
                            });
                        }),
                    )
                    .into_any_element()
            }
            DiffVirtualRow::ExpandedContextLine {
                line_no,
                styled,
                is_split,
            } => {
                if *is_split {
                    let render_ctx_half = || {
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .items_center()
                            .bg(p.panel)
                            .child(div().w(px(2.0)).h_full().flex_shrink_0())
                            .child(
                                div()
                                    .w(px(34.0))
                                    .flex_shrink_0()
                                    .pr_1p5()
                                    .text_right()
                                    .font_family(mono_font)
                                    .text_size(px(10.0))
                                    .text_color(p.muted.opacity(0.65))
                                    .child(line_no.to_string()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .pr_1p5()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .font_family(mono_font)
                                    .text_size(px(10.5))
                                    .child(render_precomputed_diff_line(
                                        styled, added_emph, p, is_dark,
                                    )),
                            )
                    };
                    h_flex()
                        .w_full()
                        .h(row_h)
                        .min_w_0()
                        .items_stretch()
                        .child(render_ctx_half())
                        .child(div().w(px(1.0)).flex_shrink_0().bg(p.line.opacity(0.5)))
                        .child(render_ctx_half())
                        .into_any_element()
                } else {
                    h_flex()
                        .w_full()
                        .h(row_h)
                        .min_w_0()
                        .items_center()
                        .bg(p.panel)
                        .child(div().w(px(2.5)).h_full().flex_shrink_0())
                        .child(
                            div()
                                .w(px(40.0))
                                .flex_shrink_0()
                                .pr_2()
                                .text_right()
                                .font_family(mono_font)
                                .text_size(px(10.5))
                                .text_color(p.muted.opacity(0.65))
                                .child(line_no.to_string()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .pr_2p5()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .font_family(mono_font)
                                .text_size(px(11.0))
                                .child(render_precomputed_diff_line(
                                    styled, added_emph, p, is_dark,
                                )),
                        )
                        .into_any_element()
                }
            }
            DiffVirtualRow::UnifiedLine {
                file_idx,
                row_idx,
                path,
                precomputed,
            } => {
                let PrecomputedDiffMode::Unified(rows) = precomputed.as_ref() else {
                    return div().h(row_h).into_any_element();
                };
                let Some(PrecomputedUnifiedRow::Line {
                    kind,
                    old_line_no,
                    new_line_no,
                    text,
                    styled,
                }) = rows.get(*row_idx)
                else {
                    return div().h(row_h).into_any_element();
                };
                let is_old = *kind == PatchLineKind::Removed;
                let line_no = if is_old { *old_line_no } else { *new_line_no };
                let (bar_col, row_bg, gutter_col, emph) = match kind {
                    PatchLineKind::Added => (p.good, added_bg, p.good, added_emph),
                    PatchLineKind::Removed => (p.bad, removed_bg, p.bad, removed_emph),
                    PatchLineKind::Context => (
                        hsla(0.0, 0.0, 0.0, 0.0),
                        p.panel,
                        p.muted.opacity(0.72),
                        added_emph,
                    ),
                };
                let num_str = line_no.map(|n| n.to_string()).unwrap_or_default();
                let p_c = path.to_string();
                let prev_c = text.clone();
                let chat_c = chat_ent.clone();
                h_flex()
                    .w_full()
                    .h(row_h)
                    .min_w_0()
                    .items_center()
                    .bg(row_bg)
                    .child(div().w(px(2.5)).h_full().flex_shrink_0().bg(bar_col))
                    .child(
                        div()
                            .id(SharedString::from(format!("diff-u-lno-{file_idx}-{row_idx}")))
                            .w(px(40.0))
                            .flex_shrink_0()
                            .pr_2()
                            .text_right()
                            .cursor_pointer()
                            .font_family(mono_font)
                            .text_size(px(10.5))
                            .text_color(gutter_col)
                            .hover(move |d| d.text_color(p.accent))
                            .tooltip(|w, cx| {
                                Tooltip::new("Click line number to add inline review comment")
                                    .build(w, cx)
                            })
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                if let Some(n) = line_no {
                                    chat_c.update(cx, |this, cx| {
                                        this.diff_comment_draft_target =
                                            Some((p_c.clone(), n, is_old, prev_c.clone()));
                                        this.diff_comment_input
                                            .update(cx, |s, cx| s.focus(window, cx));
                                        cx.notify();
                                    });
                                }
                            })
                            .child(num_str),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .pr_2p5()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .font_family(mono_font)
                            .text_size(px(11.0))
                            .child(render_precomputed_diff_line(styled, emph, p, is_dark)),
                    )
                    .into_any_element()
            }
            DiffVirtualRow::SplitPair {
                file_idx,
                row_idx,
                path,
                precomputed,
            } => {
                let PrecomputedDiffMode::Split(rows) = precomputed.as_ref() else {
                    return div().h(row_h).into_any_element();
                };
                let Some(PrecomputedSplitRow::Pair { left, right }) = rows.get(*row_idx) else {
                    return div().h(row_h).into_any_element();
                };
                let right_lno = right.as_ref().and_then(|h| h.line_no);
                let render_half = |side: Option<&PrecomputedSplitHalf>, is_right: bool| {
                    let Some(half) = side else {
                        return h_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .bg(p.bg.opacity(0.35))
                            .child(div().child(" "));
                    };
                    let (bar_col, row_bg, gutter_col, emph) = match half.kind {
                        PatchLineKind::Added => (p.good, added_bg, p.good, added_emph),
                        PatchLineKind::Removed => (p.bad, removed_bg, p.bad, removed_emph),
                        PatchLineKind::Context => (
                            hsla(0.0, 0.0, 0.0, 0.0),
                            p.panel,
                            p.muted.opacity(0.7),
                            added_emph,
                        ),
                    };
                    let p_c = path.to_string();
                    let prev_c = half.text.clone();
                    let comment_is_old = half.kind == PatchLineKind::Removed;
                    let target_lno = if comment_is_old {
                        half.line_no
                    } else {
                        right_lno.or(half.line_no)
                    };
                    let chat_c = chat_ent.clone();
                    let gutter_id = SharedString::from(format!(
                        "diff-s-lno-{file_idx}-{row_idx}-{}",
                        usize::from(is_right)
                    ));
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .items_center()
                        .bg(row_bg)
                        .child(div().w(px(2.0)).h_full().flex_shrink_0().bg(bar_col))
                        .child(
                            div()
                                .id(gutter_id)
                                .w(px(34.0))
                                .flex_shrink_0()
                                .pr_1p5()
                                .text_right()
                                .cursor_pointer()
                                .font_family(mono_font)
                                .text_size(px(10.0))
                                .text_color(gutter_col)
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    if let Some(n) = target_lno {
                                        chat_c.update(cx, |this, cx| {
                                            this.diff_comment_draft_target = Some((
                                                p_c.clone(),
                                                n,
                                                comment_is_old,
                                                prev_c.clone(),
                                            ));
                                            this.diff_comment_input
                                                .update(cx, |s, cx| s.focus(window, cx));
                                            cx.notify();
                                        });
                                    }
                                })
                                .child(half.line_no.map(|n| n.to_string()).unwrap_or_default()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .pr_1p5()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .font_family(mono_font)
                                .text_size(px(10.5))
                                .child(render_precomputed_diff_line(
                                    &half.styled,
                                    emph,
                                    p,
                                    is_dark,
                                )),
                        )
                };
                h_flex()
                    .w_full()
                    .h(row_h)
                    .min_w_0()
                    .items_stretch()
                    .child(render_half(left.as_ref(), false))
                    .child(div().w(px(1.0)).flex_shrink_0().bg(p.line.opacity(0.5)))
                    .child(render_half(right.as_ref(), true))
                    .into_any_element()
            }
            DiffVirtualRow::MetaLine { text } => h_flex()
                .w_full()
                .h(row_h)
                .px_3()
                .items_center()
                .font_family(mono_font)
                .text_size(px(10.5))
                .text_color(p.muted)
                .truncate()
                .child(text.clone())
                .into_any_element(),
            DiffVirtualRow::InlineComment {
                comment_id,
                line_no,
                is_old,
                comment,
            } => {
                let cid = *comment_id;
                let side_prefix = if *is_old { "Old line" } else { "Line" };
                let chat_rm = chat_ent.clone();
                h_flex()
                    .w_full()
                    .h(row_h)
                    .px_3()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .bg(p.accent.opacity(0.09))
                    .border_t_1()
                    .border_b_1()
                    .border_color(p.accent.opacity(0.28))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(p.text)
                            .truncate()
                            .child(format!("{side_prefix} {line_no}: {comment}")),
                    )
                    .child(
                        Button::new(("diff-rm-comment", cid))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip("Remove comment")
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                chat_rm.update(cx, |this, cx| {
                                    this.diff_review_comments.retain(|x| x.id != cid);
                                    cx.notify();
                                });
                            }),
                    )
                    .into_any_element()
            }
            DiffVirtualRow::ShowAllLines {
                file_idx,
                path,
                total_rows,
                remaining,
                show_all,
            } => {
                let p_expand = path.to_string();
                let chat_exp = chat_ent.clone();
                h_flex()
                    .w_full()
                    .h(row_h)
                    .px_3()
                    .justify_between()
                    .items_center()
                    .bg(hunk_bg)
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(if *show_all {
                                format!("Showing all {total_rows} lines")
                            } else {
                                format!("… {remaining} more lines hidden")
                            }),
                    )
                    .child(
                        Button::new(("diff-show-all-lines", *file_idx))
                            .xsmall()
                            .ghost()
                            .label(if *show_all {
                                "Collapse to 400 lines"
                            } else {
                                "Show all lines"
                            })
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                chat_exp.update(cx, |this, cx| {
                                    if !this.diff_untruncated_files.remove(&p_expand) {
                                        this.diff_untruncated_files.insert(p_expand.clone());
                                    }
                                    cx.notify();
                                });
                            }),
                    )
                    .into_any_element()
            }
        }
    }
}

impl Render for DiffListView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let item_count = self.snapshot.borrow().rows.len();
        uniform_list(
            "diff-drawer-virtual",
            item_count,
            cx.processor(move |this, range: Range<usize>, _window, _cx| {
                let Some(chat_ent) = this.chat.upgrade() else {
                    return Vec::new();
                };
                let snap = this.snapshot.borrow();
                let Some(p) = snap.palette else {
                    return Vec::new();
                };
                range
                    .filter_map(|i| {
                        let row = snap.rows.get(i)?;
                        Some(this.render_virtual_diff_row(row, &chat_ent, &snap, p))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .size_full()
        .track_scroll(&self.scroll_handle)
    }
}

impl ChatWindow {
    /// Ensures `(self.diff_gen, file_idx, self.diff_split_view)` entries exist in
    /// `self.diff_precomputed_cache` by computing any missing mode off-thread via `spawn_blocking`.
    pub(super) fn ensure_diff_mode_precomputed(&mut self, cx: &mut Context<Self>) {
        let Some(report) = self.diff_report.clone() else {
            return;
        };
        let mine = self.diff_gen;
        let split_view = self.diff_split_view;
        let all_cached = (0..report.files.len())
            .all(|fi| self.diff_precomputed_cache.contains_key(&(mine, fi, split_view)));
        if all_cached || !self.diff_precompute_in_flight.insert((mine, split_view)) {
            return;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let built = tokio::task::spawn_blocking(move || {
                let mut map = HashMap::with_capacity(report.files.len());
                for (fi, file) in report.files.iter().enumerate() {
                    let lang = detect_syntax_lang(&file.path);
                    let parsed = parse_file_patch(&file.patch);
                    map.insert(
                        (mine, fi, split_view),
                        Arc::new(precompute_diff_rows_for_mode(&parsed, lang, split_view)),
                    );
                }
                map
            })
            .await
            .unwrap_or_default();
            let _ = tx.send(built);
        });
        cx.spawn(async move |this, cx| {
            let Ok(built) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                this.diff_precompute_in_flight.remove(&(mine, split_view));
                if this.diff_gen != mine {
                    return;
                }
                this.diff_precomputed_cache.extend(built);
                cx.notify();
            });
        })
        .detach();
    }

    /// Populates `self.diff_list_snapshot` with flattened virtual diff rows derived purely from
    /// precomputed off-thread caches (zero patch parsing, LCS, or syntax lexing during `render()`).
    pub(super) fn sync_diff_list_snapshot(
        &self,
        visible_files: &[(usize, &git::DiffFile)],
        ed_lbl: Option<String>,
        p: crate::theme::Palette,
        is_dark: bool,
    ) {
        let allow_context_expand = !matches!(self.diff_scope, DiffScope::Turn(_));
        let mut rows: Vec<DiffVirtualRow> = Vec::new();
        for &(fi, file) in visible_files {
            let expanded = self.diff_expanded_files.contains(&file.path);
            let kind = infer_diff_file_kind(&file.patch, file.added, file.removed);
            let path_ss: SharedString = file.path.clone().into();
            rows.push(DiffVirtualRow::FileHeader {
                file_idx: fi,
                path: path_ss.clone(),
                added: file.added,
                removed: file.removed,
                kind,
                expanded,
            });
            if !expanded {
                continue;
            }
            let runs_code = self
                .selected_project
                .as_deref()
                .and_then(|pid| self.cached_project_file(pid, &file.path))
                .is_some_and(|f| f.runs_code);
            rows.push(DiffVirtualRow::FileActions {
                file_idx: fi,
                path: path_ss.clone(),
                runs_code,
            });

            let Some(precomputed) = self
                .diff_precomputed_cache
                .get(&(self.diff_gen, fi, self.diff_split_view))
                .cloned()
            else {
                rows.push(DiffVirtualRow::ComputingMode { file_idx: fi });
                continue;
            };

            let file_comments: Vec<&DiffReviewComment> = self
                .diff_review_comments
                .iter()
                .filter(|c| c.path == file.path)
                .collect();
            let push_comments = |rows: &mut Vec<DiffVirtualRow>, line_no: Option<usize>, is_old: bool| {
                let Some(lno) = line_no else { return };
                for c in file_comments
                    .iter()
                    .filter(|c| c.line_no == lno && c.is_old == is_old)
                {
                    rows.push(DiffVirtualRow::InlineComment {
                        comment_id: c.id,
                        line_no: lno,
                        is_old,
                        comment: c.comment.clone().into(),
                    });
                }
            };

            let show_all_lines = self.diff_untruncated_files.contains(&file.path);
            let total_rows = match precomputed.as_ref() {
                PrecomputedDiffMode::Unified(r) => r.len(),
                PrecomputedDiffMode::Split(r) => r.len(),
            };
            let row_limit = if show_all_lines {
                total_rows
            } else {
                MAX_PATCH_LINES_PER_FILE.min(total_rows)
            };

            match precomputed.as_ref() {
                PrecomputedDiffMode::Split(split_rows) => {
                    for (ri, srow) in split_rows.iter().take(row_limit).enumerate() {
                        match srow {
                            PrecomputedSplitRow::HunkSeparator {
                                hunk_index,
                                skipped_lines,
                                gap_start_new,
                                gap_end_new,
                                is_first,
                                context,
                                header,
                            } => {
                                if let Some(ctx_lines) = self
                                    .diff_expanded_context
                                    .get(&(file.path.clone(), *hunk_index))
                                {
                                    if allow_context_expand
                                        && let Some(gs) = *gap_start_new
                                        && let Some((first_lno, _)) = ctx_lines.first()
                                        && *first_lno > gs
                                    {
                                        rows.push(DiffVirtualRow::ExpandedContextMore {
                                            file_idx: fi,
                                            row_idx: ri,
                                            path: path_ss.clone(),
                                            hunk_index: *hunk_index,
                                            gap_start_new: gs,
                                            first_lno: *first_lno,
                                        });
                                    }
                                    for (lno, styled) in ctx_lines {
                                        rows.push(DiffVirtualRow::ExpandedContextLine {
                                            line_no: *lno,
                                            styled: styled.clone(),
                                            is_split: true,
                                        });
                                    }
                                } else {
                                    rows.push(DiffVirtualRow::HunkSeparator {
                                        file_idx: fi,
                                        row_idx: ri,
                                        path: path_ss.clone(),
                                        hunk_index: *hunk_index,
                                        skipped_lines: *skipped_lines,
                                        gap_start_new: *gap_start_new,
                                        gap_end_new: *gap_end_new,
                                        is_first: *is_first,
                                        context: context.clone(),
                                        header: header.clone(),
                                        is_split: true,
                                    });
                                }
                            }
                            PrecomputedSplitRow::Pair { left, right } => {
                                let left_removed_lno = left
                                    .as_ref()
                                    .filter(|h| h.kind == PatchLineKind::Removed)
                                    .and_then(|h| h.line_no);
                                let right_lno = right.as_ref().and_then(|h| h.line_no);
                                rows.push(DiffVirtualRow::SplitPair {
                                    file_idx: fi,
                                    row_idx: ri,
                                    path: path_ss.clone(),
                                    precomputed: precomputed.clone(),
                                });
                                if left_removed_lno.is_some() {
                                    push_comments(&mut rows, left_removed_lno, true);
                                }
                                push_comments(&mut rows, right_lno, false);
                            }
                            PrecomputedSplitRow::Meta(note) => {
                                rows.push(DiffVirtualRow::MetaLine {
                                    text: note.clone().into(),
                                });
                            }
                        }
                    }
                }
                PrecomputedDiffMode::Unified(unified_rows) => {
                    for (ri, urow) in unified_rows.iter().take(row_limit).enumerate() {
                        match urow {
                            PrecomputedUnifiedRow::HunkSeparator {
                                hunk_index,
                                skipped_lines,
                                gap_start_new,
                                gap_end_new,
                                is_first,
                                context,
                                header,
                            } => {
                                if let Some(ctx_lines) = self
                                    .diff_expanded_context
                                    .get(&(file.path.clone(), *hunk_index))
                                {
                                    if allow_context_expand
                                        && let Some(gs) = *gap_start_new
                                        && let Some((first_lno, _)) = ctx_lines.first()
                                        && *first_lno > gs
                                    {
                                        rows.push(DiffVirtualRow::ExpandedContextMore {
                                            file_idx: fi,
                                            row_idx: ri,
                                            path: path_ss.clone(),
                                            hunk_index: *hunk_index,
                                            gap_start_new: gs,
                                            first_lno: *first_lno,
                                        });
                                    }
                                    for (lno, styled) in ctx_lines {
                                        rows.push(DiffVirtualRow::ExpandedContextLine {
                                            line_no: *lno,
                                            styled: styled.clone(),
                                            is_split: false,
                                        });
                                    }
                                } else {
                                    rows.push(DiffVirtualRow::HunkSeparator {
                                        file_idx: fi,
                                        row_idx: ri,
                                        path: path_ss.clone(),
                                        hunk_index: *hunk_index,
                                        skipped_lines: *skipped_lines,
                                        gap_start_new: *gap_start_new,
                                        gap_end_new: *gap_end_new,
                                        is_first: *is_first,
                                        context: context.clone(),
                                        header: header.clone(),
                                        is_split: false,
                                    });
                                }
                            }
                            PrecomputedUnifiedRow::Line {
                                kind,
                                old_line_no,
                                new_line_no,
                                ..
                            } => {
                                let is_old = *kind == PatchLineKind::Removed;
                                let line_no = if is_old { *old_line_no } else { *new_line_no };
                                rows.push(DiffVirtualRow::UnifiedLine {
                                    file_idx: fi,
                                    row_idx: ri,
                                    path: path_ss.clone(),
                                    precomputed: precomputed.clone(),
                                });
                                push_comments(&mut rows, line_no, is_old);
                            }
                            PrecomputedUnifiedRow::Meta(note) => {
                                rows.push(DiffVirtualRow::MetaLine {
                                    text: note.clone().into(),
                                });
                            }
                        }
                    }
                }
            }

            if total_rows > MAX_PATCH_LINES_PER_FILE {
                rows.push(DiffVirtualRow::ShowAllLines {
                    file_idx: fi,
                    path: path_ss,
                    total_rows,
                    remaining: total_rows - MAX_PATCH_LINES_PER_FILE,
                    show_all: show_all_lines,
                });
            }
        }

        let mut snap = self.diff_list_snapshot.borrow_mut();
        snap.rows = rows;
        snap.palette = Some(p);
        snap.is_dark = is_dark;
        snap.ed_lbl = ed_lbl;
        snap.diff_scope = self.diff_scope;
        snap.diff_copied_path = self.diff_copied_path.clone();
        snap.diff_confirm_discard = self.diff_confirm_discard.clone();
    }

    /// Expands unmodified context lines for a skipped hunk gap by asynchronously reading the
    /// workspace file's real lines (honoring project containment and `hidden_paths`) and
    /// precomputing their syntax-highlighted runs off-thread.
    pub(super) fn expand_diff_hunk_context(
        &mut self,
        path: String,
        hunk_index: usize,
        start_line: usize,
        end_line_exclusive: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(pid) = self.selected_project.clone() else {
            return;
        };
        if start_line == 0 || end_line_exclusive <= start_line {
            return;
        }
        let sid = self.active_session.clone();
        let expected_diff_gen = self.diff_gen;
        let pid_check = pid.clone();
        let sid_check = sid.clone();
        let app = self.backend.app.clone();
        let path_bg = path.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let preview =
                    files::read_project_file_for_chat(&app, &pid, sid.as_deref(), &path_bg)
                        .map_err(|e| format!("{e:#}"))?;
                if preview.is_binary {
                    return Ok(Vec::new());
                }
                let lang = detect_syntax_lang(&path_bg);
                let all_lines: Vec<&str> = preview.content.lines().collect();
                let lo = start_line.saturating_sub(1);
                let hi = end_line_exclusive.saturating_sub(1).min(all_lines.len());
                if lo >= hi {
                    return Ok(Vec::new());
                }
                // Cap expansion to 80 lines per click so giant gaps stay snappy and incrementally expandable.
                let slice_start = hi.saturating_sub(80).max(lo);
                let extracted: Vec<(usize, PrecomputedDiffLine)> = all_lines[slice_start..hi]
                    .iter()
                    .enumerate()
                    .map(|(off, line)| {
                        (
                            slice_start + off + 1,
                            precompute_diff_line(line, None, lang),
                        )
                    })
                    .collect();
                Ok(extracted)
            })
            .await
            .map_err(|e| format!("{e}"))
            .and_then(|r| r);
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(extracted)) = rx.await else { return };
            if extracted.is_empty() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if this.diff_gen != expected_diff_gen
                    || this.selected_project.as_deref() != Some(pid_check.as_str())
                    || this.active_session != sid_check
                {
                    return;
                }
                let entry = this
                    .diff_expanded_context
                    .entry((path, hunk_index))
                    .or_default();
                let existing: std::collections::HashSet<usize> =
                    entry.iter().map(|(lno, _)| *lno).collect();
                let mut merged: Vec<(usize, PrecomputedDiffLine)> = extracted
                    .into_iter()
                    .filter(|(lno, _)| !existing.contains(lno))
                    .collect();
                merged.append(entry);
                merged.sort_by_key(|(lno, _)| *lno);
                *entry = merged;
                cx.notify();
            });
        })
        .detach();
    }

    /// Commits the active inline diff comment input into `self.diff_review_comments`.
    pub(super) fn commit_diff_line_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((path, line_no, is_old, line_preview)) = self.diff_comment_draft_target.take()
        else {
            return;
        };
        let body = self.diff_comment_input.read(cx).value().trim().to_string();
        self.diff_comment_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        if body.is_empty() {
            cx.notify();
            return;
        }
        self.diff_comment_next_id = self.diff_comment_next_id.wrapping_add(1);
        self.diff_review_comments.push(DiffReviewComment {
            id: self.diff_comment_next_id,
            path,
            line_no,
            is_old,
            line_preview,
            comment: body,
        });
        cx.notify();
    }

    /// Inserts all queued diff review comments into the composer as a structured review prompt.
    pub(super) fn submit_batched_diff_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.diff_review_comments.is_empty() {
            return;
        }
        let prompt = format_batched_review_prompt(&self.diff_review_comments);
        let count = self.diff_review_comments.len();
        self.diff_review_comments.clear();
        self.diff_comment_draft_target = None;
        let existing = self.composer.read(cx).value().to_string();
        let combined = if existing.trim().is_empty() {
            prompt
        } else {
            format!("{existing}\n\n{prompt}")
        };
        self.composer.update(cx, |s, cx| {
            s.set_value(combined, window, cx);
            s.focus(window, cx);
        });
        self.show_toast(
            format!(
                "Loaded {count} inline review comment{} into composer — press Enter to send.",
                if count == 1 { "" } else { "s" }
            ),
            None,
            cx,
        );
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intraline_diff_highlights_only_changed_tokens() {
        let (old_s, new_s) = compute_intraline_diff(
            "let timeout = Duration::from_secs(10);",
            "let timeout = Duration::from_secs(30);",
        );
        assert!(old_s.iter().any(|(t, c)| t == "10" && *c));
        assert!(old_s.iter().any(|(t, c)| t.contains("Duration") && !*c));
        assert!(new_s.iter().any(|(t, c)| t == "30" && *c));
        assert!(new_s.iter().any(|(t, c)| t.contains("Duration") && !*c));
    }

    #[test]
    fn precompute_diff_line_builds_valid_syntax_and_intraline_byte_ranges() {
        let old = "let timeout = Duration::from_secs(10);";
        let new = "let timeout = Duration::from_secs(30);";
        let (_, new_intra) = compute_intraline_diff(old, new);
        let pre = precompute_diff_line(new, Some(&new_intra), SyntaxLang::Rust);
        assert_eq!(pre.text.as_ref(), new);
        assert!(!pre.spans.is_empty());
        for sp in &pre.spans {
            assert!(sp.range.start < sp.range.end);
            assert!(sp.range.end <= new.len());
            assert!(new.is_char_boundary(sp.range.start));
            assert!(new.is_char_boundary(sp.range.end));
        }
        assert!(pre.spans.iter().any(|sp| &new[sp.range.clone()] == "let" && sp.kind == SyntaxKind::Keyword && !sp.changed));
        assert!(pre.spans.iter().any(|sp| &new[sp.range.clone()] == "30" && sp.kind == SyntaxKind::Number && sp.changed));
    }

    #[test]
    fn precompute_report_cache_populates_unified_and_split_modes() {
        let report = DiffReport {
            files: vec![git::DiffFile {
                path: "src/lib.rs".into(),
                added: 1,
                removed: 1,
                patch: "@@ -1,2 +1,2 @@\n fn a() {}\n-let x = 1;\n+let x = 2;\n".into(),
            }],
            total_added: 1,
            total_removed: 1,
        };
        let cache = precompute_report_cache(7, &report, false);
        assert!(matches!(
            cache.get(&(7, 0, false)).map(Arc::as_ref),
            Some(PrecomputedDiffMode::Unified(rows)) if rows.len() == 3
        ));
        assert!(matches!(
            cache.get(&(7, 0, true)).map(Arc::as_ref),
            Some(PrecomputedDiffMode::Split(rows)) if rows.len() == 2
        ));
    }

    #[test]
    fn split_diff_pairs_consecutive_removed_and_added_lines() {
        let rows = vec![
            ParsedDiffRow::Line {
                kind: PatchLineKind::Context,
                old_line_no: Some(1),
                new_line_no: Some(1),
                text: "ctx".into(),
            },
            ParsedDiffRow::Line {
                kind: PatchLineKind::Removed,
                old_line_no: Some(2),
                new_line_no: None,
                text: "old_a".into(),
            },
            ParsedDiffRow::Line {
                kind: PatchLineKind::Removed,
                old_line_no: Some(3),
                new_line_no: None,
                text: "old_b".into(),
            },
            ParsedDiffRow::Line {
                kind: PatchLineKind::Added,
                old_line_no: None,
                new_line_no: Some(2),
                text: "new_a".into(),
            },
        ];
        let split = build_split_diff_rows(&rows);
        assert_eq!(split.len(), 3);
        match &split[1] {
            SplitDiffRow::Pair { left, right } => {
                assert_eq!(left.as_ref().map(|x| x.2.as_str()), Some("old_a"));
                assert_eq!(right.as_ref().map(|x| x.2.as_str()), Some("new_a"));
            }
            _ => panic!("expected paired row"),
        }
        match &split[2] {
            SplitDiffRow::Pair { left, right } => {
                assert_eq!(left.as_ref().map(|x| x.2.as_str()), Some("old_b"));
                assert!(right.is_none());
            }
            _ => panic!("expected unbalanced removed row"),
        }
    }

    #[test]
    fn formats_batched_inline_review_comments_cleanly() {
        let prompt = format_batched_review_prompt(&[
            DiffReviewComment {
                id: 1,
                path: "src/main.rs".into(),
                line_no: 42,
                is_old: false,
                line_preview: "let x = unwrap();".into(),
                comment: "Handle this error instead of panicking.".into(),
            },
            DiffReviewComment {
                id: 2,
                path: "src/lib.rs".into(),
                line_no: 12,
                is_old: false,
                line_preview: "".into(),
                comment: "Add a doc comment.".into(),
            },
        ]);
        assert!(prompt.contains("1. @src/main.rs:42 (`let x = unwrap();`)"));
        assert!(prompt.contains("Handle this error instead of panicking."));
        assert!(prompt.contains("2. @src/lib.rs:12"));
        assert!(prompt.contains("Add a doc comment."));
    }
}
