//! Whole-turn folding (`Worked · N steps` / `Cut off by a steer`), tool-call visibility modes
//! (`Show all` / `Hide successful` / `Hide all` / `Zen`), long-thread turn windowing, and
//! auto-folding for tall user prompts.

use super::*;

/// Default number of most-recent user turns mounted eagerly in the GPUI transcript.
/// Older turns stay collapsed behind a one-click `"Show earlier N turns"` bar (and auto-reveal
/// on Minimap or Transcript Find jumps) so opening 100–200+ turn threads stays fast.
pub(super) const DEFAULT_VISIBLE_TURNS: usize = 24;

/// Computes `(start_block_idx, hidden_turn_count)` for trailing turn windowing.
/// Returns `(0, 0)` when `visible_turns` is `None` or the thread has `<= limit` user turns.
pub(super) fn compute_visible_window_start(
    blocks: &[ChatBlock],
    visible_turns: Option<usize>,
) -> (usize, usize) {
    let Some(limit) = visible_turns else {
        return (0, 0);
    };
    if limit == 0 || blocks.is_empty() {
        return (0, 0);
    }
    let user_positions: Vec<usize> = blocks
        .iter()
        .enumerate()
        .filter_map(|(i, b)| matches!(b, ChatBlock::User { .. }).then_some(i))
        .collect();
    if user_positions.len() <= limit {
        return (0, 0);
    }
    let hidden = user_positions.len() - limit;
    (user_positions[hidden], hidden)
}

/// Returns the updated `visible_turn_window` needed to ensure `block_idx` is mounted
/// (with a small leading buffer of 4 turns, or `None` when reaching the start of the thread).
pub(super) fn window_for_block_idx(
    blocks: &[ChatBlock],
    current_window: Option<usize>,
    block_idx: usize,
) -> Option<usize> {
    let (start_idx, _) = compute_visible_window_start(blocks, current_window);
    if block_idx >= start_idx {
        return current_window;
    }
    let user_positions: Vec<usize> = blocks
        .iter()
        .enumerate()
        .filter_map(|(i, b)| matches!(b, ChatBlock::User { .. }).then_some(i))
        .collect();
    let total_turns = user_positions.len();
    let target_turn = user_positions
        .iter()
        .rposition(|&pos| pos <= block_idx)
        .unwrap_or(0);
    let desired_start_turn = target_turn.saturating_sub(4);
    if desired_start_turn == 0 {
        None
    } else {
        Some(total_turns - desired_start_turn)
    }
}

/// Structural fingerprint of `blocks` that intentionally ignores streaming text length/content
/// once an assistant block is non-empty, so `derive_turn_folds` and `compute_turn_edit_summaries`
/// stay cached across every 33ms streaming repaint.
pub(super) fn blocks_structure_fingerprint(blocks: &[ChatBlock]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    blocks.len().hash(&mut h);
    for b in blocks {
        std::mem::discriminant(b).hash(&mut h);
        match b {
            ChatBlock::User { steered, .. } => {
                steered.hash(&mut h);
            }
            ChatBlock::Assistant {
                id,
                text,
                guard_notes,
                ..
            } => {
                id.hash(&mut h);
                (!text.trim().is_empty()).hash(&mut h);
                (!guard_notes.is_empty()).hash(&mut h);
            }
            ChatBlock::Thinking { id, .. } => {
                id.hash(&mut h);
            }
            ChatBlock::ToolCall(tc) => {
                tc.id.hash(&mut h);
                tc.kind.hash(&mut h);
                tc.status.hash(&mut h);
                tc.approval.is_some().hash(&mut h);
                tc.subject.hash(&mut h);
                tc.diff.len().hash(&mut h);
            }
            ChatBlock::Compaction { id, .. } | ChatBlock::SessionDivider { id, .. } => {
                id.hash(&mut h);
            }
            ChatBlock::StatusNote { is_error, .. } => {
                is_error.hash(&mut h);
            }
        }
    }
    h.finish()
}

