//! Per-turn token stats footer on finished assistant replies (local harness).
//!
//! When the built-in harness reports a turn's [`TurnMetrics`], they are pinned to that turn's
//! final reply block so the transcript can show a quiet line such as
//! `12.4k in · 3.1k cached · 812 out · 38.2 tok/s · 4.2s` beside the reply actions.
//! Only fields the harness actually measured are shown. The backend saves each turn's stats with
//! the chat (keyed by the reply's message index), so footers survive restarts; the
//! "Hide/Show token stats" choice is a setting.

use super::*;

/// Turn stats for the open chat.
#[derive(Clone, Debug, Default)]
pub(super) struct TurnStatsMap {
    /// Turns finished in this window, keyed by the final assistant block's id (block ids are
    /// never reused): the reply may not know its message index yet.
    live: HashMap<usize, TurnMetrics>,
    /// Stats saved with the chat, keyed by the reply's message index.
    saved: HashMap<usize, TurnMetrics>,
}

impl TurnStatsMap {
    pub(super) fn clear(&mut self) {
        self.live.clear();
        self.saved.clear();
    }

    pub(super) fn set_saved(&mut self, saved: HashMap<usize, TurnMetrics>) {
        self.saved = saved;
    }

    pub(super) fn insert_saved(&mut self, msg_index: usize, metrics: TurnMetrics) {
        self.saved.insert(msg_index, metrics);
    }

    fn get(&self, block_id: usize, msg_index: Option<usize>) -> Option<&TurnMetrics> {
        self.live
            .get(&block_id)
            .or_else(|| self.saved.get(&msg_index?))
    }
}

/// The block that should carry stats for the turn that just ended: the last assistant reply
/// with text after the most recent user prompt.
pub(super) fn turn_stats_anchor(blocks: &[ChatBlock]) -> Option<usize> {
    for block in blocks.iter().rev() {
        match block {
            ChatBlock::User { .. } => return None,
            ChatBlock::Assistant { id, text, .. } if !text.trim().is_empty() => return Some(*id),
            _ => {}
        }
    }
    None
}

/// Short footer line, e.g. `12.4k in · 3.1k cached · 812 out · 38.2 tok/s · 4.2s`.
pub(super) fn format_turn_stats(m: &TurnMetrics) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if m.prompt_tokens > 0 {
        parts.push(format!("{} in", crate::format::format_tokens_compact(m.prompt_tokens)));
    }
    if m.cached_tokens > 0 {
        parts.push(format!(
            "{} cached",
            crate::format::format_tokens_compact(m.cached_tokens)
        ));
    }
    if m.completion_tokens > 0 {
        parts.push(format!(
            "{} out",
            crate::format::format_tokens_compact(m.completion_tokens)
        ));
    }
    if parts.is_empty() {
        return None;
    }
    if let Some(tps) = m.tokens_per_sec() {
        parts.push(format!("{tps:.1} tok/s"));
    }
    if m.elapsed_ms > 0 {
        parts.push(crate::format::format_duration_ms(m.elapsed_ms));
    }
    Some(parts.join(" · "))
}

/// Longer hover text explaining the footer numbers.
pub(super) fn turn_stats_tooltip(m: &TurnMetrics) -> String {
    let mut lines = vec![format!(
        "Input: {} tokens across {} model call{}",
        m.prompt_tokens,
        m.steps,
        if m.steps == 1 { "" } else { "s" }
    )];
    if m.cached_tokens > 0 {
        let pct = m
            .cache_hit_percent()
            .map(|p| format!(" ({p}%)"))
            .unwrap_or_default();
        lines.push(format!("Reused from cache: {} tokens{pct}", m.cached_tokens));
    }
    lines.push(format!("Output: {} tokens", m.completion_tokens));
    if m.llm_ms > 0 {
        lines.push(format!(
            "Model time: {}",
            crate::format::format_duration_ms(m.llm_ms)
        ));
    }
    if m.tool_ms > 0 {
        lines.push(format!(
            "Tool time: {}",
            crate::format::format_duration_ms(m.tool_ms)
        ));
    }
    lines.join("\n")
}

