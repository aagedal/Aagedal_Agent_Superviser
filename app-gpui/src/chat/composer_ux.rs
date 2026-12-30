//! Composer ergonomics & fast thread switching (T3 Code-inspired):
//! - Prompt Stash (`⌘S` in composer) with interactive stash drawer
//! - Large-Paste-to-Attachment guard (`>= 32 KiB` pasted text becomes a compact chip)
//! - Queue edit pop (`⌥↑` pulls most recently queued follow-up into composer without losing draft)
//! - Background Start & Send-and-Next (`⌘↵` on draft / idle thread)
//! - Visual `Ctrl+Tab` Recent Thread Switcher overlay

use super::*;

pub(super) const LARGE_PASTE_THRESHOLD_BYTES: usize = 32 * 1024;
pub(super) const MAX_STASHED_PROMPTS: usize = 50;

/// A masked secret attached in the composer (via paste-time API-key detection or `/secret`).
/// Raw values are never serialized to chat transcripts or shown in chat history.
#[derive(Clone)]
pub(super) struct ComposerSecret {
    pub(super) id: usize,
    pub(super) name: String,
    pub(super) value: String,
    pub(super) kind_label: &'static str,
    pub(super) is_onepassword_ref: bool,
}

impl std::fmt::Debug for ComposerSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ComposerSecret")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("value", &"<redacted>")
            .field("kind_label", &self.kind_label)
            .field("is_onepassword_ref", &self.is_onepassword_ref)
            .finish()
    }
}

impl ComposerSecret {
    pub(super) fn masked_preview(&self) -> String {
        if self.is_onepassword_ref || self.value.trim().starts_with("op://") {
            let trimmed = self.value.trim();
            if trimmed.chars().count() <= 24 {
                return trimmed.to_string();
            }
            let tail: String = trimmed
                .chars()
                .rev()
                .take(16)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            return format!("op://…{tail}");
        }
        let chars: Vec<char> = self.value.chars().collect();
        if chars.len() <= 6 {
            "••••••".to_string()
        } else {
            let tail: String = chars[chars.len() - 4..].iter().collect();
            format!("••••{tail}")
        }
    }

    pub(super) fn to_turn_secret(&self) -> superviser_backend::TurnSecret {
        superviser_backend::TurnSecret {
            name: self.name.clone(),
            value: self.value.clone(),
            is_onepassword_ref: self.is_onepassword_ref,
        }
    }
}

/// Inspects a single-line clipboard paste and returns `(default_env_name, value, kind_label, is_op_ref)`
/// when the text matches a well-known API key, token, or 1Password `op://` reference.
pub(super) fn detect_pasted_secret(text: &str) -> Option<(String, String, &'static str, bool)> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.contains('\n') || trimmed.contains('\r')
    {
        return None;
    }

    // Support `KEY=VALUE` or `export KEY=VALUE` single-line pastes when VALUE is a recognized secret.
    let without_export = trimmed
        .strip_prefix("export ")
        .map(str::trim_start)
        .unwrap_or(trimmed);
    if let Some((lhs, rhs)) = without_export.split_once('=') {
        let name = lhs.trim();
        let val = rhs.trim().trim_matches('"').trim_matches('\'');
        if superviser_backend::validate_secret_env_name(name).is_ok()
            && let Some((_, clean_val, kind, is_op)) = classify_secret_token(val)
        {
            return Some((name.to_string(), clean_val, kind, is_op));
        }
    }

    classify_secret_token(trimmed)
}

