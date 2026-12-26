//! Dedicated isolated GPUI views for the virtualized chat transcript (`TranscriptListView`)
//! and chapter indicator rail (`TimelineMinimapView`), plus bounded `Entity<TextViewState>`
//! caching with incremental `push_str` streaming updates.
//!
//! Hosting the transcript in its own child `Entity<TranscriptListView>` backed by GPUI's
//! variable-height `list(ListState, ...)` (`SumTree` O(log N) layout + `FollowMode::Tail`) and
//! hosting the minimap in its own child `Entity<TimelineMinimapView>` ensures:
//! - Trackpad/wheel scrolling only lays out and paints the ~3–8 visible rows + 400px overdraw,
//!   never re-running `ChatWindow::render()` (sidebar, header, composer, Workspace Dock, terminal).
//! - Hovering the minimap rail only re-renders `TimelineMinimapView`, never touching `ChatWindow`
//!   or the transcript rows.
//! - Scrolling back over previously visited Markdown blocks reuses cached `Entity<TextViewState>`
//!   instances (zero `String::clone()`, zero Markdown re-parsing, zero tree-sitter re-highlighting).
//! - Prepending, folding, or streaming updates use minimal `ListState::splice` / `remeasure_items`
//!   diffs that preserve the reader's exact scroll anchor.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::base::text::TextViewState;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::text::TextView;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::{
    App, AppContext, Bounds, Context, Entity, FollowMode, InteractiveElement, IntoElement,
    ListOffset, ListState, MouseButton, MouseMoveEvent, ParentElement, Pixels, Render,
    StatefulInteractiveElement, Styled, Subscription, WeakEntity, Window, canvas, div, list, px,
};

use super::*;

/// Vertical overdraw buffer for GPUI's virtualized `list` (in pixels above and below viewport).
pub(super) const TRANSCRIPT_LIST_OVERDRAW: Pixels = px(400.0);
/// Default height hint for unmeasured rows so the scrollbar is sensibly proportioned before
/// scrolling through all rows of a 200+ turn thread.
const TRANSCRIPT_UNIFORM_HEIGHT_HINT: Pixels = px(120.0);
/// Maximum number of `Entity<TextViewState>` instances kept warm per active thread.
const MAX_CACHED_MARKDOWN_STATES: usize = 160;

/// One virtualized top-level row in the chat transcript `ListState`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TranscriptRow {
    TurnFold {
        span: turn_folding::TurnFoldSpan,
        expanded: bool,
    },
    WorkGroup {
        group_id: usize,
        block_indices: Vec<usize>,
        is_live: bool,
        filtered: bool,
    },
    Block {
        block_idx: usize,
    },
}

/// Shared render snapshot written by `ChatWindow::render()` and read by `TranscriptListView`
/// and `TimelineMinimapView` without forcing `ChatWindow` re-renders during scroll or hover.
pub(super) struct TranscriptSnapshot {
    pub(super) chat_gen: u64,
    pub(super) rows: Vec<TranscriptRow>,
    pub(super) row_sigs: Vec<u64>,
    /// Maps `block_idx -> row_idx` for O(1) Minimap, Find, and Quote jumps.
    pub(super) row_for_block: Arc<Vec<usize>>,
    pub(super) minimap_items: Arc<Vec<minimap::MinimapItem>>,
    pub(super) active_find_matches: Arc<Vec<usize>>,
    pub(super) turn_edit_summaries: Arc<HashMap<usize, (usize, usize, usize, bool)>>,
    pub(super) loaded_explain_model: Option<String>,
    pub(super) palette: Option<crate::theme::Palette>,
    pub(super) is_dark: bool,
    pub(super) is_busy: bool,
    pub(super) chat_area_w: f32,
    pub(super) visible_range: Range<usize>,
    pub(super) is_following_tail: bool,
}

impl Default for TranscriptSnapshot {
    fn default() -> Self {
        Self {
            chat_gen: 0,
            rows: Vec::new(),
            row_sigs: Vec::new(),
            row_for_block: Arc::new(Vec::new()),
            minimap_items: Arc::new(Vec::new()),
            active_find_matches: Arc::new(Vec::new()),
            turn_edit_summaries: Arc::new(HashMap::new()),
            loaded_explain_model: None,
            palette: None,
            is_dark: false,
            is_busy: false,
            chat_area_w: 960.0,
            visible_range: 0..0,
            is_following_tail: true,
        }
    }
}

/// Minimal sync operation computed between consecutive `TranscriptRow` snapshots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ListSyncOp {
    /// No structural or height changes.
    Noop,
    /// Full reset (e.g. switched chat or cleared transcript).
    Reset(usize),
    /// Splice `old_range` with `new_count` rows and remeasure any surviving changed indices.
    Splice {
        old_range: Range<usize>,
        new_count: usize,
        remeasure: Vec<usize>,
    },
    /// Same row structure; remeasure only the listed indices whose content/height changed.
    Remeasure(Vec<usize>),
}

