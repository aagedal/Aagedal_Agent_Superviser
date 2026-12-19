//! Streaming repetition-loop detector for local LLM SSE responses.
//!
//! Local models occasionally enter degenerate generation loops—repeating the same
//! sentence, reasoning fragment, or multi-line cycle until context or `max_tokens`
//! exhaustion. Running this lightweight detector inside the guard proxy protects
//! every connected harness (OpenCode, Pi, Codex CLI, Claude Code, etc.) and lets
//! the proxy drop the upstream connection immediately so `llama-server` /
//! `mlx_lm.server` stops burning compute.

use std::collections::VecDeque;

/// Maximum bytes retained in the sliding tail buffer.
const MAX_TAIL_BYTES: usize = 8 * 1024;
/// Trim threshold before slicing back to `MAX_TAIL_BYTES` (amortizes memmove).
const TRIM_TAIL_BYTES: usize = 10 * 1024;
/// Maximum recent normalized substantive lines retained for line/cycle checks.
const MAX_RECENT_LINES: usize = 24;
/// Minimum normalized length for a line to count toward line-level repetition.
const MIN_LINE_CHARS: usize = 24;
/// Minimum normalized length for a line inside a fenced code block.
const MIN_CODE_LINE_CHARS: usize = 30;
/// Cap on a single buffered line without newlines.
const MAX_LINE_BUF_BYTES: usize = 2048;

/// Minimum candidate period (in chars) for tail-period detection.
const MIN_TAIL_PERIOD: usize = 16;
/// Maximum candidate period (in chars) for tail-period detection.
const MAX_TAIL_PERIOD: usize = 320;
/// Number of trailing chars inspected during tail-period scans.
const TAIL_SCAN_CHARS: usize = 2048;
/// Minimum new chars between tail-period scans (keeps streaming overhead negligible).
const TAIL_CHECK_STRIDE: usize = 32;

/// Classification of a detected repetition loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepetitionKind {
    /// Same substantive line repeated consecutively.
    RepeatedLine,
    /// Multi-line cycle (2–4 lines) repeating consecutively.
    RepeatedCycle,
    /// Inline substring/sentence period repeating consecutively at the stream tail.
    RepeatedTail,
}

/// Details of a detected runaway repetition loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepetitionHit {
    pub kind: RepetitionKind,
    pub unit_chars: usize,
    pub repeats: usize,
}

impl RepetitionHit {
    /// Human-readable notice appended before terminating the stream.
    pub fn notice(&self, channel: &str) -> String {
        format!(
            "[guard] stopped runaway repetition loop in {channel} ({} repeats of ~{} chars)",
            self.repeats, self.unit_chars
        )
    }
}

/// Incremental, UTF-8-safe repetition detector for a single text stream channel
/// (such as `content` or `reasoning`).
#[derive(Debug, Default)]
pub struct RepetitionDetector {
    tail: String,
    line_buf: String,
    recent_lines: VecDeque<String>,
    /// Active Markdown code fence delimiter (`b'\`'` or `b'~'`) and opening length (`>= 3`).
    code_fence: Option<(u8, usize)>,
    chars_since_tail_check: usize,
    /// Reusable char scratch buffer for `check_tail_period` (avoids 8 KiB heap allocations every 32 chars).
    scratch_chars: Vec<char>,
    triggered: Option<RepetitionHit>,
}

impl RepetitionDetector {
    pub fn new() -> Self {
        Self::default()
    }

    fn in_code_fence(&self) -> bool {
        self.code_fence.is_some()
    }

    /// Returns the latched hit if this detector has already tripped.
    pub fn triggered(&self) -> Option<&RepetitionHit> {
        self.triggered.as_ref()
    }

    /// Feeds a streamed text delta. Returns `Some(hit)` on the first chunk that
    /// crosses a high-confidence repetition threshold.
    pub fn feed(&mut self, delta: &str) -> Option<RepetitionHit> {
        if let Some(hit) = &self.triggered {
            return Some(hit.clone());
        }
        if delta.is_empty() {
            return None;
        }

        // Maintain bounded sliding tail on UTF-8 char boundaries.
        self.tail.push_str(delta);
        if self.tail.len() > TRIM_TAIL_BYTES {
            let cut = floor_char_boundary(&self.tail, self.tail.len() - MAX_TAIL_BYTES);
            self.tail.drain(..cut);
        }

        let mut saw_newline = false;
        for ch in delta.chars() {
            self.chars_since_tail_check += 1;
            if ch == '\n' {
                saw_newline = true;
                if let Some(hit) = self.finish_line() {
                    self.triggered = Some(hit.clone());
                    return Some(hit);
                }
            } else if ch != '\r' && self.line_buf.len() < MAX_LINE_BUF_BYTES {
                self.line_buf.push(ch);
            }
        }

        const MIN_NEWLINE_TAIL_STRIDE: usize = 32;
        if (saw_newline && self.chars_since_tail_check >= MIN_NEWLINE_TAIL_STRIDE)
            || self.chars_since_tail_check >= TAIL_CHECK_STRIDE
        {
            self.chars_since_tail_check = 0;
            if let Some(hit) = self.check_tail_period() {
                self.triggered = Some(hit.clone());
                return Some(hit);
            }
        }

        None
    }

