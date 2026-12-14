//! Settings → Speech tab: Handy-style language selector, language-filtered Whisper & Parakeet V3
//! model catalog, automatic in-place detection of models already downloaded by Handy, bundled
//! Silero VAD v4 silence removal, and cached live-meeting audio capture preferences.
//!
//! All disk scans and CoreAudio/CPAL device enumeration happen off the UI thread via
//! [`SettingsWindow::refresh_speech_tab_data`] so scrolling stays 120 FPS smooth.

use superviser_speech::{
    CaptureSource, LANGUAGES, SpeechModelSource, language_label, list_input_devices,
    models_for_language, system_audio_supported,
};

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
            let _ = tx.send(devices);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.speech_refresh_gen != refresh_gen {
                    return;
                }
                this.speech_rescanning = false;
                if let Ok(devices) = res {
                    this.speech_input_devices = devices;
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

    pub(super) fn render_speech_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx.theme().mode == ThemeMode::Dark);
        let speech = self.backend.app.speech.clone();
        let settings = speech.settings();
        let selected_lang = settings.language.clone();
        let active_target = speech.resolve_active_target(Some(&selected_lang));
        let active_id = active_target.as_ref().map(|t| t.id.as_str());
        let filtered_models = models_for_language(&selected_lang);
        let external_models = speech.discovered_external_models();
        let input_devices = &self.speech_input_devices;

        let mut visible_langs: Vec<_> = if self.show_all_speech_languages {
            LANGUAGES.iter().collect()
        } else {
            LANGUAGES.iter().take(12).collect()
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

        // 1. Models already detected in external apps (e.g. Handy) — ready to use in place!
        let mut external_section = v_flex().gap_2();
        for (idx, ext) in external_models.iter().enumerate() {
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

            external_section = external_section.child(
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
                                        .font_family("Menlo")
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

        // 2. Curated Whisper + Parakeet catalog filtered by selected language
        let mut models_list = v_flex().gap_2p5();
        for spec in &filtered_models {
            let loc = speech.model_location(spec.id);
            let is_active = active_id == Some(spec.id);
            let dl_key = format!("speech:{}", spec.id);
            let active_dl = self.downloads.get(&dl_key).map(|(ev, _, _)| ev.clone());
            let spec_id = spec.id.to_string();
            let spec_name = spec.name.to_string();

            let mut badges = h_flex().gap_1p5().items_center().flex_wrap();
            if spec.recommended {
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

            let mut actions = h_flex().gap_1p5().items_center();
            if let Some(ev) = active_dl {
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
                            .child(format!("Downloading {pct:.0}%…")),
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

            let card = v_flex()
                .p_3()
                .gap_1p5()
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
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child(spec.name),
                                )
                                .child(badges),
                        )
                        .child(actions),
                )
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

        let handy_path_hint = "~/.cache/huggingface/hub (Handy GGUF) and com.pais.handy/models";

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
                                    .child("Local Speech & Meetings"),
                            )
                            .child(
                                div().text_sm().text_color(p.muted).child(
                                    "Transcribe audio files, chat voice input, and live meetings 100% locally with Whisper or Parakeet. Models already downloaded by Handy are used in place without copying.",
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
                                "Rescan Handy & Mics"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_speech_tab_data(true, cx);
                            })),
                    ),
            )
            // Language selector card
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
                            "Models below are filtered and ranked for your selected language. Picking a specific language improves accuracy and prevents Whisper from translating into English.",
                        ),
                    )
                    .child(lang_pills),
            )
            // Detected from Handy: show full card when models exist, or a compact 1-line hint when empty.
            .when(!external_models.is_empty(), |col| {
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
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child(format!(
                                            "Detected from Handy ({})",
                                            external_models.len()
                                        )),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("Used in place · never copied or deleted"),
                                ),
                        )
                        .child(external_section),
                )
            })
            .when(external_models.is_empty(), |col| {
                col.child(
                    div()
                        .px_1()
                        .text_xs()
                        .text_color(p.muted)
                        .child(format!(
                            "Tip: Speech models downloaded in Handy ({handy_path_hint}) are automatically detected in place — click Rescan anytime."
                        )),
                )
            })
            // Curated downloadable models card
            .child(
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
                                        "Downloadable models for {}",
                                        language_label(&selected_lang)
                                    )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(format!("{} compatible", filtered_models.len())),
                            ),
                    )
                    .child(models_list),
            )
            // Bundled Silero VAD v4 card
            .child(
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
                            "Silero VAD v4 is bundled directly in Agent Superviser (no download required). It strips dead air before transcription so Whisper & Parakeet run faster and avoid hallucinations during pauses.",
                        ),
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
    }
}
