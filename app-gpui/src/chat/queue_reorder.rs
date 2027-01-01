//! Reordering queued follow-ups (move up / move down buttons and drag-to-reorder rows) and
//! sending one right away ("Send now").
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

/// How "Send now" delivers a queued follow-up while a turn runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SendNowRoute {
    /// The running built-in turn takes it as a steer, like pressing Enter mid-turn.
    Steer,
    /// Stop the running turn, then send it as the next turn.
    StopThenSend,
}

/// Steering only reaches a built-in turn, can't carry turn-scoped secrets, and keeps the
/// running turn's model; anything else stops the turn first.
pub(super) fn send_now_route(
    builtin: bool,
    has_secrets: bool,
    queued_model: &str,
    running_model: Option<&str>,
) -> SendNowRoute {
    if builtin && !has_secrets && running_model == Some(queued_model) {
        SendNowRoute::Steer
    } else {
        SendNowRoute::StopThenSend
    }
}

impl ChatWindow {
    /// Moves a queued follow-up from `from` to `to`, keeping its attachments with it.
    pub(super) fn move_queued_followup(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        if move_item(&mut self.queued_followups, from, to).is_some() {
            cx.notify();
        }
    }

    /// Sends the first queued follow-up (unpausing the queue). If it can't go out right away
    /// (e.g. a model needs room), it goes back to the front and the queue pauses.
    pub(super) fn dispatch_next_queued_followup(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.queue_paused = false;
        if self.queued_followups.is_empty() {
            return false;
        }
        let next = self.queued_followups.remove(0);
        let backup = next.clone();
        self.queued_dispatch_secrets = Some(next.secrets);
        let sent = self.send_or_prompt_room(
            next.raw_text,
            next.display_text,
            next.prompt_text,
            next.images,
            next.referenced_threads,
            next.pasted_texts,
            next.quotes,
            next.active_skill,
            next.model_id,
            false,
            window,
            cx,
        );
        if !sent {
            if self.pending_send.is_none() {
                self.queued_followups.insert(0, backup);
            }
            self.queue_paused = true;
        }
        sent
    }

    /// How "Send now" would deliver queued follow-up `index` right now.
    pub(super) fn send_now_route_for(&self, index: usize) -> SendNowRoute {
        let Some(item) = self.queued_followups.get(index) else {
            return SendNowRoute::StopThenSend;
        };
        send_now_route(
            self.engine == ChatEngine::Builtin,
            !item.secrets.is_empty(),
            &item.model_id,
            self.selected_model.as_deref(),
        )
    }

    /// "Send now" on a queued row: sends that follow-up next, with its images, secrets, skill
    /// and model. A running built-in turn takes it as a steer when it can; otherwise the turn
    /// is stopped and the message goes out as soon as it has ended.
    pub(super) fn send_queued_followup_now(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index >= self.queued_followups.len() {
            return;
        }
        move_item(&mut self.queued_followups, index, 0);
        if !self.busy {
            self.dispatch_next_queued_followup(window, cx);
            cx.notify();
            return;
        }
        if self.send_now_route_for(0) == SendNowRoute::Steer && !self.sending_pre_turn {
            let item = self.queued_followups.remove(0);
            if self.queued_followups.is_empty() {
                self.queue_paused = false;
            }
            // Like typing mid-turn: a pending tool approval is declined and redirected.
            let _ = self.respond_pending_permission(false, cx);
            self.dispatch_steer(
                item.raw_text,
                item.display_text,
                item.prompt_text,
                item.images,
                item.referenced_threads,
                item.pasted_texts,
                item.quotes,
                item.model_id,
                window,
                cx,
            );
            return;
        }
        self.send_queued_after_stop = self.selected_project.clone().zip(self.active_session.clone());
        self.stop_current(cx);
        if !self.busy {
            // Stopped before the turn reached the harness: nothing more to wait for.
            self.send_queued_after_stop = None;
            self.dispatch_next_queued_followup(window, cx);
        }
        cx.notify();
    }

    /// At the end of a turn: whether "Send now" is waiting for this thread's turn to end.
    pub(super) fn take_send_queued_after_stop(&mut self) -> bool {
        let Some(key) = self.send_queued_after_stop.take() else {
            return false;
        };
        let here = self.selected_project.as_deref() == Some(key.0.as_str())
            && self.active_session.as_deref() == Some(key.1.as_str());
        if !here {
            // Another thread's turn ended; keep waiting for ours.
            self.send_queued_after_stop = Some(key);
        }
        here && !self.queued_followups.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::{SendNowRoute, move_item, send_now_route};

    #[test]
    fn send_now_steers_only_when_a_steer_carries_everything() {
        assert_eq!(send_now_route(true, false, "m", Some("m")), SendNowRoute::Steer);
        // Secrets only apply to a fresh turn.
        assert_eq!(send_now_route(true, true, "m", Some("m")), SendNowRoute::StopThenSend);
        // A different model needs a new turn.
        assert_eq!(send_now_route(true, false, "m2", Some("m")), SendNowRoute::StopThenSend);
        assert_eq!(send_now_route(true, false, "m", None), SendNowRoute::StopThenSend);
        // ACP harnesses can't be steered.
        assert_eq!(send_now_route(false, false, "m", Some("m")), SendNowRoute::StopThenSend);
    }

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