    fn finish_line(&mut self) -> Option<RepetitionHit> {
        let raw = std::mem::take(&mut self.line_buf);
        let trimmed = raw.trim();
        let fence_char = trimmed.as_bytes().first().copied().filter(|&b| b == b'`' || b == b'~');
        if let Some(ch) = fence_char {
            let run_len = trimmed.bytes().take_while(|&b| b == ch).count();
            if run_len >= 3 {
                let rest = &trimmed[run_len..];
                match self.code_fence {
                    None => {
                        // Ignore inline code spans like ```inline``` on a single line (backtick fence
                        // info strings cannot contain backticks per CommonMark).
                        if ch != b'`' || !rest.contains('`') {
                            self.code_fence = Some((ch, run_len));
                            return None;
                        }
                    }
                    Some((open_ch, open_len)) => {
                        if ch == open_ch && run_len >= open_len && rest.trim().is_empty() {
                            self.code_fence = None;
                            return None;
                        }
                    }
                }
            }
        }

        let in_code_fence = self.in_code_fence();
        let norm = normalize_whitespace(trimmed);
        let min_len = if in_code_fence { MIN_CODE_LINE_CHARS } else { MIN_LINE_CHARS };
        if norm.chars().count() < min_len || is_exempt_line(&norm) {
            return None;
        }

        if self.recent_lines.len() >= MAX_RECENT_LINES {
            self.recent_lines.pop_front();
        }
        self.recent_lines.push_back(norm);

        // 1. Consecutive identical line check.
        let last = self.recent_lines.back()?;
        let consecutive = self
            .recent_lines
            .iter()
            .rev()
            .take_while(|line| *line == last)
            .count();
        let line_threshold = if in_code_fence { 10 } else { 6 };
        if consecutive >= line_threshold {
            return Some(RepetitionHit {
                kind: RepetitionKind::RepeatedLine,
                unit_chars: last.chars().count(),
                repeats: consecutive,
            });
        }

        // 2. Multi-line cycle check (period 2..=4 lines).
        let n = self.recent_lines.len();
        let min_cycles = if in_code_fence { 6 } else { 4 };
        for period in 2..=4 {
            let needed = period * min_cycles;
            if n < needed {
                continue;
            }
            let cycle_chars: usize = (n - period..n)
                .map(|idx| self.recent_lines[idx].chars().count())
                .sum();
            if cycle_chars < 48 {
                continue;
            }
            let mut matched = true;
            for offset in 0..needed {
                if self.recent_lines[n - 1 - offset] != self.recent_lines[n - 1 - (offset % period)] {
                    matched = false;
                    break;
                }
            }
            if matched {
                return Some(RepetitionHit {
                    kind: RepetitionKind::RepeatedCycle,
                    unit_chars: cycle_chars,
                    repeats: min_cycles,
                });
            }
        }

        None
    }

    fn check_tail_period(&mut self) -> Option<RepetitionHit> {
        let in_code_fence = self.in_code_fence();
        // Fast byte lower bound before populating char buffer.
        let min_bytes = if in_code_fence { 480 } else { 180 };
        if self.tail.len() < min_bytes {
            return None;
        }

        let start = tail_start_for_chars(&self.tail, TAIL_SCAN_CHARS);
        self.scratch_chars.clear();
        self.scratch_chars.extend(self.tail[start..].chars());
        let chars = &self.scratch_chars;
        let n = chars.len();
        let min_chars_floor = if in_code_fence { 480 } else { 140 };
        if n < min_chars_floor {
            return None;
        }

        let last_ch = chars[n - 1];
        for period in MIN_TAIL_PERIOD..=MAX_TAIL_PERIOD {
            let base_repeats = if in_code_fence {
                if period < 60 { 10 } else { 8 }
            } else if period < 32 {
                8
            } else if period < 60 {
                6
            } else {
                4
            };
            if period * base_repeats > n {
                continue;
            }
            // Fast 2-point pre-filter rejects almost all non-periods in O(1).
            if chars[n - 1 - period] != last_ch || chars[n - period] != chars[n - 2 * period] {
                continue;
            }

            let unit = &chars[n - period..n];
            let min_span: usize = if in_code_fence {
                560
            } else if is_non_ascii_dense(unit) {
                140
            } else {
                240
            };
            let required_repeats = base_repeats.max(min_span.div_ceil(period));
            if period * required_repeats > n {
                continue;
            }

            let mut all_match = true;
            for r in 1..required_repeats {
                let slice = &chars[n - (r + 1) * period..n - r * period];
                if slice != unit {
                    all_match = false;
                    break;
                }
            }
            if !all_match {
                continue;
            }
            if !is_substantive_unit(unit) {
                continue;
            }

            // Count any additional repeats already present in the tail for accurate reporting.
            let mut total_repeats = required_repeats;
            while (total_repeats + 1) * period <= n {
                let next_slice = &chars[n - (total_repeats + 1) * period..n - total_repeats * period];
                if next_slice == unit {
                    total_repeats += 1;
                } else {
                    break;
                }
            }
            return Some(RepetitionHit {
                kind: RepetitionKind::RepeatedTail,
                unit_chars: period,
                repeats: total_repeats,
            });
        }

        None
    }
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn tail_start_for_chars(s: &str, max_chars: usize) -> usize {
    let mut count = 0;
    for (idx, _) in s.char_indices().rev() {
        count += 1;
        if count == max_chars {
            return idx;
        }
    }
    0
}

fn normalize_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim().to_string()
}