impl ChatWindow {
    /// Pins a finished turn's metrics to its final reply.
    pub(super) fn record_turn_stats(&mut self, metrics: &TurnMetrics) {
        if let Some(id) = turn_stats_anchor(&self.blocks) {
            self.turn_stats.live.insert(id, metrics.clone());
        }
    }

    /// Footer label and tooltip for an assistant block, when stats are known and shown.
    pub(super) fn turn_stats_footer(
        &self,
        block_id: usize,
        msg_index: Option<usize>,
    ) -> Option<(String, String)> {
        if !self.show_turn_stats || self.tool_visibility == turn_folding::ToolCallVisibility::Zen {
            return None;
        }
        let m = self.turn_stats.get(block_id, msg_index)?;
        Some((format_turn_stats(m)?, turn_stats_tooltip(m)))
    }

    pub(super) fn toggle_turn_stats(&mut self, cx: &mut Context<Self>) {
        self.show_turn_stats = !self.show_turn_stats;
        if let Err(e) = self.backend.app.set_show_turn_stats(self.show_turn_stats) {
            tracing::warn!("failed to save the token stats setting: {e:#}");
        }
        self.show_toast(
            if self.show_turn_stats {
                "Showing token stats under replies".into()
            } else {
                "Hiding token stats under replies".into()
            },
            None,
            cx,
        );
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(prompt: u64, cached: u64, completion: u64, llm_ms: u64, elapsed_ms: u64) -> TurnMetrics {
        TurnMetrics {
            steps: 2,
            prompt_tokens: prompt,
            cached_tokens: cached,
            completion_tokens: completion,
            llm_ms,
            elapsed_ms,
            ..TurnMetrics::default()
        }
    }

    fn user() -> ChatBlock {
        ChatBlock::User {
            key: None,
            text: "hi".into(),
            images: Vec::new(),
            msg_index: None,
            steered: false,
        }
    }

    fn assistant(id: usize, text: &str) -> ChatBlock {
        ChatBlock::Assistant {
            id,
            key: format!("a{id}"),
            raw_text: text.into(),
            text: text.into(),
            guard_notes: Vec::new(),
            msg_index: None,
        }
    }

    #[test]
    fn formats_only_measured_fields() {
        let full = metrics(12_400, 3_100, 812, 21_250, 4_200);
        assert_eq!(
            format_turn_stats(&full).as_deref(),
            Some("12.4k in · 3.1k cached · 812 out · 38.2 tok/s · 4.2s")
        );
        let no_cache = metrics(950, 0, 40, 0, 0);
        assert_eq!(format_turn_stats(&no_cache).as_deref(), Some("950 in · 40 out"));
        assert_eq!(format_turn_stats(&TurnMetrics::default()), None);
        // Timing alone is not a token footer.
        assert_eq!(format_turn_stats(&metrics(0, 0, 0, 500, 900)), None);
    }

    #[test]
    fn tooltip_mentions_cache_share_and_calls() {
        let tip = turn_stats_tooltip(&metrics(1_000, 250, 10, 2_000, 3_000));
        assert!(tip.contains("1000 tokens across 2 model calls"));
        assert!(tip.contains("Reused from cache: 250 tokens (25%)"));
        assert!(tip.contains("Model time: 2.0s"));
    }

    #[test]
    fn anchors_to_last_reply_of_current_turn() {
        let blocks = vec![user(), assistant(1, "first"), user(), assistant(2, "a"), assistant(3, "final")];
        assert_eq!(turn_stats_anchor(&blocks), Some(3));
        let blank_tail = vec![user(), assistant(4, "answer"), assistant(5, "   ")];
        assert_eq!(turn_stats_anchor(&blank_tail), Some(4));
        let no_reply = vec![assistant(1, "old"), user()];
        assert_eq!(turn_stats_anchor(&no_reply), None);
    }
}
