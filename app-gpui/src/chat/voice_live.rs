//! Hands-free local Voice Live assistant: continuous VAD listening, Skydive-style local
//! addressee gating, drag-image + speak auto-dispatch, subtle synthesized audio chimes, and
//! an unmistakable mic-reactive pulsing privacy indicator across Chat and Presentation Mode.

use std::time::{Duration, Instant};

use gpui_kit::AnyElement;
use superviser_backend::{
    VoiceAssistantEvent, VoiceGateContext, VoiceGateDecision, VoiceQuickAction, attachments,
};
use superviser_speech::ChimeKind;

use super::*;
use crate::theme::Palette;

const VOICE_LIVE_TICK_MS: u64 = 45;
const ATTACHMENT_BIND_WINDOW_SECS: u64 = 10;
const UNCERTAIN_CONFIRM_TTL_SECS: u64 = 22;
const IGNORED_CONFIRM_TTL_SECS: u64 = 18;

/// Which local voice engine backs the unified hands-free Voice Live UI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum VoiceLiveEngine {
    /// Phase 1: Neural Engine / CPU local STT + Silero VAD + Smart Listen (works with any model).
    #[default]
    LocalStt,
    /// Phase 2: Native MiniCPM-o 5.5 full-duplex audio+vision stream via `llama-omni-server` (TTS off).
    OmniDuplex,
}

/// Held utterance waiting for quick user confirmation ("Was this for me?") via click or by
/// simply saying "yes" / "no".
#[derive(Debug, Clone)]
pub(super) struct VoicePendingConfirm {
    pub text: String,
    pub created_at: Instant,
    pub ttl_secs: u64,
    pub uncertain: bool,
}

impl VoicePendingConfirm {
    pub fn remaining_secs(&self) -> u64 {
        let elapsed = self.created_at.elapsed().as_secs();
        self.ttl_secs.saturating_sub(elapsed)
    }

    pub fn remaining_fraction(&self) -> f32 {
        let total = self.ttl_secs.max(1) as f32;
        (1.0 - (self.created_at.elapsed().as_secs_f32() / total)).clamp(0.0, 1.0)
    }

    pub fn is_expired(&self) -> bool {
        self.created_at.elapsed() >= Duration::from_secs(self.ttl_secs)
    }
}

impl ChatWindow {
    /// Returns `true` when either Phase 1 (Local STT) or Phase 2 (MiniCPM-o Omni Duplex) is live.
    pub(super) fn is_voice_live_active(&self) -> bool {
        self.backend.app.speech.is_voice_assistant_active() || self.backend.app.omni.is_active()
    }

    pub(super) fn voice_live_raw_mic_level(&self) -> f32 {
        if self.backend.app.omni.is_active() {
            self.backend.app.omni.mic_level()
        } else {
            self.backend.app.speech.voice_assistant_mic_level()
        }
    }

    pub(super) fn voice_live_hearing_speech(&self) -> bool {
        if self.backend.app.omni.is_active() {
            self.backend.app.omni.hearing_speech()
        } else {
            self.backend.app.speech.voice_assistant_hearing_speech()
        }
    }

    /// Plays a subtle earcon chime when chimes are enabled.
    pub(super) fn maybe_play_voice_chime(&self, kind: ChimeKind) {
        if self.voice_live_chimes {
            self.backend.app.speech.play_chime(kind);
        }
    }

    /// Toggles hands-free local Voice Live listening on or off (`⌘⇧L` or `/voice`).
    pub(super) fn toggle_voice_live(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.voice_live_starting {
            return;
        }
        if self.is_voice_live_active() {
            self.stop_voice_live(cx);
            return;
        }
        match self.voice_live_engine {
            VoiceLiveEngine::LocalStt => self.start_local_stt_voice_live(window, cx),
            VoiceLiveEngine::OmniDuplex => self.start_omni_duplex_voice_live(window, cx),
        }
    }

