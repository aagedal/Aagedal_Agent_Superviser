//! Thread Chapter Indicator (`TimelineMinimap`) — T3 Code-inspired vertical turn rail
//! anchored in the left gutter of the chat timeline.
//!
//! Renders one horizontal tick per user turn (merging dense neighbors cleanly), highlights
//! every turn currently overlapping the viewport, applies fisheye hover magnification with a
//! floating prompt + reply preview card, and supports click-to-jump and Previous/Next stepping.

use super::*;

pub(super) const MINIMAP_MIN_ITEMS: usize = 2;
pub(super) const MINIMAP_ITEM_SPACING_PX: f32 = 9.0;
pub(super) const MINIMAP_MIN_MARK_SPACING_PX: f32 = 5.0;
pub(super) const MINIMAP_PERSISTENT_GUTTER_PX: f32 = 48.0;
pub(super) const MINIMAP_TARGET_OFFSET_PX: f32 = 24.0;

#[derive(Clone)]
pub(super) struct MinimapCacheEntry {
    pub(super) key: (u64, usize, u64),
    pub(super) items: Arc<Vec<MinimapItem>>,
}

/// Attempts an $O(1)$ incremental update of `cached_items` when only the trailing
/// `ChatBlock::Assistant` grew during live streaming (`chat_gen` and `blocks.len()` unchanged),
/// avoiding re-stripping Markdown previews across every historical turn 30×/sec.
pub(super) fn try_update_trailing_minimap_item(
    cached_items: &[MinimapItem],
    blocks: &[ChatBlock],
) -> Option<Vec<MinimapItem>> {
    let last_item = cached_items.last()?;
    if last_item.next_block_idx.is_some() {
        return None;
    }
    let ChatBlock::Assistant { text, .. } = blocks.last()? else {
        return None;
    };
    let last_idx = blocks.len() - 1;
    if last_idx <= last_item.block_idx {
        return None;
    }
    // Once the live reply already has a saturated 240-char preview (`…`-terminated) and the
    // streaming text is still at least 240 bytes, further appended tokens cannot change the
    // leading 240-char preview; skip re-stripping.
    if text.len() >= 240
        && let Some(prev) = last_item.assistant_preview.as_deref()
        && prev.ends_with('…')
        && prev.chars().count() >= 240
    {
        return Some(cached_items.to_vec());
    }
    let trimmed = text.trim();
    let next_preview = if !trimmed.is_empty() {
        Some(strip_markdown_preview(text, 240)).filter(|s| !s.is_empty())
    } else {
        // Rare case: trailing block is whitespace-only; fall back to full rebuild.
        return None;
    };
    let mut updated = cached_items.to_vec();
    if let Some(last) = updated.last_mut() {
        last.assistant_preview = next_preview;
    }
    Some(updated)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MinimapItem {
    pub(super) turn_idx: usize,
    pub(super) block_idx: usize,
    pub(super) next_block_idx: Option<usize>,
    pub(super) user_preview: String,
    pub(super) assistant_preview: Option<String>,
    pub(super) steered: bool,
}

/// Strips common Markdown syntax into a clean single-line prose preview for the minimap card.
/// Falls back to fenced code contents when a reply consists exclusively of code blocks.
pub(super) fn strip_markdown_preview(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars + 32));
    let mut code_fallback = String::new();
    let mut in_fence = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            if out.is_empty() && !trimmed.is_empty() && code_fallback.chars().count() < max_chars + 16
            {
                if !code_fallback.is_empty() {
                    code_fallback.push(' ');
                }
                code_fallback.push_str(trimmed);
            }
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        // Strip leading headings, blockquotes, and list markers.
        let mut s = trimmed.trim_start_matches('#').trim_start();
        while let Some(rest) = s
            .strip_prefix("> ")
            .or_else(|| s.strip_prefix("- "))
            .or_else(|| s.strip_prefix("* "))
            .or_else(|| s.strip_prefix("+ "))
        {
            s = rest.trim_start();
        }
        // Strip simple checkbox markers.
        if let Some(rest) = s
            .strip_prefix("[ ] ")
            .or_else(|| s.strip_prefix("[x] "))
            .or_else(|| s.strip_prefix("[X] "))
        {
            s = rest.trim_start();
        }
        if s.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        // Convert inline `[label](url)` and `![alt](url)` to their visible text and strip emphasis.
        let chars: Vec<char> = s.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '!' && i + 1 < chars.len() && chars[i + 1] == '[' {
                i += 1;
                continue;
            }
            if c == '['
                && let Some(close_bracket) = chars[i + 1..].iter().position(|&ch| ch == ']')
            {
                let close_idx = i + 1 + close_bracket;
                if close_idx + 1 < chars.len()
                    && chars[close_idx + 1] == '('
                    && let Some(close_paren) =
                        chars[close_idx + 2..].iter().position(|&ch| ch == ')')
                {
                    let inner = &chars[i + 1..close_idx];
                    for (j, &lc) in inner.iter().enumerate() {
                        let is_word_underscore = lc == '_'
                            && j > 0
                            && j + 1 < inner.len()
                            && inner[j - 1].is_alphanumeric()
                            && inner[j + 1].is_alphanumeric();
                        if !matches!(lc, '*' | '`') && (lc != '_' || is_word_underscore) {
                            out.push(lc);
                        }
                    }
                    i = close_idx + 2 + close_paren + 1;
                    continue;
                }
            }
            // Keep underscores inside snake_case identifiers; only strip boundary emphasis `_`.
            let is_word_underscore = c == '_'
                && i > 0
                && i + 1 < chars.len()
                && chars[i - 1].is_alphanumeric()
                && chars[i + 1].is_alphanumeric();
            if !matches!(c, '*' | '`' | '~') && (c != '_' || is_word_underscore) {
                out.push(c);
            }
            i += 1;
        }
        if out.chars().count() >= max_chars + 16 {
            break;
        }
    }

    let source = if out.trim().is_empty() {
        &code_fallback
    } else {
        &out
    };
    // Collapse runs of whitespace.
    let collapsed: String = source.split_whitespace().collect::<Vec<_>>().join(" ");
    let char_count = collapsed.chars().count();
    if char_count <= max_chars {
        collapsed
    } else {
        let truncated: String = collapsed.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{}…", truncated.trim_end())
    }
}