/// Computes the minimal `ListState` update needed to transition from `(old_rows, old_sigs)` to
/// `(new_rows, new_sigs)`. Preserves scroll anchors across streaming appends, mid-thread fold
/// toggles, and prepended history.
pub(super) fn diff_row_lists(
    reset_needed: bool,
    old_rows: &[TranscriptRow],
    old_sigs: &[u64],
    new_rows: &[TranscriptRow],
    new_sigs: &[u64],
) -> ListSyncOp {
    if reset_needed {
        return ListSyncOp::Reset(new_rows.len());
    }
    let old_len = old_rows.len();
    let new_len = new_rows.len();

    let mut prefix = 0usize;
    while prefix < old_len && prefix < new_len && old_rows[prefix] == new_rows[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (old_len - prefix)
        && suffix < (new_len - prefix)
        && old_rows[old_len - 1 - suffix] == new_rows[new_len - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = prefix..(old_len - suffix);
    let new_mid_len = new_len - prefix - suffix;

    if !old_mid.is_empty() || new_mid_len > 0 {
        let mut remeasure = Vec::new();
        for i in 0..prefix {
            if old_sigs.get(i) != new_sigs.get(i) {
                remeasure.push(i);
            }
        }
        for s in 0..suffix {
            let old_i = old_len - suffix + s;
            let new_i = new_len - suffix + s;
            if old_sigs.get(old_i) != new_sigs.get(new_i) {
                remeasure.push(new_i);
            }
        }
        // Row 0 carries top padding and the last row carries bottom padding instead of inter-row
        // gap; remeasure boundary survivors whenever first/last status may have changed.
        if new_len > 0 {
            if prefix == 0 {
                remeasure.push(0);
                if new_mid_len < new_len {
                    remeasure.push(new_mid_len);
                }
            }
            if suffix == 0 {
                let last = new_len - 1;
                remeasure.push(last);
                if let Some(prev) = prefix.checked_sub(1)
                    && prev != last
                {
                    remeasure.push(prev);
                }
            }
        }
        remeasure.sort_unstable();
        remeasure.dedup();
        ListSyncOp::Splice {
            old_range: old_mid,
            new_count: new_mid_len,
            remeasure,
        }
    } else {
        let mut changed = Vec::new();
        for i in 0..new_len {
            if old_sigs.get(i) != new_sigs.get(i) {
                changed.push(i);
            }
        }
        if changed.is_empty() {
            ListSyncOp::Noop
        } else {
            ListSyncOp::Remeasure(changed)
        }
    }
}

/// Resolves `(in_view, current_turn_idx)` for the minimap directly from the virtualized list's
/// `visible_range` and `row_for_block` mapping — zero per-block `canvas` coordinate probes.
pub(super) fn resolve_visible_turns_from_rows(
    items: &[minimap::MinimapItem],
    row_for_block: &[usize],
    visible_range: Range<usize>,
    total_rows: usize,
    is_following_tail: bool,
) -> (Vec<bool>, Option<usize>) {
    let n = items.len();
    if n == 0 {
        return (Vec::new(), None);
    }
    if total_rows == 0 || row_for_block.is_empty() {
        let mut in_view = vec![false; n];
        let idx = if is_following_tail { n - 1 } else { 0 };
        in_view[idx] = true;
        return (in_view, Some(idx));
    }
    if visible_range.is_empty() {
        let mut in_view = vec![false; n];
        let idx = if is_following_tail { n - 1 } else { 0 };
        in_view[idx] = true;
        return (in_view, Some(idx));
    }

    let mut in_view = vec![false; n];
    for (i, item) in items.iter().enumerate() {
        let start_row = row_for_block
            .get(item.block_idx)
            .copied()
            .unwrap_or(0);
        let next_block = items
            .get(i + 1)
            .map(|it| it.block_idx)
            .unwrap_or(row_for_block.len());
        let end_block = next_block.saturating_sub(1).max(item.block_idx);
        let end_row = row_for_block
            .get(end_block)
            .copied()
            .unwrap_or(start_row)
            .max(start_row);
        if start_row < visible_range.end && end_row >= visible_range.start {
            in_view[i] = true;
        }
    }

    let current = in_view.iter().position(|&v| v).or_else(|| {
        // Fallback when visible_range lands on a boundary row: pick the last turn starting <= start.
        items
            .iter()
            .rposition(|it| {
                row_for_block
                    .get(it.block_idx)
                    .copied()
                    .unwrap_or(usize::MAX)
                    <= visible_range.start
            })
            .or(Some(0))
    });
    if let Some(c) = current
        && !in_view.iter().any(|&v| v)
    {
        in_view[c] = true;
    }
    (in_view, current)
}

/// Checks whether a sorted `matches` slice contains any block index in `start..end` in O(log M).
#[inline]
pub(super) fn sorted_slice_has_in_range(sorted: &[usize], start: usize, end: usize) -> bool {
    if sorted.is_empty() || start >= end {
        return false;
    }
    let pos = sorted.partition_point(|&m| m < start);
    sorted.get(pos).is_some_and(|&m| m < end)
}

/// Stable cache key for a persistent `Entity<TextViewState>` across virtualized row mounts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum MarkdownCacheKey {
    Message(usize),
    MessageSegment(u64),
    Thought(usize),
    Compaction(usize),
    StatusNote(usize),
}

struct CachedMarkdownEntry {
    entity: Entity<TextViewState>,
    last_len: usize,
    last_hash: u64,
    last_used: u64,
}

/// Bounded per-thread cache of `Entity<TextViewState>` instances so virtualized rows scrolling
/// offscreen and back never re-parse Markdown or re-run tree-sitter, and live streaming uses
/// incremental `TextViewState::push_str` instead of cloning and replacing the full string.
#[derive(Default)]
pub(super) struct MarkdownStateCache {
    entries: HashMap<MarkdownCacheKey, CachedMarkdownEntry>,
    clock: u64,
}

#[inline]
fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

impl MarkdownStateCache {
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.clock = 0;
    }

    /// Returns a warm `Entity<TextViewState>` synced to `text`, performing incremental `push_str`
    /// when `text` is an append-only streaming update of the cached content.
    pub(super) fn get_or_sync(
        &mut self,
        key: MarkdownCacheKey,
        text: &str,
        cx: &mut App,
    ) -> Entity<TextViewState> {
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        let len = text.len();
        let full_hash = hash_bytes(text.as_bytes());

        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_used = tick;
            if entry.last_len == len && entry.last_hash == full_hash {
                return entry.entity.clone();
            }
            // Fast path: append-only streaming delta (verify prefix hash before incremental append).
            if len > entry.last_len
                && text.is_char_boundary(entry.last_len)
                && hash_bytes(&text.as_bytes()[..entry.last_len]) == entry.last_hash
            {
                let delta = &text[entry.last_len..];
                entry.entity.update(cx, |state, cx| {
                    state.push_str(delta, cx);
                });
            } else {
                entry.entity.update(cx, |state, cx| {
                    state.set_text(text, cx);
                });
            }
            entry.last_len = len;
            entry.last_hash = full_hash;
            return entry.entity.clone();
        }

        if self.entries.len() >= MAX_CACHED_MARKDOWN_STATES {
            // Evict the least-recently-used quarter to amortize eviction cost.
            let target_evict = MAX_CACHED_MARKDOWN_STATES / 4;
            let mut ages: Vec<(u64, MarkdownCacheKey)> = self
                .entries
                .iter()
                .map(|(k, v)| (v.last_used, *k))
                .collect();
            ages.sort_unstable_by_key(|(used, _)| *used);
            for (_, evict_key) in ages.into_iter().take(target_evict) {
                self.entries.remove(&evict_key);
            }
        }

        let entity = cx.new(|cx| TextViewState::markdown(text, cx));
        self.entries.insert(
            key,
            CachedMarkdownEntry {
                entity: entity.clone(),
                last_len: len,
                last_hash: full_hash,
                last_used: tick,
            },
        );
        entity
    }
}

/// Isolated child view hosting the virtualized variable-height chat transcript (`ListState`)
/// and the floating `↓ Jump to bottom` / `↓ Follow output` pill.
pub(super) struct TranscriptListView {
    chat: WeakEntity<ChatWindow>,
    snapshot: Rc<RefCell<TranscriptSnapshot>>,
    list_state: ListState,
    minimap: WeakEntity<TimelineMinimapView>,
    uniform_height_pending: Cell<bool>,
    reported_scrolled_up: Cell<bool>,
    _chat_obs: Subscription,
}