    fn start_local_stt_voice_live(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.backend.app.speech.has_installed_model() {
            open_settings(Some(SettingsTab::Speech), cx);
            self.show_toast(
                "Install a local speech model in Settings → Speech to use Voice Live.".into(),
                None,
                cx,
            );
            return;
        }
        self.backend.app.omni.stop();
        self.voice_live_omni_setup_open = false;
        self.voice_live_starting = true;
        self.voice_live_start_stage = Some("Loading speech model…".to_string());
        self.voice_live_partial = None;
        self.voice_live_pending_confirm = None;
        let vocab_scope = self.active_vocab_scope();
        let rx = self.backend.start_voice_assistant(Some(vocab_scope));
        let win_handle = window.window_handle();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("Voice Live start cancelled.".into()));
            let _ = win_handle.update(cx, |_, _window, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.voice_live_starting = false;
                    this.voice_live_start_stage = None;
                    match res {
                        Ok(_model_name) => {
                            this.maybe_play_voice_chime(ChimeKind::ListeningStarted);
                            this.start_voice_live_ticker(cx);
                        }
                        Err(e) => {
                            this.show_toast(format!("Could not start Voice Live: {e}"), None, cx);
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn start_omni_duplex_voice_live(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let status = self.backend.app.omni.status();
        if !status.is_ready() {
            self.voice_live_omni_setup_open = true;
            self.voice_live_omni_notice = None;
            cx.notify();
            return;
        }
        self.backend.app.speech.stop_voice_assistant();
        self.voice_live_omni_setup_open = false;
        self.voice_live_omni_notice = None;
        self.voice_live_starting = true;
        self.voice_live_partial = None;
        self.voice_live_pending_confirm = None;
        let rx = self.backend.start_omni_duplex();
        let win_handle = window.window_handle();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("Omni Duplex start cancelled.".into()));
            let _ = win_handle.update(cx, |_, _window, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.voice_live_starting = false;
                    match res {
                        Ok(model_name) => {
                            this.maybe_play_voice_chime(ChimeKind::ListeningStarted);
                            this.start_voice_live_ticker(cx);
                            this.show_toast(
                                format!("MiniCPM-o Full-Duplex live ({model_name}, TTS off)"),
                                None,
                                cx,
                            );
                        }
                        Err(e) => {
                            this.voice_live_omni_setup_open = true;
                            this.voice_live_omni_notice = Some(e);
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Switches between Phase 1 (Local STT) and Phase 2 (MiniCPM-o Omni Duplex).
    pub(super) fn select_voice_live_engine(
        &mut self,
        engine: VoiceLiveEngine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.voice_live_engine == engine && !self.voice_live_omni_setup_open {
            return;
        }
        let was_active = self.is_voice_live_active();
        self.voice_live_engine = engine;
        self.voice_live_omni_notice = None;
        match engine {
            VoiceLiveEngine::LocalStt => {
                self.voice_live_omni_setup_open = false;
                if was_active {
                    self.start_local_stt_voice_live(window, cx);
                } else {
                    cx.notify();
                }
            }
            VoiceLiveEngine::OmniDuplex => {
                let status = self.backend.app.omni.status();
                if status.is_ready() {
                    self.start_omni_duplex_voice_live(window, cx);
                } else {
                    self.backend.app.speech.stop_voice_assistant();
                    self.voice_live_omni_setup_open = true;
                    cx.notify();
                }
            }
        }
    }

    /// Clones and builds `OpenBMB/llama.cpp-omni` (`llama-omni-server`) into managed runtimes.
    pub(super) fn build_omni_runtime(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.backend.app.omni.is_installing() {
            return;
        }
        self.voice_live_omni_notice =
            Some("Cloning & building OpenBMB/llama.cpp-omni with CMake (this may take a few minutes)…".into());
        let rx = self.backend.install_omni_runtime();
        let win_handle = window.window_handle();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("Build task cancelled.".into()));
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    match res {
                        Ok(info) => {
                            this.voice_live_omni_notice = Some(format!(
                                "Installed llama-omni-server at {}",
                                info.path.display()
                            ));
                            if this.backend.app.omni.status().is_ready() {
                                this.start_omni_duplex_voice_live(window, cx);
                            }
                        }
                        Err(e) => {
                            this.voice_live_omni_notice = Some(format!("Build failed: {e}"));
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Stops hands-free Voice Live listening immediately and releases the microphone.
    pub(super) fn stop_voice_live(&mut self, cx: &mut Context<Self>) {
        let was_active = self.is_voice_live_active();
        self.backend.app.speech.stop_voice_assistant();
        self.backend.app.omni.stop();
        self.voice_live_starting = false;
        self.voice_live_start_stage = None;
        self.voice_live_checking = false;
        self.voice_live_smoothed_level = 0.0;
        self.voice_live_partial = None;
        self.voice_live_pending_confirm = None;
        self.voice_live_omni_setup_open = false;
        self.voice_live_turn_pending_chime = false;
        if was_active {
            self.maybe_play_voice_chime(ChimeKind::ListeningStopped);
        }
        cx.notify();
    }

    /// Runs a smooth ~22 fps animation ticker while Voice Live is active so the pulsing privacy
    /// halo and waveform bars respond organically to live microphone amplitude.
    pub(super) fn start_voice_live_ticker(&mut self, cx: &mut Context<Self>) {
        if self.voice_live_ticker_active {
            return;
        }
        self.voice_live_ticker_active = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(VOICE_LIVE_TICK_MS))
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        let active = this.is_voice_live_active();
                        // Gate the mic while Read Aloud / voice-memo playback is audible.
                        let speaker_busy = this.speaker_output_active();
                        this.backend.app.speech.set_speaker_active(speaker_busy);
                        if !active {
                            this.voice_live_ticker_active = false;
                            this.voice_live_smoothed_level = 0.0;
                            cx.notify();
                            return false;
                        }
                        let raw_level =
                            (this.voice_live_raw_mic_level() * 1.45).clamp(0.0, 1.0);
                        // Fast attack, smooth organic decay so pulses match speech cadences.
                        let alpha = if raw_level > this.voice_live_smoothed_level {
                            0.55
                        } else {
                            0.22
                        };
                        this.voice_live_smoothed_level +=
                            (raw_level - this.voice_live_smoothed_level) * alpha;
                        this.voice_live_phase =
                            (this.voice_live_phase + 0.14) % std::f32::consts::TAU;

                        // Auto-expire the "Was this for me?" prompt once its countdown finishes.
                        if this
                            .voice_live_pending_confirm
                            .as_ref()
                            .is_some_and(VoicePendingConfirm::is_expired)
                        {
                            this.voice_live_pending_confirm = None;
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// Handles live backend events from `SpeechManager`'s continuous Voice Live listener.
    pub(super) fn handle_voice_assistant_event(
        &mut self,
        event: VoiceAssistantEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            VoiceAssistantEvent::Starting { stage } => {
                if self.voice_live_starting {
                    self.voice_live_start_stage = Some(stage);
                    cx.notify();
                }
            }
            VoiceAssistantEvent::StateChanged { active } => {
                if active {
                    self.start_voice_live_ticker(cx);
                } else {
                    self.voice_live_starting = false;
                    self.voice_live_checking = false;
                    self.voice_live_partial = None;
                    self.voice_live_smoothed_level = 0.0;
                }
                self.voice_live_start_stage = None;
                cx.notify();
            }
            VoiceAssistantEvent::Partial { text } => {
                if !self.is_visible_in_main.get() {
                    return;
                }
                let trimmed = text.trim().to_string();
                self.voice_live_partial = (!trimmed.is_empty()).then_some(trimmed);
                cx.notify();
            }
            VoiceAssistantEvent::Error { message } => {
                self.show_toast(message, None, cx);
                cx.notify();
            }
            VoiceAssistantEvent::OmniResponse { text } => {
                if !self.is_visible_in_main.get() {
                    return;
                }
                let trimmed = text.trim().to_string();
                if trimmed.is_empty() {
                    return;
                }
                self.voice_live_partial = None;
                self.voice_live_pending_confirm = None;
                self.dispatch_voice_live_command(trimmed, window, cx);
                cx.notify();
            }
            VoiceAssistantEvent::Utterance { text, .. } => {
                // Only the currently visible ChatWindow handles live voice commands so hidden
                // tabs or popout windows never double-dispatch the same utterance.
                if !self.is_visible_in_main.get() {
                    return;
                }
                self.voice_live_partial = None;
                let trimmed = text.trim().to_string();
                if trimmed.is_empty() {
                    return;
                }
                let ctx = self.build_voice_gate_context();
                let preferred_model = self.selected_model.clone();
                self.voice_live_checking = true;
                let rx = self
                    .backend
                    .classify_voice_utterance(trimmed, ctx, preferred_model);
                let win_handle = window.window_handle();
                cx.notify();

                cx.spawn(async move |this, cx| {
                    let Ok(decision) = rx.await else {
                        return;
                    };
                    let _ = win_handle.update(cx, |_, window, cx| {
                        let _ = this.update(cx, |this, cx| {
                            this.voice_live_checking = false;
                            if !this.is_voice_live_active() {
                                cx.notify();
                                return;
                            }
                            match decision {
                                VoiceGateDecision::QuickAction { action } => match action {
                                    VoiceQuickAction::UndoLastChange => {
                                        this.maybe_play_voice_chime(ChimeKind::Done);
                                        if this.active_presentation.is_some() {
                                            this.undo_presentation_edit(window, cx);
                                        } else {
                                            this.undo_latest_checkpoint(cx);
                                        }
                                    }
                                    VoiceQuickAction::StopGeneration => {
                                        this.maybe_play_voice_chime(ChimeKind::Done);
                                        this.stop_current(cx);
                                    }
                                    VoiceQuickAction::ConfirmUncertain => {
                                        if let Some(pending) =
                                            this.voice_live_pending_confirm.take()
                                        {
                                            this.dispatch_voice_live_command(
                                                pending.text,
                                                window,
                                                cx,
                                            );
                                        }
                                    }
                                    VoiceQuickAction::DismissUncertain => {
                                        this.voice_live_pending_confirm = None;
                                    }
                                },
                                VoiceGateDecision::Direct { text, .. } => {
                                    this.voice_live_pending_confirm = None;
                                    this.dispatch_voice_live_command(text, window, cx);
                                }
                                VoiceGateDecision::Uncertain { text, .. } => {
                                    if !text.is_empty() {
                                        this.maybe_play_voice_chime(ChimeKind::Uncertain);
                                        this.voice_live_pending_confirm =
                                            Some(VoicePendingConfirm {
                                                text,
                                                created_at: Instant::now(),
                                                ttl_secs: UNCERTAIN_CONFIRM_TTL_SECS,
                                                uncertain: true,
                                            });
                                    }
                                }
                                VoiceGateDecision::Ignored {
                                    text,
                                    offer_confirm,
                                    ..
                                } => {
                                    if offer_confirm && !text.is_empty() {
                                        this.maybe_play_voice_chime(ChimeKind::Uncertain);
                                        this.voice_live_pending_confirm =
                                            Some(VoicePendingConfirm {
                                                text,
                                                created_at: Instant::now(),
                                                ttl_secs: IGNORED_CONFIRM_TTL_SECS,
                                                uncertain: false,
                                            });
                                    }
                                }
                            }
                            cx.notify();
                        });
                    });
                })
                .detach();
            }
        }
    }

    /// `true` while Read Aloud (`say`) or voice-memo playback child processes are still running.
    fn speaker_output_active(&mut self) -> bool {
        let running = |slot: &mut Option<(usize, std::process::Child)>| {
            slot.as_mut()
                .is_some_and(|(_, child)| matches!(child.try_wait(), Ok(None)))
        };
        running(&mut self.tts_child) | running(&mut self.voice_play_child)
    }

    /// Confirms the held "Was this for me?" utterance (⌘Y) and sends it to the agent.
    /// No-op when no confirmation card is open.
    pub(super) fn confirm_pending_voice_utterance(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self
            .voice_live_pending_confirm
            .take()
            .filter(|c| !c.is_expired())
        else {
            return;
        };
        self.dispatch_voice_live_command(pending.text, window, cx);
        cx.notify();
    }

    fn build_voice_gate_context(&self) -> VoiceGateContext {
        let dropped_recently = self
            .last_attachment_at
            .is_some_and(|t| t.elapsed() <= Duration::from_secs(ATTACHMENT_BIND_WINDOW_SECS));

        let active_presentation = self.active_presentation.as_ref().map(|pres| {
            let rel = pres
                .path
                .strip_prefix(&pres.project_root)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| pres.path.display().to_string());
            (rel, pres.slide_idx + 1, pres.deck.slides.len())
        });

        let last_assistant_snippet = self.blocks.iter().rev().find_map(|b| match b {
            ChatBlock::Assistant { text, .. } if !text.trim().is_empty() => Some(text.trim()),
            _ => None,
        });
        let has_active_question = self
            .active_session
            .as_deref()
            .is_some_and(|sid| self.pending_user_questions_by_session.contains_key(sid));
        let assistant_expecting_reply = has_active_question
            || last_assistant_snippet.is_some_and(|s| s.trim_end().ends_with('?'));

        let pending_uncertain_prompt = self
            .voice_live_pending_confirm
            .as_ref()
            .is_some_and(|c| !c.is_expired());

        VoiceGateContext {
            has_pending_images: !self.pending_images.is_empty(),
            dropped_attachment_recently: dropped_recently,
            active_presentation,
            assistant_expecting_reply,
            pending_uncertain_prompt,
            last_assistant_snippet: last_assistant_snippet.map(|s| s.chars().take(180).collect()),
            agent_busy: self.busy,
            smart_listen: self.voice_live_smart_listen,
        }
    }

    /// Auto-copies any pending dragged/pasted images into `<project>/assets/`, enriches the
    /// hidden prompt with active UI/presentation context, and dispatches (or steers) immediately
    /// without requiring the user to press Send.
    pub(super) fn dispatch_voice_live_command(
        &mut self,
        spoken_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let spoken = spoken_text.trim().to_string();
        if spoken.is_empty() {
            return;
        }
        if self.selected_project.is_none() {
            self.show_toast("Select a project folder first to use Voice Live.".into(), None, cx);
            return;
        }
        let model_id = if let Some(provider) = self.engine.subscription() {
            self.resolved_cloud_model(provider)
                .map(|r| r.raw_model_id)
                .or_else(|| self.provider_selected_model.get(&provider).cloned())
                .unwrap_or_default()
        } else {
            let Some(mid) = self.selected_model.clone() else {
                self.show_toast("Load a local model first to use Voice Live.".into(), None, cx);
                return;
            };
            mid
        };

        self.maybe_play_voice_chime(ChimeKind::HeardActing);
        self.voice_live_turn_pending_chime = true;

        // If the user has dragged/pasted images waiting in the composer, copy any external ones
        // into `<project>/assets/` right now so the model gets real workspace-relative paths
        // ready to pass directly into `update_presentation` (`image_path`).
        let mut workspace_image_rels: Vec<String> = Vec::new();
        if let Some(root) = self.project_root() {
            for item in &mut self.pending_images {
                if let Some(rel) = item
                    .attachment
                    .source_path
                    .as_deref()
                    .and_then(|sp| attachments::project_relative_image_path(sp, &root))
                {
                    workspace_image_rels.push(rel);
                } else if let Ok((dest_abs, rel)) =
                    attachments::copy_image_into_project(&item.attachment, &root)
                {
                    Arc::make_mut(&mut item.attachment).source_path =
                        Some(dest_abs.display().to_string());
                    workspace_image_rels.push(rel);
                }
            }
            if !workspace_image_rels.is_empty() {
                self.image_rel_cache.borrow_mut().clear();
            }
        }

        // Build hidden live context prefix so deictic phrases ("put this into the presentation",
        // "tighten this slide") resolve immediately while keeping the visible chat bubble crisp.
        let mut ctx_lines = vec![
            "[Voice Live Context — user is speaking hands-free]".to_string(),
            "- Execute the requested action directly with tools and reply with a concise 1-2 sentence confirmation in chat.".to_string(),
        ];
        if let Some(pres) = &self.active_presentation {
            let rel = pres
                .path
                .strip_prefix(&pres.project_root)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| pres.path.display().to_string());
            let slide_title = pres
                .deck
                .slides
                .get(pres.slide_idx)
                .map(|s| s.title.as_str())
                .unwrap_or("");
            ctx_lines.push(format!(
                "- Currently open presentation: `{rel}` — viewing slide {} of {} (\"{}\"). Prefer `update_presentation` for incremental edits.",
                pres.slide_idx + 1,
                pres.deck.slides.len(),
                slide_title
            ));
        } else if !self.desk_presentations.is_empty() {
            let list: Vec<String> = self
                .desk_presentations
                .iter()
                .take(4)
                .map(|d| format!("`presentations/{}` (\"{}\", {} slides)", d.filename, d.title, d.slide_count))
                .collect();
            ctx_lines.push(format!(
                "- Available presentations in project: {}. Prefer `update_presentation` when editing an existing deck.",
                list.join(", ")
            ));
        }
        if !workspace_image_rels.is_empty() {
            ctx_lines.push(format!(
                "- Newly attached images saved in workspace (ready for `update_presentation` `image_path`): {}",
                workspace_image_rels
                    .iter()
                    .map(|r| format!("`{r}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }

        // Combine any typed draft text with the spoken utterance cleanly.
        let existing_draft = self.composer.read(cx).value().trim().to_string();
        let display_text = if existing_draft.is_empty() {
            spoken.clone()
        } else {
            format!("{existing_draft} {spoken}")
        };
        let prompt_text = format!("{}\n\nUser said: {}", ctx_lines.join("\n"), display_text);

        if self.busy {
            let _ = self.respond_pending_permission(false, cx);
            let images = std::mem::take(&mut self.pending_images);
            let referenced_threads = std::mem::take(&mut self.pending_referenced_threads);
            let pasted_texts = std::mem::take(&mut self.pending_pasted_texts);
            let quotes = std::mem::take(&mut self.pending_quotes);
            self.composer
                .update(cx, |state, cx| state.set_value("", window, cx));
            self.dispatch_steer(
                display_text.clone(),
                display_text,
                prompt_text,
                images,
                referenced_threads,
                pasted_texts,
                quotes,
                model_id,
                window,
                cx,
            );
            return;
        }

        let images = self.pending_images.clone();
        let referenced_threads = self.pending_referenced_threads.clone();
        let pasted_texts = self.pending_pasted_texts.clone();
        let quotes = self.pending_quotes.clone();
        let active_skill = self.active_skill.clone();
        self.send_or_prompt_room(
            display_text.clone(),
            display_text,
            prompt_text,
            images,
            referenced_threads,
            pasted_texts,
            quotes,
            active_skill,
            model_id,
            true,
            window,
            cx,
        );
    }

    /// Renders a concentric pulsing mic orb whose outer halo expands and brightens in real time
    /// with live microphone RMS + a gentle idle breathing curve so the user can always tell at a
    /// glance that the microphone is active.
    pub(super) fn render_pulsing_mic_orb(&self, color: Hsla, compact: bool) -> AnyElement {
        let level = self.voice_live_smoothed_level.clamp(0.0, 1.0);
        let breath = (self.voice_live_phase.sin() * 0.5 + 0.5).clamp(0.0, 1.0);
        let pulse = (breath * 0.28 + level * 0.92).clamp(0.0, 1.0);

        let box_sz = if compact { 18.0 } else { 24.0 };
        let outer_sz = if compact {
            10.0 + pulse * 8.0
        } else {
            13.0 + pulse * 11.0
        };
        let mid_sz = if compact {
            8.0 + pulse * 4.0
        } else {
            10.0 + pulse * 6.0
        };
        let core_sz = if compact { 6.5 } else { 8.5 };

        div()
            .relative()
            .size(px(box_sz))
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            // Outer reactive audio halo
            .child(
                div()
                    .absolute()
                    .size(px(outer_sz))
                    .rounded_full()
                    .bg(color.opacity(0.12 + pulse * 0.24)),
            )
            // Mid pulsing ring
            .child(
                div()
                    .absolute()
                    .size(px(mid_sz))
                    .rounded_full()
                    .border_1()
                    .border_color(color.opacity(0.32 + pulse * 0.45)),
            )
            // Solid bright core dot
            .child(
                div()
                    .size(px(core_sz))
                    .rounded_full()
                    .bg(color),
            )
            .into_any_element()
    }

    /// Compact unmistakable privacy pill shown in the top Chat header AND Presentation Mode bar
    /// whenever Voice Live is capturing audio — click anywhere on it to stop listening immediately.
    pub(super) fn render_voice_live_privacy_pill(
        &self,
        id: &'static str,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let active = self.is_voice_live_active();
        if !active && !self.voice_live_starting {
            return None;
        }
        let hearing = self.voice_live_hearing_speech();
        let omni_active = self.backend.app.omni.is_active();
        let accent = if self.voice_live_checking || omni_active {
            p.accent
        } else if hearing {
            p.good
        } else {
            p.good.opacity(0.92)
        };
        let label = if self.voice_live_starting {
            "MIC STARTING"
        } else if self.voice_live_checking {
            "CHECKING"
        } else if omni_active {
            if hearing { "OMNI HEARING" } else { "OMNI DUPLEX" }
        } else if hearing {
            "HEARING YOU"
        } else {
            "MIC LIVE"
        };

        Some(
            h_flex()
                .id(id)
                .flex_shrink_0()
                .cursor_pointer()
                .pl_1p5()
                .pr_2p5()
                .py(px(2.0))
                .gap_1()
                .items_center()
                .rounded_full()
                .bg(accent.opacity(0.14 + self.voice_live_smoothed_level * 0.14))
                .border_1()
                .border_color(accent.opacity(0.45 + self.voice_live_smoothed_level * 0.45))
                .hover(move |d| d.bg(accent.opacity(0.24)))
                .tooltip(|w, cx| {
                    Tooltip::new(
                        "Microphone is listening locally (100% private, on-device). Click to stop (⌘⇧L)",
                    )
                    .build(w, cx)
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.stop_voice_live(cx);
                }))
                .child(self.render_pulsing_mic_orb(accent, true))
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(accent)
                        .child(label),
                )
                .into_any_element(),
        )
    }

    /// Rich inline Voice Live banner inside the top of the composer card showing the pulsing
    /// mic-reactive indicator, 7-bar audio level visualizer, Smart Listen toggle, Chimes toggle,
    /// Stop button, and a transparent 1-click override strip for ignored background speech.
    pub(super) fn render_voice_live_composer_bar(
        &self,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let active = self.is_voice_live_active();
        let omni_setup = self.voice_live_omni_setup_open;
        if !active && !self.voice_live_starting && !omni_setup {
            return None;
        }
        let omni_active = self.backend.app.omni.is_active();
        let hearing = self.voice_live_hearing_speech();
        let level = self.voice_live_smoothed_level.clamp(0.0, 1.0);
        let accent = if self.voice_live_checking || omni_active || omni_setup {
            p.accent
        } else {
            p.good
        };
        let status_label: String = if omni_setup {
            "MiniCPM-o 5.5 Full-Duplex Setup".to_string()
        } else if self.voice_live_starting {
            if self.voice_live_engine == VoiceLiveEngine::OmniDuplex {
                "Starting MiniCPM-o Full-Duplex (TTS off)…".to_string()
            } else {
                self.voice_live_start_stage
                    .clone()
                    .unwrap_or_else(|| "Loading speech model…".to_string())
            }
        } else if omni_active {
            if hearing {
                "MiniCPM-o Duplex · Hearing you…".to_string()
            } else {
                "MiniCPM-o Duplex · Listening (TTS off)".to_string()
            }
        } else if self.voice_live_checking {
            "Checking if addressed to assistant…".to_string()
        } else if self.voice_live_partial.is_some() {
            "Listening… (keep speaking or pause to send)".to_string()
        } else if hearing {
            "Hearing you…".to_string()
        } else if self.voice_live_smart_listen {
            "Listening locally · Smart Listen".to_string()
        } else {
            "Listening locally · Hands-free".to_string()
        };
        let hint_text = if omni_setup {
            "Native audio+vision streaming via llama-omni-server (zero TTS voice)".to_string()
        } else if let Some(partial) = self.voice_live_partial.as_deref() {
            format!("“{partial}…”")
        } else if omni_active {
            self.backend
                .app
                .omni
                .active_model_name()
                .map(|m| format!("{m} · Drag images & speak naturally"))
                .unwrap_or_else(|| "Drag images & speak naturally".to_string())
        } else if self.voice_live_starting {
            "First start takes a few seconds while the on-device model loads".to_string()
        } else if !self.pending_images.is_empty() {
            "Image ready — speak to act immediately".to_string()
        } else if self.voice_live_smart_listen {
            "Drag images & speak, or talk directly to the assistant".to_string()
        } else {
            "Every spoken phrase sends automatically".to_string()
        };
        let bar_weights = [0.35_f32, 0.65, 0.92, 1.0, 0.88, 0.62, 0.38];
        let phase = self.voice_live_phase;
        let smart_on = self.voice_live_smart_listen;
        let chimes_on = self.voice_live_chimes;
        let engine = self.voice_live_engine;
        let omni_status = if omni_setup {
            Some(self.backend.app.omni.status())
        } else {
            None
        };
        let omni_installing = self.backend.app.omni.is_installing();
        let omni_notice = self.voice_live_omni_notice.clone();
        let pending_confirm = self
            .voice_live_pending_confirm
            .as_ref()
            .filter(|c| !c.is_expired())
            .cloned();

        Some(
            v_flex()
                .id("composer-voice-live-bar")
                .flex_shrink_0()
                .w_full()
                .bg(accent.opacity(0.08 + level * 0.06))
                .border_b_1()
                .border_color(accent.opacity(0.28 + level * 0.32))
                .child(
                    h_flex()
                        .w_full()
                        .px_3()
                        .py_1p5()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .child(
                            h_flex()
                                .min_w_0()
                                .gap_2()
                                .items_center()
                                .child(self.render_pulsing_mic_orb(accent, false))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(accent)
                                        .flex_shrink_0()
                                        .child(status_label),
                                )
                                .when(active, |row| {
                                    row.child(
                                        h_flex()
                                            .h(px(16.0))
                                            .gap(px(2.0))
                                            .items_center()
                                            .flex_shrink_0()
                                            .children(bar_weights.into_iter().enumerate().map(
                                                |(i, w)| {
                                                    let wave = ((phase + i as f32 * 0.75).sin()
                                                        * 0.5
                                                        + 0.5)
                                                        * 0.22;
                                                    let h = 3.0
                                                        + ((level * w + wave * 0.5).clamp(0.0, 1.0)
                                                            * 12.0);
                                                    div()
                                                        .w(px(2.5))
                                                        .h(px(h))
                                                        .rounded_full()
                                                        .bg(accent.opacity(0.4 + level * 0.6))
                                                },
                                            )),
                                    )
                                })
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(hint_text),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .flex_shrink_0()
                                .child(
                                    h_flex()
                                        .id("voice-live-engine-toggle")
                                        .cursor_pointer()
                                        .px_2()
                                        .py(px(2.0))
                                        .items_center()
                                        .gap_1()
                                        .rounded(px(6.0))
                                        .bg(if engine == VoiceLiveEngine::OmniDuplex {
                                            p.accent.opacity(0.18)
                                        } else {
                                            p.surface_subtle
                                        })
                                        .border_1()
                                        .border_color(if engine == VoiceLiveEngine::OmniDuplex {
                                            p.accent.opacity(0.55)
                                        } else {
                                            p.line
                                        })
                                        .hover(move |d| d.bg(p.hover))
                                        .text_size(px(11.0))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(if engine == VoiceLiveEngine::OmniDuplex {
                                            p.accent
                                        } else {
                                            p.text
                                        })
                                        .tooltip(move |w, cx| {
                                            let tip = if engine == VoiceLiveEngine::OmniDuplex {
                                                "Phase 2 Omni Duplex (MiniCPM-o 5.5 via llama-omni-server, TTS off). Click to switch back to Local STT."
                                            } else {
                                                "Switch to Phase 2 MiniCPM-o 5.5 native full-duplex audio+vision engine (TTS disabled)"
                                            };
                                            Tooltip::new(tip).build(w, cx)
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            let next = match engine {
                                                VoiceLiveEngine::LocalStt => {
                                                    VoiceLiveEngine::OmniDuplex
                                                }
                                                VoiceLiveEngine::OmniDuplex => {
                                                    VoiceLiveEngine::LocalStt
                                                }
                                            };
                                            this.select_voice_live_engine(next, window, cx);
                                        }))
                                        .child(if engine == VoiceLiveEngine::OmniDuplex {
                                            "Omni Duplex"
                                        } else {
                                            "Local STT"
                                        }),
                                )
                                .when(engine == VoiceLiveEngine::LocalStt, |row| {
                                    row.child(
                                        h_flex()
                                            .id("voice-live-smart-toggle")
                                            .cursor_pointer()
                                            .px_2()
                                            .py(px(2.0))
                                            .items_center()
                                            .gap_1()
                                            .rounded(px(6.0))
                                            .bg(if smart_on {
                                                p.accent.opacity(0.14)
                                            } else {
                                                p.surface_subtle
                                            })
                                            .border_1()
                                            .border_color(if smart_on {
                                                p.accent.opacity(0.45)
                                            } else {
                                                p.line
                                            })
                                            .hover(move |d| d.bg(p.hover))
                                            .text_size(px(11.0))
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(if smart_on { p.accent } else { p.muted })
                                            .tooltip(move |w, cx| {
                                                let tip = if smart_on {
                                                    "Smart Listen ON: ignores thinking out loud & side chatter; auto-sends commands directed at the assistant or paired with dropped images. Click for Always Send."
                                                } else {
                                                    "Always Send ON: sends every spoken phrase automatically. Click to enable Smart Listen addressee detection."
                                                };
                                                Tooltip::new(tip).build(w, cx)
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.voice_live_smart_listen =
                                                    !this.voice_live_smart_listen;
                                                cx.notify();
                                            }))
                                            .child(if smart_on {
                                                "Smart Listen"
                                            } else {
                                                "Always Send"
                                            }),
                                    )
                                })
                                .child(
                                    h_flex()
                                        .id("voice-live-chimes-toggle")
                                        .cursor_pointer()
                                        .px_1p5()
                                        .py(px(2.0))
                                        .items_center()
                                        .rounded(px(6.0))
                                        .bg(p.surface_subtle)
                                        .border_1()
                                        .border_color(p.line)
                                        .hover(move |d| d.bg(p.hover))
                                        .text_size(px(11.0))
                                        .text_color(if chimes_on { p.text } else { p.muted })
                                        .tooltip(move |w, cx| {
                                            let tip = if chimes_on {
                                                "Subtle audio chimes ON (click to mute)"
                                            } else {
                                                "Audio chimes muted (click to enable)"
                                            };
                                            Tooltip::new(tip).build(w, cx)
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.voice_live_chimes = !this.voice_live_chimes;
                                            if this.voice_live_chimes {
                                                this.maybe_play_voice_chime(ChimeKind::HeardActing);
                                            }
                                            cx.notify();
                                        }))
                                        .child(if chimes_on { "Chimes" } else { "Muted" }),
                                )
                                .child(
                                    h_flex()
                                        .id("voice-live-stop-btn")
                                        .cursor_pointer()
                                        .px_2()
                                        .py(px(2.0))
                                        .gap_1()
                                        .items_center()
                                        .rounded(px(6.0))
                                        .bg(p.bad.opacity(0.14))
                                        .border_1()
                                        .border_color(p.bad.opacity(0.42))
                                        .hover(move |d| d.bg(p.bad.opacity(0.24)))
                                        .text_size(px(11.0))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.bad)
                                        .tooltip(|w, cx| {
                                            Tooltip::new("Stop Voice Live & release microphone (⌘⇧L)")
                                                .build(w, cx)
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.stop_voice_live(cx);
                                        }))
                                        .child("Stop"),
                                ),
                        ),
                )
                .when_some(omni_status, |col, st| {
                    let has_bin = st.runtime.is_some() || st.external_url.is_some();
                    let has_model = !st.models.is_empty() || st.external_url.is_some();
                    col.child(
                        v_flex()
                            .w_full()
                            .px_3()
                            .py_2()
                            .gap_1p5()
                            .border_t_1()
                            .border_color(p.accent.opacity(0.35))
                            .bg(p.surface_subtle.opacity(0.85))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.text)
                                            .child(if has_bin {
                                                "1. Runtime: llama-omni-server ready"
                                            } else {
                                                "1. Runtime: llama-omni-server not built yet (needs git + cmake)"
                                            }),
                                    )
                                    .when(!has_bin, |row| {
                                        row.child(
                                            h_flex()
                                                .id("voice-live-build-omni")
                                                .cursor_pointer()
                                                .px_2p5()
                                                .py_1()
                                                .rounded(px(6.0))
                                                .bg(p.accent)
                                                .hover(move |d| d.bg(p.accent.opacity(0.88)))
                                                .text_size(px(11.0))
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.accent_text)
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.build_omni_runtime(window, cx);
                                                }))
                                                .child(if omni_installing {
                                                    "Building…"
                                                } else {
                                                    "Build llama-omni-server"
                                                }),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(if has_model { p.good } else { p.muted })
                                            .child(if let Some(m) = st.models.first() {
                                                format!("2. Model: {} ready", m.name)
                                            } else {
                                                "2. Model: download openbmb/MiniCPM-o-5_5-gguf (auto-detected from HF cache, LM Studio, or SUPERVISER_OMNI_MODEL_DIR)".into()
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .id("voice-live-back-stt")
                                            .cursor_pointer()
                                            .px_2()
                                            .py(px(3.0))
                                            .rounded(px(6.0))
                                            .bg(p.panel)
                                            .border_1()
                                            .border_color(p.line)
                                            .hover(move |d| d.bg(p.hover))
                                            .text_size(px(11.0))
                                            .text_color(p.text)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.select_voice_live_engine(
                                                    VoiceLiveEngine::LocalStt,
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .child("Use Local STT"),
                                    ),
                            )
                            .when_some(omni_notice, |box_el, msg| {
                                box_el.child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(p.warn)
                                        .child(msg),
                                )
                            }),
                    )
                })
                .when_some(pending_confirm, |col, confirm| {
                    let send_text = confirm.text.clone();
                    let rem_secs = confirm.remaining_secs();
                    let rem_frac = confirm.remaining_fraction();
                    let tone = if confirm.uncertain { p.warn } else { p.accent };
                    let heading = if confirm.uncertain {
                        "Was this for me?"
                    } else {
                        "Was this for me? (looked like side speech)"
                    };

                    col.child(
                        v_flex()
                            .w_full()
                            .border_t_1()
                            .border_color(tone.opacity(0.45))
                            .bg(tone.opacity(0.11))
                            .child(
                                h_flex()
                                    .w_full()
                                    .px_3()
                                    .py_2()
                                    .gap_3()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_2()
                                            .items_start()
                                            .child(
                                                div()
                                                    .mt(px(3.0))
                                                    .w(px(3.0))
                                                    .h(px(28.0))
                                                    .flex_shrink_0()
                                                    .rounded_full()
                                                    .bg(tone),
                                            )
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .gap(px(2.0))
                                                    .child(
                                                        h_flex()
                                                            .gap_2()
                                                            .items_center()
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(tone)
                                                                    .child(heading),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(10.5))
                                                                    .text_color(p.muted)
                                                                    .child(format!(
                                                                        "Say “yes”, press ⌘Y or click · {rem_secs}s"
                                                                    )),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(p.text)
                                                            .child(format!("“{}”", confirm.text)),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .flex_shrink_0()
                                            .child(
                                                h_flex()
                                                    .id("voice-live-send-ignored")
                                                    .cursor_pointer()
                                                    .px_2p5()
                                                    .py_1()
                                                    .rounded(px(7.0))
                                                    .bg(p.accent)
                                                    .hover(move |d| d.bg(p.accent.opacity(0.88)))
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.accent_text)
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.voice_live_pending_confirm = None;
                                                            this.dispatch_voice_live_command(
                                                                send_text.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child("Yes, send it  ⌘Y"),
                                            )
                                            .child(
                                                h_flex()
                                                    .id("voice-live-dismiss-ignored")
                                                    .cursor_pointer()
                                                    .px_2()
                                                    .py_1()
                                                    .rounded(px(7.0))
                                                    .bg(p.surface_subtle)
                                                    .border_1()
                                                    .border_color(p.line)
                                                    .hover(move |d| d.bg(p.hover))
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.voice_live_pending_confirm = None;
                                                        cx.notify();
                                                    }))
                                                    .child("No"),
                                            ),
                                    ),
                            )
                            // Gentle visual countdown bar along the bottom edge
                            .child(
                                div()
                                    .w_full()
                                    .h(px(2.0))
                                    .bg(tone.opacity(0.12))
                                    .child(
                                        div()
                                            .h_full()
                                            .w(gpui_kit::relative(rem_frac))
                                            .bg(tone.opacity(0.65)),
                                    ),
                            ),
                    )
                })
                .into_any_element(),
        )
    }
}