/// Extracts one chapter item per `ChatBlock::User`, paired with the turn's final non-empty
/// assistant reply preview.
pub(super) fn derive_minimap_items(blocks: &[ChatBlock]) -> Vec<MinimapItem> {
    let user_positions: Vec<usize> = blocks
        .iter()
        .enumerate()
        .filter_map(|(idx, b)| matches!(b, ChatBlock::User { .. }).then_some(idx))
        .collect();

    let mut items = Vec::with_capacity(user_positions.len());
    for (turn_idx, &block_idx) in user_positions.iter().enumerate() {
        let next_block_idx = user_positions.get(turn_idx + 1).copied();
        let end_idx = next_block_idx.unwrap_or(blocks.len());

        let (user_preview, steered) = match &blocks[block_idx] {
            ChatBlock::User {
                text,
                images,
                steered,
                ..
            } => {
                let clean = strip_markdown_preview(text, 110);
                let label = if !clean.is_empty() {
                    clean
                } else if !images.is_empty() {
                    if images.len() == 1 {
                        format!("Image: {}", images[0].attachment.name)
                    } else {
                        format!("{} attached images", images.len())
                    }
                } else {
                    format!("Turn {}", turn_idx + 1)
                };
                (label, *steered)
            }
            _ => continue,
        };

        let mut final_assistant: Option<&str> = None;
        for b in &blocks[block_idx + 1..end_idx] {
            if let ChatBlock::Assistant { text, .. } = b
                && !text.trim().is_empty()
            {
                final_assistant = Some(text.as_str());
            }
        }
        let assistant_preview = final_assistant
            .map(|t| strip_markdown_preview(t, 240))
            .filter(|s| !s.is_empty());

        items.push(MinimapItem {
            turn_idx,
            block_idx,
            next_block_idx,
            user_preview,
            assistant_preview,
            steered,
        });
    }
    items
}

/// Computes the rail height in px, matching T3 Code's natural item spacing clamped to the viewport.
pub(super) fn minimap_rail_height_px(item_count: usize, viewport_height: f32) -> f32 {
    if item_count <= 1 {
        return 32.0;
    }
    let natural = ((item_count - 1) as f32) * MINIMAP_ITEM_SPACING_PX;
    let max_h = (viewport_height - 210.0).max(64.0);
    natural.clamp(32.0, max_h)
}