impl TranscriptListView {
    pub(super) fn new(
        chat: Entity<ChatWindow>,
        snapshot: Rc<RefCell<TranscriptSnapshot>>,
        list_state: ListState,
        minimap: WeakEntity<TimelineMinimapView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let obs = cx.observe(&chat, |_, _, cx| cx.notify());
        let weak_self = cx.weak_entity();
        let chat_for_scroll = chat.downgrade();
        let snap_for_scroll = snapshot.clone();
        let minimap_for_scroll = minimap.clone();
        let list_for_scroll = list_state.clone();

        list_state.set_scroll_handler(move |ev, _, cx| {
            {
                let mut snap = snap_for_scroll.borrow_mut();
                snap.visible_range = ev.visible_range.clone();
                snap.is_following_tail = ev.is_following_tail;
            }
            let weak_self = weak_self.clone();
            let chat_for_scroll = chat_for_scroll.clone();
            let minimap_for_scroll = minimap_for_scroll.clone();
            let list_for_scroll = list_for_scroll.clone();
            cx.defer(move |cx| {
                // Only notify TranscriptListView if the Jump-to-bottom pill visibility flipped.
                let mut scrolled_up_flipped = false;
                if let Some(view) = weak_self.upgrade() {
                    let scrolled_up = list_is_scrolled_up(&list_for_scroll);
                    let changed = {
                        let v = view.read(cx);
                        v.reported_scrolled_up.replace(scrolled_up) != scrolled_up
                    };
                    if changed {
                        scrolled_up_flipped = true;
                        view.update(cx, |_, cx| cx.notify());
                    }
                }
                // Only notify ChatWindow when a pending approval needs the sticky approval dock
                // shown/hidden; normal scrolling never touches ChatWindow::render().
                if scrolled_up_flipped
                    && let Some(chat_ent) = chat_for_scroll.upgrade()
                    && chat_ent.read(cx).has_pending_approval()
                {
                    chat_ent.update(cx, |_, cx| cx.notify());
                }
                // Only notify TimelineMinimapView if the visible turn band or active turn changed.
                if let Some(mm) = minimap_for_scroll.upgrade() {
                    mm.update(cx, |m, cx| m.notify_if_visible_turns_changed(cx));
                }
            });
        });

        Self {
            chat: chat.downgrade(),
            snapshot,
            list_state,
            minimap,
            uniform_height_pending: Cell::new(true),
            reported_scrolled_up: Cell::new(false),
            _chat_obs: obs,
        }
    }

    pub(super) fn apply_sync_op(&self, op: ListSyncOp) {
        match op {
            ListSyncOp::Noop => {}
            ListSyncOp::Reset(count) => {
                if self.list_state.viewport_bounds().size.width > px(0.0) {
                    self.list_state
                        .reset_with_uniform_height(count, TRANSCRIPT_UNIFORM_HEIGHT_HINT);
                    self.uniform_height_pending.set(false);
                } else {
                    self.list_state.reset(count);
                    self.uniform_height_pending.set(true);
                }
                self.list_state.set_follow_mode(FollowMode::Tail);
                self.list_state.scroll_to_end();
                self.reported_scrolled_up.set(false);
                let mut snap = self.snapshot.borrow_mut();
                snap.visible_range = 0..0;
                snap.is_following_tail = true;
            }
            ListSyncOp::Splice {
                old_range,
                new_count,
                remeasure,
            } => {
                let len = self.list_state.item_count();
                let clamped_start = old_range.start.min(len);
                let clamped_end = old_range.end.min(len).max(clamped_start);
                self.list_state
                    .splice(clamped_start..clamped_end, new_count);
                let after_len = self.list_state.item_count();
                for idx in remeasure {
                    if idx < after_len {
                        self.list_state.remeasure_items(idx..idx + 1);
                    }
                }
            }
            ListSyncOp::Remeasure(indices) => {
                let len = self.list_state.item_count();
                for idx in indices {
                    if idx < len {
                        self.list_state.remeasure_items(idx..idx + 1);
                    }
                }
            }
        }
    }