/// Controls how much intermediate tool and narration activity is shown in the chat timeline.
/// Approvals, guard blocks, and errors are always shown regardless of mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ToolCallVisibility {
    #[default]
    ShowAll,
    HideSuccessful,
    HideAll,
    Zen,
}

impl ToolCallVisibility {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::ShowAll => "Show all",
            Self::HideSuccessful => "Hide successful",
            Self::HideAll => "Hide all",
            Self::Zen => "Zen",
        }
    }

    pub(super) fn next(self) -> Self {
        match self {
            Self::ShowAll => Self::HideSuccessful,
            Self::HideSuccessful => Self::HideAll,
            Self::HideAll => Self::Zen,
            Self::Zen => Self::ShowAll,
        }
    }

    pub(super) fn description(self) -> &'static str {
        match self {
            Self::ShowAll => "Shows all tool calls and folded multi-step turn summaries",
            Self::HideSuccessful => "Keeps running, failed, or approval-needing calls; hides successful ones",
            Self::HideAll => "Hides tool calls except approvals, guard notes, and errors",
            Self::Zen => "Shows only your prompts and final replies (hides tools and intermediate notes)",
        }
    }
}

/// A foldable intermediate span within a completed turn (`start..end` in `ChatWindow::blocks`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TurnFoldSpan {
    /// Index of the owning `ChatBlock::User` (stable key for `expanded_turn_folds`).
    pub(super) turn_key: usize,
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) tool_count: usize,
    pub(super) note_count: usize,
    pub(super) cut_off_by_steer: bool,
}

impl TurnFoldSpan {
    pub(super) fn label(&self) -> String {
        let mut parts = Vec::new();
        if self.tool_count > 0 {
            parts.push(format!(
                "{} tool{}",
                self.tool_count,
                if self.tool_count == 1 { "" } else { "s" }
            ));
        }
        if self.note_count > 0 {
            parts.push(format!(
                "{} update{}",
                self.note_count,
                if self.note_count == 1 { "" } else { "s" }
            ));
        }
        let detail = if parts.is_empty() {
            format!("{} step{}", self.end - self.start, if self.end - self.start == 1 { "" } else { "s" })
        } else {
            parts.join(", ")
        };
        if self.cut_off_by_steer {
            format!("Cut off by a steer · {detail}")
        } else {
            format!("Worked · {detail}")
        }
    }
}

/// Estimates visual line count of a user prompt inside the `580px` bubble and returns
/// `Some(estimated_lines)` when the prompt is at least 2× the folded height (~8 lines),
/// matching T3 Code's `useTallEnoughToFold` rule so expanding always reveals substantial text.
pub(super) fn user_prompt_fold_lines(text: &str) -> Option<usize> {
    const APPROX_COLS: usize = 70;
    const MIN_LINES_TO_FOLD: usize = 16;
    if text.len() < 420 && !text.contains('\n') {
        return None;
    }
    let lines: usize = text
        .split('\n')
        .map(|l| l.chars().count().div_ceil(APPROX_COLS).max(1))
        .sum();
    (lines >= MIN_LINES_TO_FOLD).then_some(lines)
}

/// Returns `true` when a work block should remain visible under `visibility`.
pub(super) fn work_block_visible(block: &ChatBlock, visibility: ToolCallVisibility) -> bool {
    match visibility {
        ToolCallVisibility::ShowAll => true,
        ToolCallVisibility::HideSuccessful => match block {
            ChatBlock::ToolCall(tc) => {
                tc.approval.is_some()
                    || matches!(
                        tc.status.as_str(),
                        "running…"
                            | "waiting for you"
                            | "failed"
                            | "declined"
                            | "blocked"
                            | "blocked by guard"
                    )
            }
            ChatBlock::Thinking { .. } => true,
            _ => true,
        },
        ToolCallVisibility::HideAll | ToolCallVisibility::Zen => match block {
            ChatBlock::ToolCall(tc) => {
                tc.approval.is_some()
                    || matches!(
                        tc.status.as_str(),
                        "waiting for you"
                            | "failed"
                            | "declined"
                            | "blocked"
                            | "blocked by guard"
                    )
            }
            ChatBlock::Thinking { .. } => false,
            _ => true,
        },
    }
}