fn classify_secret_token(raw: &str) -> Option<(String, String, &'static str, bool)> {
    let token = raw.trim();
    if token.is_empty() || token.chars().any(char::is_whitespace) {
        return None;
    }
    if let Some(rest) = token.strip_prefix("op://") {
        let segs: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        if segs.len() >= 3 {
            let derived = sanitize_env_name(segs.last().copied().unwrap_or("OP_SECRET"));
            return Some((derived, token.to_string(), "1Password ref", true));
        }
        return None;
    }
    let looks_token_chars = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !looks_token_chars(token) {
        return None;
    }
    if token.starts_with("sk-ant-") && token.len() >= 24 {
        return Some(("ANTHROPIC_API_KEY".into(), token.into(), "Anthropic key", false));
    }
    if token.starts_with("sk-or-v1-") && token.len() >= 24 {
        return Some(("OPENROUTER_API_KEY".into(), token.into(), "OpenRouter key", false));
    }
    if (token.starts_with("sk-proj-") && token.len() >= 24)
        || (token.starts_with("sk-") && token.len() >= 32)
    {
        return Some(("OPENAI_API_KEY".into(), token.into(), "OpenAI key", false));
    }
    if (token.starts_with("ghp_")
        || token.starts_with("gho_")
        || token.starts_with("ghu_")
        || token.starts_with("ghs_"))
        && token.len() >= 24
    {
        return Some(("GITHUB_TOKEN".into(), token.into(), "GitHub token", false));
    }
    if token.starts_with("github_pat_") && token.len() >= 32 {
        return Some(("GITHUB_TOKEN".into(), token.into(), "GitHub PAT", false));
    }
    if token.starts_with("hf_") && token.len() >= 20 {
        return Some(("HF_TOKEN".into(), token.into(), "Hugging Face token", false));
    }
    if token.starts_with("AIza") && token.len() >= 30 {
        return Some(("GOOGLE_API_KEY".into(), token.into(), "Google API key", false));
    }
    if (token.starts_with("xoxb-") || token.starts_with("xoxp-")) && token.len() >= 24 {
        return Some(("SLACK_TOKEN".into(), token.into(), "Slack token", false));
    }
    None
}

fn sanitize_env_name(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_uppercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    let candidate = if trimmed.is_empty()
        || trimmed.chars().next().is_some_and(|c| c.is_ascii_digit())
    {
        format!("OP_{trimmed}")
    } else {
        trimmed
    };
    if superviser_backend::validate_secret_env_name(&candidate).is_ok() {
        candidate
    } else {
        "OP_SECRET".into()
    }
}

pub(super) enum ParsedSecretSlash {
    Clear,
    Attach {
        name: String,
        value: String,
        kind_label: &'static str,
        is_onepassword_ref: bool,
    },
}

/// Parses `/secret` arguments:
/// - `/secret clear`
/// - `/secret NAME=VALUE`
/// - `/secret NAME VALUE` (including `op://vault/item/field`)
/// - `/secret <recognized-key-or-op-ref>`
pub(super) fn parse_secret_slash_arg(arg: &str) -> Result<ParsedSecretSlash, String> {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return Err(
            "Usage: `/secret NAME=VALUE`, `/secret NAME op://vault/item/field`, or `/secret clear`."
                .into(),
        );
    }
    if trimmed.eq_ignore_ascii_case("clear") {
        return Ok(ParsedSecretSlash::Clear);
    }
    if let Some((lhs, rhs)) = trimmed.split_once('=') {
        let name = lhs.trim();
        let value = rhs.trim().trim_matches('"').trim_matches('\'');
        if value.is_empty() {
            return Err(format!("Provide a non-empty value for `{name}`."));
        }
        superviser_backend::validate_secret_env_name(name).map_err(|e| e.to_string())?;
        let is_op = value.starts_with("op://");
        let kind_label = if is_op {
            "1Password ref"
        } else {
            classify_secret_token(value)
                .map(|(_, _, k, _)| k)
                .unwrap_or("Secret")
        };
        return Ok(ParsedSecretSlash::Attach {
            name: name.to_string(),
            value: value.to_string(),
            kind_label,
            is_onepassword_ref: is_op,
        });
    }
    if let Some((name, rest)) = trimmed.split_once(char::is_whitespace) {
        let name = name.trim();
        let value = rest.trim().trim_matches('"').trim_matches('\'');
        if !value.is_empty() && superviser_backend::validate_secret_env_name(name).is_ok() {
            let is_op = value.starts_with("op://");
            let kind_label = if is_op {
                "1Password ref"
            } else {
                classify_secret_token(value)
                    .map(|(_, _, k, _)| k)
                    .unwrap_or("Secret")
            };
            return Ok(ParsedSecretSlash::Attach {
                name: name.to_string(),
                value: value.to_string(),
                kind_label,
                is_onepassword_ref: is_op,
            });
        }
    }
    if let Some((name, value, kind_label, is_onepassword_ref)) = detect_pasted_secret(trimmed) {
        return Ok(ParsedSecretSlash::Attach {
            name,
            value,
            kind_label,
            is_onepassword_ref,
        });
    }
    Err("Use `/secret NAME=VALUE` (or `/secret NAME op://vault/item/field`).".into())
}

