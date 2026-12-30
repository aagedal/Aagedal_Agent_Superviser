//! High-leverage Chat UX enhancements inspired by Unsloth Desktop & T3 Code:
//! - Cross-project persisted Thread Groups (`thread-groups.json`) with sidebar pinning & folding
//! - Pop-out thread windows (`configure_popout_thread` / `pop_out_current_thread`)
//! - Inline Composer Prompt Enhancer (`Improve` / `Rephrase` / saved `Custom` instruction + Undo)
//! - Native Read Aloud (macOS `say`) toggle for assistant replies
//! - Resumable Voice Draft audio chips (replay / re-transcribe / discard)
//! - Dock attention badge syncing for threads awaiting user approval

use std::path::{Path, PathBuf};
use std::process::Child;
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use superviser_backend::explain::{
    PromptEnhanceMode, enhance_prompt, save_custom_enhance_instruction,
};

use super::*;

const THREAD_GROUPS_FILENAME: &str = "thread-groups.json";
const MAX_THREAD_GROUPS: usize = 32;

/// A user-created cross-project folder grouping related threads in the sidebar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ThreadGroup {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub collapsed: bool,
    /// `(project_id, session_id)` members.
    #[serde(default)]
    pub threads: Vec<(String, String)>,
    /// Heading icon; `None` shows the default folder.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::thread_group_style::lenient"
    )]
    pub icon: Option<super::thread_group_style::GroupIcon>,
    /// Icon colour (and tint colour).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::thread_group_style::lenient"
    )]
    pub color: Option<crate::theme::TagColor>,
    /// Tints the heading and rows with `color`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tint: bool,
}

pub(super) fn load_thread_groups(data_dir: &Path) -> Vec<ThreadGroup> {
    let path = data_dir.join(THREAD_GROUPS_FILENAME);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<ThreadGroup>>(&raw).ok())
        .unwrap_or_default()
}

pub(super) fn save_thread_groups(data_dir: &Path, groups: &[ThreadGroup]) {
    let path = data_dir.join(THREAD_GROUPS_FILENAME);
    let _ = std::fs::create_dir_all(data_dir);
    if let Ok(json) = serde_json::to_string_pretty(groups) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// Preserved voice dictation recording chip attached to the composer until sent or discarded.
#[derive(Clone, Debug)]
pub(super) struct VoiceDraft {
    pub id: usize,
    pub wav_path: PathBuf,
    pub duration_secs: f32,
    pub transcript: String,
    pub error: Option<String>,
    pub retranscribing: bool,
}

/// Clean plain-text extraction for Read Aloud (`say`), stripping code blocks and Markdown syntax.
pub(super) fn markdown_to_speech_text(raw: &str) -> String {
    let mut out = String::new();
    let mut in_code = false;
    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code || t.is_empty() {
            continue;
        }
        let cleaned = t
            .trim_start_matches(['#', '>', '-', '*', '+'])
            .replace("**", "")
            .replace("__", "")
            .replace('`', "");
        let cleaned = cleaned.trim();
        if !cleaned.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(cleaned);
        }
    }
    out.chars().take(4_000).collect()
}