    pub(super) fn jump_to_bottom(&self, cx: &mut Context<Self>) {
        self.list_state.set_follow_mode(FollowMode::Tail);
        self.list_state.scroll_to_end();
        self.reported_scrolled_up.set(false);
        self.snapshot.borrow_mut().is_following_tail = true;
        if let Some(mm) = self.minimap.upgrade() {
            mm.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    pub(super) fn scroll_to_offset(&self, offset: ListOffset, cx: &mut Context<Self>) {
        let count = self.list_state.item_count();
        if count == 0 {
            return;
        }
        let clamped = ListOffset {
            item_ix: offset.item_ix.min(count.saturating_sub(1)),
            offset_in_item: offset.offset_in_item.max(px(0.0)),
        };
        self.list_state.scroll_to(clamped);
        let scrolled_up = list_is_scrolled_up(&self.list_state);
        self.reported_scrolled_up.set(scrolled_up);
        self.snapshot.borrow_mut().is_following_tail = self.list_state.is_following_tail();
        if let Some(mm) = self.minimap.upgrade() {
            mm.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    pub(super) fn scroll_to_row(&self, row_idx: usize, cx: &mut Context<Self>) {
        self.scroll_to_offset(
            ListOffset {
                item_ix: row_idx,
                offset_in_item: px(0.0),
            },
            cx,
        );
    }

    pub(super) fn scroll_by_pages(&self, delta_pages: f32, cx: &mut Context<Self>) {
        let bounds = self.list_state.viewport_bounds();
        let step = (bounds.size.height * 0.8).max(px(160.0)) * delta_pages;
        self.list_state.scroll_by(step);
        let scrolled_up = list_is_scrolled_up(&self.list_state);
        self.reported_scrolled_up.set(scrolled_up);
        self.snapshot.borrow_mut().is_following_tail = self.list_state.is_following_tail();
        if let Some(mm) = self.minimap.upgrade() {
            mm.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    pub(super) fn scroll_to_top(&self, cx: &mut Context<Self>) {
        self.scroll_to_offset(
            ListOffset {
                item_ix: 0,
                offset_in_item: px(0.0),
            },
            cx,
        );
    }
}

#[inline]
pub(super) fn list_is_scrolled_up(list_state: &ListState) -> bool {
    list_state.max_offset_for_scrollbar().y > px(0.0)
        && !list_state.is_following_tail()
        && !list_state.is_scrolled_to_end().unwrap_or(false)
}

impl Render for TranscriptListView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.uniform_height_pending.get()
            && self.list_state.viewport_bounds().size.width > px(0.0)
        {
            self.uniform_height_pending.set(false);
            let _ = self
                .list_state
                .clone()
                .with_uniform_item_height(TRANSCRIPT_UNIFORM_HEIGHT_HINT);
        }

        let (item_count, palette, is_dark, is_busy) = {
            let snap = self.snapshot.borrow();
            (snap.rows.len(), snap.palette, snap.is_dark, snap.is_busy)
        };
        let scrolled_up = list_is_scrolled_up(&self.list_state);
        self.reported_scrolled_up.set(scrolled_up);

        let chat_weak = self.chat.clone();
        let snap_for_rows = self.snapshot.clone();
        let list_el = list(self.list_state.clone(), move |row_ix, window, cx| {
            let Some(chat_ent) = chat_weak.upgrade() else {
                return div().into_any_element();
            };
            let (row, active_find_matches, turn_edit_summaries, loaded_explain_model, row_palette, row_is_dark) = {
                let snap = snap_for_rows.borrow();
                let Some(row) = snap.rows.get(row_ix).cloned() else {
                    return div().into_any_element();
                };
                (
                    row,
                    snap.active_find_matches.clone(),
                    snap.turn_edit_summaries.clone(),
                    snap.loaded_explain_model.clone(),
                    snap.palette,
                    snap.is_dark,
                )
            };
            let inner = chat_ent.update(cx, |chat, cx| {
                chat.render_virtual_transcript_row(
                    &row,
                    &active_find_matches,
                    &turn_edit_summaries,
                    loaded_explain_model.as_deref(),
                    row_palette,
                    row_is_dark,
                    window,
                    cx,
                )
            });
            // Put vertical padding on rows (never on `list` itself) so GPUI's SumTree
            // scroll extent includes top/bottom insets and reaches the true bottom cleanly.
            div()
                .w_full()
                .when(row_ix == 0, |d| d.pt_5())
                .when(row_ix + 1 == item_count, |d| d.pb_6())
                .when(row_ix + 1 < item_count, |d| d.pb_4())
                .child(
                    div()
                        .w_full()
                        .max_w(px(780.0))
                        .mx_auto()
                        .px_6()
                        .child(inner),
                )
                .into_any_element()
        })
        .size_full()
        .min_h_0();

        div()
            .id("chat-messages")
            .relative()
            .size_full()
            .min_h_0()
            .child(list_el)
            .vertical_scrollbar(&self.list_state)
            .when_some(
                (scrolled_up && item_count > 0)
                    .then_some(palette)
                    .flatten(),
                |wrap, p| {
                    wrap.child(
                        div()
                            .absolute()
                            .bottom(px(14.0))
                            .left_0()
                            .right_0()
                            .flex()
                            .justify_center()
                            .child(
                                h_flex()
                                    .id("jump-bottom-floating")
                                    .cursor_pointer()
                                    .px_3()
                                    .py_1p5()
                                    .gap_1p5()
                                    .items_center()
                                    .rounded_full()
                                    .bg(p.panel)
                                    .shadow(crate::design::shadow::popover(is_dark))
                                    .hover(move |d| d.bg(p.surface_subtle))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.jump_to_bottom(cx);
                                    }))
                                    .when(is_busy, |pill| {
                                        pill.child(
                                            div()
                                                .size(px(6.5))
                                                .rounded_full()
                                                .bg(p.accent),
                                        )
                                    })
                                    .child(
                                        Icon::new(IconName::ArrowDown)
                                            .size(px(12.0))
                                            .text_color(p.text),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(p.text)
                                            .child(if is_busy {
                                                "Follow output"
                                            } else {
                                                "Jump to bottom"
                                            }),
                                    ),
                            ),
                    )
                },
            )
    }
}

/// Isolated child view for the left-gutter thread chapter rail (`TimelineMinimapView`).
/// Hovering the rail or scrolling past turns only re-renders this tiny overlay — never
/// `ChatWindow` or `TranscriptListView`.
pub(super) struct TimelineMinimapView {
    chat: WeakEntity<ChatWindow>,
    snapshot: Rc<RefCell<TranscriptSnapshot>>,
    list_state: ListState,
    hover_idx: Option<usize>,
    rail_hovered: bool,
    rail_bounds: Rc<Cell<Option<(f32, f32)>>>,
    last_visible_turns: RefCell<(Vec<bool>, Option<usize>)>,
    last_items_ptr: Cell<usize>,
    last_items_len: Cell<usize>,
    last_chat_area_w: Cell<u32>,
    _chat_obs: Subscription,
}

impl TimelineMinimapView {
    pub(super) fn new(
        chat: Entity<ChatWindow>,
        snapshot: Rc<RefCell<TranscriptSnapshot>>,
        list_state: ListState,
        cx: &mut Context<Self>,
    ) -> Self {
        let obs = cx.observe(&chat, |this, _, cx| {
            let (ptr, len, w_bits) = {
                let snap = this.snapshot.borrow();
                (
                    Arc::as_ptr(&snap.minimap_items) as usize,
                    snap.minimap_items.len(),
                    snap.chat_area_w.to_bits(),
                )
            };
            // Always notify when the minimap item list or available gutter width changed.
            if this.last_items_ptr.replace(ptr) != ptr
                || this.last_items_len.replace(len) != len
                || this.last_chat_area_w.replace(w_bits) != w_bits
            {
                if this.hover_idx.is_some_and(|i| i >= len) {
                    this.hover_idx = None;
                }
                cx.notify();
            } else {
                this.notify_if_visible_turns_changed(cx);
            }
        });
        Self {
            chat: chat.downgrade(),
            snapshot,
            list_state,
            hover_idx: None,
            rail_hovered: false,
            rail_bounds: Rc::new(Cell::new(None)),
            last_visible_turns: RefCell::new((Vec::new(), None)),
            last_items_ptr: Cell::new(0),
            last_items_len: Cell::new(0),
            last_chat_area_w: Cell::new(0),
            _chat_obs: obs,
        }
    }

    pub(super) fn reset_hover(&mut self, cx: &mut Context<Self>) {
        self.hover_idx = None;
        self.rail_hovered = false;
        self.rail_bounds.set(None);
        cx.notify();
    }

    pub(super) fn notify_if_visible_turns_changed(&mut self, cx: &mut Context<Self>) {
        let vis = {
            let snap = self.snapshot.borrow();
            if snap.minimap_items.len() < minimap::MINIMAP_MIN_ITEMS {
                return;
            }
            resolve_visible_turns_from_rows(
                &snap.minimap_items,
                &snap.row_for_block,
                snap.visible_range.clone(),
                snap.rows.len(),
                snap.is_following_tail,
            )
        };
        let mut prev = self.last_visible_turns.borrow_mut();
        if *prev != vis {
            *prev = vis;
            drop(prev);
            cx.notify();
        }
    }

    pub(super) fn current_turn_index(&self) -> Option<usize> {
        let snap = self.snapshot.borrow();
        let (_, cur) = resolve_visible_turns_from_rows(
            &snap.minimap_items,
            &snap.row_for_block,
            snap.visible_range.clone(),
            snap.rows.len(),
            snap.is_following_tail,
        );
        cur
    }
}

impl Render for TimelineMinimapView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (items, row_for_block, visible_range, total_rows, is_following_tail, chat_area_w, palette, is_dark) = {
            let snap = self.snapshot.borrow();
            (
                snap.minimap_items.clone(),
                snap.row_for_block.clone(),
                snap.visible_range.clone(),
                snap.rows.len(),
                snap.is_following_tail,
                snap.chat_area_w,
                snap.palette,
                snap.is_dark,
            )
        };
        let Some(p) = palette else {
            return div().into_any_element();
        };
        if items.len() < minimap::MINIMAP_MIN_ITEMS || total_rows == 0 {
            return div().into_any_element();
        }