/// Number of visual marks that fit inside `rail_height` without collapsing into a solid bar.
pub(super) fn resolve_mark_count(item_count: usize, rail_height: f32) -> usize {
    if item_count <= 1 || rail_height <= 0.0 {
        return item_count;
    }
    let capacity = (rail_height / MINIMAP_MIN_MARK_SPACING_PX).floor() as usize + 1;
    item_count.min(capacity.max(2))
}

/// Maps an item index onto its nearest visual mark index.
pub(super) fn resolve_mark_index(item_index: usize, item_count: usize, mark_count: usize) -> usize {
    if item_count <= 1 || mark_count <= 1 || mark_count >= item_count {
        return item_index.min(mark_count.saturating_sub(1));
    }
    let frac = (item_index as f32) / ((item_count - 1) as f32);
    (frac * ((mark_count - 1) as f32)).round() as usize
}

/// Resolves which turn index corresponds to a vertical pointer position on the rail.
pub(super) fn resolve_index_from_pointer(
    item_count: usize,
    rail_top: f32,
    rail_height: f32,
    pointer_y: f32,
) -> Option<usize> {
    if item_count == 0 || rail_height <= 0.0 {
        return None;
    }
    if item_count == 1 {
        return Some(0);
    }
    let progress = ((pointer_y - rail_top) / rail_height).clamp(0.0, 1.0);
    let idx = (progress * ((item_count - 1) as f32)).round() as usize;
    Some(idx.min(item_count - 1))
}

/// Fisheye tick width in px based on distance from the currently hovered mark.
pub(super) fn fisheye_width_px(mark_idx: usize, active_mark_idx: Option<usize>) -> f32 {
    match active_mark_idx.map(|a| a.abs_diff(mark_idx)) {
        Some(0) => 24.0,
        Some(1) => 16.0,
        Some(2) => 11.0,
        _ => 8.0,
    }
}

/// Determines which turns currently overlap the visible scroll window `[view_top, view_bottom]`
/// and which turn index is the "current" turn for Previous/Next stepping.
///
/// Turns before `window_start_idx` are unmounted by long-thread turn windowing and are excluded
/// from `in_view` / `current` so they never collide with mounted turns in `0..content_height`.
pub(super) fn resolve_visible_turns(
    items: &[MinimapItem],
    total_blocks: usize,
    window_start_idx: usize,
    block_tops: &HashMap<usize, f32>,
    view_top: f32,
    view_bottom: f32,
    content_height: f32,
) -> (Vec<bool>, Option<usize>) {
    if items.is_empty() {
        return (Vec::new(), None);
    }
    let visible_blocks_f = total_blocks.saturating_sub(window_start_idx).max(1) as f32;
    let total_h = content_height.max(view_bottom).max(1.0);

    let starts: Vec<Option<f32>> = items
        .iter()
        .map(|item| {
            if item.block_idx < window_start_idx {
                return None;
            }
            Some(block_tops.get(&item.block_idx).copied().unwrap_or_else(|| {
                let rel = item.block_idx.saturating_sub(window_start_idx);
                (rel as f32 / visible_blocks_f) * total_h
            }))
        })
        .collect();
    let mut in_view = vec![false; items.len()];
    let mut first_visible_start: Option<usize> = None;
    let mut spanning_top: Option<usize> = None;
    let mut first_mounted: Option<usize> = None;

    for (i, start_opt) in starts.iter().enumerate() {
        let Some(start_y) = *start_opt else {
            continue;
        };
        if first_mounted.is_none() {
            first_mounted = Some(i);
        }
        let end_y = starts[i + 1..]
            .iter()
            .find_map(|s| *s)
            .unwrap_or(total_h + 1.0);
        if start_y <= view_bottom && end_y > view_top {
            in_view[i] = true;
        }
        if first_visible_start.is_none() && start_y >= view_top - 4.0 && start_y <= view_bottom {
            first_visible_start = Some(i);
        }
        if start_y <= view_top + 28.0 {
            spanning_top = Some(i);
        }
    }

    let current = first_visible_start
        .or(spanning_top)
        .or_else(|| in_view.iter().position(|&v| v))
        .or(first_mounted)
        .or(Some(0));
    (in_view, current)
}