pub(super) fn unique_secret_name(base: &str, existing: &[ComposerSecret]) -> String {
    if !existing.iter().any(|s| s.name == base) {
        return base.to_string();
    }
    for n in 2..=99 {
        let candidate = format!("{base}_{n}");
        if !existing.iter().any(|s| s.name == candidate) {
            return candidate;
        }
    }
    format!("{base}_{}", existing.len() + 1)
}

/// Appends safe masked secret metadata (variable names only, NEVER raw values) onto display and
/// prompt strings so the model knows which `$VAR` names are available for sandboxed commands.
pub(super) fn append_secret_markers(
    base_display: &str,
    base_prompt: &str,
    secrets: &[ComposerSecret],
) -> (String, String) {
    if secrets.is_empty() {
        return (base_display.to_string(), base_prompt.to_string());
    }
    let names_display: Vec<String> = secrets.iter().map(|s| format!("🔒 ${}", s.name)).collect();
    let names_prompt: Vec<String> = secrets.iter().map(|s| format!("${}", s.name)).collect();

    let display = if base_display.trim().is_empty() {
        format!("[Attached secrets: {}]", names_display.join(", "))
    } else {
        format!("{base_display}\n\n[Attached secrets: {}]", names_display.join(", "))
    };
    let secret_note = format!(
        "<attached_secrets>\nThe user securely attached these turn-scoped environment variables for sandboxed shell commands: {}.\nReference them as $NAME in shell commands without echoing or logging their values.\n</attached_secrets>",
        names_prompt.join(", ")
    );
    let prompt = if base_prompt.trim().is_empty() {
        secret_note
    } else {
        format!("{base_prompt}\n\n{secret_note}")
    };
    (display, prompt)
}

#[derive(Clone, Debug)]
pub(super) struct PastedTextAttachment {
    pub(super) id: usize,
    pub(super) label: String,
    pub(super) line_count: usize,
    pub(super) byte_len: usize,
    pub(super) content: String,
}

impl PastedTextAttachment {
    pub(super) fn from_text(id: usize, content: String) -> Self {
        let byte_len = content.len();
        let line_count = content.lines().count().max(1);
        let first_line = content
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("Pasted text");
        let snippet: String = first_line.chars().take(34).collect();
        let label = if first_line.chars().count() > 34 {
            format!("{}…", snippet.trim_end())
        } else {
            snippet
        };
        Self {
            id,
            label,
            line_count,
            byte_len,
            content,
        }
    }

    pub(super) fn size_label(&self) -> String {
        if self.byte_len >= 1024 * 1024 {
            format!("{:.1} MB", self.byte_len as f64 / (1024.0 * 1024.0))
        } else {
            format!("{} KB", self.byte_len.div_ceil(1024))
        }
    }
}

/// Formats pasted text attachments cleanly onto the prompt text sent to the model.
pub(super) fn append_pasted_attachments(
    base_display: &str,
    base_prompt: &str,
    attachments: &[PastedTextAttachment],
) -> (String, String) {
    if attachments.is_empty() {
        return (base_display.to_string(), base_prompt.to_string());
    }
    let mut display_parts = Vec::new();
    let mut prompt_parts = Vec::new();
    if !base_display.trim().is_empty() {
        display_parts.push(base_display.to_string());
    }
    if !base_prompt.trim().is_empty() {
        prompt_parts.push(base_prompt.to_string());
    }
    for (i, att) in attachments.iter().enumerate() {
        display_parts.push(format!(
            "[Pasted text #{}: {} ({}, {} lines)]",
            i + 1,
            att.label,
            att.size_label(),
            att.line_count
        ));
        prompt_parts.push(format!(
            "<pasted_attachment index=\"{}\" lines=\"{}\" bytes=\"{}\">\n{}\n</pasted_attachment>",
            i + 1,
            att.line_count,
            att.byte_len,
            att.content
        ));
    }
    (display_parts.join("\n\n"), prompt_parts.join("\n\n"))
}

#[derive(Clone)]
pub(super) struct StashedPrompt {
    pub(super) id: usize,
    pub(super) text: String,
    pub(super) images: Vec<AttachedImage>,
    pub(super) referenced_threads: Vec<ReferencedThread>,
    pub(super) pasted_texts: Vec<PastedTextAttachment>,
    pub(super) quotes: Vec<side_chat::AssistantQuote>,
    pub(super) secrets: Vec<ComposerSecret>,
    pub(super) created_at: Instant,
}