        let viewport_h = self
            .list_state
            .viewport_bounds()
            .size
            .height
            .as_f32()
            .max(320.0);
        let side_gutter = ((chat_area_w - 780.0) / 2.0).max(0.0);
        let has_persistent_gutter = side_gutter >= minimap::MINIMAP_PERSISTENT_GUTTER_PX;
        let is_hovered = self.rail_hovered || self.hover_idx.is_some();

        let (left_offset_px, root_hit_w, wrap_w, strip_w) =
            minimap::minimap_layout_widths(side_gutter, is_hovered);
        let rail_h = minimap::minimap_rail_height_px(items.len(), viewport_h);
        let mark_count = minimap::resolve_mark_count(items.len(), rail_h);

        let (in_view, current_idx) = resolve_visible_turns_from_rows(
            &items,
            &row_for_block,
            visible_range,
            total_rows,
            is_following_tail,
        );
        *self.last_visible_turns.borrow_mut() = (in_view.clone(), current_idx);

        let mut mark_in_view = vec![false; mark_count];
        for (item_i, &vis) in in_view.iter().enumerate() {
            if vis {
                let m = minimap::resolve_mark_index(item_i, items.len(), mark_count);
                if let Some(slot) = mark_in_view.get_mut(m) {
                    *slot = true;
                }
            }
        }

        let hover_idx = self.hover_idx.filter(|&i| i < items.len());
        let active_mark_idx =
            hover_idx.map(|i| minimap::resolve_mark_index(i, items.len(), mark_count));
        let item_count = items.len();
        let block_indices: Vec<usize> = items.iter().map(|it| it.block_idx).collect();

        let can_prev = current_idx.is_some_and(|c| c > 0);
        let can_next =
            current_idx.is_some_and(|c| c + 1 < items.len()) && !is_following_tail;
        let show_nav_buttons = is_hovered;
        let rail_opacity = if has_persistent_gutter || is_hovered {
            1.0
        } else {
            0.22
        };

        let rail_center_top = ((viewport_h - rail_h) / 2.0).max(40.0);
        let rail_bounds_cell = self.rail_bounds.clone();
        let rail_bounds_for_move = self.rail_bounds.clone();
        let rail_bounds_for_click = self.rail_bounds.clone();

        let marks_el = (0..mark_count).map(|m_idx| {
            let frac = if mark_count <= 1 {
                0.0
            } else {
                (m_idx as f32) / ((mark_count - 1) as f32)
            };
            let top_px = frac * (rail_h - 3.0).max(0.0);
            let width_px = minimap::fisheye_width_px(m_idx, active_mark_idx);
            let is_active_hover = active_mark_idx == Some(m_idx);
            let is_vis = mark_in_view[m_idx];
            let bar_color = if is_active_hover {
                p.accent
            } else if is_vis {
                p.text.opacity(0.68)
            } else {
                p.muted.opacity(0.32)
            };
            div()
                .absolute()
                .left_0()
                .top(px(top_px))
                .h(px(2.5))
                .w(px(width_px))
                .rounded_full()
                .bg(bar_color)
        });

        let preview_card = hover_idx.and_then(|idx| {
            let item = items.get(idx)?;
            let frac = if item_count <= 1 {
                0.0
            } else {
                (idx as f32) / ((item_count - 1) as f32)
            };
            let raw_top = rail_center_top + frac * rail_h - 42.0;
            let card_top = raw_top.clamp(12.0, (viewport_h - 148.0).max(12.0));
            let turn_label = format!("Turn {} of {}", idx + 1, item_count);
            let prompt_preview = if item.user_preview.is_empty() {
                "(Attachment or empty prompt)".to_string()
            } else {
                item.user_preview.clone()
            };
            let reply_preview = item.assistant_preview.clone();
            let card_bg = if is_dark { p.panel } else { p.bg };
            Some(
                v_flex()
                    .id("timeline-minimap-preview")
                    .absolute()
                    .left(px(left_offset_px + 34.0))
                    .top(px(card_top))
                    .w(px(268.0))
                    .p_2p5()
                    .gap_1p5()
                    .rounded(crate::design::radius::MD)
                    .bg(card_bg)
                    .border_1()
                    .border_color(p.line)
                    .shadow_lg()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.accent)
                                    .child(turn_label),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(p.muted.opacity(0.75))
                                    .child("Click to jump"),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(p.text)
                            .line_height(px(16.0))
                            .child(prompt_preview),
                    )
                    .when_some(reply_preview, |card, reply| {
                        card.child(
                            div()
                                .pt_1()
                                .border_t_1()
                                .border_color(p.line.opacity(0.5))
                                .text_size(px(11.0))
                                .text_color(p.muted)
                                .line_height(px(15.0))
                                .child(reply),
                        )
                    }),
            )
        });

        let chat_prev = self.chat.clone();
        let chat_next = self.chat.clone();
        let chat_click = self.chat.clone();

        div()
            .id("timeline-minimap-root")
            .absolute()
            .left_0()
            .top_0()
            .bottom_0()
            .w(px(root_hit_w))
            .child(
                v_flex()
                    .id("timeline-minimap-rail-wrap")
                    .absolute()
                    .left(px(left_offset_px))
                    .top(px((rail_center_top - 26.0).max(8.0)))
                    .w(px(wrap_w))
                    .gap_1()
                    .items_start()
                    .opacity(rail_opacity)
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        if this.rail_hovered != *hovered {
                            this.rail_hovered = *hovered;
                            if !*hovered {
                                this.hover_idx = None;
                            }
                            cx.notify();
                        }
                    }))
                    .child(
                        h_flex()
                            .id("minimap-prev-turn")
                            .size(px(20.0))
                            .items_center()
                            .justify_center()
                            .rounded(crate::design::radius::XS)
                            .opacity(if show_nav_buttons {
                                if can_prev { 0.9 } else { 0.28 }
                            } else {
                                0.0
                            })
                            .when(can_prev && show_nav_buttons, |el| {
                                el.cursor_pointer()
                                    .hover(move |d| d.bg(p.hover).text_color(p.text))
                                    .tooltip(|w, cx| {
                                        Tooltip::new("Previous turn (⌘⇧[)").build(w, cx)
                                    })
                                    .on_click(move |_, _, cx| {
                                        if let Some(chat) = chat_prev.upgrade() {
                                            chat.update(cx, |this, cx| {
                                                this.step_chapter(-1, cx);
                                            });
                                        }
                                    })
                            })
                            .child(
                                Icon::new(IconName::ChevronUp)
                                    .size(px(12.0))
                                    .text_color(p.muted),
                            ),
                    )
                    .child(
                        div()
                            .id("timeline-minimap-strip")
                            .relative()
                            .w(px(strip_w))
                            .h(px(rail_h))
                            .cursor_pointer()
                            .on_mouse_move(cx.listener(
                                move |this, ev: &MouseMoveEvent, _, cx| {
                                    if let Some((top_y, h)) = rail_bounds_for_move.get() {
                                        let next = minimap::resolve_index_from_pointer(
                                            item_count,
                                            top_y,
                                            h,
                                            ev.position.y.as_f32(),
                                        );
                                        if this.hover_idx != next {
                                            this.hover_idx = next;
                                            cx.notify();
                                        }
                                    }
                                },
                            ))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &gpui_kit::MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    let idx = rail_bounds_for_click
                                        .get()
                                        .and_then(|(top_y, h)| {
                                            minimap::resolve_index_from_pointer(
                                                item_count,
                                                top_y,
                                                h,
                                                ev.position.y.as_f32(),
                                            )
                                        })
                                        .or(this.hover_idx);
                                    if let Some(i) = idx
                                        && let Some(&bidx) = block_indices.get(i)
                                        && let Some(chat) = chat_click.upgrade()
                                    {
                                        chat.update(cx, |c, cx| c.jump_to_block(bidx, cx));
                                    }
                                }),
                            )
                            .child(
                                canvas(
                                    move |bounds: Bounds<Pixels>, _, _| {
                                        rail_bounds_cell.set(Some((
                                            bounds.origin.y.as_f32(),
                                            bounds.size.height.as_f32(),
                                        )));
                                    },
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .inset_0(),
                            )
                            .children(marks_el),
                    )
                    .child(
                        h_flex()
                            .id("minimap-next-turn")
                            .size(px(20.0))
                            .items_center()
                            .justify_center()
                            .rounded(crate::design::radius::XS)
                            .opacity(if show_nav_buttons {
                                if can_next { 0.9 } else { 0.28 }
                            } else {
                                0.0
                            })
                            .when(can_next && show_nav_buttons, |el| {
                                el.cursor_pointer()
                                    .hover(move |d| d.bg(p.hover).text_color(p.text))
                                    .tooltip(|w, cx| {
                                        Tooltip::new("Next turn (⌘⇧])").build(w, cx)
                                    })
                                    .on_click(move |_, _, cx| {
                                        if let Some(chat) = chat_next.upgrade() {
                                            chat.update(cx, |this, cx| {
                                                this.step_chapter(1, cx);
                                            });
                                        }
                                    })
                            })
                            .child(
                                Icon::new(IconName::ChevronDown)
                                    .size(px(12.0))
                                    .text_color(p.muted),
                            ),
                    ),
            )
            .when_some(preview_card, |root, card| root.child(card))
            .into_any_element()
    }
}

