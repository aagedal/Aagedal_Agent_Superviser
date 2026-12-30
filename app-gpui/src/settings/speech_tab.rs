//! Settings → Speech tab: Handy-style language selector, language-filtered Whisper & Parakeet V3
//! model catalog, automatic in-place detection of models already downloaded by Handy, bundled
//! Silero VAD v4 silence removal, and cached live-meeting audio capture preferences.
//!
//! All disk scans and CoreAudio/CPAL device enumeration happen off the UI thread via
//! [`SettingsWindow::refresh_speech_tab_data`] so scrolling stays 120 FPS smooth.

use superviser_backend::VocabularyScope;
use superviser_speech::{
    CaptureSource, LANGUAGES, SPEECH_MODELS, SpeechBackend, SpeechModelSource, SpeechModelSpec,
    SpeechRunner, language_label, list_input_devices, models_for_language_and_runner,
    resolve_whisper_server, system_audio_supported,
};

use super::kit;
use super::*;

struct SpeechDropdownTrigger {
    id: SharedString,
    label: SharedString,
    bg: Hsla,
    hover_bg: Hsla,
    border: Hsla,
    text: Hsla,
    muted: Hsla,
    selected: bool,
}

impl Selectable for SpeechDropdownTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for SpeechDropdownTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        h_flex()
            .id(self.id)
            .w_full()
            .min_w(px(190.0))
            .cursor_pointer()
            .px_2p5()
            .py(px(6.0))
            .gap_2()
            .items_center()
            .justify_between()
            .rounded(crate::design::radius::SM)
            .bg(if self.selected { hover_bg } else { self.bg })
            .border_1()
            .border_color(self.border)
            .hover(move |d| d.bg(hover_bg))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(self.text)
                    .truncate()
                    .child(self.label),
            )
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(12.0))
                    .flex_shrink_0()
                    .text_color(self.muted),
            )
    }
}