/// Fast O(1) fingerprint of the tail of `blocks` so the cached minimap invalidates whenever
/// streaming appends tokens or the trailing block changes, without scanning the whole transcript.
pub(super) fn minimap_blocks_fingerprint(blocks: &[ChatBlock]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    blocks.len().hash(&mut h);
    if let Some(last) = blocks.last() {
        std::mem::discriminant(last).hash(&mut h);
        match last {
            ChatBlock::User { text, steered, images, .. } => {
                text.len().hash(&mut h);
                steered.hash(&mut h);
                images.len().hash(&mut h);
                let tail_start = text.len().saturating_sub(24);
                text.as_bytes()[tail_start..].hash(&mut h);
            }
            ChatBlock::Assistant { id, text, .. } => {
                id.hash(&mut h);
                text.len().hash(&mut h);
                let tail_start = text.len().saturating_sub(24);
                text.as_bytes()[tail_start..].hash(&mut h);
            }
            ChatBlock::Thinking { id, text, .. } => {
                id.hash(&mut h);
                text.len().hash(&mut h);
            }
            ChatBlock::ToolCall(tc) => {
                tc.id.hash(&mut h);
                tc.status.hash(&mut h);
            }
            ChatBlock::Compaction { id, .. } | ChatBlock::SessionDivider { id, .. } => {
                id.hash(&mut h);
            }
            ChatBlock::StatusNote { text, is_error } => {
                text.len().hash(&mut h);
                is_error.hash(&mut h);
            }
        }
    }
    h.finish()
}

/// Computes `(left_offset_px, root_hit_width_px, wrap_width_px, strip_width_px)` for the minimap
/// rail. On narrow viewports (`side_gutter < 24px`) while unhovered, keeps the hit zone `<= 18px`
/// so it never overlaps the message column's `24px` left padding.
pub(super) fn minimap_layout_widths(side_gutter: f32, is_hovered: bool) -> (f32, f32, f32, f32) {
    if side_gutter >= MINIMAP_PERSISTENT_GUTTER_PX {
        let left = (side_gutter - 44.0).clamp(14.0, 40.0);
        (left, left + 34.0, 32.0, 30.0)
    } else if side_gutter < 24.0 && !is_hovered {
        (4.0, 16.0, 12.0, 12.0)
    } else {
        let left = if side_gutter < 24.0 { 4.0 } else { 6.0 };
        (left, left + 34.0, 32.0, 30.0)
    }
}

impl ChatWindow {
    /// Returns cached minimap items keyed by `(chat_gen, blocks.len(), tail_fingerprint)` so
    /// frames and scroll handlers don't rebuild previews over the whole transcript.
    /// During active streaming, updates only the trailing turn's preview in $O(1)$.
    pub(super) fn minimap_items_cached(&self) -> Arc<Vec<MinimapItem>> {
        let key = (
            self.chat_gen,
            self.blocks.len(),
            minimap_blocks_fingerprint(&self.blocks),
        );
        let mut cache = self.minimap_items_cache.borrow_mut();
        if let Some(cached) = cache.as_ref() {
            if cached.key == key {
                return cached.items.clone();
            }
            // Same thread and block count, only trailing assistant text mutated during streaming.
            if cached.key.0 == key.0
                && cached.key.1 == key.1
                && let Some(updated) =
                    try_update_trailing_minimap_item(&cached.items, &self.blocks)
            {
                let arc = Arc::new(updated);
                *cache = Some(MinimapCacheEntry {
                    key,
                    items: arc.clone(),
                });
                return arc;
            }
        }
        let built = Arc::new(derive_minimap_items(&self.blocks));
        *cache = Some(MinimapCacheEntry {
            key,
            items: built.clone(),
        });
        built
    }