/// Longest assistant or status update (in characters) that counts as a short progress update,
/// such as a background or sub-agent "still running" note.
pub(super) const SHORT_UPDATE_CHARS: usize = 280;

/// Computes whole-turn fold spans across `blocks` for completed multi-step turns (turns with
/// intermediate assistant updates interleaved with tools, multiple separate work groups,
/// superseded steered attempts, any intermediate work in `Zen` mode, or only short progress
/// updates — background and sub-agent notes — that the turn's final reply replaced).
pub(super) fn derive_turn_folds(
    blocks: &[ChatBlock],
    is_busy: bool,
    visibility: ToolCallVisibility,
) -> Vec<TurnFoldSpan> {
    let user_positions: Vec<usize> = blocks
        .iter()
        .enumerate()
        .filter_map(|(i, b)| matches!(b, ChatBlock::User { .. }).then_some(i))
        .collect();

    let mut folds = Vec::new();
    for (ti, &user_idx) in user_positions.iter().enumerate() {
        let next_user = user_positions.get(ti + 1).copied();
        let raw_turn_end = next_user.unwrap_or(blocks.len());
        // Never span a turn fold across a `/clear` SessionDivider.
        let divider_pos = (user_idx + 1..raw_turn_end)
            .find(|&i| matches!(blocks[i], ChatBlock::SessionDivider { .. }));
        let turn_end = divider_pos.unwrap_or(raw_turn_end);
        let is_last_turn = next_user.is_none() && divider_pos.is_none();
        if is_last_turn && is_busy {
            // Never fold the currently active streaming turn.
            continue;
        }
        let cut_off_by_steer = divider_pos.is_none()
            && next_user.is_some_and(|ni| {
                matches!(blocks.get(ni), Some(ChatBlock::User { steered: true, .. }))
            });

        let body_start = user_idx + 1;
        if body_start >= turn_end {
            continue;
        }

        // Find the turn's final non-empty Assistant reply (if not cut off by a steer).
        let final_assistant = if cut_off_by_steer {
            None
        } else {
            (body_start..turn_end).rev().find(|&i| {
                matches!(
                    &blocks[i],
                    ChatBlock::Assistant { text, guard_notes, .. }
                        if !text.trim().is_empty() || !guard_notes.is_empty()
                )
            })
        };

        let fold_end = final_assistant.unwrap_or(turn_end);
        if fold_end <= body_start {
            continue;
        }
        let span = &blocks[body_start..fold_end];

        // Never fold away pending approvals, failed/declined/blocked/running tool calls, dividers,
        // compaction cards, or error status notes.
        let has_pinned_block = span.iter().any(|b| match b {
            ChatBlock::ToolCall(tc) => {
                tc.approval.is_some()
                    || matches!(
                        tc.status.as_str(),
                        "running…"
                            | "waiting for you"
                            | "failed"
                            | "declined"
                            | "blocked"
                            | "blocked by guard"
                    )
            }
            ChatBlock::Compaction { .. } | ChatBlock::SessionDivider { .. } => true,
            ChatBlock::StatusNote { is_error: true, .. } => true,
            ChatBlock::Assistant { guard_notes, .. } if !guard_notes.is_empty() => true,
            _ => false,
        });
        if has_pinned_block {
            continue;
        }

        let mut tool_count = 0usize;
        let mut note_count = 0usize;
        let mut status_count = 0usize;
        let mut work_groups = 0usize;
        let mut prev_was_work = false;
        // Whether the span holds only short updates (no work, no long notes).
        let mut only_short_updates = true;
        for b in span {
            let is_work = is_work_block(b);
            if is_work && !prev_was_work {
                work_groups += 1;
            }
            prev_was_work = is_work;
            match b {
                ChatBlock::ToolCall(_) => {
                    tool_count += 1;
                    only_short_updates = false;
                }
                ChatBlock::Assistant { text, .. } if !text.trim().is_empty() => {
                    note_count += 1;
                    only_short_updates &= text.trim().chars().count() <= SHORT_UPDATE_CHARS;
                }
                ChatBlock::Assistant { .. } => {}
                ChatBlock::StatusNote { text, .. } => {
                    status_count += 1;
                    only_short_updates &= text.trim().chars().count() <= SHORT_UPDATE_CHARS;
                }
                _ => only_short_updates = false,
            }
        }
        // Short progress updates (e.g. "the sub-agent is still running") that a newer reply in
        // the same turn replaced: fold them behind "Worked · N updates".
        let stale_updates =
            only_short_updates && final_assistant.is_some() && note_count + status_count > 0;
        if stale_updates {
            note_count += status_count;
        }

        let should_fold = cut_off_by_steer
            || stale_updates
            || (visibility == ToolCallVisibility::Zen && (tool_count > 0 || note_count > 0))
            || (note_count > 0 && tool_count > 0)
            || work_groups >= 2;

        if should_fold {
            folds.push(TurnFoldSpan {
                turn_key: user_idx,
                start: body_start,
                end: fold_end,
                tool_count,
                note_count,
                cut_off_by_steer,
            });
        }
    }
    folds
}