impl ChatWindow {
    /// Returns `true` when any tool call in the active transcript is awaiting user approval.
    pub(super) fn has_pending_approval(&self) -> bool {
        self.blocks
            .iter()
            .any(|b| matches!(b, ChatBlock::ToolCall(tc) if tc.approval.is_some()))
    }

    /// Returns a `TextView` backed by a cached per-thread `Entity<TextViewState>` so virtualized
    /// rows scrolling offscreen and back never re-parse Markdown or re-highlight code blocks, and
    /// live streaming appends incrementally via `TextViewState::push_str`.
    pub(super) fn cached_markdown_text_view(
        &self,
        key: MarkdownCacheKey,
        text: &str,
        cx: &mut Context<Self>,
    ) -> TextView {
        let state = self
            .markdown_state_cache
            .borrow_mut()
            .get_or_sync(key, text, cx);
        TextView::new(&state)
    }

    /// Builds the lightweight virtualized `TranscriptRow` list, per-row height signatures, and
    /// `row_for_block` lookup table in a single O(N) pass (zero GPUI elements created).
    pub(super) fn build_transcript_rows_and_sigs(
        &self,
        turn_folds: &[turn_folding::TurnFoldSpan],
        active_find_matches: &[usize],
        turn_edit_summaries: &HashMap<usize, (usize, usize, usize, bool)>,
    ) -> (Vec<TranscriptRow>, Vec<u64>, Vec<usize>) {
        use std::hash::{Hash, Hasher};

        let mut rows: Vec<TranscriptRow> = Vec::with_capacity(self.blocks.len().min(512));
        let mut sigs: Vec<u64> = Vec::with_capacity(self.blocks.len().min(512));
        let mut row_for_block: Vec<usize> = vec![0; self.blocks.len()];

        let active_find_block = if self.show_transcript_find && !active_find_matches.is_empty() {
            Some(active_find_matches[self.transcript_find_idx % active_find_matches.len()])
        } else {
            None
        };

        let mut fold_cursor = 0usize;
        let mut bi = 0usize;
        let mut expanded_fold_end = 0usize;

        while bi < self.blocks.len() {
            while fold_cursor < turn_folds.len() && turn_folds[fold_cursor].start < bi {
                fold_cursor += 1;
            }
            if fold_cursor < turn_folds.len() && turn_folds[fold_cursor].start == bi {
                let fold = &turn_folds[fold_cursor];
                fold_cursor += 1;
                let has_find_hit =
                    sorted_slice_has_in_range(active_find_matches, fold.start, fold.end);
                let fold_expanded =
                    self.expanded_turn_folds.contains(&fold.turn_key) || has_find_hit;
                let row_idx = rows.len();
                let mut h = std::collections::hash_map::DefaultHasher::new();
                0u8.hash(&mut h);
                fold.turn_key.hash(&mut h);
                fold_expanded.hash(&mut h);
                fold.tool_count.hash(&mut h);
                fold.note_count.hash(&mut h);
                rows.push(TranscriptRow::TurnFold {
                    span: fold.clone(),
                    expanded: fold_expanded,
                });
                sigs.push(h.finish());
                if !fold_expanded {
                    for slot in &mut row_for_block[fold.start..fold.end] {
                        *slot = row_idx;
                    }
                    bi = fold.end;
                    continue;
                }
                expanded_fold_end = expanded_fold_end.max(fold.end);
            }

            if is_work_block(&self.blocks[bi]) {
                let start = bi;
                while bi < self.blocks.len() && is_work_block(&self.blocks[bi]) {
                    bi += 1;
                }
                let slice = &self.blocks[start..bi];
                let group_id = work_group_id(&slice[0]).unwrap_or(start);
                let is_live = self.busy && bi == self.blocks.len();
                let has_find_hit = sorted_slice_has_in_range(active_find_matches, start, bi);
                let inside_expanded_fold = start < expanded_fold_end;

                let (indices, filtered) = if self.tool_visibility
                    == turn_folding::ToolCallVisibility::ShowAll
                    || has_find_hit
                    || inside_expanded_fold
                {
                    ((start..bi).collect::<Vec<usize>>(), false)
                } else {
                    let mut filtered_indices = Vec::new();
                    for (offset, b) in slice.iter().enumerate() {
                        if turn_folding::work_block_visible(b, self.tool_visibility) {
                            filtered_indices.push(start + offset);
                        }
                    }
                    (filtered_indices, true)
                };

                if !indices.is_empty() {
                    let row_idx = rows.len();
                    for slot in &mut row_for_block[start..bi] {
                        *slot = row_idx;
                    }
                    let sig = self.work_group_height_sig(
                        group_id,
                        &indices,
                        is_live,
                        active_find_matches,
                        active_find_block,
                    );
                    rows.push(TranscriptRow::WorkGroup {
                        group_id,
                        block_indices: indices,
                        is_live,
                        filtered,
                    });
                    sigs.push(sig);
                } else {
                    let fallback = rows.len().saturating_sub(1);
                    for slot in &mut row_for_block[start..bi] {
                        *slot = fallback;
                    }
                }
            } else {
                let empty_assistant = matches!(
                    &self.blocks[bi],
                    ChatBlock::Assistant {
                        text,
                        guard_notes,
                        ..
                    } if text.trim().is_empty() && guard_notes.is_empty()
                );
                if !empty_assistant {
                    let row_idx = rows.len();
                    row_for_block[bi] = row_idx;
                    let sig = self.block_height_sig(
                        bi,
                        &self.blocks[bi],
                        active_find_matches,
                        active_find_block,
                        turn_edit_summaries,
                    );
                    rows.push(TranscriptRow::Block { block_idx: bi });
                    sigs.push(sig);
                } else {
                    row_for_block[bi] = rows.len().saturating_sub(1);
                }
                bi += 1;
            }
        }

        (rows, sigs, row_for_block)
    }