    /// Scrolls the chat timeline directly to `block_idx`, auto-expanding the trailing turn window
    /// when `block_idx` lies in earlier hidden turns and deferring scroll alignment until after
    /// the expanded layout/prepaint pass populates fresh `block_content_tops`.
    pub(super) fn jump_to_block(&mut self, block_idx: usize, cx: &mut Context<Self>) {
        let expanded_window =
            turn_folding::window_for_block_idx(&self.blocks, self.visible_turn_window, block_idx);
        if expanded_window != self.visible_turn_window {
            self.visible_turn_window = expanded_window;
            self.block_content_tops.borrow_mut().clear();
            self.pending_jump_block = Some((self.chat_gen, block_idx));
            cx.notify();
            return;
        }
        let max_y = self.scroll_handle.max_offset().y.as_f32();
        if max_y <= 0.0 || self.blocks.is_empty() {
            cx.notify();
            return;
        }
        let (window_start, _) =
            turn_folding::compute_visible_window_start(&self.blocks, self.visible_turn_window);
        let visible_span = self.blocks.len().saturating_sub(window_start).max(1);
        let target_content_y = self
            .block_content_tops
            .borrow()
            .get(&block_idx)
            .copied()
            .unwrap_or_else(|| {
                let rel = block_idx.saturating_sub(window_start);
                (rel as f32 / visible_span as f32) * max_y
            });
        let clamped_y = (target_content_y - MINIMAP_TARGET_OFFSET_PX).clamp(0.0, max_y);
        let target_offset = px(-clamped_y);
        self.auto_scroll = (max_y - clamped_y) <= 16.0;
        self.scroll_handle.set_offset(point(px(0.0), target_offset));
        self.last_offset_y = target_offset;
        cx.notify();
    }

    /// Steps to the previous (`delta < 0`) or next (`delta > 0`) chapter turn in the active thread.
    pub(super) fn step_chapter(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let items = self.minimap_items_cached();
        if items.len() < MINIMAP_MIN_ITEMS {
            return false;
        }
        let view_top = (-self.scroll_handle.offset().y.as_f32()).max(0.0);
        let view_h = self.scroll_handle.bounds().size.height.as_f32().max(1.0);
        let content_h = self.scroll_handle.max_offset().y.as_f32().max(0.0) + view_h;
        let (window_start, _) =
            turn_folding::compute_visible_window_start(&self.blocks, self.visible_turn_window);
        let tops = self.block_content_tops.borrow();
        let (_, current) = resolve_visible_turns(
            &items,
            self.blocks.len(),
            window_start,
            &tops,
            view_top,
            view_top + view_h,
            content_h,
        );
        drop(tops);
        let cur = current.unwrap_or(0) as isize;
        let next = cur + delta;
        if next < 0 || next >= items.len() as isize {
            return false;
        }
        let target_block = items[next as usize].block_idx;
        self.jump_to_block(target_block, cx);
        true
    }