impl StashedPrompt {
    pub(super) fn snippet(&self) -> String {
        let collapsed: String = self.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            if collapsed.chars().count() <= 84 {
                return collapsed;
            }
            let cut: String = collapsed.chars().take(83).collect();
            return format!("{}…", cut.trim_end());
        }
        let mut parts = Vec::new();
        if !self.images.is_empty() {
            parts.push(format!(
                "{} image{}",
                self.images.len(),
                if self.images.len() == 1 { "" } else { "s" }
            ));
        }
        if !self.pasted_texts.is_empty() {
            parts.push(format!(
                "{} pasted text{}",
                self.pasted_texts.len(),
                if self.pasted_texts.len() == 1 { "" } else { "s" }
            ));
        }
        if !self.quotes.is_empty() {
            parts.push(format!(
                "{} quote{}",
                self.quotes.len(),
                if self.quotes.len() == 1 { "" } else { "s" }
            ));
        }
        if !self.referenced_threads.is_empty() {
            parts.push(format!(
                "{} thread ref{}",
                self.referenced_threads.len(),
                if self.referenced_threads.len() == 1 { "" } else { "s" }
            ));
        }
        if !self.secrets.is_empty() {
            parts.push(format!(
                "{} secret{}",
                self.secrets.len(),
                if self.secrets.len() == 1 { "" } else { "s" }
            ));
        }
        if parts.is_empty() {
            "(empty)".into()
        } else {
            format!("({})", parts.join(" · "))
        }
    }
}

impl ChatWindow {
    pub(super) fn stash_current_composer_if_non_empty(&mut self, cx: &App) -> bool {
        let cur_text = self.composer.read(cx).value().to_string();
        let has_draft = !cur_text.trim().is_empty()
            || !self.pending_images.is_empty()
            || !self.pending_referenced_threads.is_empty()
            || !self.pending_pasted_texts.is_empty()
            || !self.pending_quotes.is_empty()
            || !self.pending_secrets.is_empty();
        if !has_draft {
            return false;
        }
        let id = self.alloc_image_id();
        let entry = StashedPrompt {
            id,
            text: cur_text,
            images: std::mem::take(&mut self.pending_images),
            referenced_threads: std::mem::take(&mut self.pending_referenced_threads),
            pasted_texts: std::mem::take(&mut self.pending_pasted_texts),
            quotes: std::mem::take(&mut self.pending_quotes),
            secrets: std::mem::take(&mut self.pending_secrets),
            created_at: Instant::now(),
        };
        self.prompt_stash.insert(0, entry);
        self.prompt_stash.truncate(MAX_STASHED_PROMPTS);
        true
    }

    /// Stashes the current non-empty composer draft onto the local stash stack, or restores /
    /// opens the stash picker when the composer is empty (`⌘S`).
    pub(super) fn handle_prompt_stash_shortcut(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.stash_current_composer_if_non_empty(cx) {
            self.composer.update(cx, |s, cx| s.set_value("", window, cx));
            if matches!(self.active_modal, Some(ActiveModal::StashDrawer)) {
                self.active_modal = None;
            }
            self.show_toast(
                format!(
                    "Stashed prompt ({} saved — press ⌘S in an empty composer to restore).",
                    self.prompt_stash.len()
                ),
                None,
                cx,
            );
            cx.notify();
            return;
        }

        if self.prompt_stash.is_empty() {
            self.show_toast("Prompt stash is empty — type a draft and press ⌘S to stash it.".into(), None, cx);
            return;
        }
        if self.prompt_stash.len() == 1 {
            self.restore_stashed_prompt(0, window, cx);
        } else {
            if matches!(self.active_modal, Some(ActiveModal::StashDrawer)) {
                self.active_modal = None;
            } else {
                self.active_modal = Some(ActiveModal::StashDrawer);
            }
            self.stash_selected = 0;
            cx.notify();
        }
    }