impl ChatWindow {
    pub(super) fn cycle_tool_visibility(&mut self, cx: &mut Context<Self>) {
        self.tool_visibility = self.tool_visibility.next();
        self.block_content_tops.borrow_mut().clear();
        self.show_toast(
            format!("Tool calls in chat: {}", self.tool_visibility.label()),
            None,
            cx,
        );
        cx.notify();
    }

    pub(super) fn render_turn_fold_row(
        &self,
        fold: &TurnFoldSpan,
        expanded: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let turn_key = fold.turn_key;
        let label = fold.label();
        let steered = fold.cut_off_by_steer;

        h_flex()
            .id(("turn-fold-row", turn_key))
            .w_full()
            .cursor_pointer()
            .px_2()
            .py_1()
            .gap_2()
            .items_center()
            .rounded(crate::design::radius::SM)
            .border_b_1()
            .border_color(p.line.opacity(0.45))
            .hover(move |d| d.bg(p.hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.expanded_turn_folds.remove(&turn_key) {
                    this.expanded_turn_folds.insert(turn_key);
                }
                this.block_content_tops.borrow_mut().clear();
                cx.notify();
            }))
            .child(
                Icon::new(if expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size(px(12.0))
                .flex_shrink_0()
                .text_color(p.muted.opacity(0.8)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .font_weight(if expanded {
                        gpui_kit::FontWeight::MEDIUM
                    } else {
                        gpui_kit::FontWeight::NORMAL
                    })
                    .text_color(if steered {
                        p.warn
                    } else if expanded {
                        p.text.opacity(0.88)
                    } else {
                        p.muted
                    })
                    .truncate()
                    .child(label),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str, steered: bool) -> ChatBlock {
        ChatBlock::User {
            key: None,
            text: text.to_string(),
            images: Vec::new(),
            msg_index: None,
            steered,
        }
    }

    fn assistant(id: usize, text: &str) -> ChatBlock {
        ChatBlock::Assistant {
            id,
            key: format!("a-{id}"),
            raw_text: text.to_string(),
            text: text.to_string(),
            guard_notes: Vec::new(),
            msg_index: None,
        }
    }

    fn tool(id: usize, status: &str) -> ChatBlock {
        ChatBlock::ToolCall(Box::new(ToolCallBlock {
            id,
            call_id: format!("c-{id}"),
            kind: "read".into(),
            verb: "Read".into(),
            subject: "src/main.rs".into(),
            status: status.into(),
            open: false,
            diff: Vec::new(),
            output: None,
            approval: None,
            raw: Value::Null,
        }))
    }

    #[test]
    fn folds_completed_multi_step_turn_and_keeps_final_reply() {
        let blocks = vec![
            user("Fix the bug", false),
            tool(1, "done"),
            assistant(2, "Let me check tests next."),
            tool(3, "done"),
            assistant(4, "Fixed and verified."),
        ];
        let folds = derive_turn_folds(&blocks, false, ToolCallVisibility::ShowAll);
        assert_eq!(folds.len(), 1);
        assert_eq!(folds[0].turn_key, 0);
        assert_eq!(folds[0].start, 1);
        assert_eq!(folds[0].end, 4);
        assert_eq!(folds[0].tool_count, 2);
        assert_eq!(folds[0].note_count, 1);
        assert!(!folds[0].cut_off_by_steer);
        assert_eq!(folds[0].label(), "Worked · 2 tools, 1 update");
    }

    #[test]
    fn folds_steered_attempt_with_cut_off_label() {
        let blocks = vec![
            user("First ask", false),
            tool(1, "done"),
            assistant(2, "Starting work..."),
            user("Actually change direction", true),
            assistant(3, "Done with new direction."),
        ];
        let folds = derive_turn_folds(&blocks, false, ToolCallVisibility::ShowAll);
        assert_eq!(folds.len(), 1);
        assert!(folds[0].cut_off_by_steer);
        assert_eq!(folds[0].start, 1);
        assert_eq!(folds[0].end, 3);
        assert!(folds[0].label().starts_with("Cut off by a steer"));
    }

    #[test]
    fn folds_short_updates_a_newer_reply_replaced() {
        let note = |text: &str| ChatBlock::StatusNote {
            text: text.into(),
            is_error: false,
        };
        let blocks = vec![
            user("Run the suite in the background", false),
            assistant(1, "Started the test suite in a background sub-agent."),
            note("Sub-agent still running (2m)"),
            assistant(2, "Still waiting on the sub-agent…"),
            assistant(3, "All 412 tests passed."),
        ];
        let folds = derive_turn_folds(&blocks, false, ToolCallVisibility::ShowAll);
        assert_eq!(folds.len(), 1);
        assert_eq!((folds[0].start, folds[0].end), (1, 4));
        assert_eq!(folds[0].label(), "Worked · 3 updates");

        // A long intermediate message is real content, not a progress note: keep it.
        let long = "x".repeat(SHORT_UPDATE_CHARS + 1);
        let blocks = vec![
            user("Explain", false),
            assistant(1, &long),
            assistant(2, "Done."),
        ];
        assert!(derive_turn_folds(&blocks, false, ToolCallVisibility::ShowAll).is_empty());

        // Nothing replaced them yet while the turn is live.
        let blocks = vec![
            user("Run it", false),
            assistant(1, "Started."),
            assistant(2, "Still running…"),
        ];
        assert!(derive_turn_folds(&blocks, true, ToolCallVisibility::ShowAll).is_empty());

        // Error notes stay pinned.
        let blocks = vec![
            user("Run it", false),
            ChatBlock::StatusNote {
                text: "Sub-agent failed".into(),
                is_error: true,
            },
            assistant(2, "It failed; here's why."),
        ];
        assert!(derive_turn_folds(&blocks, false, ToolCallVisibility::ShowAll).is_empty());
    }

    #[test]
    fn never_folds_live_busy_last_turn() {
        let blocks = vec![
            user("Working", false),
            tool(1, "done"),
            assistant(2, "Checking..."),
            tool(3, "running…"),
        ];
        let folds = derive_turn_folds(&blocks, true, ToolCallVisibility::ShowAll);
        assert!(folds.is_empty());
    }

    #[test]
    fn user_prompt_folding_requires_substantial_height() {
        assert_eq!(user_prompt_fold_lines("Short prompt"), None);
        let tall = (0..18).map(|i| format!("Line {i}")).collect::<Vec<_>>().join("\n");
        assert_eq!(user_prompt_fold_lines(&tall), Some(18));
    }

    #[test]
    fn visibility_modes_differentiate_hide_successful_from_hide_all_and_zen() {
        let done_tool = tool(1, "done");
        let running_tool = tool(2, "running…");
        let failed_tool = tool(3, "failed");
        let declined_tool = tool(4, "declined");
        let waiting_tool = tool(5, "waiting for you");
        let thinking = ChatBlock::Thinking {
            id: 6,
            key: "t6".into(),
            text: "Considering options".into(),
            open: false,
        };

        // HideSuccessful hides only completed successful tools; keeps running, errors, approvals, and thinking.
        assert!(!work_block_visible(&done_tool, ToolCallVisibility::HideSuccessful));
        assert!(work_block_visible(&running_tool, ToolCallVisibility::HideSuccessful));
        assert!(work_block_visible(&failed_tool, ToolCallVisibility::HideSuccessful));
        assert!(work_block_visible(&declined_tool, ToolCallVisibility::HideSuccessful));
        assert!(work_block_visible(&waiting_tool, ToolCallVisibility::HideSuccessful));
        assert!(work_block_visible(&thinking, ToolCallVisibility::HideSuccessful));

        // HideAll and Zen hide completed tools, running non-approval tools, and thinking; keep errors & approvals.
        for mode in [ToolCallVisibility::HideAll, ToolCallVisibility::Zen] {
            assert!(!work_block_visible(&done_tool, mode));
            assert!(!work_block_visible(&running_tool, mode));
            assert!(!work_block_visible(&thinking, mode));
            assert!(work_block_visible(&failed_tool, mode));
            assert!(work_block_visible(&declined_tool, mode));
            assert!(work_block_visible(&waiting_tool, mode));
        }
    }

    #[test]
    fn declined_tool_pins_turn_against_folding() {
        let blocks = vec![
            user("Try running command", false),
            tool(1, "declined"),
            assistant(2, "Command was declined."),
            tool(3, "done"),
            assistant(4, "Done."),
        ];
        let folds = derive_turn_folds(&blocks, false, ToolCallVisibility::ShowAll);
        assert!(folds.is_empty());
    }

    #[test]
    fn visible_turn_window_slices_trailing_turns_and_reveals_target_block() {
        let mut blocks = Vec::new();
        for i in 0..30 {
            blocks.push(user(&format!("Turn {i}"), false));
            blocks.push(assistant(i * 2 + 1, &format!("Reply {i}")));
        }
        // 30 turns, default window 24 -> 6 hidden turns, starting at turn 6 (block index 12).
        assert_eq!(compute_visible_window_start(&blocks, Some(24)), (12, 6));
        assert_eq!(compute_visible_window_start(&blocks, None), (0, 0));
        assert_eq!(compute_visible_window_start(&blocks, Some(40)), (0, 0));

        // Jumping inside the visible window keeps the current window unchanged.
        assert_eq!(window_for_block_idx(&blocks, Some(24), 20), Some(24));
        // Jumping near the beginning reveals all turns cleanly.
        assert_eq!(window_for_block_idx(&blocks, Some(24), 2), None);
        // Jumping to turn 5 in a 40-turn thread expands enough to include turn 5 + 4 margin.
        let mut long_blocks = Vec::new();
        for i in 0..40 {
            long_blocks.push(user(&format!("Turn {i}"), false));
            long_blocks.push(assistant(i * 2 + 1, &format!("Reply {i}")));
        }
        let expanded = window_for_block_idx(&long_blocks, Some(24), 20);
        assert_eq!(expanded, Some(34)); // turn 10 - 4 margin = turn 6 -> 40 - 6 = 34 turns
        let (new_start, _) = compute_visible_window_start(&long_blocks, expanded);
        assert!(new_start <= 20);
    }

    #[test]
    fn structure_fingerprint_stays_stable_while_streaming_text_grows() {
        let mut blocks = vec![user("Hi", false), assistant(1, "Hello")];
        let fp1 = blocks_structure_fingerprint(&blocks);
        if let Some(ChatBlock::Assistant { text, .. }) = blocks.last_mut() {
            text.push_str(" world, streaming many more tokens...");
        }
        let fp2 = blocks_structure_fingerprint(&blocks);
        assert_eq!(fp1, fp2, "streaming text appends must not invalidate structural caches");

        // Adding a new tool call must invalidate the structural fingerprint.
        blocks.push(tool(2, "running…"));
        let fp3 = blocks_structure_fingerprint(&blocks);
        assert_ne!(fp2, fp3);
    }
}