/// Returns true for structural/decorative lines that legitimately repeat in
/// markdown tables, ASCII rules, JSON arrays, or bullet scaffolding.
fn is_exempt_line(norm: &str) -> bool {
    if norm.starts_with('|') && norm.ends_with('|') {
        return true;
    }
    let pipe_count = norm.chars().filter(|&c| c == '|').count();
    if pipe_count >= 3 {
        return true;
    }
    let mut alnum = 0usize;
    let mut distinct_alpha = [false; 26];
    let mut non_ascii_alpha = 0usize;
    for ch in norm.chars() {
        if ch.is_alphanumeric() {
            alnum += 1;
            if ch.is_ascii_alphabetic() {
                distinct_alpha[(ch.to_ascii_lowercase() as u8 - b'a') as usize] = true;
            } else if ch.is_alphabetic() {
                non_ascii_alpha += 1;
            }
        }
    }
    if alnum < 12 {
        return true;
    }
    let distinct_ascii = distinct_alpha.iter().filter(|&&b| b).count();
    distinct_ascii < 3 && non_ascii_alpha < 6
}

fn is_non_ascii_dense(unit: &[char]) -> bool {
    let non_ascii = unit.iter().filter(|c| !c.is_ascii() && c.is_alphabetic()).count();
    non_ascii * 2 >= unit.len()
}