    pub(super) fn restore_stashed_prompt(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if idx >= self.prompt_stash.len() {
            return;
        }
        let entry = self.prompt_stash.remove(idx);
        // Preserve any non-empty current draft in the stash rather than silently clobbering it.
        self.stash_current_composer_if_non_empty(cx);
        self.composer.update(cx, |s, cx| {
            s.set_value(entry.text, window, cx);
            s.focus(window, cx);
        });
        self.pending_images = entry.images;
        self.pending_referenced_threads = entry.referenced_threads;
        self.pending_pasted_texts = entry.pasted_texts;
        self.pending_quotes = entry.quotes;
        self.pending_secrets = entry.secrets;
        if matches!(self.active_modal, Some(ActiveModal::StashDrawer)) {
            self.active_modal = None;
        }
        self.stash_selected = 0;
        cx.notify();
    }

    pub(super) fn delete_stashed_prompt(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx >= self.prompt_stash.len() {
            return;
        }
        self.prompt_stash.remove(idx);
        if self.prompt_stash.is_empty() {
            if matches!(self.active_modal, Some(ActiveModal::StashDrawer)) {
                self.active_modal = None;
            }
        } else if self.stash_selected >= self.prompt_stash.len() {
            self.stash_selected = self.prompt_stash.len() - 1;
        }
        cx.notify();
    }

