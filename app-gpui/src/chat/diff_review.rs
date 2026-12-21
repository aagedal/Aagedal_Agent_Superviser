//! Advanced diff review helpers: intraline word-level diffing, side-by-side split pairing,
//! syntax-highlighted diff line rendering, expandable context gaps, and batched line-level
//! review comment formatting.

use super::file_viewer::{SyntaxLang, highlight_code_line, syntax_color};
use super::workspace::{ParsedDiffRow, PatchLineKind};
use super::*;

/// A queued line-level review comment attached to a specific file & line in the Diff Review tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DiffReviewComment {
    pub(super) id: usize,
    pub(super) path: String,
    pub(super) line_no: usize,
    pub(super) line_preview: String,
    pub(super) comment: String,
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
    // Guard against quadratic blowup on minified single-line bundles.
    if a.len().saturating_mul(b.len()) > 20_000 {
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
                line_no,
                text,
            } => {
                out.push(SplitDiffRow::Pair {
                    left: Some((*line_no, PatchLineKind::Context, text.clone())),
                    right: Some((*line_no, PatchLineKind::Context, text.clone())),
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
                            line_no,
                            text,
                        } => {
                            removed.push((*line_no, PatchLineKind::Removed, text.clone()));
                            i += 1;
                        }
                        ParsedDiffRow::Line {
                            kind: PatchLineKind::Added,
                            line_no,
                            text,
                        } => {
                            added.push((*line_no, PatchLineKind::Added, text.clone()));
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

/// Renders a single diff line with syntax highlighting and optional intraline emphasis pills.
pub(super) fn render_highlighted_diff_line(
    text: &str,
    intraline: Option<&[(String, bool)]>,
    lang: SyntaxLang,
    emph_bg: Hsla,
    p: crate::theme::Palette,
    is_dark: bool,
) -> Div {
    if text.is_empty() {
        return div().child(" ");
    }
    let mut row = h_flex().min_w_0().items_baseline().flex_wrap();
    match intraline {
        Some(spans) => {
            for (seg, changed) in spans {
                let tokens = highlight_code_line(seg, lang);
                if *changed {
                    let mut pill = h_flex()
                        .items_baseline()
                        .rounded(px(2.5))
                        .bg(emph_bg);
                    for (tok, kind) in tokens {
                        pill = pill.child(div().text_color(syntax_color(kind, p, is_dark)).child(tok));
                    }
                    row = row.child(pill);
                } else {
                    for (tok, kind) in tokens {
                        row = row.child(div().text_color(syntax_color(kind, p, is_dark)).child(tok));
                    }
                }
            }
        }
        None => {
            for (tok, kind) in highlight_code_line(text, lang) {
                row = row.child(div().text_color(syntax_color(kind, p, is_dark)).child(tok));
            }
        }
    }
    row
}

/// Formats queued line-level diff review comments into a single structured code review prompt.
pub(super) fn format_batched_review_prompt(comments: &[DiffReviewComment]) -> String {
    if comments.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "Please address the following inline diff review comments:\n",
    );
    for (idx, c) in comments.iter().enumerate() {
        out.push_str(&format!("\n{}. @{}:{}", idx + 1, c.path, c.line_no));
        let snippet = c.line_preview.trim();
        if !snippet.is_empty() {
            let clamped: String = snippet.chars().take(90).collect();
            out.push_str(&format!(" (`{clamped}`)"));
        }
        out.push_str(&format!("\n   {}\n", c.comment.trim()));
    }
    out
}

impl ChatWindow {
    /// Expands unmodified context lines for a skipped hunk gap by asynchronously reading the
    /// workspace file's real lines (honoring project containment and `hidden_paths`).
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
        let app = self.backend.app.clone();
        let path_bg = path.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                files::read_project_file_for_chat(&app, &pid, sid.as_deref(), &path_bg)
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .map_err(|e| format!("{e}"))
            .and_then(|r| r);
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(preview)) = rx.await else { return };
            if preview.is_binary {
                return;
            }
            let all_lines: Vec<String> = preview.content.lines().map(str::to_string).collect();
            let lo = start_line.saturating_sub(1);
            let hi = end_line_exclusive.saturating_sub(1).min(all_lines.len());
            if lo >= hi {
                return;
            }
            // Cap expansion to 80 lines per gap so giant gaps stay snappy.
            let slice_start = hi.saturating_sub(80).max(lo);
            let extracted: Vec<(usize, String)> = all_lines[slice_start..hi]
                .iter()
                .enumerate()
                .map(|(off, line)| (slice_start + off + 1, line.clone()))
                .collect();
            let _ = this.update(cx, |this, cx| {
                this.diff_expanded_context
                    .insert((path, hunk_index), extracted);
                cx.notify();
            });
        })
        .detach();
    }

    /// Commits the active inline diff comment input into `self.diff_review_comments`.
    pub(super) fn commit_diff_line_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((path, line_no, line_preview)) = self.diff_comment_draft_target.take() else {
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
        self.composer.update(cx, |s, cx| {
            s.set_value(prompt, window, cx);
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
    fn split_diff_pairs_consecutive_removed_and_added_lines() {
        let rows = vec![
            ParsedDiffRow::Line {
                kind: PatchLineKind::Context,
                line_no: Some(1),
                text: "ctx".into(),
            },
            ParsedDiffRow::Line {
                kind: PatchLineKind::Removed,
                line_no: Some(2),
                text: "old_a".into(),
            },
            ParsedDiffRow::Line {
                kind: PatchLineKind::Removed,
                line_no: Some(3),
                text: "old_b".into(),
            },
            ParsedDiffRow::Line {
                kind: PatchLineKind::Added,
                line_no: Some(2),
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
                line_preview: "let x = unwrap();".into(),
                comment: "Handle this error instead of panicking.".into(),
            },
            DiffReviewComment {
                id: 2,
                path: "src/lib.rs".into(),
                line_no: 12,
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