impl SettingsWindow {
    /// Refreshes microphone device list and rescans managed + external (Handy) speech models on
    /// a background thread so `render_speech_tab()` never blocks scrolling with CoreAudio/disk I/O.
    pub(super) fn refresh_speech_tab_data(&mut self, notify_user: bool, cx: &mut Context<Self>) {
        self.speech_devices_loaded = true;
        self.speech_rescanning = true;
        self.speech_refresh_gen = self.speech_refresh_gen.wrapping_add(1);
        let refresh_gen = self.speech_refresh_gen;
        cx.notify();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            app.speech.rescan_models();
            let devices = list_input_devices();
            let whisper_server_ok = resolve_whisper_server().is_some();
            let _ = tx.send((devices, whisper_server_ok));
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.speech_refresh_gen != refresh_gen {
                    return;
                }
                this.speech_rescanning = false;
                if let Ok((devices, whisper_server_ok)) = res {
                    this.speech_input_devices = devices;
                    this.speech_whisper_server_available = whisper_server_ok;
                    if notify_user {
                        this.set_notice(
                            "Rescanned Handy models and audio input devices.",
                            false,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn add_speech_vocab_from_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw = self.speech_vocab_input.read(cx).value().to_string();
        if raw.trim().is_empty() {
            return;
        }
        let scope = self.speech_vocab_scope;
        let prev_len = self
            .backend
            .app
            .speech
            .settings()
            .vocabulary_for_scope(scope)
            .len();
        match self.backend.app.speech.add_vocabulary_terms(scope, &raw) {
            Ok(updated) => {
                let total = updated.len();
                let added = total.saturating_sub(prev_len);
                self.speech_vocab_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.confirm_clear_speech_vocab = false;
                let msg = if added == 0 {
                    format!(
                        "All entered terms are already in {} vocabulary ({total} total).",
                        scope.label()
                    )
                } else {
                    format!(
                        "Added {added} term{} to {} vocabulary ({total} total).",
                        if added == 1 { "" } else { "s" },
                        scope.label()
                    )
                };
                self.set_notice(msg, false, cx);
            }
            Err(e) => {
                self.set_notice(format!("Could not save vocabulary: {e:#}"), true, cx);
            }
        }
    }

    fn import_speech_vocab(&mut self, cx: &mut Context<Self>) {
        if self.speech_vocab_busy {
            return;
        }
        let scope = self.speech_vocab_scope;
        let ent = cx.entity().downgrade();
        choose_file(
            "Import custom vocabulary (.txt, .csv, .tsv, or .json)",
            move |path, cx| {
                let Some(ent) = ent.upgrade() else {
                    return;
                };
                ent.update(cx, |this, cx| {
                    this.speech_vocab_busy = true;
                    this.confirm_clear_speech_vocab = false;
                    cx.notify();
                    let app = this.backend.app.clone();
                    let path_for_io = path.clone();
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    this.backend.tokio.spawn_blocking(move || {
                        let res = app
                            .speech
                            .import_vocabulary_file(&path_for_io, scope, false)
                            .map_err(|e| format!("{e:#}"));
                        let _ = tx.send(res);
                    });
                    cx.spawn(async move |this, cx| {
                        let res = rx
                            .await
                            .unwrap_or_else(|_| Err("Import cancelled".into()));
                        let _ = this.update(cx, |this, cx| {
                            this.speech_vocab_busy = false;
                            match res {
                                Ok((added, total)) => {
                                    let file = path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("file");
                                    this.set_notice(
                                        format!(
                                            "Imported {added} new term{} from {file} ({total} total).",
                                            if added == 1 { "" } else { "s" }
                                        ),
                                        false,
                                        cx,
                                    );
                                }
                                Err(e) => this.set_notice(
                                    format!("Could not import vocabulary: {e}"),
                                    true,
                                    cx,
                                ),
                            }
                        });
                    })
                    .detach();
                });
            },
            cx,
        );
    }

    fn export_speech_vocab(&mut self, scope: Option<VocabularyScope>, cx: &mut Context<Self>) {
        if self.speech_vocab_busy {
            return;
        }
        let suggested = match scope {
            None => "vocabulary-all.json",
            Some(VocabularyScope::Shared) => "vocabulary-shared.txt",
            Some(VocabularyScope::Coding) => "vocabulary-coding.txt",
            Some(VocabularyScope::Office) => "vocabulary-office.txt",
        };
        let ent = cx.entity().downgrade();
        choose_save_path(
            suggested,
            move |path, cx| {
                let Some(ent) = ent.upgrade() else {
                    return;
                };
                ent.update(cx, |this, cx| {
                    this.speech_vocab_busy = true;
                    cx.notify();
                    let app = this.backend.app.clone();
                    let path_for_io = path.clone();
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    this.backend.tokio.spawn_blocking(move || {
                        let res = app
                            .speech
                            .export_vocabulary_file(&path_for_io, scope)
                            .map_err(|e| format!("{e:#}"));
                        let _ = tx.send(res);
                    });
                    cx.spawn(async move |this, cx| {
                        let res = rx
                            .await
                            .unwrap_or_else(|_| Err("Export cancelled".into()));
                        let _ = this.update(cx, |this, cx| {
                            this.speech_vocab_busy = false;
                            match res {
                                Ok(count) => {
                                    let file = path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("file");
                                    this.set_notice(
                                        format!(
                                            "Exported {count} term{} to {file}.",
                                            if count == 1 { "" } else { "s" }
                                        ),
                                        false,
                                        cx,
                                    );
                                }
                                Err(e) => this.set_notice(
                                    format!("Could not export vocabulary: {e}"),
                                    true,
                                    cx,
                                ),
                            }
                        });
                    })
                    .detach();
                });
            },
            cx,
        );
    }

    pub(super) fn render_speech_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx.theme().mode == ThemeMode::Dark);
        let speech = self.backend.app.speech.clone();
        let settings = speech.settings();
        let selected_lang = settings.language.clone();
        let active_target = speech.resolve_active_target(Some(&selected_lang));
        let active_id = active_target.as_ref().map(|t| t.id.as_str());
        let active_runner_filter = self.speech_runner_filter;
        let filtered_models =
            models_for_language_and_runner(&selected_lang, active_runner_filter);
        let external_models = speech.discovered_external_models();
        let input_devices = &self.speech_input_devices;
        let apple_silicon = cfg!(all(target_os = "macos", target_arch = "aarch64"));

        // Collect all currently available (installed managed + external Handy/HF Cache) models
        // so the Available tab mirrors Settings → Models cleanly.
        let installed_curated: Vec<(&'static SpeechModelSpec, superviser_speech::ResolvedSpeechModel)> =
            SPEECH_MODELS
                .iter()
                .filter_map(|spec| {
                    let loc = speech.model_location(spec.id)?;
                    Some((spec, loc))
                })
                .collect();
        let installed_curated_ids: HashSet<&str> =
            installed_curated.iter().map(|(s, _)| s.id).collect();
        let extra_external: Vec<_> = external_models
            .iter()
            .filter(|ext| {
                ext.curated_id
                    .as_deref()
                    .is_none_or(|cid| !installed_curated_ids.contains(cid))
            })
            .collect();
        let total_available_count = installed_curated.len() + extra_external.len();

        let mut visible_langs: Vec<_> = if self.show_all_speech_languages {
            LANGUAGES.iter().collect()
        } else {
            let mut quick: Vec<_> = LANGUAGES.iter().take(12).collect();
            for code in ["no", "sv", "ar"] {
                if let Some(lang) = LANGUAGES.iter().find(|l| l.code == code)
                    && !quick.iter().any(|l| l.code == code)
                {
                    quick.push(lang);
                }
            }
            quick
        };
        if !self.show_all_speech_languages
            && !visible_langs
                .iter()
                .any(|l| l.code.eq_ignore_ascii_case(&selected_lang))
            && let Some(cur) = LANGUAGES
                .iter()
                .find(|l| l.code.eq_ignore_ascii_case(&selected_lang))
        {
            visible_langs.push(cur);
        }

        // Hardware runner filter pills (shared across Available and Discover)
        let runner_choices: Vec<SpeechRunner> = if apple_silicon {
            vec![
                SpeechRunner::All,
                SpeechRunner::NeuralEngine,
                SpeechRunner::Gpu,
                SpeechRunner::Cpu,
            ]
        } else {
            vec![SpeechRunner::All, SpeechRunner::Gpu, SpeechRunner::Cpu]
        };
        let render_runner_pills = |id_prefix: &'static str, cx: &mut Context<Self>| {
            h_flex()
                .gap_1p5()
                .flex_wrap()
                .items_center()
                .children(runner_choices.iter().enumerate().map(|(i, &runner)| {
                    let is_sel = active_runner_filter == runner;
                    div()
                        .id(SharedString::from(format!("{id_prefix}-{i}")))
                        .cursor_pointer()
                        .px_2p5()
                        .py_1()
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(if is_sel { p.accent } else { p.line })
                        .bg(if is_sel {
                            p.accent.opacity(0.14)
                        } else {
                            p.bg
                        })
                        .text_xs()
                        .font_weight(if is_sel {
                            gpui_kit::FontWeight::SEMIBOLD
                        } else {
                            gpui_kit::FontWeight::NORMAL
                        })
                        .text_color(if is_sel { p.accent } else { p.text })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.speech_runner_filter = runner;
                            cx.notify();
                        }))
                        .child(runner.label())
                }))
        };
        let available_runner_pills = render_runner_pills("speech-avail-runner", cx);
        let discover_runner_pills = render_runner_pills("speech-disc-runner", cx);

        // 1. Available models list (curated installed + external Handy/HF Cache, runner-filtered)
        let mut available_section = v_flex().gap_2();
        let mut available_shown = 0usize;

        for (spec, resolved) in &installed_curated {
            if !active_runner_filter.matches_backend(spec.backend) {
                continue;
            }
            available_shown += 1;
            let is_active = active_id == Some(spec.id);
            let supports_lang = spec.supports_language(&selected_lang);
            let spec_id = spec.id.to_string();
            let spec_name = spec.name.to_string();

            let mut badges = h_flex().gap_1p5().items_center().flex_wrap();
            match &resolved.source {
                SpeechModelSource::Managed => {
                    badges = badges.child(Tag::success().small().child("Installed"));
                }
                SpeechModelSource::External { app } => {
                    badges = badges.child(Tag::success().small().child(format!("Found in {app}")));
                }
            }
            badges = badges.child(Tag::secondary().small().child(spec.backend.hardware_badge()));
            if resolved.size_bytes > 0 {
                badges = badges.child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .child(crate::format::format_bytes_compact(resolved.size_bytes)),
                );
            }
            if !supports_lang {
                badges = badges.child(
                    Tag::warning()
                        .small()
                        .child(format!("Not tuned for {}", language_label(&selected_lang))),
                );
            }
            if is_active {
                badges = badges.child(Tag::success().small().child("Active"));
            }
            if spec.backend == SpeechBackend::WhisperCoreMl
                && self.speech_devices_loaded
                && !self.speech_rescanning
                && !self.speech_whisper_server_available
            {
                badges = badges.child(Tag::warning().small().child("Needs whisper-server"));
            }

            let mut actions = h_flex().gap_1p5().items_center();
            if !is_active {
                let id_use = spec_id.clone();
                let name_use = spec_name.clone();
                actions = actions.child(
                    Button::new(SharedString::from(format!("speech-avail-use-{spec_id}")))
                        .small()
                        .primary()
                        .label("Use")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            match this.backend.app.speech.update_settings(|s| {
                                s.active_model_id = Some(id_use.clone());
                            }) {
                                Ok(_) => this.set_notice(
                                    format!("Active speech model set to {name_use}."),
                                    false,
                                    cx,
                                ),
                                Err(e) => this.set_notice(
                                    format!("Could not save speech setting: {e:#}"),
                                    true,
                                    cx,
                                ),
                            }
                        })),
                );
            }
            if resolved.source == SpeechModelSource::Managed {
                let confirming_del = self.confirm_delete_speech_model.as_deref() == Some(spec.id);
                let deleting = self.deleting_speech_models.contains(spec.id);
                let id_del = spec_id.clone();
                let name_del = spec_name.clone();
                if confirming_del {
                    actions = actions
                        .child(
                            Button::new(SharedString::from(format!(
                                "speech-avail-del-yes-{spec_id}"
                            )))
                            .small()
                            .danger()
                            .disabled(deleting)
                            .label(if deleting { "Deleting…" } else { "Confirm" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.confirm_delete_speech_model = None;
                                this.deleting_speech_models.insert(id_del.clone());
                                cx.notify();
                                let rx = this.backend.delete_speech_model(id_del.clone());
                                let id_done = id_del.clone();
                                let name_done = name_del.clone();
                                cx.spawn(async move |this, cx| {
                                    let res = rx
                                        .await
                                        .unwrap_or_else(|_| Err("Delete cancelled".into()));
                                    let _ = this.update(cx, |this, cx| {
                                        this.deleting_speech_models.remove(&id_done);
                                        match res {
                                            Ok(()) => this.set_notice(
                                                format!("Deleted {name_done}."),
                                                false,
                                                cx,
                                            ),
                                            Err(e) => this.set_notice(
                                                format!("Could not delete {name_done}: {e}"),
                                                true,
                                                cx,
                                            ),
                                        }
                                    });
                                })
                                .detach();
                            })),
                        )
                        .child(
                            Button::new(SharedString::from(format!(
                                "speech-avail-del-no-{spec_id}"
                            )))
                            .small()
                            .ghost()
                            .disabled(deleting)
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_delete_speech_model = None;
                                cx.notify();
                            })),
                        );
                } else {
                    actions = actions.child(
                        Button::new(SharedString::from(format!("speech-avail-del-{spec_id}")))
                            .small()
                            .ghost()
                            .disabled(deleting)
                            .label(if deleting { "Deleting…" } else { "Delete" })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.confirm_delete_speech_model = Some(id_del.clone());
                                cx.notify();
                            })),
                    );
                }
            }

            available_section = available_section.child(
                h_flex()
                    .p_3()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .rounded(crate::design::radius::MD)
                    .bg(p.surface_subtle)
                    .border_1()
                    .border_color(if is_active { p.accent } else { p.line })
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .truncate()
                                    .child(spec.name),
                            )
                            .child(badges),
                    )
                    .child(actions),
            );
        }

        for (idx, ext) in extra_external.iter().enumerate() {
            if !active_runner_filter.matches_backend(ext.backend) {
                continue;
            }
            available_shown += 1;
            let is_active = active_id == Some(ext.id.as_str())
                || (ext.curated_id.is_some() && active_id == ext.curated_id.as_deref());
            let supports_lang = ext.supports_language(&selected_lang);
            let ext_id = ext.id.clone();
            let ext_name = ext.name.clone();
            let file_hint = ext
                .load_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();

            let mut badges = h_flex().gap_1p5().items_center().flex_wrap();
            badges = badges.child(
                Tag::success()
                    .small()
                    .child(format!("Found in {}", ext.app)),
            );
            badges = badges.child(Tag::secondary().small().child(ext.backend.hardware_badge()));
            if ext.size_bytes > 0 {
                badges = badges.child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .child(crate::format::format_bytes_compact(ext.size_bytes)),
                );
            }
            if !supports_lang {
                badges = badges.child(
                    Tag::warning()
                        .small()
                        .child(format!("Not tuned for {}", language_label(&selected_lang))),
                );
            }
            if is_active {
                badges = badges.child(Tag::success().small().child("Active"));
            }
            if ext.backend == SpeechBackend::WhisperCoreMl
                && self.speech_devices_loaded
                && !self.speech_rescanning
                && !self.speech_whisper_server_available
            {
                badges = badges.child(Tag::warning().small().child("Needs whisper-server"));
            }

            available_section = available_section.child(
                h_flex()
                    .p_3()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .rounded(crate::design::radius::MD)
                    .bg(p.surface_subtle)
                    .border_1()
                    .border_color(if is_active { p.accent } else { p.line })
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .truncate()
                                    .child(ext.name.clone()),
                            )
                            .child(badges)
                            .when(!file_hint.is_empty(), |col| {
                                col.child(
                                    div()
                                        .text_xs()
                                        .font_family(crate::design::font::MONO)
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(file_hint),
                                )
                            }),
                    )
                    .when(!is_active, |row| {
                        row.child(
                            Button::new(SharedString::from(format!("speech-ext-use-{idx}")))
                                .small()
                                .primary()
                                .label("Use")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    match this.backend.app.speech.update_settings(|s| {
                                        s.active_model_id = Some(ext_id.clone());
                                    }) {
                                        Ok(_) => this.set_notice(
                                            format!("Active speech model set to {ext_name}."),
                                            false,
                                            cx,
                                        ),
                                        Err(e) => this.set_notice(
                                            format!("Could not save speech setting: {e:#}"),
                                            true,
                                            cx,
                                        ),
                                    }
                                })),
                        )
                    }),
            );
        }

        // 2. Discover: Group filtered models by family (Whisper Multilingual, NB-Whisper,
        // KB-Whisper, Parakeet, Cohere, Miskal) with a size/variant dropdown per family.
        let mut family_order: Vec<&'static str> = Vec::new();
        let mut families: HashMap<&'static str, Vec<&'static SpeechModelSpec>> = HashMap::new();
        for &spec in &filtered_models {
            let fid = spec.family_id();
            if !families.contains_key(fid) {
                family_order.push(fid);
            }
            families.entry(fid).or_default().push(spec);
        }

        let mut models_list = v_flex().gap_2p5();
        for (fi, fid) in family_order.iter().enumerate() {
            let Some(variants) = families.get(fid) else {
                continue;
            };
            if variants.is_empty() {
                continue;
            }
            // Pick user's remembered variant for this family if compatible with current filters,
            // else prefer the currently active variant in this family, else top-ranked default.
            let selected_spec = self
                .speech_family_selection
                .get(*fid)
                .and_then(|chosen| variants.iter().copied().find(|v| v.id == chosen))
                .or_else(|| {
                    active_id.and_then(|aid| variants.iter().copied().find(|v| v.id == aid))
                })
                .unwrap_or(variants[0]);

            let spec = selected_spec;
            let loc = speech.model_location(spec.id);
            let is_active = active_id == Some(spec.id);
            let dl_key = format!("speech:{}", spec.id);
            let active_dl = self
                .downloads
                .get(&dl_key)
                .map(|(ev, meter)| (ev.clone(), meter.summary(ev.done, ev.total)));
            let spec_id = spec.id.to_string();
            let spec_name = spec.name.to_string();
            let any_rec = variants.iter().any(|v| v.recommended);

            let mut badges = h_flex().gap_1p5().items_center().flex_wrap();
            if any_rec {
                badges = badges.child(Tag::secondary().small().child("Recommended"));
            }
            badges = badges.child(Tag::secondary().small().child(spec.backend.hardware_badge()));
            badges = badges.child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child(format!(
                        "~{}",
                        crate::format::format_bytes_compact(spec.approx_bytes)
                    )),
            );
            if let Some(ref resolved) = loc {
                match &resolved.source {
                    SpeechModelSource::Managed => {
                        badges = badges.child(Tag::success().small().child("Installed"));
                    }
                    SpeechModelSource::External { app } => {
                        badges = badges.child(
                            Tag::success()
                                .small()
                                .child(format!("Found in {app}")),
                        );
                    }
                }
            }
            if is_active {
                badges = badges.child(Tag::success().small().child("Active"));
            }
            if spec.backend == SpeechBackend::WhisperCoreMl
                && self.speech_devices_loaded
                && !self.speech_rescanning
                && !self.speech_whisper_server_available
            {
                badges = badges.child(Tag::warning().small().child("Needs whisper-server"));
            }

            let mut actions = h_flex().gap_1p5().items_center();
            if let Some((ev, rate)) = active_dl {
                let pct = if ev.total > 0 {
                    ((ev.done as f64 / ev.total as f64) * 100.0).min(100.0)
                } else {
                    0.0
                };
                let dl_id = ev.id.clone();
                actions = actions
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.accent)
                            .child(format!("Downloading {pct:.0}%{rate}")),
                    )
                    .child(
                        Button::new(SharedString::from(format!("speech-cancel-{spec_id}")))
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.backend.app.cancel_download(&dl_id);
                                this.set_notice("Cancelling speech model download…", false, cx);
                            })),
                    );
            } else if let Some(ref resolved) = loc {
                if !is_active {
                    let id_use = spec_id.clone();
                    let name_use = spec_name.clone();
                    actions = actions.child(
                        Button::new(SharedString::from(format!("speech-use-{spec_id}")))
                            .small()
                            .primary()
                            .label("Use")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                match this.backend.app.speech.update_settings(|s| {
                                    s.active_model_id = Some(id_use.clone());
                                }) {
                                    Ok(_) => this.set_notice(
                                        format!("Active speech model set to {name_use}."),
                                        false,
                                        cx,
                                    ),
                                    Err(e) => this.set_notice(
                                        format!("Could not save speech setting: {e:#}"),
                                        true,
                                        cx,
                                    ),
                                }
                            })),
                    );
                }
                if resolved.source == SpeechModelSource::Managed {
                    let confirming_del =
                        self.confirm_delete_speech_model.as_deref() == Some(spec.id);
                    let deleting = self.deleting_speech_models.contains(spec.id);
                    let id_del = spec_id.clone();
                    let name_del = spec_name.clone();
                    if confirming_del {
                        actions = actions
                            .child(
                                Button::new(SharedString::from(format!(
                                    "speech-del-yes-{spec_id}"
                                )))
                                .small()
                                .danger()
                                .disabled(deleting)
                                .label(if deleting { "Deleting…" } else { "Confirm" })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.confirm_delete_speech_model = None;
                                    this.deleting_speech_models.insert(id_del.clone());
                                    cx.notify();
                                    let rx = this.backend.delete_speech_model(id_del.clone());
                                    let id_done = id_del.clone();
                                    let name_done = name_del.clone();
                                    cx.spawn(async move |this, cx| {
                                        let res = rx
                                            .await
                                            .unwrap_or_else(|_| Err("Delete cancelled".into()));
                                        let _ = this.update(cx, |this, cx| {
                                            this.deleting_speech_models.remove(&id_done);
                                            match res {
                                                Ok(()) => this.set_notice(
                                                    format!("Deleted {name_done}."),
                                                    false,
                                                    cx,
                                                ),
                                                Err(e) => this.set_notice(
                                                    format!("Could not delete {name_done}: {e}"),
                                                    true,
                                                    cx,
                                                ),
                                            }
                                        });
                                    })
                                    .detach();
                                })),
                            )
                            .child(
                                Button::new(SharedString::from(format!(
                                    "speech-del-no-{spec_id}"
                                )))
                                .small()
                                .ghost()
                                .disabled(deleting)
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm_delete_speech_model = None;
                                    cx.notify();
                                })),
                            );
                    } else {
                        actions = actions.child(
                            Button::new(SharedString::from(format!("speech-del-{spec_id}")))
                                .small()
                                .ghost()
                                .disabled(deleting)
                                .label(if deleting { "Deleting…" } else { "Delete" })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.confirm_delete_speech_model = Some(id_del.clone());
                                    cx.notify();
                                })),
                        );
                    }
                }
            } else {
                let id_dl = spec_id.clone();
                let name_dl = spec_name.clone();
                actions = actions.child(
                    Button::new(SharedString::from(format!("speech-dl-{spec_id}")))
                        .small()
                        .primary()
                        .label("Download")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            match this.backend.download_speech_model(id_dl.clone()) {
                                Ok(_) => this.set_notice(
                                    format!("Downloading {name_dl}…"),
                                    false,
                                    cx,
                                ),
                                Err(e) => this.set_notice(
                                    format!("Could not start download: {e}"),
                                    true,
                                    cx,
                                ),
                            }
                        })),
                );
            }

            // Optional variant/size dropdown menu when a family has multiple sizes or runners
            let variant_dropdown = if variants.len() > 1 {
                let ent_var = cx.entity();
                let family_key = (*fid).to_string();
                let chosen_id = spec.id.to_string();
                let variants_owned: Vec<(&'static SpeechModelSpec, bool)> = variants
                    .iter()
                    .map(|&v| (v, speech.model_location(v.id).is_some()))
                    .collect();
                let trigger_label: SharedString = format!(
                    "{} ({})",
                    spec.variant_label(),
                    crate::format::format_bytes_compact(spec.approx_bytes)
                )
                .into();
                Some(
                    Popover::new(SharedString::from(format!("speech-fam-var-{fi}")))
                        .anchor(Anchor::BottomLeft)
                        .arrow(false)
                        .trigger(SpeechDropdownTrigger {
                            id: SharedString::from(format!("speech-fam-var-trig-{fi}")),
                            label: trigger_label,
                            bg: p.bg,
                            hover_bg: p.hover,
                            border: p.line,
                            text: p.text,
                            muted: p.muted,
                            selected: false,
                        })
                        .content(move |_, _, cx| {
                            let pop_state = cx.entity().downgrade();
                            let ent = ent_var.clone();
                            let fam = family_key.clone();
                            let cur_id = chosen_id.clone();
                            v_flex()
                                .w(px(330.0))
                                .max_h(px(320.0))
                                .overflow_y_scrollbar()
                                .gap_0p5()
                                .children(variants_owned.iter().enumerate().map(
                                    |(vi, &(v, installed))| {
                                        let is_sel = v.id == cur_id;
                                        let vid = v.id.to_string();
                                        let fam_pick = fam.clone();
                                        let ent_pick = ent.clone();
                                        let pop_pick = pop_state.clone();
                                        h_flex()
                                            .id(("speech-fam-opt", fi * 100 + vi))
                                            .w_full()
                                            .cursor_pointer()
                                            .px_2p5()
                                            .py_1p5()
                                            .gap_2()
                                            .items_center()
                                            .justify_between()
                                            .rounded(crate::design::radius::SM)
                                            .when(is_sel, |d| d.bg(p.selected))
                                            .hover(move |h| h.bg(p.hover))
                                            .on_click(move |_, window, cx| {
                                                if let Some(pop) = pop_pick.upgrade() {
                                                    pop.update(cx, |s, cx| s.dismiss(window, cx));
                                                }
                                                ent_pick.update(cx, |this, cx| {
                                                    this.speech_family_selection
                                                        .insert(fam_pick.clone(), vid.clone());
                                                    cx.notify();
                                                });
                                            })
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .gap_0p5()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(
                                                                gpui_kit::FontWeight::MEDIUM,
                                                            )
                                                            .text_color(p.text)
                                                            .truncate()
                                                            .child(v.variant_label()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(10.5))
                                                            .text_color(p.muted)
                                                            .child(format!(
                                                                "{} · ~{}{}",
                                                                v.backend.hardware_badge(),
                                                                crate::format::format_bytes_compact(
                                                                    v.approx_bytes
                                                                ),
                                                                if installed {
                                                                    " · Installed"
                                                                } else {
                                                                    ""
                                                                }
                                                            )),
                                                    ),
                                            )
                                            .when(is_sel, |r| {
                                                r.child(
                                                    Icon::new(IconName::Check)
                                                        .size(px(12.0))
                                                        .flex_shrink_0()
                                                        .text_color(p.accent),
                                                )
                                            })
                                    },
                                ))
                        }),
                )
            } else {
                None
            };

            let card = v_flex()
                .p_3()
                .gap_2()
                .rounded(crate::design::radius::MD)
                .bg(p.surface_subtle)
                .border_1()
                .border_color(if is_active { p.accent } else { p.line })
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.text)
                                                .child(spec.family_name()),
                                        )
                                        .when(variants.len() > 1, |row| {
                                            row.child(
                                                div()
                                                    .text_size(px(10.5))
                                                    .text_color(p.muted)
                                                    .child(format!("{} options", variants.len())),
                                            )
                                        }),
                                )
                                .child(badges),
                        )
                        .child(actions),
                )
                .when_some(variant_dropdown, |col, dd| {
                    col.child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Size / runner:"),
                            )
                            .child(div().w(px(300.0)).max_w_full().child(dd)),
                    )
                })
                .child(div().text_xs().text_color(p.muted).child(spec.summary));
            models_list = models_list.child(card);
        }

        // Language selector pills
        let mut lang_pills = h_flex().gap_1p5().flex_wrap().items_center();
        for lang in visible_langs {
            let is_sel = selected_lang.eq_ignore_ascii_case(lang.code);
            let code = lang.code.to_string();
            lang_pills = lang_pills.child(
                div()
                    .id(SharedString::from(format!("speech-lang-{}", lang.code)))
                    .cursor_pointer()
                    .px_2p5()
                    .py_1()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(if is_sel { p.accent } else { p.line })
                    .bg(if is_sel {
                        p.accent.opacity(0.14)
                    } else {
                        p.bg
                    })
                    .text_xs()
                    .font_weight(if is_sel {
                        gpui_kit::FontWeight::SEMIBOLD
                    } else {
                        gpui_kit::FontWeight::NORMAL
                    })
                    .text_color(if is_sel { p.accent } else { p.text })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Err(e) = this.backend.app.speech.update_settings(|s| {
                            s.language = code.clone();
                        }) {
                            this.set_notice(format!("{e:#}"), true, cx);
                        } else {
                            cx.notify();
                        }
                    }))
                    .child(lang.label),
            );
        }
        lang_pills = lang_pills.child(
            Button::new("speech-lang-more")
                .xsmall()
                .ghost()
                .label(if self.show_all_speech_languages {
                    "Show fewer"
                } else {
                    "More languages…"
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.show_all_speech_languages = !this.show_all_speech_languages;
                    cx.notify();
                })),
        );

        // Capture source dropdown
        let active_source = settings.capture_source;
        let ent_src = cx.entity();
        let source_dropdown = Popover::new("speech-source-dropdown")
            .anchor(Anchor::BottomLeft)
            .arrow(false)
            .trigger(SpeechDropdownTrigger {
                id: "speech-source-trigger".into(),
                label: active_source.label().into(),
                bg: p.bg,
                hover_bg: p.hover,
                border: p.line,
                text: p.text,
                muted: p.muted,
                selected: false,
            })
            .content(move |_, _, cx| {
                let pop_state = cx.entity().downgrade();
                let ent = ent_src.clone();
                let sys_ok = system_audio_supported();
                let sources = [
                    (CaptureSource::MicOnly, "Mic only", "Your microphone only"),
                    (
                        CaptureSource::MicAndSystem,
                        "Mic + System",
                        "Your mic (You) + system audio (Other)",
                    ),
                    (
                        CaptureSource::SystemOnly,
                        "System only",
                        "System audio playback only (Other)",
                    ),
                ];
                v_flex()
                    .w(px(260.0))
                    .gap_0p5()
                    .children(sources.into_iter().enumerate().map(|(i, (src, label, hint))| {
                        let is_sel = active_source == src;
                        let disabled = src.includes_system() && !sys_ok;
                        let ent_pick = ent.clone();
                        let pop_pick = pop_state.clone();
                        h_flex()
                            .id(("speech-src-opt", i))
                            .w_full()
                            .when(!disabled, |d| d.cursor_pointer())
                            .px_2p5()
                            .py_1p5()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .rounded(crate::design::radius::SM)
                            .when(is_sel, |d| d.bg(p.selected))
                            .when(!disabled, |d| d.hover(move |h| h.bg(p.hover)))
                            .when(disabled, |d| {
                                d.tooltip(|w, cx| {
                                    Tooltip::new(if cfg!(target_os = "macos") {
                                        "System audio capture requires macOS 14.2 or later"
                                    } else {
                                        "System audio capture requires PipeWire on Linux"
                                    })
                                    .build(w, cx)
                                })
                            })
                            .when(!disabled, |d| {
                                d.on_click(move |_, window, cx| {
                                    if let Some(pop) = pop_pick.upgrade() {
                                        pop.update(cx, |s, cx| s.dismiss(window, cx));
                                    }
                                    ent_pick.update(cx, |this, cx| {
                                        if let Err(e) =
                                            this.backend.app.speech.update_settings(|s| {
                                                s.capture_source = src;
                                            })
                                        {
                                            this.set_notice(format!("{e:#}"), true, cx);
                                        } else {
                                            cx.notify();
                                        }
                                    });
                                })
                            })
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(if disabled { p.muted } else { p.text })
                                            .child(label),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(p.muted)
                                            .child(hint),
                                    ),
                            )
                            .when(is_sel, |r| {
                                r.child(
                                    Icon::new(IconName::Check)
                                        .size(px(12.0))
                                        .flex_shrink_0()
                                        .text_color(p.accent),
                                )
                            })
                    }))
            });

        // Microphone device dropdown (System default + cached input devices)
        let active_mic = settings.mic_device.clone();
        let mic_disconnected = active_mic.as_deref().is_some_and(|name| {
            self.speech_devices_loaded
                && !self.speech_rescanning
                && !input_devices.iter().any(|d| d.name == name)
        });
        let mic_disabled = active_source == CaptureSource::SystemOnly;
        let aec_applicable = active_source == CaptureSource::MicAndSystem;
        let active_mic_label: SharedString = active_mic
            .as_deref()
            .unwrap_or("System default")
            .to_string()
            .into();
        let active_mic_label_disabled = active_mic_label.clone();
        let devices_for_menu = input_devices.clone();
        let ent_mic = cx.entity();
        let mic_dropdown = Popover::new("speech-mic-dropdown")
            .anchor(Anchor::BottomLeft)
            .arrow(false)
            .trigger(SpeechDropdownTrigger {
                id: "speech-mic-trigger".into(),
                label: active_mic_label,
                bg: p.bg,
                hover_bg: p.hover,
                border: p.line,
                text: p.text,
                muted: p.muted,
                selected: false,
            })
            .content(move |_, _, cx| {
                let pop_state = cx.entity().downgrade();
                let ent = ent_mic.clone();
                let active_cur = active_mic.clone();
                let mut options: Vec<(Option<String>, String, bool)> = vec![(
                    None,
                    "System default".to_string(),
                    active_cur.is_none(),
                )];
                for dev in &devices_for_menu {
                    let is_sel = active_cur.as_deref() == Some(dev.name.as_str());
                    options.push((Some(dev.name.clone()), dev.name.clone(), is_sel));
                }
                v_flex()
                    .w(px(280.0))
                    .max_h(px(260.0))
                    .overflow_y_scrollbar()
                    .gap_0p5()
                    .children(options.into_iter().enumerate().map(|(i, (val, label, is_sel))| {
                        let ent_pick = ent.clone();
                        let pop_pick = pop_state.clone();
                        h_flex()
                            .id(("speech-mic-opt", i))
                            .w_full()
                            .cursor_pointer()
                            .px_2p5()
                            .py_1p5()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .rounded(crate::design::radius::SM)
                            .when(is_sel, |d| d.bg(p.selected))
                            .hover(move |h| h.bg(p.hover))
                            .on_click(move |_, window, cx| {
                                if let Some(pop) = pop_pick.upgrade() {
                                    pop.update(cx, |s, cx| s.dismiss(window, cx));
                                }
                                let chosen = val.clone();
                                ent_pick.update(cx, |this, cx| {
                                    if let Err(e) = this.backend.app.speech.update_settings(|s| {
                                        s.mic_device = chosen.clone();
                                    }) {
                                        this.set_notice(format!("{e:#}"), true, cx);
                                    } else {
                                        cx.notify();
                                    }
                                });
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.text)
                                    .truncate()
                                    .child(label),
                            )
                            .when(is_sel, |r| {
                                r.child(
                                    Icon::new(IconName::Check)
                                        .size(px(12.0))
                                        .flex_shrink_0()
                                        .text_color(p.accent),
                                )
                            })
                    }))
            });


        // Speaker diarization max-speaker pills
        let max_speaker_choices: &[(Option<u8>, &str)] = &[
            (None, "Auto"),
            (Some(2), "2"),
            (Some(3), "3"),
            (Some(4), "4"),
            (Some(6), "6"),
            (Some(8), "8"),
        ];
        let mut max_speaker_pills = h_flex().gap_1p5().flex_wrap().items_center();
        for &(val, label) in max_speaker_choices {
            let is_sel = settings.max_speakers == val;
            let enabled = settings.enable_diarization;
            max_speaker_pills = max_speaker_pills.child(
                div()
                    .id(SharedString::from(format!("speech-max-spk-{label}")))
                    .when(enabled, |d| d.cursor_pointer())
                    .px_2p5()
                    .py_1()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(if is_sel && enabled { p.accent } else { p.line })
                    .bg(if is_sel && enabled {
                        p.accent.opacity(0.14)
                    } else {
                        p.bg
                    })
                    .when(!enabled, |d| d.opacity(0.5))
                    .text_xs()
                    .font_weight(if is_sel {
                        gpui_kit::FontWeight::SEMIBOLD
                    } else {
                        gpui_kit::FontWeight::NORMAL
                    })
                    .text_color(if is_sel && enabled {
                        p.accent
                    } else if enabled {
                        p.text
                    } else {
                        p.muted
                    })
                    .when(enabled, |d| {
                        d.on_click(cx.listener(move |this, _, _, cx| {
                            if let Err(e) = this.backend.app.speech.update_settings(|s| {
                                s.max_speakers = val;
                            }) {
                                this.set_notice(format!("{e:#}"), true, cx);
                            } else {
                                cx.notify();
                            }
                        }))
                    })
                    .child(label),
            );
        }

        // Custom vocabulary (Shared / Coding / Office)
        let active_vocab_scope = self.speech_vocab_scope;
        let active_vocab_terms = settings.vocabulary_for_scope(active_vocab_scope);
        let total_vocab_terms = settings.custom_vocabulary.len()
            + settings.coding_vocabulary.len()
            + settings.office_vocabulary.len();
        let vocab_scope_hint = match active_vocab_scope {
            VocabularyScope::Shared => {
                "Always applied to both Coding and Office voice input (names, company, universal acronyms)."
            }
            VocabularyScope::Coding => {
                "Applied in Develop/Build projects and coding voice input (e.g. PR, Git, SwiftUI, Tokio) — never biases Office documents."
            }
            VocabularyScope::Office => {
                "Applied in Office/Desk projects, document dictation, and meetings (e.g. OKR, Q3, client names) — never biases Coding voice input."
            }
        };

        let mut vocab_scope_tabs = h_flex().gap_1p5().flex_wrap().items_center();
        for &scope in VocabularyScope::ALL {
            let is_sel = scope == active_vocab_scope;
            let count = settings.vocabulary_for_scope(scope).len();
            vocab_scope_tabs = vocab_scope_tabs.child(
                h_flex()
                    .id(SharedString::from(format!("speech-vocab-scope-{scope:?}")))
                    .cursor_pointer()
                    .px_2p5()
                    .py_1()
                    .gap_1p5()
                    .items_center()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(if is_sel { p.accent } else { p.line })
                    .bg(if is_sel {
                        p.accent.opacity(0.14)
                    } else {
                        p.bg
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.speech_vocab_scope = scope;
                        this.confirm_clear_speech_vocab = false;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(if is_sel {
                                gpui_kit::FontWeight::SEMIBOLD
                            } else {
                                gpui_kit::FontWeight::MEDIUM
                            })
                            .text_color(if is_sel { p.accent } else { p.text })
                            .child(scope.label()),
                    )
                    .child(
                        div()
                            .px_1p5()
                            .py(px(1.0))
                            .rounded(px(999.0))
                            .bg(if is_sel {
                                p.accent.opacity(0.20)
                            } else {
                                p.surface_subtle
                            })
                            .text_size(px(10.5))
                            .text_color(if is_sel { p.accent } else { p.muted })
                            .child(format!("{count}")),
                    ),
            );
        }

        let mut vocab_chips = h_flex().gap_1p5().flex_wrap().items_center();
        for (idx, term) in active_vocab_terms.iter().enumerate() {
            let term_del = term.clone();
            vocab_chips = vocab_chips.child(
                h_flex()
                    .id(("speech-vocab-chip", idx))
                    .px_2()
                    .py(px(3.0))
                    .gap_1()
                    .items_center()
                    .rounded(px(999.0))
                    .bg(p.surface_subtle)
                    .border_1()
                    .border_color(p.line)
                    .child(div().text_xs().text_color(p.text).child(term.clone()))
                    .child(
                        div()
                            .id(("speech-vocab-rm", idx))
                            .cursor_pointer()
                            .px(px(2.0))
                            .rounded(px(4.0))
                            .text_xs()
                            .text_color(p.muted)
                            .hover(move |d| d.text_color(p.bad).bg(p.hover))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Err(e) = this
                                    .backend
                                    .app
                                    .speech
                                    .remove_vocabulary_term(active_vocab_scope, &term_del)
                                {
                                    this.set_notice(format!("{e:#}"), true, cx);
                                } else {
                                    cx.notify();
                                }
                            }))
                            .child("×"),
                    ),
            );
        }
        let has_vocab_input = !self.speech_vocab_input.read(cx).value().trim().is_empty();

        let speech_view = self.speech_view;
        let speech_view_idx = match speech_view {
            SpeechView::Available => 0,
            SpeechView::Discover => 1,
        };
        let available_tab_label = if total_available_count > 0 {
            format!("Available ({total_available_count})")
        } else {
            "Available".to_string()
        };
        let family_count = family_order.len();

        v_flex()
            .w_full()
            .gap_4()
            .child(
                h_flex()
                    .justify_between()
                    .items_start()
                    .gap_3()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("Speech"),
                            )
                            .child(
                                div().text_sm().text_color(p.muted).child(
                                    "Talk to the agent, dictate, and transcribe meetings, all on this Mac. Pick your language, then download a model from Discover to get started.",
                                ),
                            ),
                    )
                    .child(
                        Button::new("speech-rescan-btn")
                            .small()
                            .disabled(self.speech_rescanning)
                            .label(if self.speech_rescanning {
                                "Rescanning…"
                            } else {
                                "Rescan"
                            })
                            .tooltip("Look again for microphones and for speech models other apps (like Handy) downloaded")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_speech_tab_data(true, cx);
                            })),
                    ),
            )
            // Segmented Available / Discover switcher (matching Settings → Models)
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        TabBar::new("speech-view-switcher")
                            .segmented()
                            .selected_index(speech_view_idx)
                            .on_click(cx.listener(|this, ix, _, cx| {
                                this.speech_view = match *ix {
                                    0 => SpeechView::Available,
                                    _ => SpeechView::Discover,
                                };
                                cx.notify();
                            }))
                            .child(Tab::new().label(available_tab_label))
                            .child(Tab::new().label("Discover")),
                    )
                    .when(speech_view == SpeechView::Available, |row| {
                        row.child(available_runner_pills)
                    }),
            )
            // --- AVAILABLE VIEW ---
            .when(speech_view == SpeechView::Available, |col| {
                col.child(
                    v_flex()
                        .p_4()
                        .gap_2p5()
                        .rounded(crate::design::radius::LG)
                        .bg(p.panel)
                        .border_1()
                        .border_color(p.line)
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child(format!("Available on this Mac ({total_available_count})")),
                                )
                                .child(
                                    Button::new("speech-avail-to-discover")
                                        .ghost()
                                        .xsmall()
                                        .label("Browse Discover →")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.speech_view = SpeechView::Discover;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(if available_shown > 0 {
                            available_section.into_any_element()
                        } else if total_available_count > 0 {
                            div()
                                .py_4()
                                .text_xs()
                                .text_color(p.muted)
                                .child(format!(
                                    "No installed models match the {} filter. Switch to All runners or browse Discover.",
                                    active_runner_filter.label()
                                ))
                                .into_any_element()
                        } else {
                            v_flex()
                                .py_4()
                                .gap_2()
                                .items_start()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(
                                            "No speech models yet. Download one from Discover. Models other apps like Handy already downloaded show up here on their own.",
                                        ),
                                )
                                .child(
                                    Button::new("speech-empty-discover")
                                        .small()
                                        .primary()
                                        .label("Explore Discover")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.speech_view = SpeechView::Discover;
                                            cx.notify();
                                        })),
                                )
                                .into_any_element()
                        }),
                )
            })
            // Language + Hardware Runner filter card
            .child(
                v_flex()
                    .p_4()
                    .gap_2p5()
                    .rounded(crate::design::radius::LG)
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("Transcription language"),
                            )
                            .child(
                                Tag::info()
                                    .small()
                                    .child(language_label(&selected_lang)),
                            ),
                    )
                    .child(
                        div().text_xs().text_color(p.muted).child(
                            "Picking a specific language improves accuracy, prevents Whisper from translating into English, and surfaces specialized models like NB-Whisper (Norwegian) and KB-Whisper (Swedish).",
                        ),
                    )
                    .child(lang_pills)
                    .when(speech_view == SpeechView::Discover, |card| {
                        card.child(
                            div()
                                .w_full()
                                .h(px(1.0))
                                .my_1()
                                .bg(p.line.opacity(0.65)),
                        )
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child("Hardware runner"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(format!(
                                            "{family_count} {} · {} variants",
                                            if family_count == 1 { "family" } else { "families" },
                                            filtered_models.len()
                                        )),
                                ),
                        )
                        .child(discover_runner_pills)
                    }),
            )
            // --- DISCOVER VIEW ---
            .when(speech_view == SpeechView::Discover, |col| {
                col.child(
                    v_flex()
                        .p_4()
                        .gap_3()
                        .rounded(crate::design::radius::LG)
                        .bg(p.panel)
                        .border_1()
                        .border_color(p.line)
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child(format!(
                                            "Discover models for {}",
                                            language_label(&selected_lang)
                                        )),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(active_runner_filter.label()),
                                ),
                        )
                        .child(if family_count > 0 {
                            models_list.into_any_element()
                        } else {
                            div()
                                .py_4()
                                .text_xs()
                                .text_color(p.muted)
                                .child(format!(
                                    "No speech models match {} on {}. Try switching Hardware runner to All runners.",
                                    language_label(&selected_lang),
                                    active_runner_filter.label()
                                ))
                                .into_any_element()
                        }),
                )
            })
            // Bundled Silero VAD v4, Speaker Diarization, Custom Vocabulary & Audio Capture
            // (shown in the Available view so Discover stays focused on browsing & downloading)
            .when(speech_view == SpeechView::Available, |col| {
                col.child(kit::fold_header(
                    "speech-advanced",
                    "Advanced: transcription & meetings",
                    "Silence removal, speaker labels, custom words, meeting capture",
                    self.speech_advanced_open,
                    cx.listener(|this, _, _, cx| {
                        this.speech_advanced_open = !this.speech_advanced_open;
                        cx.notify();
                    }),
                    p,
                ))
                .when(self.speech_advanced_open, |col| {
                col.child(
                v_flex()
                    .p_4()
                    .gap_2()
                    .rounded(crate::design::radius::LG)
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                Checkbox::new("speech-use-vad")
                                    .checked(settings.use_vad)
                                    .label("Remove silence with Silero VAD before transcribing")
                                    .on_click(cx.listener(|this, checked, _, cx| {
                                        if let Err(e) =
                                            this.backend.app.speech.update_settings(|s| {
                                                s.use_vad = *checked;
                                            })
                                        {
                                            this.set_notice(format!("{e:#}"), true, cx);
                                        } else {
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(Tag::success().small().child("Silero VAD v4 · Built-in")),
                    )
                    .child(
                        div().text_xs().text_color(p.muted).child(
                            "Silero VAD v4 is bundled directly in Agent Superviser (no download required). It strips dead air before transcription so speech models run faster and avoid hallucinations during pauses.",
                        ),
                    ),
            )
            // Speaker diarization card
            .child(
                v_flex()
                    .p_4()
                    .gap_2p5()
                    .rounded(crate::design::radius::LG)
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                Checkbox::new("speech-enable-diarization")
                                    .checked(settings.enable_diarization)
                                    .label("Identify multiple speakers (diarization)")
                                    .on_click(cx.listener(|this, checked, _, cx| {
                                        if let Err(e) =
                                            this.backend.app.speech.update_settings(|s| {
                                                s.enable_diarization = *checked;
                                            })
                                        {
                                            this.set_notice(format!("{e:#}"), true, cx);
                                        } else {
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(Tag::success().small().child("Pure-Rust · Local")),
                    )
                    .child(
                        div().text_xs().text_color(p.muted).child(
                            "Automatically clusters distinct voices on single-track recordings (Speaker 1, Speaker 2, …) and multi-person remote calls (Other 1, Other 2, …) while keeping your mic labeled You.",
                        ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .flex_wrap()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(p.muted)
                                    .child("Max speakers:"),
                            )
                            .child(max_speaker_pills),
                    ),
            )
            // Custom vocabulary (Shared / Coding / Office) card
            .child(
                v_flex()
                    .p_4()
                    .gap_2p5()
                    .rounded(crate::design::radius::LG)
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("Custom vocabulary"),
                            )
                            .child(Tag::info().small().child(format!(
                                "{total_vocab_terms} term{}",
                                if total_vocab_terms == 1 { "" } else { "s" }
                            ))),
                    )
                    .child(
                        div().text_xs().text_color(p.muted).child(
                            "Guide Whisper & Parakeet toward names, acronyms, and jargon. Keep technical terms in Coding and business/document terms in Office so neither biases the other.",
                        ),
                    )
                    .child(vocab_scope_tabs)
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .child(vocab_scope_hint),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&self.speech_vocab_input).small()),
                            )
                            .child(
                                Button::new("speech-vocab-add-btn")
                                    .small()
                                    .primary()
                                    .disabled(!has_vocab_input || self.speech_vocab_busy)
                                    .label("Add")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.add_speech_vocab_from_input(window, cx);
                                    })),
                            ),
                    )
                    .when(active_vocab_terms.is_empty(), |col| {
                        col.child(
                            div()
                                .py_1()
                                .text_xs()
                                .text_color(p.muted)
                                .child(format!(
                                    "No {} vocabulary terms yet. Add terms above or import a .txt, .csv, or .json file.",
                                    active_vocab_scope.label()
                                )),
                        )
                    })
                    .when(!active_vocab_terms.is_empty(), |col| {
                        col.child(
                            div()
                                .max_h(px(150.0))
                                .overflow_y_scrollbar()
                                .child(vocab_chips),
                        )
                    })
                    .child(
                        h_flex()
                            .pt_1()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .flex_wrap()
                                    .child(
                                        Button::new("speech-vocab-import")
                                            .small()
                                            .disabled(self.speech_vocab_busy)
                                            .label("Import…")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.import_speech_vocab(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("speech-vocab-export-scope")
                                            .small()
                                            .disabled(
                                                self.speech_vocab_busy
                                                    || active_vocab_terms.is_empty(),
                                            )
                                            .label(format!("Export {}…", active_vocab_scope.label()))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.export_speech_vocab(
                                                    Some(active_vocab_scope),
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new("speech-vocab-export-all")
                                            .small()
                                            .ghost()
                                            .disabled(
                                                self.speech_vocab_busy || total_vocab_terms == 0,
                                            )
                                            .label("Export all (.json)…")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.export_speech_vocab(None, cx);
                                            })),
                                    ),
                            )
                            .when(!active_vocab_terms.is_empty(), |row| {
                                if self.confirm_clear_speech_vocab {
                                    row.child(
                                        h_flex()
                                            .gap_1()
                                            .items_center()
                                            .child(
                                                Button::new("speech-vocab-clear-yes")
                                                    .small()
                                                    .danger()
                                                    .label("Confirm clear")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.confirm_clear_speech_vocab = false;
                                                        match this
                                                            .backend
                                                            .app
                                                            .speech
                                                            .clear_vocabulary(active_vocab_scope)
                                                        {
                                                            Ok(_) => this.set_notice(
                                                                format!(
                                                                    "Cleared {} vocabulary.",
                                                                    active_vocab_scope.label()
                                                                ),
                                                                false,
                                                                cx,
                                                            ),
                                                            Err(e) => this.set_notice(
                                                                format!("{e:#}"),
                                                                true,
                                                                cx,
                                                            ),
                                                        }
                                                    })),
                                            )
                                            .child(
                                                Button::new("speech-vocab-clear-no")
                                                    .small()
                                                    .ghost()
                                                    .label("Cancel")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.confirm_clear_speech_vocab = false;
                                                        cx.notify();
                                                    })),
                                            ),
                                    )
                                } else {
                                    row.child(
                                        Button::new("speech-vocab-clear")
                                            .small()
                                            .ghost()
                                            .label(format!("Clear {}", active_vocab_scope.label()))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_clear_speech_vocab = true;
                                                cx.notify();
                                            })),
                                    )
                                }
                            }),
                    ),
            )
            // Live meeting capture settings card
            .child(
                v_flex()
                    .p_4()
                    .gap_3()
                    .rounded(crate::design::radius::LG)
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child("Live meeting recording (Desk mode)"),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_3()
                            .flex_wrap()
                            .items_start()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w(px(190.0))
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(p.muted)
                                            .child("Default audio source"),
                                    )
                                    .child(source_dropdown),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w(px(190.0))
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(p.muted)
                                                    .child("Microphone"),
                                            )
                                            .when(mic_disconnected && !mic_disabled, |row| {
                                                row.child(
                                                    Tag::warning().small().child("Not connected"),
                                                )
                                            }),
                                    )
                                    .child(if mic_disabled {
                                        h_flex()
                                            .w_full()
                                            .min_w(px(190.0))
                                            .px_2p5()
                                            .py(px(6.0))
                                            .gap_2()
                                            .items_center()
                                            .justify_between()
                                            .rounded(crate::design::radius::SM)
                                            .bg(p.surface_subtle)
                                            .border_1()
                                            .border_color(p.line)
                                            .opacity(0.55)
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(p.muted)
                                                    .truncate()
                                                    .child(active_mic_label_disabled),
                                            )
                                            .child(
                                                Icon::new(IconName::ChevronDown)
                                                    .size(px(12.0))
                                                    .flex_shrink_0()
                                                    .text_color(p.muted),
                                            )
                                            .into_any_element()
                                    } else {
                                        mic_dropdown.into_any_element()
                                    })
                                    .when(mic_disabled, |col| {
                                        col.child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(p.muted)
                                                .child("Not used in System only mode."),
                                        )
                                    })
                                    .when(mic_disconnected && !mic_disabled, |col| {
                                        col.child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(p.warn)
                                                .child("Saved microphone is not connected — System default will be used until reconnected."),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        Checkbox::new("speech-keep-wav")
                            .checked(settings.keep_raw_audio)
                            .label("Also save raw 16 kHz .wav audio alongside Markdown transcripts in meetings/ (stereo L/R for Mic + System)")
                            .on_click(cx.listener(|this, checked, _, cx| {
                                if let Err(e) = this.backend.app.speech.update_settings(|s| {
                                    s.keep_raw_audio = *checked;
                                }) {
                                    this.set_notice(format!("{e:#}"), true, cx);
                                } else {
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                Checkbox::new("speech-enable-aec")
                                    .checked(settings.enable_aec)
                                    .disabled(!aec_applicable)
                                    .label("Cancel speaker echo (AEC) during Mic + System recordings")
                                    .on_click(cx.listener(|this, checked, _, cx| {
                                        if let Err(e) =
                                            this.backend.app.speech.update_settings(|s| {
                                                s.enable_aec = *checked;
                                            })
                                        {
                                            this.set_notice(format!("{e:#}"), true, cx);
                                        } else {
                                            cx.notify();
                                        }
                                    })),
                            )
                            .when(!aec_applicable, |col| {
                                col.child(
                                    div()
                                        .pl_5()
                                        .text_size(px(11.0))
                                        .text_color(p.muted)
                                        .child("Only applies when recording Mic + System audio."),
                                )
                            }),
                    )
                    .child(
                        Checkbox::new("speech-notify-call")
                            .checked(settings.notify_on_call_detected)
                            .label("Notify me when a video or audio call starts (optional reminder — never auto-records)")
                            .on_click(cx.listener(|this, checked, _, cx| {
                                if let Err(e) = this.backend.app.speech.update_settings(|s| {
                                    s.notify_on_call_detected = *checked;
                                }) {
                                    this.set_notice(format!("{e:#}"), true, cx);
                                } else {
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        div().text_xs().text_color(p.muted).child(
                            if cfg!(target_os = "macos") {
                                "Mic audio is labeled 'You' and system audio (captured via macOS CoreAudio Process Tap without Screen Recording permission) is labeled 'Other'. Recording is always user-initiated."
                            } else {
                                "Mic audio is labeled 'You' and system audio (captured via PipeWire sink monitor) is labeled 'Other'. Recording is always user-initiated."
                            },
                        ),
                    ),
            )
            })
            })
    }
}