    /// Pops the most recently queued follow-up back into the composer (`⌥↑`), stashing any
    /// existing composer draft first so nothing is lost.
    pub(super) fn pop_last_queued_to_composer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(last) = self.queued_followups.pop() else {
            return false;
        };
        self.stash_current_composer_if_non_empty(cx);
        let restored_text = if last.pasted_texts.is_empty() && last.quotes.is_empty() {
            if !last.raw_text.is_empty() {
                last.raw_text
            } else {
                last.prompt_text
            }
        } else {
            last.raw_text
        };
        self.composer.update(cx, |s, cx| {
            s.set_value(restored_text, window, cx);
            s.focus(window, cx);
        });
        self.pending_images = last.images;
        self.pending_referenced_threads = last.referenced_threads;
        self.pending_pasted_texts = last.pasted_texts;
        self.pending_quotes = last.quotes;
        self.pending_secrets = last.secrets;
        self.active_skill = last.active_skill;
        self.show_toast("Loaded queued follow-up into composer.".into(), None, cx);
        cx.notify();
        true
    }

    /// `⌘↵` while composer is ready:
    /// - On a new draft: submits the prompt in the background and immediately opens another blank
    ///   draft in the same project so parallel tasks can be kicked off rapidly.
    /// - On an existing idle thread: sends and jumps straight to the next active thread.
    pub(super) fn send_background_or_next(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_draft = self.active_session.is_none();
        let pid_before = self.selected_project.clone();
        let gen_before = self.last_dispatch_gen;
        self.send_current(window, cx);
        // Only navigate away if a turn was actually dispatched (not paused on room confirmation,
        // handled as a local slash command, or rejected due to missing model).
        if self.last_dispatch_gen == gen_before {
            return;
        }
        if was_draft {
            if let Some(pid) = pid_before {
                self.start_new_chat_in_project(pid, window, cx);
                self.show_toast(
                    "Started in background — ready for your next draft.".into(),
                    None,
                    cx,
                );
            }
        } else {
            self.switch_adjacent_chat(1, window, cx);
        }
    }

    /// Builds ordered MRU candidates for the visual `Ctrl+Tab` Recent Thread Switcher.
    pub(super) fn recent_switcher_candidates(&self, cx: &App) -> Vec<SessionMeta> {
        let mut out: Vec<SessionMeta> = Vec::new();
        for (pid, sid, _) in &self.mru_sessions {
            if self.is_archived(pid, sid) {
                continue;
            }
            if let Some(meta) = self
                .sessions
                .iter()
                .find(|s| s.project_id == *pid && s.id == *sid)
                && !out.iter().any(|x| x.project_id == meta.project_id && x.id == meta.id)
            {
                out.push(meta.clone());
            }
        }
        // Fill remaining slots with visible active threads so switcher is useful even early in a session.
        for s in self.visible_sessions(cx) {
            if self.is_archived(&s.project_id, &s.id) {
                continue;
            }
            if !out.iter().any(|x| x.project_id == s.project_id && x.id == s.id) {
                out.push(s);
            }
            if out.len() >= 12 {
                break;
            }
        }
        out
    }

    pub(super) fn open_or_step_recent_switcher(
        &mut self,
        reverse: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let candidates = self.recent_switcher_candidates(cx);
        if candidates.len() < 2 {
            if matches!(self.active_modal, Some(ActiveModal::RecentSwitcher)) {
                self.active_modal = None;
            }
            self.switch_mru_chat(reverse, window, cx);
            cx.notify();
            return;
        }
        if !matches!(self.active_modal, Some(ActiveModal::RecentSwitcher)) {
            self.active_modal = Some(ActiveModal::RecentSwitcher);
            let first_is_current = candidates.first().is_some_and(|c| {
                self.selected_project.as_deref() == Some(c.project_id.as_str())
                    && self.active_session.as_deref() == Some(c.id.as_str())
            });
            self.recent_switcher_selected = if reverse {
                candidates.len() - 1
            } else if first_is_current {
                1
            } else {
                0
            };
        } else {
            let len = candidates.len();
            self.recent_switcher_selected = if reverse {
                (self.recent_switcher_selected + len - 1) % len
            } else {
                (self.recent_switcher_selected + 1) % len
            };
        }
        cx.notify();
    }

    pub(super) fn commit_recent_switcher(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let candidates = self.recent_switcher_candidates(cx);
        if matches!(self.active_modal, Some(ActiveModal::RecentSwitcher)) {
            self.active_modal = None;
        }
        if let Some(target) = candidates
            .get(self.recent_switcher_selected)
            .or_else(|| candidates.first())
            .cloned()
        {
            self.mark_sidebar_user_action();
            self.open_session(target.project_id, target.id, target.engine, window, cx);
        }
        cx.notify();
    }

    pub(super) fn render_prompt_stash_drawer(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let stash_len = self.prompt_stash.len();
        let selected = self.stash_selected.min(stash_len.saturating_sub(1));

        v_flex()
            .w_full()
            .rounded(crate::design::radius::MD)
            .bg(p.panel)
            .border_1()
            .border_color(p.line)
            .overflow_hidden()
            .child(
                h_flex()
                    .px_3()
                    .py_1p5()
                    .justify_between()
                    .items_center()
                    .border_b_1()
                    .border_color(p.line.opacity(0.7))
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(format!("Stashed prompts ({stash_len})")),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.muted)
                                    .child("Enter to restore · Esc to close"),
                            ),
                    )
                    .child(
                        Button::new("close-stash-drawer")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip("Close (Esc)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                if matches!(this.active_modal, Some(ActiveModal::StashDrawer)) {
                                    this.active_modal = None;
                                }
                                this.focus_composer(window, cx);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .max_h(px(180.0))
                    .overflow_y_scrollbar()
                    .p_1()
                    .gap_0p5()
                    .children(self.prompt_stash.iter().enumerate().map(|(i, entry)| {
                        let is_sel = i == selected;
                        let entry_id = entry.id;
                        let snippet = entry.snippet();
                        let age = format_working_compact(entry.created_at.elapsed().as_secs());
                        h_flex()
                            .id(("stash-row", entry_id))
                            .w_full()
                            .px_2()
                            .py_1()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .rounded(crate::design::radius::SM)
                            .cursor_pointer()
                            .when(is_sel, |d| d.bg(p.selected))
                            .hover(move |d| d.bg(p.hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.restore_stashed_prompt(i, window, cx);
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.text)
                                    .truncate()
                                    .child(snippet),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(p.muted)
                                            .child(format!("{age} ago")),
                                    )
                                    .child(
                                        Button::new(("stash-rm", entry_id))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Trash)
                                            .tooltip("Delete stashed prompt")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.delete_stashed_prompt(i, cx);
                                            })),
                                    ),
                            )
                    })),
            )
    }

    pub(super) fn render_recent_switcher(
        &self,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let candidates = self.recent_switcher_candidates(cx);
        let selected = self
            .recent_switcher_selected
            .min(candidates.len().saturating_sub(1));

        div()
            .id("recent-switcher-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .bg(hsla(0.0, 0.0, 0.0, if is_dark { 0.45 } else { 0.22 }))
            .flex()
            .items_start()
            .justify_center()
            .pt(px(88.0))
            .on_click(cx.listener(|this, _, window, cx| {
                this.active_modal = None;
                this.focus_composer(window, cx);
                cx.notify();
            }))
            .child(
                v_flex()
                    .id("recent-switcher-card")
                    .w(px(520.0))
                    .max_h(px(420.0))
                    .rounded(crate::design::radius::XL)
                    .bg(if is_dark { p.panel } else { p.bg })
                    .border_1()
                    .border_color(p.line)
                    .shadow(crate::design::shadow::popover(is_dark))
                    .overflow_hidden()
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        h_flex()
                            .px_3p5()
                            .py_2()
                            .justify_between()
                            .items_center()
                            .border_b_1()
                            .border_color(p.line.opacity(0.7))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("Recent threads"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.muted)
                                    .child("Ctrl+Tab / ↑↓ to step · Enter to open · Esc to cancel"),
                            ),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scrollbar()
                            .p_1p5()
                            .gap_0p5()
                            .children(candidates.into_iter().enumerate().map(|(i, s)| {
                                let is_sel = i == selected;
                                let (bg, fg) = project_badge_colors(&s.project_id, is_dark);
                                let mono = project_monogram(&s.project_name);
                                let title = self.display_session_title(&s);
                                let awaiting_approval = self
                                    .pending_approvals_by_session
                                    .get(&s.id)
                                    .is_some_and(|l| !l.is_empty());
                                let is_working =
                                    self.working_since_by_session.contains_key(&s.id);
                                let is_done = self.done_sessions.contains(&s.id);
                                let is_err = self.errored_sessions.contains(&s.id);
                                let has_draft = self.session_has_unsent_draft(&s.project_id, &s.id);
                                let rel = s.updated_at.map(format_relative_time);
                                let pid = s.project_id.clone();
                                let sid = s.id.clone();
                                let eng = s.engine;

                                h_flex()
                                    .id(("recent-switcher-row", i))
                                    .w_full()
                                    .px_2p5()
                                    .py_2()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .rounded(crate::design::radius::MD)
                                    .cursor_pointer()
                                    .when(is_sel, |d| d.bg(p.selected))
                                    .hover(move |d| d.bg(p.hover))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.active_modal = None;
                                        this.mark_sidebar_user_action();
                                        this.open_session(
                                            pid.clone(),
                                            sid.clone(),
                                            eng,
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                h_flex()
                                                    .size(px(20.0))
                                                    .flex_shrink_0()
                                                    .rounded(crate::design::radius::XS)
                                                    .items_center()
                                                    .justify_center()
                                                    .bg(bg)
                                                    .text_color(fg)
                                                    .text_size(px(9.0))
                                                    .font_weight(gpui_kit::FontWeight::BOLD)
                                                    .child(mono),
                                            )
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(
                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(p.text)
                                                            .truncate()
                                                            .child(title),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .text_color(p.muted)
                                                            .truncate()
                                                            .child(s.project_name.clone()),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_shrink_0()
                                            .gap_1p5()
                                            .items_center()
                                            .when(has_draft, |row| {
                                                row.child(
                                                    div()
                                                        .text_size(px(10.0))
                                                        .text_color(p.warn)
                                                        .child("Draft"),
                                                )
                                            })
                                            .child(if awaiting_approval {
                                                div()
                                                    .text_xs()
                                                    .text_color(p.warn)
                                                    .child("⚠ Approval")
                                                    .into_any_element()
                                            } else if is_working {
                                                div()
                                                    .text_xs()
                                                    .text_color(p.accent)
                                                    .child("● Working")
                                                    .into_any_element()
                                            } else if is_err {
                                                div()
                                                    .text_xs()
                                                    .text_color(p.bad)
                                                    .child("✕ Error")
                                                    .into_any_element()
                                            } else if is_done {
                                                div()
                                                    .text_xs()
                                                    .text_color(p.good)
                                                    .child("✓ Done")
                                                    .into_any_element()
                                            } else if let Some(t) = rel {
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(p.muted)
                                                    .child(t)
                                                    .into_any_element()
                                            } else {
                                                div().into_any_element()
                                            }),
                                    )
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_text_attachment_formats_cleanly() {
        let raw = (0..1200)
            .map(|i| format!("line {i}: some diagnostic trace output here"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(raw.len() > LARGE_PASTE_THRESHOLD_BYTES);
        let att = PastedTextAttachment::from_text(1, raw.clone());
        assert_eq!(att.line_count, 1200);
        assert!(att.size_label().ends_with("KB"));
        let (disp, prompt) = append_pasted_attachments("Check this log", "Check this log", &[att]);
        assert!(disp.contains("Pasted text #1"));
        assert!(prompt.contains("<pasted_attachment"));
        assert!(prompt.contains("line 0:"));
    }

    #[test]
    fn stashed_prompt_snippet_truncates_and_falls_back() {
        let s = StashedPrompt {
            id: 1,
            text: "   hello   world   ".into(),
            images: Vec::new(),
            referenced_threads: Vec::new(),
            pasted_texts: Vec::new(),
            quotes: Vec::new(),
            secrets: Vec::new(),
            created_at: Instant::now(),
        };
        assert_eq!(s.snippet(), "hello world");

        let empty_with_paste = StashedPrompt {
            id: 2,
            text: "  ".into(),
            images: Vec::new(),
            referenced_threads: Vec::new(),
            pasted_texts: vec![PastedTextAttachment::from_text(1, "abc".into())],
            quotes: Vec::new(),
            secrets: Vec::new(),
            created_at: Instant::now(),
        };
        assert_eq!(empty_with_paste.snippet(), "(1 pasted text)");
    }

    #[test]
    fn detects_pasted_api_keys_and_onepassword_refs_without_leaking_values() {
        let (name, val, kind, is_op) =
            detect_pasted_secret("sk-ant-api03-abcdefghijklmnopqrstuvwxyz1234").unwrap();
        assert_eq!(name, "ANTHROPIC_API_KEY");
        assert_eq!(kind, "Anthropic key");
        assert!(!is_op);
        assert!(val.starts_with("sk-ant-"));

        let (name, _, kind, is_op) =
            detect_pasted_secret("ghp_1234567890abcdef1234567890abcdef").unwrap();
        assert_eq!(name, "GITHUB_TOKEN");
        assert_eq!(kind, "GitHub token");
        assert!(!is_op);

        let (name, _, kind, is_op) =
            detect_pasted_secret("op://Work/StripeProd/api_key").unwrap();
        assert_eq!(name, "API_KEY");
        assert_eq!(kind, "1Password ref");
        assert!(is_op);

        let (name, _, _, _) =
            detect_pasted_secret("export CUSTOM_GH=ghp_1234567890abcdef1234567890abcdef").unwrap();
        assert_eq!(name, "CUSTOM_GH");

        // Regular prose or short words must never trigger secret interception.
        assert!(detect_pasted_secret("please fix the login handler").is_none());
        assert!(detect_pasted_secret("sk-short").is_none());
        assert!(detect_pasted_secret("line1\nline2").is_none());

        let sec = ComposerSecret {
            id: 1,
            name: "STRIPE_KEY".into(),
            value: "sk_live_very_secret_9999".into(),
            kind_label: "Secret",
            is_onepassword_ref: false,
        };
        assert_eq!(sec.masked_preview(), "••••9999");
        assert!(!format!("{sec:?}").contains("sk_live_very_secret_9999"));

        let (disp, prompt) = append_secret_markers("Run deploy", "Run deploy", &[sec]);
        assert!(disp.contains("$STRIPE_KEY"));
        assert!(!disp.contains("sk_live_very_secret_9999"));
        assert!(prompt.contains("$STRIPE_KEY"));
        assert!(!prompt.contains("sk_live_very_secret_9999"));
    }

    #[test]
    fn parses_secret_slash_commands() {
        assert!(matches!(
            parse_secret_slash_arg("clear"),
            Ok(ParsedSecretSlash::Clear)
        ));
        match parse_secret_slash_arg("MY_TOKEN=super-secret-value-123").unwrap() {
            ParsedSecretSlash::Attach { name, value, is_onepassword_ref, .. } => {
                assert_eq!(name, "MY_TOKEN");
                assert_eq!(value, "super-secret-value-123");
                assert!(!is_onepassword_ref);
            }
            _ => panic!("expected Attach"),
        }
        match parse_secret_slash_arg("PROD_DB op://Dev/Postgres/password").unwrap() {
            ParsedSecretSlash::Attach { name, value, is_onepassword_ref, .. } => {
                assert_eq!(name, "PROD_DB");
                assert_eq!(value, "op://Dev/Postgres/password");
                assert!(is_onepassword_ref);
            }
            _ => panic!("expected Attach"),
        }
        assert!(parse_secret_slash_arg("PATH=/evil").is_err());
        assert!(parse_secret_slash_arg("").is_err());
    }
}