    fn work_group_height_sig(
        &self,
        group_id: usize,
        block_indices: &[usize],
        is_live: bool,
        active_find_matches: &[usize],
        active_find_block: Option<usize>,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        1u8.hash(&mut h);
        group_id.hash(&mut h);
        is_live.hash(&mut h);
        self.expanded_work_groups.contains(&group_id).hash(&mut h);
        block_indices.len().hash(&mut h);
        for &bidx in block_indices {
            if let Some(b) = self.blocks.get(bidx) {
                match b {
                    ChatBlock::Thinking { id, text, open, .. } => {
                        id.hash(&mut h);
                        open.hash(&mut h);
                        if *open {
                            text.len().hash(&mut h);
                        }
                    }
                    ChatBlock::ToolCall(tc) => {
                        tc.id.hash(&mut h);
                        tc.open.hash(&mut h);
                        tc.status.hash(&mut h);
                        tc.approval.is_some().hash(&mut h);
                        if tc.open || tc.approval.is_some() {
                            tc.output.as_ref().map(String::len).hash(&mut h);
                            tc.diff.len().hash(&mut h);
                        }
                        self.expanded_cli_groups.contains(&tc.id).hash(&mut h);
                    }
                    _ => {}
                }
            }
            if active_find_block == Some(bidx) {
                true.hash(&mut h);
            } else if !active_find_matches.is_empty() {
                active_find_matches.binary_search(&bidx).is_ok().hash(&mut h);
            }
        }
        h.finish()
    }

    fn block_height_sig(
        &self,
        block_idx: usize,
        block: &ChatBlock,
        active_find_matches: &[usize],
        active_find_block: Option<usize>,
        turn_edit_summaries: &HashMap<usize, (usize, usize, usize, bool)>,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        2u8.hash(&mut h);
        block_idx.hash(&mut h);
        let is_match = !active_find_matches.is_empty()
            && active_find_matches.binary_search(&block_idx).is_ok();
        is_match.hash(&mut h);
        (active_find_block == Some(block_idx)).hash(&mut h);
        match block {
            ChatBlock::User {
                text,
                images,
                steered,
                ..
            } => {
                text.len().hash(&mut h);
                images.len().hash(&mut h);
                steered.hash(&mut h);
                self.expanded_user_prompts.contains(&block_idx).hash(&mut h);
            }
            ChatBlock::Assistant {
                id,
                key,
                text,
                guard_notes,
                msg_index,
                ..
            } => {
                id.hash(&mut h);
                key.hash(&mut h);
                text.len().hash(&mut h);
                guard_notes.len().hash(&mut h);
                msg_index
                    .and_then(|idx| self.citations_by_msg.get(&idx))
                    .map(|c| c.sources.len())
                    .hash(&mut h);
                turn_edit_summaries.get(id).hash(&mut h);
                self.desk_presentations.len().hash(&mut h);
                (self.busy && block_idx + 1 == self.blocks.len()).hash(&mut h);
            }
            ChatBlock::Compaction {
                id,
                summary,
                open,
                ..
            } => {
                id.hash(&mut h);
                open.hash(&mut h);
                summary.len().hash(&mut h);
            }
            ChatBlock::SessionDivider { id, label } => {
                id.hash(&mut h);
                label.len().hash(&mut h);
            }
            ChatBlock::StatusNote { text, is_error } => {
                text.len().hash(&mut h);
                is_error.hash(&mut h);
                self.busy.hash(&mut h);
                self.compacting.hash(&mut h);
                self.checkpoints.len().hash(&mut h);
            }
            ChatBlock::Thinking { id, text, open, .. } => {
                id.hash(&mut h);
                open.hash(&mut h);
                text.len().hash(&mut h);
            }
            ChatBlock::ToolCall(tc) => {
                tc.id.hash(&mut h);
                tc.open.hash(&mut h);
                tc.status.hash(&mut h);
                tc.output.as_ref().map(String::len).hash(&mut h);
                tc.diff.len().hash(&mut h);
                tc.approval.is_some().hash(&mut h);
            }
        }
        h.finish()
    }

    /// Synchronizes `TranscriptSnapshot` and the virtualized `ListState` from current `ChatWindow`
    /// state, returning the number of virtual rows.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn sync_transcript_snapshot(
        &mut self,
        turn_folds: &[turn_folding::TurnFoldSpan],
        active_find_matches: Vec<usize>,
        turn_edit_summaries: Arc<HashMap<usize, (usize, usize, usize, bool)>>,
        loaded_explain_model: Option<String>,
        chat_area_w: f32,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> usize {
        let (rows, row_sigs, row_for_block) =
            self.build_transcript_rows_and_sigs(turn_folds, &active_find_matches, &turn_edit_summaries);
        let row_count = rows.len();
        let minimap_items = self.minimap_items_cached();
        let reset_needed = self.transcript_synced_chat_gen != self.chat_gen;
        self.transcript_synced_chat_gen = self.chat_gen;

        let sync_op = {
            let mut snap = self.transcript_snapshot.borrow_mut();
            let op = diff_row_lists(
                reset_needed,
                &snap.rows,
                &snap.row_sigs,
                &rows,
                &row_sigs,
            );
            snap.chat_gen = self.chat_gen;
            snap.rows = rows;
            snap.row_sigs = row_sigs;
            snap.row_for_block = Arc::new(row_for_block);
            snap.minimap_items = minimap_items;
            snap.active_find_matches = Arc::new(active_find_matches);
            snap.turn_edit_summaries = turn_edit_summaries;
            snap.loaded_explain_model = loaded_explain_model;
            snap.palette = Some(p);
            snap.is_dark = is_dark;
            snap.is_busy = self.busy || self.compacting;
            snap.chat_area_w = chat_area_w;
            op
        };

        self.transcript_list_view.read(cx).apply_sync_op(sync_op);
        row_count
    }

