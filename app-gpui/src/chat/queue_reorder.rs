//! Reordering queued follow-ups: move up / move down buttons and drag-to-reorder rows.
//!
//! Each `QueuedFollowup` is moved as a whole, so its images, pasted text, quotes, secrets, skill
//! and model choice always travel with the message.

use super::*;

/// Moves `items[from]` so it ends up at index `to` (clamped to the last slot).
/// Returns the new index when the order actually changed.
pub(super) fn move_item<T>(items: &mut Vec<T>, from: usize, to: usize) -> Option<usize> {
    if from >= items.len() {
        return None;
    }
    let to = to.min(items.len() - 1);
    if from == to {
        return None;
    }
    let item = items.remove(from);
    items.insert(to, item);
    Some(to)
}

/// Drag payload for a queued follow-up row (also renders the floating drag preview).
#[derive(Clone)]
pub(super) struct DraggedQueuedFollowup {
    pub(super) index: usize,
    pub(super) preview: String,
}

impl gpui_kit::Render for DraggedQueuedFollowup {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = crate::theme::palette(is_dark);
        div()
            .px_2p5()
            .py_1p5()
            .max_w(px(320.0))
            .rounded(crate::design::radius::MD)
            .bg(p.panel)
            .shadow(crate::design::shadow::notice(p.accent, is_dark))
            .text_xs()
            .text_color(p.text)
            .truncate()
            .child(self.preview.clone())
    }
}

impl ChatWindow {
    /// Moves a queued follow-up from `from` to `to`, keeping its attachments with it.
    pub(super) fn move_queued_followup(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        if move_item(&mut self.queued_followups, from, to).is_some() {
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::move_item;

    #[test]
    fn moves_up_and_down() {
        let mut v = vec!['a', 'b', 'c', 'd'];
        assert_eq!(move_item(&mut v, 2, 1), Some(1));
        assert_eq!(v, ['a', 'c', 'b', 'd']);
        assert_eq!(move_item(&mut v, 0, 1), Some(1));
        assert_eq!(v, ['c', 'a', 'b', 'd']);
    }

    #[test]
    fn drag_moves_across_several_slots() {
        let mut v = vec![1, 2, 3, 4, 5];
        assert_eq!(move_item(&mut v, 4, 0), Some(0));
        assert_eq!(v, [5, 1, 2, 3, 4]);
        assert_eq!(move_item(&mut v, 0, 3), Some(3));
        assert_eq!(v, [1, 2, 3, 5, 4]);
    }

    #[test]
    fn ignores_noops_and_out_of_range() {
        let mut v = vec![1, 2, 3];
        assert_eq!(move_item(&mut v, 1, 1), None);
        assert_eq!(move_item(&mut v, 3, 0), None);
        // Past-the-end targets clamp to the last slot.
        assert_eq!(move_item(&mut v, 0, 99), Some(2));
        assert_eq!(v, [2, 3, 1]);
        let mut empty: Vec<u8> = Vec::new();
        assert_eq!(move_item(&mut empty, 0, 0), None);
    }
}