/// Ensures a repeating tail unit carries real prose/code content rather than
/// whitespace padding, decorative borders, markdown tables, or trivial 2-char patterns.
fn is_substantive_unit(unit: &[char]) -> bool {
    let unit_str: String = unit.iter().collect();
    // If every non-empty line inside the repeating unit is structurally exempt
    // (markdown tables, borders, etc.), do not treat it as a runaway prose loop.
    let non_empty_lines: Vec<String> = unit_str
        .lines()
        .map(normalize_whitespace)
        .filter(|l| !l.is_empty())
        .collect();
    if !non_empty_lines.is_empty() && non_empty_lines.iter().all(|l| is_exempt_line(l)) {
        return false;
    }

    let mut alnum = 0usize;
    let mut pipes = 0usize;
    let mut distinct_ascii = [false; 26];
    let mut non_ascii_alpha = 0usize;
    let mut tokens = 0usize;
    let mut in_token = false;

    for &ch in unit {
        if ch == '|' {
            pipes += 1;
        }
        if ch.is_alphanumeric() {
            alnum += 1;
            if ch.is_ascii_alphabetic() {
                distinct_ascii[(ch.to_ascii_lowercase() as u8 - b'a') as usize] = true;
            } else if ch.is_alphabetic() {
                non_ascii_alpha += 1;
            }
            if !in_token {
                tokens += 1;
                in_token = true;
            }
        } else {
            in_token = false;
        }
    }

    if alnum < 12 {
        return false;
    }
    if pipes >= 3 && pipes * 16 >= unit.len() {
        return false;
    }
    let distinct_count = distinct_ascii.iter().filter(|&&b| b).count();
    if distinct_count < 4 && non_ascii_alpha < 8 {
        return false;
    }
    // Require either multi-word content or substantial non-ASCII (e.g. CJK) text.
    tokens >= 2 || non_ascii_alpha >= 12
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_prose_never_triggers() {
        let mut det = RepetitionDetector::new();
        let paragraphs = [
            "First, inspect the configuration parser in crates/core/src/hub.rs to understand how files are indexed.\n",
            "Second, check how the backend picks companion tables and passes them to llama-server at startup.\n",
            "Third, verify that the settings panel displays badges for installed vision projectors and Engram tables.\n",
            "Finally, run the full workspace test suite and make sure all existing streaming tests stay green.\n",
        ];
        for p in paragraphs {
            for chunk in p.as_bytes().chunks(7) {
                assert!(det.feed(std::str::from_utf8(chunk).unwrap()).is_none());
            }
        }
        assert!(det.triggered().is_none());
    }

    #[test]
    fn catches_inline_sentence_loop() {
        let mut det = RepetitionDetector::new();
        let phrase = "Wait, let me double-check the file path before editing it. ";
        let mut hit = None;
        for _ in 0..10 {
            if let Some(h) = det.feed(phrase) {
                hit = Some(h);
                break;
            }
        }
        let hit = hit.expect("should catch inline sentence repetition loop");
        assert_eq!(hit.kind, RepetitionKind::RepeatedTail);
        assert!(hit.repeats >= 4);
    }

    #[test]
    fn catches_consecutive_repeated_lines() {
        let mut det = RepetitionDetector::new();
        let line = "I should check the build output again to be completely sure.\n";
        let mut hit = None;
        for _ in 0..8 {
            if let Some(h) = det.feed(line) {
                hit = Some(h);
                break;
            }
        }
        let hit = hit.expect("should catch consecutive repeated lines");
        assert!(matches!(hit.kind, RepetitionKind::RepeatedLine | RepetitionKind::RepeatedTail));
    }

    #[test]
    fn catches_two_line_alternating_cycle() {
        let mut det = RepetitionDetector::new();
        let cycle = "Let me check the first function implementation carefully.\nActually, let me re-read the caller before making changes.\n";
        let mut hit = None;
        for _ in 0..6 {
            if let Some(h) = det.feed(cycle) {
                hit = Some(h);
                break;
            }
        }
        let hit = hit.expect("should catch 2-line alternating loop");
        assert!(matches!(hit.kind, RepetitionKind::RepeatedCycle | RepetitionKind::RepeatedTail));
    }

    #[test]
    fn ignores_markdown_tables_and_borders() {
        let mut det = RepetitionDetector::new();
        for _ in 0..20 {
            assert!(det.feed("| Column A | Column B | Column C |\n").is_none());
            assert!(det.feed("| -------- | -------- | -------- |\n").is_none());
        }
        for _ in 0..30 {
            assert!(det.feed("========================================\n").is_none());
        }
        assert!(det.triggered().is_none());
    }

    #[test]
    fn tolerates_normal_repetitive_code_in_fence_but_catches_runaway_loop() {
        let mut det = RepetitionDetector::new();
        assert!(det.feed("```rust\n").is_none());
        // 5 similar lines inside code block should NOT trigger.
        for _ in 0..5 {
            assert!(det.feed("    assert_eq!(parse_token(\"alpha\"), Ok(Token::Alpha));\n").is_none());
        }
        assert!(det.feed("```\n").is_none());

        // 12 identical lines inside a code block SHOULD trigger.
        let mut det2 = RepetitionDetector::new();
        assert!(det2.feed("```rust\n").is_none());
        let mut hit = None;
        for _ in 0..14 {
            if let Some(h) = det2.feed("    // TODO: implement the remaining handler logic here\n") {
                hit = Some(h);
                break;
            }
        }
        assert!(hit.is_some(), "should catch extreme runaway loop inside code fence");
    }

    #[test]
    fn catches_cjk_repetition_loop_utf8_safely() {
        let mut det = RepetitionDetector::new();
        let phrase = "我们需要再次检查配置文件中的参数是否正确设置。";
        let mut hit = None;
        for _ in 0..12 {
            for ch in phrase.chars() {
                let mut buf = [0u8; 4];
                if let Some(h) = det.feed(ch.encode_utf8(&mut buf)) {
                    hit = Some(h);
                    break;
                }
            }
            if hit.is_some() {
                break;
            }
        }
        assert!(hit.is_some(), "should catch CJK repetition loop without UTF-8 panics");
    }

    #[test]
    fn catches_short_period_tail_loop_and_ignores_inline_backticks() {
        let mut det = RepetitionDetector::new();
        // Single-line inline code span must not toggle `in_code_fence`.
        assert!(det.feed("Use ```inline``` syntax.\n").is_none());
        assert!(!det.in_code_fence());
        // 20-char period (16..30 range) repeating past min_span (240 chars) must trigger.
        let unit = "wait let me rethink ";
        assert_eq!(unit.chars().count(), 20);
        let mut hit = None;
        for _ in 0..16 {
            if let Some(h) = det.feed(unit) {
                hit = Some(h);
                break;
            }
        }
        assert!(hit.is_some(), "expected 20-char repeating tail loop to trigger");
    }
}