    /// Renders a single virtualized row for `TranscriptListView`'s `list` closure.
    /// Called only for rows inside the viewport + overdraw buffer.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_virtual_transcript_row(
        &self,
        row: &TranscriptRow,
        active_find_matches: &[usize],
        turn_edit_summaries: &HashMap<usize, (usize, usize, usize, bool)>,
        loaded_explain_ref: Option<&str>,
        row_palette: Option<crate::theme::Palette>,
        is_dark: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::AnyElement {
        let p = row_palette.unwrap_or_else(|| palette(is_dark));
        match row {
            TranscriptRow::TurnFold { span, expanded } => self
                .render_turn_fold_row(span, *expanded, p, cx)
                .into_any_element(),
            TranscriptRow::WorkGroup {
                group_id,
                block_indices,
                is_live,
                filtered,
            } => {
                if !filtered
                    && let Some(&first) = block_indices.first()
                    && let Some(&last) = block_indices.last()
                    && last < self.blocks.len()
                    && last + 1 - first == block_indices.len()
                {
                    let slice = &self.blocks[first..=last];
                    self.render_work_group(
                        *group_id,
                        block_indices,
                        slice,
                        *is_live,
                        loaded_explain_ref,
                        window,
                        cx,
                    )
                    .into_any_element()
                } else {
                    let filtered_blocks: Vec<ChatBlock> = block_indices
                        .iter()
                        .filter_map(|&idx| self.blocks.get(idx).cloned())
                        .collect();
                    if filtered_blocks.is_empty() {
                        div().into_any_element()
                    } else {
                        self.render_work_group(
                            *group_id,
                            block_indices,
                            &filtered_blocks,
                            *is_live,
                            loaded_explain_ref,
                            window,
                            cx,
                        )
                        .into_any_element()
                    }
                }
            }
            TranscriptRow::Block { block_idx } => {
                if let Some(block) = self.blocks.get(*block_idx) {
                    self.render_block(
                        *block_idx,
                        block,
                        active_find_matches,
                        turn_edit_summaries,
                        loaded_explain_ref,
                        window,
                        cx,
                    )
                    .into_any_element()
                } else {
                    div().into_any_element()
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_row(i: usize) -> TranscriptRow {
        TranscriptRow::Block { block_idx: i }
    }

    #[test]
    fn diff_row_lists_handles_noop_streaming_and_mid_splice() {
        let rows = vec![block_row(0), block_row(1), block_row(2)];
        let sigs = vec![10, 20, 30];

        // Identical -> Noop
        assert_eq!(
            diff_row_lists(false, &rows, &sigs, &rows, &sigs),
            ListSyncOp::Noop
        );

        // Reset requested -> Reset
        assert_eq!(
            diff_row_lists(true, &rows, &sigs, &rows, &sigs),
            ListSyncOp::Reset(3)
        );

        // Tail streaming growth -> Remeasure only last index
        let sigs_grow = vec![10, 20, 31];
        assert_eq!(
            diff_row_lists(false, &rows, &sigs, &rows, &sigs_grow),
            ListSyncOp::Remeasure(vec![2])
        );

        // Streaming append at end -> Splice(3..3, 1) + remeasure old last (2) & new last (3)
        let rows_appended = vec![block_row(0), block_row(1), block_row(2), block_row(3)];
        let sigs_appended = vec![10, 20, 30, 40];
        assert_eq!(
            diff_row_lists(false, &rows, &sigs, &rows_appended, &sigs_appended),
            ListSyncOp::Splice {
                old_range: 3..3,
                new_count: 1,
                remeasure: vec![2, 3],
            }
        );

        // Middle fold expansion (replacing row 1 with 2 rows) preserves prefix & suffix
        let rows_expanded = vec![block_row(0), block_row(10), block_row(11), block_row(2)];
        let sigs_expanded = vec![10, 100, 110, 30];
        assert_eq!(
            diff_row_lists(false, &rows, &sigs, &rows_expanded, &sigs_expanded),
            ListSyncOp::Splice {
                old_range: 1..2,
                new_count: 2,
                remeasure: vec![],
            }
        );
    }

    #[test]
    fn resolve_visible_turns_from_rows_tracks_spanning_and_tail_turns() {
        let items = vec![
            minimap::MinimapItem {
                turn_idx: 0,
                block_idx: 0,
                next_block_idx: Some(3),
                user_preview: "Turn 1".into(),
                assistant_preview: None,
                steered: false,
            },
            minimap::MinimapItem {
                turn_idx: 1,
                block_idx: 3,
                next_block_idx: Some(5),
                user_preview: "Turn 2".into(),
                assistant_preview: None,
                steered: false,
            },
            minimap::MinimapItem {
                turn_idx: 2,
                block_idx: 5,
                next_block_idx: None,
                user_preview: "Turn 3".into(),
                assistant_preview: None,
                steered: false,
            },
        ];
        // blocks 0..6 mapped onto 4 rows: [0]=user0, [1]=work(1,2), [2]=user3+assistant4? ->
        // row 0: block 0, row 1: blocks 1,2, row 2: block 3, row 3: block 4, row 4: block 5
        let row_for_block = vec![0, 1, 1, 2, 3, 4];

        // Viewport showing only row 1 (inside Turn 1's work group)
        let (in_view, cur) =
            resolve_visible_turns_from_rows(&items, &row_for_block, 1..2, 5, false);
        assert_eq!(in_view, vec![true, false, false]);
        assert_eq!(cur, Some(0));

        // Viewport showing rows 2..5 (spans Turn 2 and Turn 3)
        let (in_view, cur) =
            resolve_visible_turns_from_rows(&items, &row_for_block, 2..5, 5, true);
        assert_eq!(in_view, vec![false, true, true]);
        assert_eq!(cur, Some(1));

        // Empty visible_range right after reset while following tail -> highlights last turn
        let (in_view, cur) =
            resolve_visible_turns_from_rows(&items, &row_for_block, 0..0, 5, true);
        assert_eq!(in_view, vec![false, false, true]);
        assert_eq!(cur, Some(2));
    }

    #[test]
    fn sorted_slice_has_in_range_works_at_boundaries() {
        let matches = vec![2, 5, 11];
        assert!(!sorted_slice_has_in_range(&matches, 0, 2));
        assert!(sorted_slice_has_in_range(&matches, 0, 3));
        assert!(sorted_slice_has_in_range(&matches, 5, 6));
        assert!(!sorted_slice_has_in_range(&matches, 6, 11));
        assert!(sorted_slice_has_in_range(&matches, 6, 12));
    }
}