/// Stops a running child process (used for TTS `say` or `afplay` voice-draft playback) and
/// reaps it off the UI thread so `child.wait()` never stalls GPUI rendering.
pub(super) fn stop_child_process(slot: &mut Option<(usize, Child)>) {
    if let Some((_, mut child)) = slot.take() {
        let _ = child.kill();
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// Non-blocking check that reaps a naturally finished TTS/audio child process and returns `true`
/// if its state transitioned from running to stopped.
pub(super) fn reap_finished_child(slot: &mut Option<(usize, Child)>) -> bool {
    let finished = match slot.as_mut() {
        Some((_, child)) => !matches!(child.try_wait(), Ok(None)),
        None => false,
    };
    if finished {
        *slot = None;
    }
    finished
}

impl Drop for ChatWindow {
    fn drop(&mut self) {
        stop_child_process(&mut self.tts_child);
        stop_child_process(&mut self.voice_play_child);
        for tab in &mut self.terminal_tabs {
            if let Some(tx) = tab.kill_tx.take() {
                let _ = tx.send(());
            }
        }
        let leftover_wavs: Vec<PathBuf> = self
            .pending_voice_drafts
            .drain(..)
            .map(|d| d.wav_path)
            .collect();
        if !leftover_wavs.is_empty() {
            std::thread::spawn(move || {
                for p in leftover_wavs {
                    let _ = std::fs::remove_file(p);
                }
            });
        }
    }
}

impl ChatWindow {
    // --- Pop-out thread window ---

    /// Configures this `ChatWindow` instance as a dedicated pop-out window for a single thread
    /// with the sidebar collapsed by default.
    pub fn configure_popout_thread(
        &mut self,
        project_id: String,
        session_id: String,
        harness: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_collapsed = true;
        self.open_thread_by_harness(project_id, session_id, &harness, window, cx);
    }

    /// Pops the currently active thread out into its own dedicated desktop window.
    pub(super) fn pop_out_current_thread(&self, cx: &mut Context<Self>) {
        let (Some(pid), Some(sid)) = (
            self.selected_project.clone(),
            self.active_session.clone(),
        ) else {
            return;
        };
        let harness = self.engine.harness_key().to_string();
        let title = self
            .sessions
            .iter()
            .find(|s| s.project_id == pid && s.id == sid)
            .map(|s| self.display_session_title(s))
            .unwrap_or_else(|| "Thread".to_string());
        crate::windows::open_popout_chat(pid, sid, harness, title, cx);
    }

    // --- Dock attention badge sync ---

    pub(super) fn sync_dock_attention_badge(&self) {
        let count: usize = self
            .pending_approvals_by_session
            .values()
            .map(Vec::len)
            .sum();
        crate::windows::set_dock_attention_count(count);
    }

    // --- Read Aloud (macOS `say`) ---

    pub(super) fn stop_read_aloud(&mut self, cx: &mut Context<Self>) {
        stop_child_process(&mut self.tts_child);
        cx.notify();
    }

    pub(super) fn is_reading_block_aloud(&mut self, block_id: usize) -> bool {
        if let Some((active_id, child)) = self.tts_child.as_mut() {
            if matches!(child.try_wait(), Ok(Some(_))) {
                self.tts_child = None;
                return false;
            }
            return *active_id == block_id;
        }
        false
    }

    pub(super) fn toggle_read_aloud(
        &mut self,
        block_id: usize,
        raw_text: &str,
        cx: &mut Context<Self>,
    ) {
        if self.is_reading_block_aloud(block_id) {
            self.stop_read_aloud(cx);
            return;
        }
        stop_child_process(&mut self.tts_child);

        let spoken = markdown_to_speech_text(raw_text);
        if spoken.is_empty() {
            self.show_toast("Nothing readable in this reply.".into(), None, cx);
            return;
        }

        #[cfg(target_os = "macos")]
        {
            match Command::new("/usr/bin/say")
                .arg("--")
                .arg(&spoken)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => {
                    self.tts_child = Some((block_id, child));
                    cx.notify();
                }
                Err(e) => {
                    self.show_toast(format!("Read aloud unavailable: {e}"), None, cx);
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = spoken;
            self.show_toast("Read aloud is currently supported on macOS.".into(), None, cx);
        }
    }

    // --- Composer Prompt Enhancer ---

    pub(super) fn enhance_composer_prompt(
        &mut self,
        mode: PromptEnhanceMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.enhancing_prompt {
            return;
        }
        let draft = self.composer.read(cx).value().to_string();
        if draft.trim().is_empty() {
            self.show_toast("Type or dictate a draft prompt first.".into(), None, cx);
            return;
        }
        let custom_inst = if mode == PromptEnhanceMode::Custom {
            let val = self.custom_enhance_input.read(cx).value().trim().to_string();
            let _ = save_custom_enhance_instruction(&self.backend.app.paths.data, &val);
            Some(val)
        } else {
            None
        };
        let preferred_model = self.loaded_explain_model().map(|(id, _)| id);
        self.enhancing_prompt = true;
        self.enhance_gen = self.enhance_gen.wrapping_add(1);
        let req_gen = self.enhance_gen;
        let origin_chat_gen = self.chat_gen;
        let original_draft = draft.clone();
        cx.notify();

        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = enhance_prompt(
                &app,
                &draft,
                mode,
                custom_inst.as_deref(),
                preferred_model.as_deref(),
            )
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });

        cx.spawn_in(window, async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("Prompt enhancement was interrupted.".into()));
            let _ = this.update_in(cx, |this, window, cx| {
                if this.enhance_gen != req_gen || this.chat_gen != origin_chat_gen {
                    return;
                }
                this.enhancing_prompt = false;
                match res {
                    Ok(rewritten) => {
                        this.pre_enhance_draft = Some(original_draft);
                        this.composer.update(cx, |s, cx| {
                            s.set_value(rewritten, window, cx);
                            s.focus(window, cx);
                        });
                        this.show_toast(
                            format!("Prompt enhanced ({}). Click Undo to revert.", mode.label()),
                            None,
                            cx,
                        );
                    }
                    Err(err) => {
                        this.show_toast(format!("Could not enhance prompt: {err}"), None, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn undo_composer_enhance(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(prev) = self.pre_enhance_draft.take() {
            self.composer.update(cx, |s, cx| {
                s.set_value(prev, window, cx);
                s.focus(window, cx);
            });
            self.show_toast("Restored original prompt draft.".into(), None, cx);
            cx.notify();
        }
    }

    pub(super) fn render_enhance_controls_strip(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if !self.enhancing_prompt
            && self.pre_enhance_draft.is_none()
            && !self.show_custom_enhance_editor
        {
            return None;
        }
        let mut bar = v_flex()
            .flex_shrink_0()
            .mx_4()
            .mb_1()
            .px_2p5()
            .py_1p5()
            .gap_1p5()
            .rounded(crate::design::radius::MD)
            .bg(p.surface_subtle)
            .border_1()
            .border_color(p.accent.opacity(0.35));

        if self.enhancing_prompt || self.pre_enhance_draft.is_some() {
            bar = bar.child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Icon::new(IconName::Sparkles)
                                    .size(px(12.5))
                                    .text_color(p.accent),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text)
                                    .child(if self.enhancing_prompt {
                                        "Enhancing prompt locally…"
                                    } else {
                                        "Prompt rewritten — keep editing or revert to your original draft."
                                    }),
                            ),
                    )
                    .when(!self.enhancing_prompt && self.pre_enhance_draft.is_some(), |row| {
                        row.child(
                            h_flex()
                                .gap_1()
                                .child(
                                    Button::new("enhance-undo-btn")
                                        .ghost()
                                        .xsmall()
                                        .label("Undo")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.undo_composer_enhance(window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("enhance-keep-btn")
                                        .ghost()
                                        .xsmall()
                                        .label("Keep")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.pre_enhance_draft = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                    }),
            );
        }

        if self.show_custom_enhance_editor {
            bar = bar.child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(div().flex_1().child(Input::new(&self.custom_enhance_input).small()))
                    .child(
                        Button::new("enhance-custom-run")
                            .primary()
                            .xsmall()
                            .disabled(self.enhancing_prompt)
                            .label("Apply")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_custom_enhance_editor = false;
                                this.enhance_composer_prompt(PromptEnhanceMode::Custom, window, cx);
                            })),
                    )
                    .child(
                        Button::new("enhance-custom-close")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip("Close (Esc)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_custom_enhance_editor = false;
                                this.focus_composer(window, cx);
                                cx.notify();
                            })),
                    ),
            );
        }
        Some(bar)
    }

    // --- Voice Draft chips (preserved dictation audio) ---

    pub(super) fn play_or_stop_voice_draft(
        &mut self,
        draft_id: usize,
        wav_path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if let Some((active_id, child)) = self.voice_play_child.as_mut() {
            let exited = matches!(child.try_wait(), Ok(Some(_)));
            if !exited && *active_id == draft_id {
                stop_child_process(&mut self.voice_play_child);
                cx.notify();
                return;
            }
        }
        stop_child_process(&mut self.voice_play_child);

        #[cfg(target_os = "macos")]
        {
            match Command::new("/usr/bin/afplay")
                .arg(&wav_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => {
                    self.voice_play_child = Some((draft_id, child));
                    cx.notify();
                }
                Err(e) => {
                    self.show_toast(format!("Could not play voice draft: {e}"), None, cx);
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = wav_path;
            self.show_toast("Audio playback preview is supported on macOS.".into(), None, cx);
        }
    }

    pub(super) fn retranscribe_voice_draft(
        &mut self,
        draft_id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.pending_voice_drafts.iter_mut().find(|d| d.id == draft_id) else {
            return;
        };
        if draft.retranscribing {
            return;
        }
        draft.retranscribing = true;
        draft.error = None;
        let wav_path = draft.wav_path.clone();
        let vocab_scope = Some(if self.chat_mode.is_desk() {
            superviser_backend::VocabularyScope::Office
        } else {
            superviser_backend::VocabularyScope::Coding
        });
        cx.notify();

        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = app
                .speech
                .retranscribe_voice_draft(wav_path, vocab_scope)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("Re-transcription interrupted.".into()));
            let _ = this.update_in(cx, |this, window, cx| {
                let mut inserted = None;
                if let Some(d) = this.pending_voice_drafts.iter_mut().find(|d| d.id == draft_id) {
                    d.retranscribing = false;
                    match res {
                        Ok(text) => {
                            let clean = text.trim().to_string();
                            if clean.is_empty() {
                                d.error = Some("No speech detected.".into());
                            } else {
                                d.transcript = clean.clone();
                                d.error = None;
                                inserted = Some(clean);
                            }
                        }
                        Err(e) => {
                            d.error = Some(e);
                        }
                    }
                }
                if let Some(text) = inserted {
                    this.insert_composer_text_non_destructive(text, window, cx);
                    this.show_toast("Re-transcribed voice draft into composer.".into(), None, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn discard_voice_draft(&mut self, draft_id: usize, cx: &mut Context<Self>) {
        if self
            .voice_play_child
            .as_ref()
            .is_some_and(|(id, _)| *id == draft_id)
        {
            stop_child_process(&mut self.voice_play_child);
        }
        if let Some(pos) = self.pending_voice_drafts.iter().position(|d| d.id == draft_id) {
            let removed = self.pending_voice_drafts.remove(pos);
            let _ = std::fs::remove_file(&removed.wav_path);
        }
        cx.notify();
    }

    pub(super) fn clear_voice_drafts_on_send(&mut self) {
        stop_child_process(&mut self.voice_play_child);
        for d in self.pending_voice_drafts.drain(..) {
            let _ = std::fs::remove_file(&d.wav_path);
        }
    }

    pub(super) fn render_voice_drafts_strip(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if self.pending_voice_drafts.is_empty() {
            return None;
        }
        Some(
            h_flex()
                .flex_shrink_0()
                .mx_4()
                .mb_1()
                .gap_1p5()
                .flex_wrap()
                .items_center()
                .children(self.pending_voice_drafts.iter().map(|d| {
                    let id = d.id;
                    let wav = d.wav_path.clone();
                    let has_err = d.error.is_some();
                    let label = if d.retranscribing {
                        format!("Voice {:.1}s · transcribing…", d.duration_secs)
                    } else if let Some(err) = &d.error {
                        let short: String = err.chars().take(42).collect();
                        format!("Voice {:.1}s · {short}", d.duration_secs)
                    } else {
                        format!("Voice draft ({:.1}s)", d.duration_secs)
                    };
                    h_flex()
                        .id(("voice-draft-chip", id))
                        .px_2()
                        .py_1()
                        .gap_1p5()
                        .items_center()
                        .rounded(crate::design::radius::SM)
                        .bg(if has_err {
                            p.warn.opacity(0.14)
                        } else {
                            p.surface_subtle
                        })
                        .border_1()
                        .border_color(if has_err { p.warn } else { p.line })
                        .child(
                            Icon::new(IconName::AudioLines)
                                .size(px(12.0))
                                .text_color(if has_err { p.warn } else { p.accent }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.text)
                                .child(label),
                        )
                        .child(
                            Button::new(("voice-draft-play", id))
                                .ghost()
                                .xsmall()
                                .label("Play")
                                .tooltip("Play or stop this voice recording")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.play_or_stop_voice_draft(id, wav.clone(), cx);
                                })),
                        )
                        .child(
                            Button::new(("voice-draft-retry", id))
                                .ghost()
                                .xsmall()
                                .disabled(d.retranscribing)
                                .label("Re-transcribe")
                                .tooltip("Re-transcribe this recording with your active speech model")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.retranscribe_voice_draft(id, window, cx);
                                })),
                        )
                        .child(
                            Button::new(("voice-draft-del", id))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .tooltip("Discard saved audio draft")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.discard_voice_draft(id, cx);
                                })),
                        )
                })),
        )
    }

    // --- Cross-Project Thread Groups ---

    pub(super) fn persist_thread_groups(&self) {
        save_thread_groups(&self.backend.app.paths.data, &self.thread_groups);
    }

    pub(super) fn create_thread_group_from_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = self.new_group_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }
        if self.thread_groups.len() >= MAX_THREAD_GROUPS {
            self.show_toast("Reached maximum number of thread groups.".into(), None, cx);
            return;
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let mut threads = Vec::new();
        if let (Some(pid), Some(sid)) = (
            self.selected_project.clone(),
            self.active_session.clone(),
        ) {
            threads.push((pid, sid));
        }
        self.thread_groups.insert(
            0,
            ThreadGroup {
                id: format!("grp-{stamp}"),
                name,
                pinned: true,
                collapsed: false,
                threads,
                icon: None,
                color: None,
                tint: false,
            },
        );
        self.new_group_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.show_new_group_input = false;
        self.persist_thread_groups();
        cx.notify();
    }

    pub(super) fn toggle_thread_in_group(
        &mut self,
        group_id: &str,
        project_id: &str,
        session_id: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(g) = self.thread_groups.iter_mut().find(|g| g.id == group_id) {
            let key = (project_id.to_string(), session_id.to_string());
            if let Some(pos) = g.threads.iter().position(|t| *t == key) {
                g.threads.remove(pos);
            } else {
                g.threads.push(key);
            }
            self.persist_thread_groups();
            cx.notify();
        }
    }

    pub(super) fn delete_thread_group(&mut self, group_id: &str, cx: &mut Context<Self>) {
        self.thread_groups.retain(|g| g.id != group_id);
        self.persist_thread_groups();
        cx.notify();
    }

    pub(super) fn toggle_thread_group_pin(&mut self, group_id: &str, cx: &mut Context<Self>) {
        if let Some(g) = self.thread_groups.iter_mut().find(|g| g.id == group_id) {
            g.pinned = !g.pinned;
            self.thread_groups.sort_by_key(|g| !g.pinned);
            self.persist_thread_groups();
            cx.notify();
        }
    }

    pub(super) fn toggle_thread_group_collapsed(&mut self, group_id: &str, cx: &mut Context<Self>) {
        if let Some(g) = self.thread_groups.iter_mut().find(|g| g.id == group_id) {
            g.collapsed = !g.collapsed;
            self.persist_thread_groups();
            cx.notify();
        }
    }

    pub(super) fn render_thread_groups_sidebar_section(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        if self.thread_groups.is_empty() && !self.show_new_group_input {
            return div();
        }

        let mut container = v_flex()
            .w_full()
            .gap_1()
            .pb_1p5()
            .mb_1()
            .border_b_1()
            .border_color(p.line.opacity(0.6));

        // Header row with hover-revealed "+ New" quick button
        let groups_hdr_grp: SharedString = "sidebar-groups-hdr".into();
        container = container.child(
            h_flex()
                .group(groups_hdr_grp.clone())
                .px_1p5()
                .py(px(2.0))
                .justify_between()
                .items_center()
                .child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(
                            Icon::new(IconName::Folder)
                                .size(px(10.5))
                                .text_color(p.muted.opacity(0.85)),
                        )
                        .child(
                            div()
                                .text_size(px(10.0))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.muted.opacity(0.85))
                                .child("GROUPS"),
                        ),
                )
                .child(
                    div()
                        .id("sidebar-add-group-btn")
                        .cursor_pointer()
                        .px_1p5()
                        .py(px(1.0))
                        .rounded(crate::design::radius::XS)
                        .text_size(px(10.0))
                        .text_color(p.muted)
                        .opacity(if self.show_new_group_input { 1.0 } else { 0.0 })
                        .group_hover(groups_hdr_grp, |s| s.opacity(1.0))
                        .hover(move |d| d.bg(p.hover).text_color(p.text))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.show_new_group_input = !this.show_new_group_input;
                            if this.show_new_group_input {
                                this.new_group_input.update(cx, |s, cx| s.focus(window, cx));
                            }
                            cx.notify();
                        }))
                        .child("+ New"),
                ),
        );

        if self.show_new_group_input {
            container = container.child(
                h_flex()
                    .px_1()
                    .gap_1()
                    .items_center()
                    .child(div().flex_1().child(Input::new(&self.new_group_input).small()))
                    .child(
                        Button::new("sidebar-create-group-go")
                            .primary()
                            .xsmall()
                            .label("Add")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.create_thread_group_from_input(window, cx);
                            })),
                    ),
            );
        }

        let active_key = self
            .selected_project
            .as_ref()
            .zip(self.active_session.as_ref())
            .map(|(p, s)| (p.clone(), s.clone()));

        let is_dark = cx.theme().mode == ThemeMode::Dark;
        for (gi, group) in self.thread_groups.iter().enumerate() {
            let look = super::thread_group_style::group_look(group, p, is_dark);
            let gid_toggle = group.id.clone();
            let gid_toggle_name = group.id.clone();
            let gid_pin = group.id.clone();
            let gid_add = group.id.clone();
            let gid_del = group.id.clone();
            let active_in_group = active_key
                .as_ref()
                .is_some_and(|k| group.threads.contains(k));
            let active_key_for_add = active_key.clone();

            let mut g_col = v_flex()
                .w_full()
                .gap_0p5()
                .when_some(look.tint, |col, tint| {
                    col.bg(tint).rounded(crate::design::radius::SM)
                });
            let grp_row_name: SharedString = format!("sidebar-group-row-{gi}").into();
            let header = h_flex()
                .id(("sidebar-group-hdr", gi))
                .group(grp_row_name.clone())
                .px_1p5()
                .py(px(3.0))
                .gap_1()
                .items_center()
                .justify_between()
                .rounded(crate::design::radius::SM)
                .hover(move |d| d.bg(p.hover))
                .child(
                    div()
                        .id(("sidebar-group-chevron", gi))
                        .flex_shrink_0()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_thread_group_collapsed(&gid_toggle, cx);
                        }))
                        .child(
                            Icon::new(if group.collapsed {
                                IconName::ChevronRight
                            } else {
                                IconName::ChevronDown
                            })
                            .size(px(10.5))
                            .text_color(p.muted),
                        ),
                )
                .child(self.render_thread_group_icon_picker(gi, group, p, is_dark, cx))
                .child(
                    h_flex()
                        .id(("sidebar-group-collapse", gi))
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .items_center()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_thread_group_collapsed(&gid_toggle_name, cx);
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(p.text)
                                .truncate()
                                .child(group.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(p.muted)
                                .child(format!("{}", group.threads.len())),
                        ),
                )
                .child(
                    h_flex()
                        .gap_0p5()
                        .items_center()
                        .opacity(0.0)
                        .group_hover(grp_row_name, |s| s.opacity(1.0))
                        .when_some(active_key_for_add, |row, (pid, sid)| {
                            row.child(
                                div()
                                    .id(("sidebar-group-toggle-cur", gi))
                                    .cursor_pointer()
                                    .px_1()
                                    .rounded(crate::design::radius::XS)
                                    .text_size(px(10.0))
                                    .text_color(if active_in_group {
                                        p.accent
                                    } else {
                                        p.muted
                                    })
                                    .hover(move |d| d.bg(p.chip))
                                    .tooltip(move |w, cx| {
                                        Tooltip::new(if active_in_group {
                                            "Remove current thread from group"
                                        } else {
                                            "Add current thread to group"
                                        })
                                        .build(w, cx)
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_thread_in_group(&gid_add, &pid, &sid, cx);
                                    }))
                                    .child(if active_in_group { "✓" } else { "+" }),
                            )
                        })
                        .child(
                            div()
                                .id(("sidebar-group-pin", gi))
                                .cursor_pointer()
                                .px_1()
                                .rounded(crate::design::radius::XS)
                                .text_size(px(10.0))
                                .text_color(if group.pinned { p.accent } else { p.muted })
                                .hover(move |d| d.bg(p.chip))
                                .tooltip(|w, cx| Tooltip::new("Pin group").build(w, cx))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_thread_group_pin(&gid_pin, cx);
                                }))
                                .child(Icon::new(IconName::Pin).size(px(10.0))),
                        )
                        .child(
                            div()
                                .id(("sidebar-group-del", gi))
                                .cursor_pointer()
                                .px_1()
                                .rounded(crate::design::radius::XS)
                                .text_color(p.muted)
                                .hover(move |d| d.bg(p.chip).text_color(p.bad))
                                .tooltip(|w, cx| Tooltip::new("Delete group").build(w, cx))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.delete_thread_group(&gid_del, cx);
                                }))
                                .child(Icon::new(IconName::Close).size(px(10.0))),
                        ),
                );
            g_col = g_col.child(self.with_thread_group_menu(header, group, cx));

            if !group.collapsed {
                for (ti, (pid, sid)) in group.threads.iter().enumerate() {
                    let found = self
                        .sessions
                        .iter()
                        .find(|s| s.project_id == *pid && s.id == *sid);
                    let title = found
                        .map(|s| self.display_session_title(s))
                        .unwrap_or_else(|| sid.clone());
                    let proj_name = found
                        .map(|s| s.project_name.clone())
                        .unwrap_or_default();
                    let eng = found.map(|s| s.engine).unwrap_or(ChatEngine::Builtin);
                    let is_active = self.selected_project.as_deref() == Some(pid.as_str())
                        && self.active_session.as_deref() == Some(sid.as_str());
                    let pid_open = pid.clone();
                    let sid_open = sid.clone();
                    g_col = g_col.child(
                        h_flex()
                            .id(("sidebar-grp-thread", gi * 1000 + ti))
                            .cursor_pointer()
                            .pl_5()
                            .pr_2()
                            .py(px(3.5))
                            .gap_1p5()
                            .items_center()
                            .justify_between()
                            .rounded(crate::design::radius::SM)
                            .bg(if is_active { p.selected } else { gpui_kit::hsla(0.0, 0.0, 0.0, 0.0) })
                            .hover(move |d| d.bg(p.hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_session(pid_open.clone(), sid_open.clone(), eng, window, cx);
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(if is_active { p.text } else { p.text.opacity(0.88) })
                                    .truncate()
                                    .child(title),
                            )
                            .when(!proj_name.is_empty(), |r| {
                                r.child(
                                    div()
                                        .text_size(px(9.5))
                                        .text_color(p.muted)
                                        .child(proj_name),
                                )
                            }),
                    );
                }
            }
            container = container.child(g_col);
        }

        container
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_markdown_and_code_blocks_for_read_aloud() {
        let md = "## Summary\nHere is **important** `code`.\n```rust\nfn main() {}\n```\n- Done!";
        assert_eq!(
            markdown_to_speech_text(md),
            "Summary Here is important code. Done!"
        );
    }

    #[test]
    fn thread_groups_roundtrip_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-thread-groups-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let groups = vec![ThreadGroup {
            id: "g1".into(),
            name: "Release v0.9".into(),
            pinned: true,
            collapsed: false,
            threads: vec![("p1".into(), "s1".into()), ("p2".into(), "s2".into())],
            icon: Some(super::super::thread_group_style::GroupIcon::Bot),
            color: Some(crate::theme::TagColor::Amber),
            tint: true,
        }];
        save_thread_groups(&dir, &groups);
        let loaded = load_thread_groups(&dir);
        assert_eq!(loaded, groups);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