    /// Renders the T3 Code-style vertical chapter indicator rail in the left gutter of the chat
    /// timeline. Returns `None` when the thread has fewer than 2 user turns.
    pub(super) fn render_timeline_minimap(
        &self,
        chat_area_w: f32,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let items = self.minimap_items_cached();
        if items.len() < MINIMAP_MIN_ITEMS {
            return None;
        }

        let scroll_bounds = self.scroll_handle.bounds();
        let viewport_h = scroll_bounds.size.height.as_f32().max(320.0);
        let view_top = (-self.scroll_handle.offset().y.as_f32()).max(0.0);
        let view_bottom = view_top + viewport_h;
        let content_h = self.scroll_handle.max_offset().y.as_f32().max(0.0) + viewport_h;

        let side_gutter = ((chat_area_w - 780.0) / 2.0).max(0.0);
        let has_persistent_gutter = side_gutter >= MINIMAP_PERSISTENT_GUTTER_PX;
        let is_hovered = self.minimap_rail_hovered || self.minimap_hover_idx.is_some();

        // When narrow (`side_gutter < 24px`), keep the unhovered hit zone <= 18px so it never
        // overlaps message text inside the 24px column padding; expand smoothly on hover.
        let (left_offset_px, root_hit_w, wrap_w, strip_w) =
            minimap_layout_widths(side_gutter, is_hovered);
        let rail_h = minimap_rail_height_px(items.len(), viewport_h);
        let mark_count = resolve_mark_count(items.len(), rail_h);

        let (window_start, _) =
            turn_folding::compute_visible_window_start(&self.blocks, self.visible_turn_window);
        let tops = self.block_content_tops.borrow();
        let (in_view, current_idx) = resolve_visible_turns(
            &items,
            self.blocks.len(),
            window_start,
            &tops,
            view_top,
            view_bottom,
            content_h,
        );
        drop(tops);
        *self.minimap_last_visible_turns.borrow_mut() = (in_view.clone(), current_idx);

        // Group items onto visual marks when the rail is dense.
        let mut mark_in_view = vec![false; mark_count];
        for (item_i, &vis) in in_view.iter().enumerate() {
            if vis {
                let m = resolve_mark_index(item_i, items.len(), mark_count);
                if let Some(slot) = mark_in_view.get_mut(m) {
                    *slot = true;
                }
            }
        }

        let hover_idx = self.minimap_hover_idx.filter(|&i| i < items.len());
        let active_mark_idx = hover_idx.map(|i| resolve_mark_index(i, items.len(), mark_count));
        let item_count = items.len();
        let block_indices: Vec<usize> = items.iter().map(|it| it.block_idx).collect();

        let can_prev = current_idx.is_some_and(|c| c > 0);
        let can_next = current_idx.is_some_and(|c| c + 1 < items.len()) && !self.auto_scroll;
        let show_nav_buttons = is_hovered;
        let rail_opacity = if has_persistent_gutter || is_hovered {
            1.0
        } else {
            0.22
        };

        // Compute centered vertical origin for positioning the preview card cleanly.
        let rail_center_top = ((viewport_h - rail_h) / 2.0).max(40.0);
        let rail_bounds_cell = self.minimap_rail_bounds.clone();
        let rail_bounds_for_move = self.minimap_rail_bounds.clone();
        let rail_bounds_for_click = self.minimap_rail_bounds.clone();

        let marks_el = (0..mark_count).map(|m_idx| {
            let frac = if mark_count <= 1 {
                0.0
            } else {
                (m_idx as f32) / ((mark_count - 1) as f32)
            };
            let top_px = frac * (rail_h - 3.0).max(0.0);
            let width_px = fisheye_width_px(m_idx, active_mark_idx);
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

            Some(
                v_flex()
                    .id("minimap-preview-card")
                    .absolute()
                    .left(px(left_offset_px + 36.0))
                    .top(px(card_top))
                    .w(px(300.0))
                    .px_3()
                    .py_2p5()
                    .gap_1()
                    .rounded(crate::design::radius::LG)
                    .bg(if is_dark { p.panel } else { p.bg })
                    .border_1()
                    .border_color(p.line)
                    .shadow(crate::design::shadow::popover(is_dark))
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
                            .when(item.steered, |row| {
                                row.child(
                                    div()
                                        .text_size(px(10.0))
                                        .text_color(p.muted)
                                        .child("↳ Steered"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .truncate()
                            .child(item.user_preview.clone()),
                    )
                    .when_some(item.assistant_preview.clone(), |card, reply| {
                        card.child(
                            div()
                                .w_full()
                                .text_xs()
                                .line_height(px(16.0))
                                .max_h(px(48.0))
                                .overflow_hidden()
                                .text_color(p.muted)
                                .child(reply),
                        )
                    }),
            )
        });

        Some(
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
                            if this.minimap_rail_hovered != *hovered {
                                this.minimap_rail_hovered = *hovered;
                                if !*hovered {
                                    this.minimap_hover_idx = None;
                                }
                                cx.notify();
                            }
                        }))
                        // Previous turn button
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
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.step_chapter(-1, cx);
                                        }))
                                })
                                .text_size(px(11.0))
                                .text_color(p.muted)
                                .child("↑"),
                        )
                        // Interactive tick strip
                        .child(
                            div()
                                .id("timeline-minimap-strip")
                                .relative()
                                .w(px(strip_w))
                                .h(px(rail_h))
                                .cursor_pointer()
                                .on_mouse_move(cx.listener(
                                    move |this, ev: &gpui_kit::MouseMoveEvent, _, cx| {
                                        if let Some((top_y, h)) = rail_bounds_for_move.get() {
                                            let next = resolve_index_from_pointer(
                                                item_count,
                                                top_y,
                                                h,
                                                ev.position.y.as_f32(),
                                            );
                                            if this.minimap_hover_idx != next {
                                                this.minimap_hover_idx = next;
                                                cx.notify();
                                            }
                                        }
                                    },
                                ))
                                .on_mouse_down(MouseButton::Left, |_, window, _| {
                                    window.prevent_default();
                                })
                                .on_click(cx.listener(
                                    move |this, ev: &gpui_kit::ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        let idx = rail_bounds_for_click
                                            .get()
                                            .and_then(|(top_y, h)| {
                                                resolve_index_from_pointer(
                                                    item_count,
                                                    top_y,
                                                    h,
                                                    ev.position().y.as_f32(),
                                                )
                                            })
                                            .or(this.minimap_hover_idx);
                                        if let Some(i) = idx
                                            && let Some(&b_idx) = block_indices.get(i)
                                        {
                                            this.jump_to_block(b_idx, cx);
                                        }
                                    },
                                ))
                                // Measure rail bounds during prepaint for exact pointer mapping.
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
                                    .size_full(),
                                )
                                .children(marks_el),
                        )
                        // Next turn button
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
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.step_chapter(1, cx);
                                        }))
                                })
                                .text_size(px(11.0))
                                .text_color(p.muted)
                                .child("↓"),
                        ),
                )
                .when_some(preview_card, |root, card| root.child(card)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_block(text: &str) -> ChatBlock {
        ChatBlock::User {
            key: None,
            text: text.to_string(),
            images: Vec::new(),
            msg_index: None,
            steered: false,
        }
    }

    fn assistant_block(id: usize, text: &str) -> ChatBlock {
        ChatBlock::Assistant {
            id,
            key: format!("a-{id}"),
            raw_text: text.to_string(),
            text: text.to_string(),
            guard_notes: Vec::new(),
            msg_index: None,
        }
    }

    #[test]
    fn strip_markdown_preview_cleans_headings_links_and_fences() {
        let md = "## Summary\n- Checked **[mod.rs](file:///tmp/mod.rs)** and `minimap.rs`.\n```rust\nlet x = 1;\n```\n> Ready to ship.";
        let clean = strip_markdown_preview(md, 200);
        assert_eq!(clean, "Summary Checked mod.rs and minimap.rs. Ready to ship.");
    }

    #[test]
    fn derive_minimap_items_pairs_each_turn_with_final_assistant_reply() {
        let blocks = vec![
            user_block("First question"),
            assistant_block(1, "Intermediate note"),
            assistant_block(2, "Final **answer** one"),
            user_block("Second question"),
            assistant_block(3, "   "),
            assistant_block(4, "Answer two"),
        ];
        let items = derive_minimap_items(&blocks);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].block_idx, 0);
        assert_eq!(items[0].next_block_idx, Some(3));
        assert_eq!(items[0].user_preview, "First question");
        assert_eq!(items[0].assistant_preview.as_deref(), Some("Final answer one"));
        assert_eq!(items[1].block_idx, 3);
        assert_eq!(items[1].next_block_idx, None);
        assert_eq!(items[1].assistant_preview.as_deref(), Some("Answer two"));
    }

    #[test]
    fn mark_density_and_pointer_mapping_stay_within_bounds() {
        assert_eq!(resolve_mark_count(10, 200.0), 10);
        assert_eq!(resolve_mark_count(100, 50.0), 11);
        assert_eq!(resolve_mark_index(0, 100, 11), 0);
        assert_eq!(resolve_mark_index(99, 100, 11), 10);
        assert_eq!(resolve_index_from_pointer(5, 100.0, 80.0, 100.0), Some(0));
        assert_eq!(resolve_index_from_pointer(5, 100.0, 80.0, 140.0), Some(2));
        assert_eq!(resolve_index_from_pointer(5, 100.0, 80.0, 180.0), Some(4));
        assert_eq!(resolve_index_from_pointer(5, 100.0, 80.0, 999.0), Some(4));
    }

    #[test]
    fn visible_turns_tracks_spanning_long_reply() {
        let blocks = vec![
            user_block("Turn 1"),
            assistant_block(1, "Long reply 1"),
            user_block("Turn 2"),
            assistant_block(2, "Reply 2"),
            user_block("Turn 3"),
            assistant_block(3, "Reply 3"),
        ];
        let items = derive_minimap_items(&blocks);
        let mut tops = HashMap::new();
        tops.insert(0, 0.0);
        tops.insert(2, 1000.0);
        tops.insert(4, 1500.0);

        // Viewport is in the middle of Turn 1's long reply (400..900).
        let (in_view, current) =
            resolve_visible_turns(&items, blocks.len(), 0, &tops, 400.0, 900.0, 2000.0);
        assert_eq!(in_view, vec![true, false, false]);
        assert_eq!(current, Some(0));

        // Viewport spans Turn 2 and Turn 3 (950..1600).
        let (in_view, current) =
            resolve_visible_turns(&items, blocks.len(), 0, &tops, 950.0, 1600.0, 2000.0);
        assert_eq!(in_view, vec![true, true, true]);
        assert_eq!(current, Some(1));

        // When Turn 1 is hidden by long-thread turn windowing (`window_start_idx = 2`),
        // only mounted turns (Turn 2 & Turn 3) may be marked in view or current.
        let mut windowed_tops = HashMap::new();
        windowed_tops.insert(2, 0.0);
        windowed_tops.insert(4, 500.0);
        let (in_view, current) = resolve_visible_turns(
            &items,
            blocks.len(),
            2,
            &windowed_tops,
            0.0,
            400.0,
            1000.0,
        );
        assert_eq!(in_view, vec![false, true, false]);
        assert_eq!(current, Some(1));
    }

    #[test]
    fn narrow_gutter_slims_unhovered_minimap_hit_zone() {
        let (_, hit_narrow, _, _) = minimap_layout_widths(0.0, false);
        assert!(hit_narrow <= 18.0);
        let (_, hit_narrow_hover, _, _) = minimap_layout_widths(0.0, true);
        assert!(hit_narrow_hover > hit_narrow);
        let (_, hit_wide, _, _) = minimap_layout_widths(64.0, false);
        assert!(hit_wide > 40.0);
    }

    #[test]
    fn minimap_fingerprint_changes_on_streaming_tail_update() {
        let mut blocks = vec![user_block("Hi"), assistant_block(1, "Hel")];
        let fp1 = minimap_blocks_fingerprint(&blocks);
        if let Some(ChatBlock::Assistant { text, .. }) = blocks.last_mut() {
            text.push_str("lo world");
        }
        let fp2 = minimap_blocks_fingerprint(&blocks);
        assert_ne!(fp1, fp2);
    }

    #[test]
    fn trailing_minimap_incremental_update_matches_full_derivation() {
        let mut blocks = vec![
            user_block("Turn 1"),
            assistant_block(1, "Reply 1"),
            user_block("Turn 2"),
            assistant_block(2, "Streaming "),
        ];
        let initial = derive_minimap_items(&blocks);
        if let Some(ChatBlock::Assistant { text, .. }) = blocks.last_mut() {
            text.push_str("**bold** output");
        }
        let updated = try_update_trailing_minimap_item(&initial, &blocks)
            .expect("incremental trailing update should succeed");
        assert_eq!(updated, derive_minimap_items(&blocks));

        // Saturated preview (>240 chars) stays identical on further appends, and resets cleanly if truncated.
        let long_prefix = "word ".repeat(60);
        if let Some(ChatBlock::Assistant { text, .. }) = blocks.last_mut() {
            *text = long_prefix.clone();
        }
        let saturated = try_update_trailing_minimap_item(&updated, &blocks).unwrap();
        assert_eq!(saturated, derive_minimap_items(&blocks));

        if let Some(ChatBlock::Assistant { text, .. }) = blocks.last_mut() {
            text.push_str("trailing extra tokens");
        }
        let saturated_again = try_update_trailing_minimap_item(&saturated, &blocks).unwrap();
        assert_eq!(saturated_again, derive_minimap_items(&blocks));

        // Mid-stream reset to short text must not keep stale saturated preview.
        if let Some(ChatBlock::Assistant { text, .. }) = blocks.last_mut() {
            *text = "fresh retry".into();
        }
        let after_reset = try_update_trailing_minimap_item(&saturated_again, &blocks).unwrap();
        assert_eq!(after_reset, derive_minimap_items(&blocks));
    }
}
