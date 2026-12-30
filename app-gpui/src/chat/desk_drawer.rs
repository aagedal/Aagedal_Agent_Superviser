//! Desk mode right-side drawer & header controls:
//! - Live dual-channel meeting recorder (Mic = `You`, System Audio = `Other`) with real-time
//!   transcript feed, level meters, and user scratchpad notes.
//! - One-click audio file transcription (file picker + discovered project audio files).
//! - Saved `meetings/*.md` transcripts browser with Summarize & Open actions.
//! - Gentle organization banner when Desk mode is used inside a Git code repository.

use std::path::PathBuf;

use superviser_backend::{
    MeetingDetail, MeetingSummaryTemplate, VocabularyScope,
    delete_project_presentation_for_project, export_project_presentation_pdf_for_project,
    list_project_audio_files, list_project_documents_for_project, list_project_meetings,
    list_project_presentations_for_project, read_meeting_detail,
    search_project_meetings,
};
use superviser_core::project::ProjectKind;
use superviser_docs::{
    DocumentKind, DocumentSearchHit, DocumentSummary, export_markdown_to_docx, inspect_document,
    is_supported_document_file, search_document,
};
use superviser_speech::{
    CaptureSource, LANGUAGES, format_timestamp, is_supported_audio_file, language_label,
    system_audio_supported,
};

/// Inline document outline + keyword search state inside the Desk Docs tab (zero LLM tokens).
#[derive(Clone)]
pub(super) struct DeskInspectedDocument {
    pub path: PathBuf,
    pub rel_path: String,
    pub summary: DocumentSummary,
    pub search_query: String,
    pub hits: Vec<DocumentSearchHit>,
    pub searching: bool,
}

use super::*;
use crate::settings::SettingsTab;
use crate::windows::{choose_file, open_settings};

/// Deterministic, high-contrast badge color for speaker labels (including diarized labels like
/// `Speaker 1`, `Speaker 2`, `Other 1`, `Other 2`, and custom renamed names).
fn speaker_badge_color(label: &str, dark: bool, p: &crate::theme::Palette) -> Hsla {
    let trimmed = label.trim();
    if trimmed.eq_ignore_ascii_case("you") {
        return p.good;
    }
    const DARK_SWATCHES: [u32; 6] = [
        0x60a5fa, // blue
        0xc084fc, // purple
        0xfbbf24, // amber
        0x2dd4bf, // teal
        0xfb7185, // rose
        0x818cf8, // indigo
    ];
    const LIGHT_SWATCHES: [u32; 6] = [
        0x2563eb, // blue
        0x7c3aed, // purple
        0xd97706, // amber
        0x0d9488, // teal
        0xe11d48, // rose
        0x4f46e5, // indigo
    ];
    let swatches = if dark { &DARK_SWATCHES } else { &LIGHT_SWATCHES };
    // Map numbered diarization labels ("Speaker 1", "Other 2", …) directly by their 1-based index
    // so adjacent speakers never collide on color.
    let idx = trimmed
        .rsplit_once(' ')
        .and_then(|(_, num)| num.parse::<usize>().ok())
        .and_then(|n| n.checked_sub(1))
        .unwrap_or_else(|| {
            if trimmed.eq_ignore_ascii_case("other") {
                0
            } else {
                let mut hash: u32 = 2166136261;
                for b in trimmed.to_ascii_lowercase().bytes() {
                    hash ^= u32::from(b);
                    hash = hash.wrapping_mul(16777619);
                }
                hash as usize
            }
        });
    rgb(swatches[idx % swatches.len()]).into()
}

/// Compact icon-only dropdown trigger for choosing the live recording audio source inside the Desk drawer.
struct DeskSourceDropdownTrigger {
    source: CaptureSource,
    bg: Hsla,
    hover_bg: Hsla,
    border: Hsla,
    text: Hsla,
    muted: Hsla,
    selected: bool,
}

impl Selectable for DeskSourceDropdownTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for DeskSourceDropdownTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        let tip = format!("Audio source: {} — click to change", self.source.label());
        let includes_mic = !matches!(self.source, CaptureSource::SystemOnly);
        let includes_sys = self.source.includes_system();
        h_flex()
            .id("desk-source-dropdown-trigger")
            .h(px(28.0))
            .cursor_pointer()
            .px_2()
            .gap_1()
            .items_center()
            .justify_between()
            .rounded(crate::design::radius::SM)
            .bg(if self.selected { hover_bg } else { self.bg })
            .border_1()
            .border_color(self.border)
            .hover(move |d| d.bg(hover_bg))
            .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
            .when(includes_mic, |row| {
                row.child(
                    Icon::new(IconName::Mic)
                        .size(px(12.5))
                        .flex_shrink_0()
                        .text_color(self.text),
                )
            })
            .when(includes_sys, |row| {
                row.child(
                    Icon::new(IconName::Volume2)
                        .size(px(12.5))
                        .flex_shrink_0()
                        .text_color(self.text),
                )
            })
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(11.0))
                    .flex_shrink_0()
                    .text_color(self.muted),
            )
    }
}

/// Reusable compact dropdown trigger inside the Desk drawer (language, summary template, etc.).
struct DeskCompactDropdownTrigger {
    id: SharedString,
    icon: IconName,
    label: SharedString,
    bg: Hsla,
    hover_bg: Hsla,
    border: Hsla,
    text: Hsla,
    muted: Hsla,
    selected: bool,
}

impl Selectable for DeskCompactDropdownTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for DeskCompactDropdownTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        h_flex()
            .id(self.id)
            .h(px(26.0))
            .cursor_pointer()
            .px_2()
            .gap_1()
            .items_center()
            .justify_between()
            .rounded(crate::design::radius::SM)
            .bg(if self.selected { hover_bg } else { self.bg })
            .border_1()
            .border_color(self.border)
            .hover(move |d| d.bg(hover_bg))
            .child(
                Icon::new(self.icon)
                    .size(px(11.5))
                    .flex_shrink_0()
                    .text_color(self.muted),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(self.text)
                    .child(self.label),
            )
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(10.5))
                    .flex_shrink_0()
                    .text_color(self.muted),
            )
    }
}

fn parse_duration_label_secs(label: &str) -> Option<f32> {
    let parts: Vec<u32> = label
        .trim()
        .split(':')
        .map(|p| p.trim().parse::<u32>().ok())
        .collect::<Option<_>>()?;
    match parts.as_slice() {
        [m, s] => Some((*m as f32) * 60.0 + (*s as f32)),
        [h, m, s] => Some((*h as f32) * 3600.0 + (*m as f32) * 60.0 + (*s as f32)),
        _ => None,
    }
}

impl ChatWindow {
    /// Pauses inline meeting audio (if currently playing) and invalidates any in-flight audio
    /// decode tasks so they cannot start playback after the drawer/meeting was closed.
    pub(super) fn pause_desk_audio(&mut self) {
        self.desk_audio_gen = self.desk_audio_gen.wrapping_add(1);
        if self.backend.app.speech.is_playing_audio() {
            self.backend.app.speech.pause_audio();
        }
    }

    /// Refreshes cached Desk lists (`meetings/`, project audio files, readable documents, and
    /// presentation decks) for the active project off the GPUI UI thread. Keeps any open inline
    /// meeting viewer in sync.
    pub(super) fn refresh_desk_files(&mut self, cx: &mut Context<Self>) {
        self.desk_files_gen = self.desk_files_gen.wrapping_add(1);
        let refresh_gen = self.desk_files_gen;
        let Some(proj) = self.active_project() else {
            self.desk_meetings.clear();
            self.desk_audio_files.clear();
            self.desk_documents.clear();
            self.desk_presentations.clear();
            self.pause_desk_audio();
            self.desk_selected_meeting = None;
            self.desk_inspected_doc = None;
            cx.notify();
            return;
        };

        let origin_proj_id = proj.id.clone();
        let root = proj.main().to_path_buf();
        let selected_path = self.desk_selected_meeting.as_ref().map(|m| m.path.clone());
        let expected_selected = selected_path.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let meetings = list_project_meetings(&root);
            let audio_files = list_project_audio_files(&root);
            let documents = list_project_documents_for_project(&proj);
            let presentations = list_project_presentations_for_project(&proj);
            let refreshed_selected = selected_path.map(|sp| {
                if sp.starts_with(&root) && sp.is_file() {
                    read_meeting_detail(&sp, &root).ok()
                } else {
                    None
                }
            });
            let _ = tx.send((
                meetings,
                audio_files,
                documents,
                presentations,
                refreshed_selected,
            ));
        });

        cx.spawn(async move |this, cx| {
            let Ok((meetings, audio_files, documents, presentations, refreshed_selected)) = rx.await
            else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.desk_files_gen != refresh_gen
                    || this.selected_project.as_deref() != Some(origin_proj_id.as_str())
                {
                    return;
                }
                this.desk_meetings = meetings;
                this.desk_audio_files = audio_files;
                this.desk_documents = documents;
                this.desk_presentations = presentations;
                if let Some(updated_detail) = refreshed_selected
                    && this.desk_selected_meeting.as_ref().map(|m| &m.path)
                        == expected_selected.as_ref()
                {
                    if updated_detail.is_none() && this.desk_selected_meeting.is_some() {
                        this.pause_desk_audio();
                    }
                    this.desk_selected_meeting = updated_detail;
                }
                if !this.desk_filter_input.read(cx).value().trim().is_empty() {
                    this.refresh_desk_meeting_search(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Returns the custom vocabulary scope (`Office` vs `Coding`) for the current chat/project
    /// workflow so technical coding terms don't bias Office/Desk document & meeting voice input.
    pub(super) fn active_vocab_scope(&self) -> VocabularyScope {
        if matches!(self.chat_mode, ChatMode::Desk)
            || self
                .active_project()
                .is_some_and(|p| p.kind == ProjectKind::Office)
        {
            VocabularyScope::Office
        } else {
            VocabularyScope::Coding
        }
    }

    /// Runs full-text search across the active project's `meetings/` folder (strictly locked to
    /// `<project_root>/meetings/`) off the UI thread whenever the Desk filter query changes.
    pub(super) fn refresh_desk_meeting_search(&mut self, cx: &mut Context<Self>) {
        self.desk_meeting_search_gen = self.desk_meeting_search_gen.wrapping_add(1);
        let req_gen = self.desk_meeting_search_gen;
        let query = self.desk_filter_input.read(cx).value().trim().to_string();
        let Some(proj) = self.active_project() else {
            self.desk_meeting_search_hits.clear();
            self.desk_meeting_searching = false;
            return;
        };
        if query.is_empty() {
            self.desk_meeting_search_hits.clear();
            self.desk_meeting_searching = false;
            return;
        }
        let origin_proj_id = proj.id.clone();
        let root = proj.main().to_path_buf();
        self.desk_meeting_searching = true;
        let tokio = self.backend.tokio.handle().clone();
        cx.spawn(async move |this, cx| {
            // Brief debounce so fast typing stays smooth without firing disk reads per keystroke.
            cx.background_executor()
                .timer(std::time::Duration::from_millis(90))
                .await;
            let still_current = this
                .update(cx, |this, _| {
                    this.desk_meeting_search_gen == req_gen
                        && this.selected_project.as_deref() == Some(origin_proj_id.as_str())
                })
                .unwrap_or(false);
            if !still_current {
                return;
            }
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio.spawn_blocking(move || {
                let hits = search_project_meetings(&root, &query, None, 30);
                let _ = tx.send(hits);
            });
            let Ok(hits) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.desk_meeting_search_gen != req_gen
                    || this.selected_project.as_deref() != Some(origin_proj_id.as_str())
                {
                    return;
                }
                this.desk_meeting_search_hits = hits;
                this.desk_meeting_searching = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// Routes dropped files from Finder/Explorer: images attach to composer, documents import into
    /// the project (if external) and insert `@rel_path`, and audio files transcribe locally.
    pub(super) fn handle_dropped_external_paths(
        &mut self,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_presentation.is_some() {
            let images: Vec<PathBuf> = paths
                .iter()
                .filter(|p| attachments::is_supported_image_path(p))
                .cloned()
                .collect();
            if !images.is_empty() {
                self.drop_images_onto_active_slide(images, None, window, cx);
            } else if let Some(pres) = self.active_presentation.as_mut() {
                pres.status_msg =
                    Some("Drop PNG, JPG, WebP, GIF, AVIF, or JXL images onto a slide.".into());
                cx.notify();
            }
            return;
        }
        let mut images = Vec::new();
        let mut docs = Vec::new();
        let mut audio = Vec::new();
        for p in paths {
            if attachments::is_supported_image_path(p) {
                images.push(p.clone());
            } else if is_supported_document_file(p) {
                docs.push(p.clone());
            } else if is_supported_audio_file(p) {
                audio.push(p.clone());
            } else {
                // Other types and folders: the image flow adds them to the draft by path when the
                // agent can read them, or explains why not.
                images.push(p.clone());
            }
        }
        if !images.is_empty() {
            self.attach_image_paths(&images, window, cx);
        }
        if !docs.is_empty() {
            self.import_and_reference_documents(docs, window, cx);
        }
        if let Some(first_audio) = audio.into_iter().next() {
            if !self.chat_mode.is_desk() {
                self.info_panel_before_desk = Some(self.show_info_panel);
            }
            self.chat_mode = ChatMode::Desk;
            self.show_info_panel = false;
            self.show_desk_drawer = true;
            self.show_diff_drawer = false;
            self.desk_tab = DeskDrawerTab::Meetings;
            self.transcribe_audio_path(first_audio, window, cx);
        }
    }

    /// Opens the OS file picker to import a PDF, Word, PowerPoint, Excel/ODS, or CSV document
    /// into `<project>/documents/` and reference it non-destructively in the composer.
    pub(super) fn choose_and_import_document(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entity = cx.entity().downgrade();
        let win_handle = window.window_handle();
        choose_file(
            "Choose a document (PDF, DOCX, PPTX, XLSX, CSV) to import",
            move |path, cx| {
                let _ = win_handle.update(cx, |_, window, cx| {
                    let _ = entity.update(cx, |this, cx| {
                        this.import_and_reference_documents(vec![path], window, cx);
                    });
                });
            },
            cx,
        );
    }

    /// Copies external documents collision-safely into `<project>/documents/` off the UI thread
    /// (keeping project-local files in place), refreshes Desk Docs, and appends `@rel_path ` into
    /// the composer without overwriting any existing draft.
    pub(super) fn import_and_reference_documents(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(proj) = self.active_project() else {
            self.attach_notice =
                Some("Select or create a project first to import documents.".into());
            cx.notify();
            return;
        };
        let valid: Vec<PathBuf> = paths
            .into_iter()
            .filter(|p| is_supported_document_file(p))
            .collect();
        if valid.is_empty() {
            self.attach_notice = Some(
                "Unsupported document format (supported: PDF, DOCX, PPTX, XLSX/ODS, CSV).".into(),
            );
            cx.notify();
            return;
        }
        let origin_project = Some(proj.id.clone());
        let root = proj.main().to_path_buf();
        let win_handle = window.window_handle();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let canon_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
            let mut imported_rels = Vec::new();
            let mut copied_count = 0usize;
            for src in valid {
                if !src.is_file() {
                    continue;
                }
                let canon_src = std::fs::canonicalize(&src).unwrap_or_else(|_| src.clone());
                if let Ok(rel) = canon_src.strip_prefix(&canon_root) {
                    imported_rels.push(rel.to_string_lossy().to_string());
                    continue;
                }
                let docs_dir = root.join("documents");
                if let Err(e) = std::fs::create_dir_all(&docs_dir) {
                    let _ = tx.send(Err(format!("Could not create documents/: {e}")));
                    return;
                }
                let stem = src
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("document");
                let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("");
                let mut dest = if ext.is_empty() {
                    docs_dir.join(stem)
                } else {
                    docs_dir.join(format!("{stem}.{ext}"))
                };
                let mut suffix = 2u32;
                while dest.exists() {
                    dest = if ext.is_empty() {
                        docs_dir.join(format!("{stem}-{suffix}"))
                    } else {
                        docs_dir.join(format!("{stem}-{suffix}.{ext}"))
                    };
                    suffix += 1;
                }
                if let Err(e) = std::fs::copy(&src, &dest) {
                    let _ = tx.send(Err(format!("Could not import {}: {e}", src.display())));
                    return;
                }
                copied_count += 1;
                let rel = dest
                    .strip_prefix(&root)
                    .unwrap_or(&dest)
                    .to_string_lossy()
                    .to_string();
                imported_rels.push(rel);
            }
            let _ = tx.send(Ok((imported_rels, copied_count)));
        });

        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    if this.selected_project != origin_project {
                        return;
                    }
                    match result {
                        Ok((rels, copied_count)) if !rels.is_empty() => {
                            let refs = rels
                                .iter()
                                .map(|r| format!("@{r}"))
                                .collect::<Vec<_>>()
                                .join(" ");
                            this.insert_composer_text_non_destructive(format!("{refs} "), window, cx);
                            let msg = if copied_count > 0 {
                                format!("Imported {} into documents/ and referenced in composer.", rels.join(", "))
                            } else {
                                format!("Referenced {} in composer.", rels.join(", "))
                            };
                            this.desk_notice = Some(msg.clone());
                            this.attach_notice = Some(msg);
                            this.refresh_desk_files(cx);
                        }
                        Ok(_) => {}
                        Err(err) => {
                            this.desk_error = Some(err.clone());
                            this.attach_notice = Some(err);
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Inserts `snippet` into the composer without wiping any existing user draft.
    pub(super) fn insert_composer_text_non_destructive(
        &mut self,
        snippet: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer.update(cx, |s, cx| {
            let existing = s.value().to_string();
            let next = if existing.trim().is_empty() {
                snippet
            } else if existing.ends_with(char::is_whitespace) {
                format!("{existing}{snippet}")
            } else {
                format!("{existing} {snippet}")
            };
            s.set_value(next, window, cx);
            s.focus(window, cx);
        });
    }

    /// Sends `prompt` immediately when the composer is empty and idle, or appends it cleanly to
    /// any existing draft without clobbering the user's work.
    pub(super) fn dispatch_or_append_desk_prompt(
        &mut self,
        prompt: String,
        appended_notice: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = self.composer.read(cx).value().trim().to_string();
        if existing.is_empty() && !self.busy {
            self.composer.update(cx, |s, cx| {
                s.set_value(prompt, window, cx);
                s.focus(window, cx);
            });
            self.send_current(window, cx);
        } else if existing.is_empty() {
            self.composer.update(cx, |s, cx| {
                s.set_value(prompt, window, cx);
                s.focus(window, cx);
            });
        } else {
            let combined = format!("{existing}\n\n{prompt}");
            self.composer.update(cx, |s, cx| {
                s.set_value(combined, window, cx);
                s.focus(window, cx);
            });
            self.desk_notice = Some(appended_notice.to_string());
        }
        cx.notify();
    }

    /// Opens the inline zero-token Document Outline & Search Inspector inside the Desk Docs tab,
    /// restoring any cached inspection & search hits for `(project_id, rel_path)` immediately.
    pub(super) fn inspect_desk_document(
        &mut self,
        path: PathBuf,
        rel_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(proj) = self.active_project() else {
            return;
        };
        let cache_key = (proj.id.clone(), rel_path.clone());
        if let Some(cached) = self.desk_inspected_cache.get(&cache_key).cloned()
            && cached.path == path
        {
            self.desk_doc_search_input
                .update(cx, |s, cx| s.set_value(cached.search_query.clone(), window, cx));
            self.desk_inspected_doc = Some(cached);
            self.desk_inspecting_doc = None;
            self.desk_error = None;
            cx.notify();
            return;
        }
        let origin_project = Some(proj.id.clone());
        self.desk_doc_inspect_gen = self.desk_doc_inspect_gen.wrapping_add(1);
        let req_gen = self.desk_doc_inspect_gen;
        self.desk_inspecting_doc = Some(format!("Inspecting {rel_path}…"));
        self.desk_error = None;
        cx.notify();

        let path_bg = path.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = inspect_document(&path_bg).map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.desk_doc_inspect_gen != req_gen || this.selected_project != origin_project {
                    return;
                }
                this.desk_inspecting_doc = None;
                match result {
                    Ok(summary) => {
                        this.desk_doc_search_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        let inspected = DeskInspectedDocument {
                            path,
                            rel_path: rel_path.clone(),
                            summary,
                            search_query: String::new(),
                            hits: Vec::new(),
                            searching: false,
                        };
                        this.desk_inspected_cache
                            .insert(cache_key, inspected.clone());
                        this.desk_inspected_doc = Some(inspected);
                    }
                    Err(e) => {
                        this.desk_error = Some(format!("Could not inspect document: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Runs a pure-Rust full-text search across the currently inspected document off the UI thread.
    pub(super) fn search_inspected_desk_document(&mut self, cx: &mut Context<Self>) {
        let query = self.desk_doc_search_input.read(cx).value().trim().to_string();
        let pid_opt = self.selected_project.clone();
        let Some(doc) = self.desk_inspected_doc.as_mut() else {
            return;
        };
        doc.search_query = query.clone();
        if query.is_empty() {
            doc.hits.clear();
            doc.searching = false;
            if let Some(pid) = pid_opt {
                self.desk_inspected_cache
                    .insert((pid, doc.rel_path.clone()), doc.clone());
            }
            cx.notify();
            return;
        }
        let path = doc.path.clone();
        doc.searching = true;
        self.desk_doc_search_gen = self.desk_doc_search_gen.wrapping_add(1);
        let req_gen = self.desk_doc_search_gen;
        cx.notify();

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = search_document(&path, &query, 24)
                .map(|(_, hits)| hits)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.desk_doc_search_gen != req_gen {
                    return;
                }
                if let Some(doc) = this.desk_inspected_doc.as_mut() {
                    doc.searching = false;
                    match res {
                        Ok(hits) => doc.hits = hits,
                        Err(_) => doc.hits.clear(),
                    }
                    if let Some(pid) = this.selected_project.clone() {
                        this.desk_inspected_cache
                            .insert((pid, doc.rel_path.clone()), doc.clone());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Exports an assistant Markdown reply directly to a Word `.docx` file inside
    /// `<project>/documents/` off the UI thread and opens it in the OS viewer.
    pub(super) fn export_markdown_reply_to_docx(
        &mut self,
        markdown: String,
        cx: &mut Context<Self>,
    ) {
        let Some(proj) = self.active_project() else {
            self.attach_notice = Some("Select a project first to export a Word document.".into());
            cx.notify();
            return;
        };
        let origin_project = Some(proj.id.clone());
        let root = proj.main().to_path_buf();
        let first_heading = markdown
            .lines()
            .find_map(|l| l.trim().strip_prefix("# ").map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty());
        let base_slug: String = first_heading
            .as_deref()
            .unwrap_or("superviser-note")
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect::<String>()
            .split('-')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        let slug = if base_slug.is_empty() {
            "superviser-note".to_string()
        } else {
            base_slug.chars().take(42).collect()
        };

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let docs_dir = root.join("documents");
            if let Err(e) = std::fs::create_dir_all(&docs_dir) {
                let _ = tx.send(Err(format!("Could not create documents/: {e}")));
                return;
            }
            let mut dest = docs_dir.join(format!("{slug}.docx"));
            let mut suffix = 2u32;
            while dest.exists() {
                dest = docs_dir.join(format!("{slug}-{suffix}.docx"));
                suffix += 1;
            }
            let res = export_markdown_to_docx(&dest, first_heading.as_deref(), &markdown)
                .map(|()| dest)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.selected_project != origin_project {
                    return;
                }
                match res {
                    Ok(path) => {
                        let fname = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("document.docx")
                            .to_string();
                        let open_err = presenter::open_path_in_os(&path).err();
                        let msg = format!("Exported documents/{fname}");
                        this.desk_notice = Some(msg.clone());
                        this.attach_notice = Some(msg);
                        this.desk_error = open_err;
                        this.refresh_desk_files(cx);
                    }
                    Err(err) => {
                        let msg = format!("DOCX export failed: {err}");
                        this.desk_error = Some(msg.clone());
                        this.attach_notice = Some(msg);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Prompts the agent to inspect, read, and summarize a workspace document with exact page or
    /// slide source citations so the user can double-check every claim.
    pub(super) fn trigger_document_summary(
        &mut self,
        rel_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = format!(
            "Inspect and summarize `{rel_path}`. Structure the summary into key takeaways, important numbers or decisions, and open questions—and include exact page/slide/sheet source citations for every key point so I can double-check them."
        );
        self.dispatch_or_append_desk_prompt(
            prompt,
            "Added document summary request to your composer draft.",
            window,
            cx,
        );
    }

    /// Prompts the agent to turn a workspace document into an interactive GPUI slide deck.
    pub(super) fn trigger_make_presentation_from_doc(
        &mut self,
        rel_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = format!(
            "Read `{rel_path}` and build a crisp executive slide presentation from it using `create_presentation`. Mix clear title, bullets, two-column, and visual slides (KPIs/charts/tables where numbers exist), and include exact page/slide source citations on each slide."
        );
        self.dispatch_or_append_desk_prompt(
            prompt,
            "Added slide deck request to your composer draft.",
            window,
            cx,
        );
    }

    /// Opens an up-to-date sibling PDF directly (without needlessly re-rendering), or exports a
    /// fresh 16:9 vector PDF off the UI thread when missing or older than `.deck.json`.
    pub(super) fn open_or_export_desk_deck_pdf(
        &mut self,
        deck_path: PathBuf,
        existing_pdf: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let Some(proj) = self.active_project() else {
            return;
        };
        let origin_project = Some(proj.id.clone());
        self.desk_error = None;
        self.desk_notice = Some("Opening presentation PDF…".to_string());
        cx.notify();

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            if let Some(pdf_path) = existing_pdf
                && pdf_path.is_file()
                && let (Ok(deck_m), Ok(pdf_m)) = (
                    std::fs::metadata(&deck_path).and_then(|m| m.modified()),
                    std::fs::metadata(&pdf_path).and_then(|m| m.modified()),
                )
                && pdf_m >= deck_m
            {
                let _ = tx.send(Ok((pdf_path, false)));
                return;
            }
            let res = export_project_presentation_pdf_for_project(&proj, &deck_path)
                .map(|p| (p, true))
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("PDF export cancelled.".to_string()));
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok((pdf_path, exported)) => {
                        let fname = pdf_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("presentation.pdf")
                            .to_string();
                        let open_err = presenter::open_path_in_os(&pdf_path).err();
                        if this.selected_project == origin_project {
                            this.desk_error = open_err;
                            this.desk_notice = Some(if exported {
                                format!("Exported presentations/{fname}")
                            } else {
                                format!("Opened presentations/{fname}")
                            });
                            if exported {
                                this.refresh_desk_files(cx);
                            }
                        }
                    }
                    Err(e) => {
                        if this.selected_project == origin_project {
                            let msg = format!("PDF export failed: {e}");
                            this.desk_notice = None;
                            this.desk_error = Some(msg.clone());
                            if !this.show_desk_drawer || !this.chat_mode.is_desk() {
                                this.attach_notice = Some(msg);
                            }
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens an existing up-to-date sibling PDF for `deck_path` or exports a fresh 16:9 vector PDF
    /// off the UI thread and opens it in the OS viewer.
    pub(super) fn export_desk_deck_pdf(&mut self, deck_path: PathBuf, cx: &mut Context<Self>) {
        let sibling_pdf = deck_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".deck.json"))
            .and_then(|stem| deck_path.parent().map(|p| p.join(format!("{stem}.pdf"))));
        self.open_or_export_desk_deck_pdf(deck_path, sibling_pdf, cx);
    }

    /// Safely deletes a saved presentation deck (`.deck.json` + sibling `.pdf`) off the UI thread.
    pub(super) fn delete_desk_deck(&mut self, deck_path: PathBuf, cx: &mut Context<Self>) {
        let Some(proj) = self.active_project() else {
            return;
        };
        let origin_project = Some(proj.id.clone());
        self.desk_confirm_delete_deck = None;
        cx.notify();

        let deck_path_task = deck_path.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = delete_project_presentation_for_project(&proj, &deck_path_task)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("Delete presentation cancelled.".to_string()));
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(deleted_pdf) => {
                        if this
                            .active_presentation
                            .as_ref()
                            .is_some_and(|p| p.path == deck_path)
                        {
                            this.close_external_presentation_stage(cx);
                            this.active_presentation = None;
                        }
                        if this.selected_project == origin_project {
                            this.desk_error = None;
                            this.desk_notice = Some(if deleted_pdf {
                                "Deleted presentation deck and exported PDF.".to_string()
                            } else {
                                "Deleted presentation deck.".to_string()
                            });
                            this.refresh_desk_files(cx);
                        }
                    }
                    Err(e) => {
                        if this.selected_project == origin_project {
                            this.desk_error = Some(format!("Could not delete presentation: {e}"));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens a saved meeting transcript (and its paired audio player, if available) inline inside
    /// the Desk drawer off the UI thread and hydrates the inline title & notes editors.
    pub(super) fn open_desk_meeting(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_desk_meeting_with_search(path, None, None, window, cx);
    }

    /// Opens a meeting transcript inline, optionally pre-filling the in-transcript search bar
    /// and seeking paired audio to `seek_secs` (used when jumping from project-locked search hits).
    pub(super) fn open_desk_meeting_with_search(
        &mut self,
        path: PathBuf,
        initial_search: Option<String>,
        seek_secs: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(proj) = self.active_project() else {
            return;
        };
        let origin_project = Some(proj.id.clone());
        let root = proj.main().to_path_buf();
        self.desk_detail_gen = self.desk_detail_gen.wrapping_add(1);
        let req_gen = self.desk_detail_gen;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = read_meeting_detail(&path, &root).map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.desk_detail_gen != req_gen || this.selected_project != origin_project {
                    return;
                }
                match result {
                    Ok(detail) => {
                        // If another track was playing, stop it when switching to a different meeting.
                        if let Some(st) = this.backend.app.speech.playback_state()
                            && detail.audio_path.as_deref() != Some(st.path.as_path())
                        {
                            this.pause_desk_audio();
                        }
                        let title_val = detail.title.clone();
                        let notes_val = detail.notes.clone();
                        let audio_for_seek = detail.audio_path.clone();
                        this.desk_detail_title_input
                            .update(cx, |s, cx| s.set_value(title_val, window, cx));
                        this.desk_detail_notes_input
                            .update(cx, |s, cx| s.set_value(notes_val, window, cx));
                        this.desk_selected_meeting = Some(detail);
                        this.desk_confirm_delete_meeting = None;
                        this.desk_confirm_clear_summary = false;
                        this.desk_editing_title = false;
                        this.desk_renaming_speaker = None;
                        this.desk_editing_segment = None;
                        this.desk_copied_target = None;
                        let search_val = initial_search.unwrap_or_default();
                        this.desk_transcript_search_input
                            .update(cx, |s, cx| s.set_value(search_val, window, cx));
                        this.show_desk_drawer = true;
                        this.show_diff_drawer = false;
                        this.desk_error = None;
                        if let (Some(ap), Some(secs)) = (audio_for_seek, seek_secs) {
                            this.play_meeting_at(ap, secs, cx);
                        }
                    }
                    Err(e) => {
                        this.desk_error = Some(format!("Could not open meeting transcript: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Shows a transient Desk drawer notice and auto-dismisses it after ~4.5 seconds.
    pub(super) fn set_desk_notice(&mut self, msg: impl Into<String>, cx: &mut Context<Self>) {
        self.desk_notice_gen = self.desk_notice_gen.wrapping_add(1);
        let notice_gen = self.desk_notice_gen;
        self.desk_notice = Some(msg.into());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(4500))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.desk_notice_gen == notice_gen {
                    this.desk_notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Closes the inline meeting viewer and returns to the Desk overview.
    /// Automatically persists any unsaved notes edits so users don't lose work on Back / Esc.
    pub(super) fn close_desk_meeting(&mut self, cx: &mut Context<Self>) {
        if let (Some(proj), Some(current)) = (self.active_project(), self.desk_selected_meeting.as_ref()) {
            let notes_draft = self.desk_detail_notes_input.read(cx).value().to_string();
            if notes_draft.trim() != current.notes.trim() {
                let root = proj.main().to_path_buf();
                let path = current.path.clone();
                let title = current.title.clone();
                let app = self.backend.app.clone();
                self.backend.tokio.spawn_blocking(move || {
                    let _ = app
                        .speech
                        .update_meeting_metadata(&root, &path, &title, &notes_draft);
                });
            }
        }
        self.pause_desk_audio();
        self.desk_selected_meeting = None;
        self.desk_confirm_delete_meeting = None;
        self.desk_confirm_clear_summary = false;
        self.desk_editing_title = false;
        self.desk_renaming_speaker = None;
        self.desk_editing_segment = None;
        self.desk_copied_target = None;
        cx.notify();
    }

    /// Renames all transcript occurrences of `self.desk_renaming_speaker` to the value typed in
    /// `self.desk_speaker_rename_input` off the UI thread.
    pub(super) fn commit_desk_speaker_rename(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(proj) = self.active_project() else {
            return;
        };
        let Some(old_speaker) = self.desk_renaming_speaker.clone() else {
            return;
        };
        let Some(current) = self.desk_selected_meeting.as_ref() else {
            return;
        };
        self.desk_confirm_clear_summary = false;
        let new_speaker = self
            .desk_speaker_rename_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if new_speaker.is_empty() || new_speaker == old_speaker {
            self.desk_renaming_speaker = None;
            cx.notify();
            return;
        }
        let origin_project = Some(proj.id.clone());
        let root = proj.main().to_path_buf();
        let path = current.path.clone();
        self.desk_detail_gen = self.desk_detail_gen.wrapping_add(1);
        let req_gen = self.desk_detail_gen;
        let app = self.backend.app.clone();
        let new_speaker_label = new_speaker.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = app
                .speech
                .rename_meeting_speaker(&root, &path, &old_speaker, &new_speaker)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, _, cx| {
                if this.desk_detail_gen != req_gen || this.selected_project != origin_project {
                    return;
                }
                match result {
                    Ok(updated) => {
                        this.desk_selected_meeting = Some(updated);
                        this.desk_renaming_speaker = None;
                        this.desk_error = None;
                        this.desk_notice =
                            Some(format!("Renamed speaker to {new_speaker_label}."));
                        this.refresh_desk_files(cx);
                    }
                    Err(e) => {
                        this.desk_error = Some(format!("Could not rename speaker: {e}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Commits an inline edit to a single transcript segment off the UI thread.
    pub(super) fn commit_desk_segment_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(proj) = self.active_project() else {
            return;
        };
        let Some(line_idx) = self.desk_editing_segment else {
            return;
        };
        let Some(current) = self.desk_selected_meeting.as_ref() else {
            return;
        };
        self.desk_confirm_clear_summary = false;
        let new_text = self
            .desk_segment_edit_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let origin_project = Some(proj.id.clone());
        let root = proj.main().to_path_buf();
        let path = current.path.clone();
        self.desk_detail_gen = self.desk_detail_gen.wrapping_add(1);
        let req_gen = self.desk_detail_gen;
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = app
                .speech
                .edit_meeting_segment(&root, &path, line_idx, &new_text)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, _, cx| {
                if this.desk_detail_gen != req_gen || this.selected_project != origin_project {
                    return;
                }
                match result {
                    Ok(updated) => {
                        this.desk_selected_meeting = Some(updated);
                        this.desk_editing_segment = None;
                        this.desk_error = None;
                        this.desk_notice = Some("Updated transcript line.".to_string());
                        this.refresh_desk_files(cx);
                    }
                    Err(e) => {
                        this.desk_error = Some(format!("Could not edit transcript line: {e}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Clears the saved `## Summary` section of the open meeting transcript off the UI thread.
    pub(super) fn clear_desk_meeting_summary(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(proj) = self.active_project() else {
            return;
        };
        let Some(current) = self.desk_selected_meeting.as_ref() else {
            return;
        };
        self.desk_confirm_clear_summary = false;
        let origin_project = Some(proj.id.clone());
        let root = proj.main().to_path_buf();
        let path = current.path.clone();
        self.desk_detail_gen = self.desk_detail_gen.wrapping_add(1);
        let req_gen = self.desk_detail_gen;
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = app
                .speech
                .save_meeting_summary(&root, &path, "")
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, _, cx| {
                if this.desk_detail_gen != req_gen || this.selected_project != origin_project {
                    return;
                }
                match result {
                    Ok(updated) => {
                        this.desk_selected_meeting = Some(updated);
                        this.desk_notice = Some("Cleared saved summary.".to_string());
                        this.refresh_desk_files(cx);
                    }
                    Err(e) => {
                        this.desk_error = Some(format!("Could not clear summary: {e}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Saves arbitrary Markdown summary text into the currently open meeting's `## Summary`
    /// section off the UI thread (used by the one-click "Save to meeting" action on chat replies).
    pub(super) fn save_text_as_desk_meeting_summary(
        &mut self,
        summary: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(proj) = self.active_project() else {
            return;
        };
        let target_path = self
            .desk_selected_meeting
            .as_ref()
            .map(|m| m.path.clone())
            .or_else(|| self.desk_meetings.first().map(|m| m.path.clone()));
        let Some(path) = target_path else {
            self.desk_error = Some("No meeting transcript found to save summary into.".into());
            cx.notify();
            return;
        };
        let was_open = self
            .desk_selected_meeting
            .as_ref()
            .is_some_and(|m| m.path == path);
        let origin_project = Some(proj.id.clone());
        let root = proj.main().to_path_buf();
        self.desk_detail_gen = self.desk_detail_gen.wrapping_add(1);
        let req_gen = self.desk_detail_gen;
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = app
                .speech
                .save_meeting_summary(&root, &path, &summary)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.desk_detail_gen != req_gen || this.selected_project != origin_project {
                    return;
                }
                match result {
                    Ok(updated) => {
                        if !was_open {
                            let title_val = updated.title.clone();
                            let notes_val = updated.notes.clone();
                            this.desk_detail_title_input
                                .update(cx, |s, cx| s.set_value(title_val, window, cx));
                            this.desk_detail_notes_input
                                .update(cx, |s, cx| s.set_value(notes_val, window, cx));
                            this.desk_transcript_search_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            this.desk_editing_title = false;
                            this.desk_renaming_speaker = None;
                            this.desk_editing_segment = None;
                            this.desk_confirm_delete_meeting = None;
                        }
                        this.desk_selected_meeting = Some(updated);
                        this.desk_error = None;
                        this.desk_notice =
                            Some("Saved summary into the meeting transcript.".to_string());
                        this.refresh_desk_files(cx);
                    }
                    Err(e) => {
                        this.desk_error = Some(format!("Could not save summary: {e}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn copy_desk_meeting_text(
        &mut self,
        target: DeskCopyTarget,
        text: String,
        notice: &str,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.desk_copied_target = Some(target);
        self.set_desk_notice(notice, cx);
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(2))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.desk_copied_target == Some(target) {
                    this.desk_copied_target = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn toggle_meeting_pause(&mut self, cx: &mut Context<Self>) {
        if self.backend.app.speech.is_recording() {
            self.backend.app.speech.toggle_meeting_paused();
            cx.notify();
        }
    }

    /// Cancels active composer voice dictation and discards buffered audio without transcribing.
    pub(super) fn cancel_composer_dictation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.backend.app.speech.cancel_dictation();
        self.dictating_busy = false;
        self.dictating_starting = false;
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Persists edited title and notes from the inline meeting detail inputs back to the
    /// meeting's `meetings/*.md` file off the UI thread and refreshes the Meetings list.
    pub(super) fn save_desk_meeting_metadata(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.save_desk_meeting_metadata_with_followup(None, window, cx);
    }

    fn save_desk_meeting_metadata_with_followup(
        &mut self,
        followup_summary_filename: Option<Option<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(proj) = self.active_project() else {
            return;
        };
        let Some(current) = self.desk_selected_meeting.as_ref() else {
            return;
        };
        self.desk_confirm_clear_summary = false;
        let origin_project = Some(proj.id.clone());
        let root = proj.main().to_path_buf();
        let path = current.path.clone();
        let new_title_raw = self.desk_detail_title_input.read(cx).value().to_string();
        let new_title = if new_title_raw.trim().is_empty() {
            current.title.clone()
        } else {
            new_title_raw
        };
        let new_notes = self.desk_detail_notes_input.read(cx).value().to_string();
        self.desk_detail_gen = self.desk_detail_gen.wrapping_add(1);
        let req_gen = self.desk_detail_gen;
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = app
                .speech
                .update_meeting_metadata(&root, &path, &new_title, &new_notes)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.desk_detail_gen != req_gen || this.selected_project != origin_project {
                    return;
                }
                match result {
                    Ok(updated) => {
                        let title_val = updated.title.clone();
                        let notes_val = updated.notes.clone();
                        this.desk_detail_title_input
                            .update(cx, |s, cx| s.set_value(title_val, window, cx));
                        this.desk_detail_notes_input
                            .update(cx, |s, cx| s.set_value(notes_val, window, cx));
                        this.desk_selected_meeting = Some(updated);
                        this.desk_editing_title = false;
                        this.desk_error = None;
                        if let Some(summary_file) = followup_summary_filename {
                            this.dispatch_meeting_summary_prompt(summary_file, window, cx);
                        }
                        this.desk_notice = Some("Saved meeting title and notes.".to_string());
                        this.refresh_desk_files(cx);
                    }
                    Err(e) => {
                        this.desk_error = Some(format!("Could not save meeting details: {e}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Deletes a saved meeting transcript (`meetings/*.md`) and its paired in-app audio recording
    /// inside `meetings/` (if any), closing the inline viewer if it was open.
    pub(super) fn delete_desk_meeting(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let Some(proj) = self.active_project() else {
            return;
        };
        let origin_project = Some(proj.id.clone());
        let root = proj.main().to_path_buf();
        self.desk_confirm_delete_meeting = None;
        if self
            .desk_selected_meeting
            .as_ref()
            .is_some_and(|m| m.path == path)
        {
            self.pause_desk_audio();
        }
        let app = self.backend.app.clone();
        let path_task = path.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = app
                .speech
                .delete_meeting(&root, &path_task)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("Delete meeting cancelled.".to_string()));
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(deleted_audio) => {
                        if this
                            .desk_selected_meeting
                            .as_ref()
                            .is_some_and(|m| m.path == path)
                        {
                            this.pause_desk_audio();
                            this.desk_selected_meeting = None;
                        }
                        if this.selected_project == origin_project {
                            this.desk_error = None;
                            this.desk_notice = Some(if deleted_audio {
                                "Deleted meeting transcript and audio recording.".to_string()
                            } else {
                                "Deleted meeting transcript.".to_string()
                            });
                            this.refresh_desk_files(cx);
                        }
                    }
                    Err(e) => {
                        if this.selected_project == origin_project {
                            this.desk_error = Some(format!("Could not delete meeting: {e}"));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Toggles inline play/pause for `audio_path` (decoding off the UI thread on first play).
    pub(super) fn toggle_meeting_audio(&mut self, audio_path: PathBuf, cx: &mut Context<Self>) {
        self.desk_audio_gen = self.desk_audio_gen.wrapping_add(1);
        let audio_gen = self.desk_audio_gen;
        let rx = self.backend.toggle_audio_playback(audio_path);
        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("Audio playback cancelled.".into()));
            let _ = this.update(cx, |this, cx| {
                if this.desk_audio_gen != audio_gen
                    || !this.show_desk_drawer
                    || !this.chat_mode.is_desk()
                {
                    if this.backend.app.speech.is_playing_audio() {
                        this.backend.app.speech.pause_audio();
                    }
                    return;
                }
                match res {
                    Ok(st) => {
                        this.desk_error = None;
                        if st.playing {
                            this.start_playback_ticker(cx);
                        }
                    }
                    Err(e) => {
                        this.desk_error = Some(format!("Playback failed: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Jumps the inline audio player to `secs` and plays `audio_path`.
    pub(super) fn play_meeting_at(
        &mut self,
        audio_path: PathBuf,
        secs: f32,
        cx: &mut Context<Self>,
    ) {
        self.desk_audio_gen = self.desk_audio_gen.wrapping_add(1);
        let audio_gen = self.desk_audio_gen;
        let rx = self.backend.play_audio(audio_path, Some(secs));
        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("Audio playback cancelled.".into()));
            let _ = this.update(cx, |this, cx| {
                if this.desk_audio_gen != audio_gen
                    || !this.show_desk_drawer
                    || !this.chat_mode.is_desk()
                {
                    if this.backend.app.speech.is_playing_audio() {
                        this.backend.app.speech.pause_audio();
                    }
                    return;
                }
                match res {
                    Ok(st) => {
                        this.desk_error = None;
                        if st.playing {
                            this.start_playback_ticker(cx);
                        }
                    }
                    Err(e) => {
                        this.desk_error = Some(format!("Playback failed: {e}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Re-transcribes a saved meeting's paired audio file with the currently active local speech
    /// model and language, updating the transcript inline while preserving title and notes.
    pub(super) fn retranscribe_selected_meeting(
        &mut self,
        transcript_path: PathBuf,
        audio_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.desk_busy.is_some() {
            return;
        }
        let Some(proj) = self.active_project() else {
            return;
        };
        let pending_meta = if let Some(detail) = self.desk_selected_meeting.as_ref()
            && detail.path == transcript_path
        {
            let title_draft = self.desk_detail_title_input.read(cx).value().trim().to_string();
            let notes_draft = self.desk_detail_notes_input.read(cx).value().trim().to_string();
            (title_draft != detail.title.trim() || notes_draft != detail.notes.trim())
                .then_some((title_draft, notes_draft))
        } else {
            None
        };
        if !self.backend.app.speech.has_installed_model() {
            self.desk_error = Some(
                "No local speech model installed yet. Open Settings → Speech to pick or download a model."
                    .into(),
            );
            cx.notify();
            return;
        }
        let origin_project = Some(proj.id.clone());
        let root = proj.main().to_path_buf();
        let lang = self.backend.app.speech.settings().language;
        let win_handle = window.window_handle();
        self.desk_op_gen = self.desk_op_gen.wrapping_add(1);
        let op_gen = self.desk_op_gen;
        self.desk_error = None;
        self.desk_notice = None;
        self.desk_busy = Some("Re-transcribing audio…".into());
        cx.notify();

        let vocab_scope = self.active_vocab_scope();
        let rx = self.backend.retranscribe_meeting(
            root,
            transcript_path.clone(),
            audio_path,
            Some(lang),
            pending_meta,
            Some(vocab_scope),
        );
        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("Re-transcription cancelled.".into()));
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    if this.desk_op_gen == op_gen {
                        this.desk_busy = None;
                    }
                    if this.selected_project != origin_project {
                        cx.notify();
                        return;
                    }
                    match res {
                        Ok(t) => {
                            this.desk_notice = Some(format!(
                                "Re-transcribed with {} ({})",
                                t.model_name,
                                language_label(&t.language)
                            ));
                            this.desk_error = None;
                            if transcript_path.is_file() {
                                this.open_desk_meeting(transcript_path, window, cx);
                            }
                            this.refresh_desk_files(cx);
                        }
                        Err(e) => {
                            this.desk_error = Some(e);
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Lightweight 150ms UI ticker while inline meeting audio is playing so the scrubber and
    /// active transcript segment highlight update smoothly with zero idle CPU.
    pub(super) fn start_playback_ticker(&mut self, cx: &mut Context<Self>) {
        if self.desk_playback_ticker_active {
            return;
        }
        self.desk_playback_ticker_active = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(150))
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        let playing = this.backend.app.speech.is_playing_audio();
                        if !playing {
                            this.desk_playback_ticker_active = false;
                        }
                        cx.notify();
                        playing
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// Toggles the Desk right-side drawer open or closed.
    pub(super) fn toggle_desk_drawer(&mut self, cx: &mut Context<Self>) {
        self.show_desk_drawer = !self.show_desk_drawer;
        if self.show_desk_drawer {
            self.show_diff_drawer = false;
            self.inspected_subagent = None;
            self.subagent_full_view = false;
            self.refresh_desk_files(cx);
        } else {
            self.pause_desk_audio();
        }
        cx.notify();
    }

    /// Starts or stops a user-initiated live meeting recording in the active project.
    pub(super) fn toggle_meeting_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.desk_busy.is_some() {
            return;
        }
        if self.backend.app.speech.is_recording() {
            self.stop_meeting_recording(window, cx);
        } else {
            self.start_meeting_recording(window, cx);
        }
    }

    pub(super) fn start_meeting_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.desk_busy.is_some() {
            return;
        }
        let Some(proj) = self.active_project() else {
            let msg = "Select or create a project first to record a meeting.".to_string();
            self.desk_error = Some(msg.clone());
            if !self.show_desk_drawer {
                self.attach_notice = Some(msg);
            }
            cx.notify();
            return;
        };
        if !self.backend.app.speech.has_installed_model() {
            let msg = "No local speech model installed yet. Open Settings → Speech to download Parakeet V3 or Whisper.".to_string();
            self.desk_error = Some(msg.clone());
            self.show_desk_drawer = true;
            self.desk_tab = DeskDrawerTab::Meetings;
            cx.notify();
            return;
        }
        let origin_project = Some(proj.id.clone());
        let title_raw = self
            .desk_meeting_title_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let title = (!title_raw.is_empty()).then_some(title_raw);
        let source = self.backend.app.speech.settings().capture_source;
        let lang = self.backend.app.speech.settings().language;
        let vocab_scope = self.active_vocab_scope();
        let rx = self.backend.start_meeting(
            proj.id.clone(),
            proj.main().to_path_buf(),
            title,
            Some(source),
            Some(lang),
            Some(vocab_scope),
        );
        self.desk_op_gen = self.desk_op_gen.wrapping_add(1);
        let op_gen = self.desk_op_gen;
        self.desk_error = None;
        self.desk_busy = Some("Starting recording…".into());
        self.desk_meeting_notes_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("Recording start cancelled.".into()));
            let _ = this.update(cx, |this, cx| {
                if this.desk_op_gen == op_gen {
                    this.desk_busy = None;
                }
                match res {
                    Ok(_) => {
                        if this.selected_project == origin_project {
                            this.desk_error = None;
                            this.desk_selected_meeting = None;
                            this.show_desk_drawer = true;
                            this.show_diff_drawer = false;
                            this.refresh_desk_files(cx);
                        }
                        this.start_recording_ticker(cx);
                    }
                    Err(e) => {
                        if this.selected_project == origin_project {
                            this.desk_error = Some(e.clone());
                            this.show_desk_drawer = true;
                            this.desk_tab = DeskDrawerTab::Meetings;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn stop_meeting_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.desk_busy.is_some() {
            return;
        }
        let rx = self.backend.stop_meeting();
        let win_handle = window.window_handle();
        self.desk_op_gen = self.desk_op_gen.wrapping_add(1);
        let op_gen = self.desk_op_gen;
        self.desk_busy = Some("Finishing transcript…".into());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("Stop recording cancelled.".into()));
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    if this.desk_op_gen == op_gen {
                        this.desk_busy = None;
                    }
                    match res {
                        Ok(Some(snap)) => {
                            let same_project =
                                this.selected_project.as_deref() == Some(snap.project_id.as_str());
                            this.desk_meeting_title_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            if same_project {
                                this.desk_error = None;
                                this.desk_notice = Some(format!(
                                    "Saved transcript to {}",
                                    snap.transcript_path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("meetings/")
                                ));
                                // Keep the finished meeting open inline with its audio player & Summarize action.
                                this.open_desk_meeting(snap.transcript_path, window, cx);
                                this.refresh_desk_files(cx);
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            this.desk_error = Some(e);
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Lightweight 400ms UI tick while a live meeting is recording so elapsed time and audio
    /// level meters stay responsive without burning CPU when idle.
    pub(super) fn start_recording_ticker(&mut self, cx: &mut Context<Self>) {
        if self.desk_ticker_active {
            return;
        }
        self.desk_ticker_active = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(400))
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        let recording = this.backend.app.speech.is_recording();
                        if !recording {
                            this.desk_ticker_active = false;
                        }
                        cx.notify();
                        recording
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// Opens the OS file picker to choose an audio file and transcribe it into `meetings/`.
    pub(super) fn choose_and_transcribe_audio(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entity = cx.entity().downgrade();
        let win_handle = window.window_handle();
        choose_file(
            "Choose an audio file to transcribe",
            move |path, cx| {
                let _ = win_handle.update(cx, |_, window, cx| {
                    let _ = entity.update(cx, |this, cx| {
                        this.transcribe_audio_path(path, window, cx);
                    });
                });
            },
            cx,
        );
    }

    /// Transcribes `path` using the active local Whisper/Parakeet model and saves a Markdown
    /// transcript into `<project>/meetings/`.
    pub(super) fn transcribe_audio_path(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.desk_busy.is_some() {
            return;
        }
        let Some(proj) = self.active_project() else {
            self.desk_error = Some("Select a project first to save transcripts.".into());
            cx.notify();
            return;
        };
        if !self.backend.app.speech.has_installed_model() {
            self.desk_error = Some(
                "No local speech model installed yet. Open Settings → Speech to download Parakeet V3 or Whisper."
                    .into(),
            );
            cx.notify();
            return;
        }
        let origin_project = Some(proj.id.clone());
        let label = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("audio")
            .to_string();
        let lang = self.backend.app.speech.settings().language;
        let win_handle = window.window_handle();
        let vocab_scope = self.active_vocab_scope();
        let rx = self.backend.transcribe_audio_file(
            path,
            Some(lang),
            Some(proj.main().to_path_buf()),
            Some(vocab_scope),
        );
        self.desk_op_gen = self.desk_op_gen.wrapping_add(1);
        let op_gen = self.desk_op_gen;
        self.desk_error = None;
        self.desk_notice = None;
        self.desk_busy = Some(format!("Transcribing {label}…"));
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("Transcription cancelled.".into()));
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    if this.desk_op_gen == op_gen {
                        this.desk_busy = None;
                    }
                    if this.selected_project != origin_project {
                        cx.notify();
                        return;
                    }
                    match res {
                        Ok((t, saved)) => {
                            let where_saved = saved
                                .as_ref()
                                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
                                .map(|f| format!(" → meetings/{f}"))
                                .unwrap_or_default();
                            this.desk_notice = Some(format!(
                                "Transcribed {} ({} · {}){where_saved}",
                                label,
                                format_timestamp(t.duration_secs),
                                t.model_name
                            ));
                            this.desk_error = None;
                            if let Some(saved_path) = saved {
                                this.open_desk_meeting(saved_path, window, cx);
                            }
                            this.refresh_desk_files(cx);
                        }
                        Err(e) => {
                            this.desk_error = Some(e);
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Inserts a `/meeting-notes` prompt for the live or selected meeting right into the composer
    /// (and sends it if idle). Automatically saves any unsaved inline title/notes edits first so
    /// the summary always includes the user's latest notes.
    pub(super) fn trigger_meeting_summary(
        &mut self,
        filename: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(detail) = self.desk_selected_meeting.as_ref()
            && filename.as_deref() == Some(detail.filename.as_str())
        {
            let title_draft = self.desk_detail_title_input.read(cx).value().trim().to_string();
            let notes_draft = self.desk_detail_notes_input.read(cx).value().trim().to_string();
            if title_draft != detail.title.trim() || notes_draft != detail.notes.trim() {
                self.save_desk_meeting_metadata_with_followup(Some(filename), window, cx);
                return;
            }
        }
        self.dispatch_meeting_summary_prompt(filename, window, cx);
    }

    fn dispatch_meeting_summary_prompt(
        &mut self,
        filename: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let template = self.desk_summary_template;
        let template_guidance = template.prompt_instructions();
        let prompt = match filename {
            Some(name) => format!(
                "/meeting-notes Summarize the meeting transcript `meetings/{name}` using the **{}** template. {template_guidance} Also update the `## Summary` section of `meetings/{name}` so it stays saved with the transcript.",
                template.label()
            ),
            None => format!(
                "/meeting-notes Summarize the current meeting transcript and my notes using the **{}** template. {template_guidance}",
                template.label()
            ),
        };
        let existing = self.composer.read(cx).value().trim().to_string();
        if existing.is_empty() && !self.busy {
            self.composer.update(cx, |s, cx| {
                s.set_value(prompt, window, cx);
                s.focus(window, cx);
            });
            self.send_current(window, cx);
        } else if existing.is_empty() {
            self.composer.update(cx, |s, cx| {
                s.set_value(prompt, window, cx);
                s.focus(window, cx);
            });
        } else {
            let combined = format!("{existing}\n\n{prompt}");
            self.composer.update(cx, |s, cx| {
                s.set_value(combined, window, cx);
                s.focus(window, cx);
            });
            self.desk_notice = Some("Added meeting summary request to your composer draft.".into());
        }
        cx.notify();
    }

    /// Lightweight 100ms UI tick while composer voice dictation is active so the inline mic level
    /// meter animates smoothly and stops automatically when dictation ends.
    pub(super) fn start_dictation_ticker(&mut self, cx: &mut Context<Self>) {
        if self.dictation_ticker_active {
            return;
        }
        self.dictation_ticker_active = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(100))
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        let dictating = this.backend.app.speech.is_dictating();
                        if !dictating {
                            this.dictation_ticker_active = false;
                        }
                        cx.notify();
                        dictating
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// Toggles push-to-talk voice dictation directly into the chat composer.
    pub(super) fn toggle_composer_dictation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dictating_busy {
            return;
        }
        if self.backend.app.speech.is_dictating() {
            self.dictating_busy = true;
            self.dictating_starting = false;
            let origin_chat_gen = self.chat_gen;
            let origin_key = (self.selected_project.clone(), self.active_session.clone());
            let vocab_scope = self.active_vocab_scope();
            let rx = self.backend.stop_dictation_preserving_draft(Some(vocab_scope));
            let win_handle = window.window_handle();
            cx.notify();
            cx.spawn(async move |this, cx| {
                let outcome = rx.await.unwrap_or(superviser_backend::DictationDraftOutcome {
                    text: String::new(),
                    wav_path: None,
                    duration_secs: 0.0,
                    error: Some("Dictation cancelled.".into()),
                });
                let _ = win_handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |this, cx| {
                        this.dictating_busy = false;
                        if let Some(wav_path) = outcome.wav_path {
                            if this.chat_gen == origin_chat_gen {
                                let id = this.alloc_image_id();
                                this.pending_voice_drafts.push(super::ux_enhancements::VoiceDraft {
                                    id,
                                    wav_path,
                                    duration_secs: outcome.duration_secs,
                                    transcript: outcome.text.trim().to_string(),
                                    error: outcome.error.clone(),
                                    retranscribing: false,
                                });
                            } else {
                                // User switched threads while stopping dictation; avoid attaching
                                // the previous thread's audio chip onto the newly active thread.
                                let _ = std::fs::remove_file(&wav_path);
                            }
                        }
                        if let Some(e) = outcome.error {
                            if this.chat_gen == origin_chat_gen {
                                this.attach_notice = Some(format!(
                                    "Voice recording saved as a draft chip (transcription error: {e})"
                                ));
                            } else {
                                this.attach_notice = Some(format!("Voice dictation failed: {e}"));
                            }
                        } else {
                            let clean = outcome.text.trim();
                            if !clean.is_empty() {
                                if this.chat_gen == origin_chat_gen {
                                    this.composer.update(cx, |s, cx| {
                                        let existing = s.value().to_string();
                                        let sel = s.selected_range();
                                        let start = sel.start.min(existing.len());
                                        let end = sel.end.min(existing.len());
                                        let needs_leading_space = start > 0
                                            && existing.is_char_boundary(start)
                                            && existing[..start]
                                                .chars()
                                                .next_back()
                                                .is_some_and(|c| !c.is_whitespace());
                                        let needs_trailing_space = end < existing.len()
                                            && existing.is_char_boundary(end)
                                            && existing[end..].chars().next().is_some_and(|c| {
                                                !c.is_whitespace()
                                                    && !matches!(
                                                        c,
                                                        '.' | ',' | '!' | '?' | ';' | ':' | ')' | ']'
                                                    )
                                            });
                                        let mut to_insert = String::with_capacity(clean.len() + 2);
                                        if needs_leading_space {
                                            to_insert.push(' ');
                                        }
                                        to_insert.push_str(clean);
                                        if needs_trailing_space {
                                            to_insert.push(' ');
                                        }
                                        s.focus(window, cx);
                                        s.replace(to_insert, window, cx);
                                    });
                                } else {
                                    let entry = this.thread_ui_states.entry(origin_key).or_default();
                                    if !entry.draft_text.is_empty()
                                        && !entry.draft_text.ends_with(char::is_whitespace)
                                    {
                                        entry.draft_text.push(' ');
                                    }
                                    entry.draft_text.push_str(clean);
                                    this.attach_notice = Some(
                                        "Saved voice dictation to your previous thread's draft."
                                            .into(),
                                    );
                                }
                            } else {
                                this.focus_composer(window, cx);
                            }
                        }
                        cx.notify();
                    });
                });
            })
            .detach();
            return;
        }

        if !self.backend.app.speech.has_installed_model() {
            open_settings(Some(SettingsTab::Speech), cx);
            return;
        }
        self.dictating_busy = true;
        self.dictating_starting = true;
        let origin_chat_gen = self.chat_gen;
        let rx = self.backend.start_dictation();
        let win_handle = window.window_handle();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = rx
                .await
                .unwrap_or_else(|_| Err("Dictation start cancelled.".into()));
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.dictating_busy = false;
                    this.dictating_starting = false;
                    match res {
                        Ok(()) => {
                            // Keep the composer focused so the blinking caret marks the exact insertion point.
                            this.focus_composer(window, cx);
                            this.start_dictation_ticker(cx);
                        }
                        Err(e) => {
                            if this.chat_gen == origin_chat_gen {
                                this.blocks.push(ChatBlock::StatusNote {
                                    text: format!("Could not start dictation: {e}"),
                                    is_error: true,
                                });
                                this.scroll_if_following();
                            } else {
                                this.attach_notice =
                                    Some(format!("Could not start dictation: {e}"));
                            }
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    /// Compact header controls shown in Desk mode in place of Git branch/diff buttons.
    pub(super) fn render_desk_header_controls(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let active = self.backend.app.speech.active_meeting();
        let is_recording = active.as_ref().is_some_and(|m| m.recording);
        let is_paused = active.as_ref().is_some_and(|m| m.paused);
        let elapsed_label = active
            .as_ref()
            .map(|m| format_timestamp(m.elapsed_secs as f32))
            .unwrap_or_default();
        let desk_item_count =
            self.desk_meetings.len() + self.desk_documents.len() + self.desk_presentations.len();
        let drawer_open = self.show_desk_drawer;
        let record_busy = self.desk_busy.is_some();

        h_flex()
            .id("desk-header-controls")
            .gap_1p5()
            .items_center()
            .when(is_recording, |row| {
                row.child(
                    h_flex()
                        .id("desk-header-pause-btn")
                        .cursor_pointer()
                        .px_2()
                        .py(px(4.0))
                        .gap_1()
                        .items_center()
                        .rounded(px(7.0))
                        .border_1()
                        .border_color(if is_paused {
                            p.warn.opacity(0.6)
                        } else {
                            p.line
                        })
                        .bg(if is_paused {
                            p.warn.opacity(0.14)
                        } else {
                            p.surface_subtle
                        })
                        .hover(move |d| d.bg(p.hover))
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(if is_paused { p.warn } else { p.text })
                        .tooltip(move |w, cx| {
                            Tooltip::new(if is_paused {
                                "Resume meeting recording"
                            } else {
                                "Pause meeting recording"
                            })
                            .build(w, cx)
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_meeting_pause(cx);
                        }))
                        .child(
                            Icon::new(if is_paused {
                                IconName::Play
                            } else {
                                IconName::Pause
                            })
                            .size(px(12.0))
                            .text_color(if is_paused { p.warn } else { p.text }),
                        )
                        .child(if is_paused { "Resume" } else { "Pause" }),
                )
            })
            .child(
                h_flex()
                    .id("desk-header-record-btn")
                    .when(!record_busy, |d| d.cursor_pointer())
                    .when(record_busy, |d| d.opacity(0.55))
                    .px_2p5()
                    .py(px(4.0))
                    .gap_1p5()
                    .items_center()
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(if is_recording {
                        p.bad.opacity(0.65)
                    } else {
                        p.line
                    })
                    .bg(if is_recording {
                        p.bad.opacity(0.14)
                    } else {
                        p.surface_subtle
                    })
                    .when(!record_busy, move |d| {
                        d.hover(move |d| {
                            d.bg(if is_recording {
                                p.bad.opacity(0.22)
                            } else {
                                p.hover
                            })
                        })
                    })
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(if is_recording { p.bad } else { p.text })
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.desk_busy.is_none() {
                            this.toggle_meeting_recording(window, cx);
                        }
                    }))
                    .child(
                        Icon::new(if is_recording {
                            IconName::AudioLines
                        } else {
                            IconName::Mic
                        })
                        .size(px(13.0))
                        .text_color(if is_recording { p.bad } else { p.text }),
                    )
                    .child(if is_recording {
                        if is_paused {
                            format!("Stop  {elapsed_label} (paused)")
                        } else {
                            format!("Stop  {elapsed_label}")
                        }
                    } else {
                        "Record".to_string()
                    }),
            )
            .child(
                h_flex()
                    .id("desk-header-drawer-btn")
                    .cursor_pointer()
                    .px_2()
                    .py(px(4.0))
                    .gap_1()
                    .items_center()
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(if drawer_open {
                        p.accent.opacity(0.5)
                    } else {
                        p.line
                    })
                    .bg(if drawer_open {
                        p.accent.opacity(0.12)
                    } else {
                        p.surface_subtle
                    })
                    .hover(move |d| d.bg(p.hover))
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(if drawer_open { p.accent } else { p.text })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_desk_drawer(cx);
                    }))
                    .child(if desk_item_count > 0 {
                        format!("Desk ({desk_item_count})")
                    } else {
                        "Desk".to_string()
                    }),
            )
    }

    /// Wraps Desk drawer contents with the shared draggable left-edge resize handle.
    fn wrap_desk_drawer_shell(
        &self,
        drawer_w: f32,
        header: Div,
        sub_bars: Vec<Div>,
        body: Div,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let is_resizing = self.diff_resizing.is_some();
        let mut inner = v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .bg(p.panel)
            .child(header);
        for bar in sub_bars {
            inner = inner.child(bar);
        }
        inner = inner.child(
            div()
                .id("desk-drawer-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scrollbar()
                .child(body),
        );

        h_flex()
            .w(px(drawer_w))
            .flex_shrink_0()
            .min_h_0()
            .h_full()
            .bg(p.panel)
            .child(
                div()
                    .id("desk-drawer-resize-handle")
                    .w(px(5.0))
                    .h_full()
                    .flex_shrink_0()
                    .cursor_col_resize()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(if is_resizing {
                        p.accent.opacity(0.22)
                    } else {
                        hsla(0.0, 0.0, 0.0, 0.0)
                    })
                    .hover(move |d| d.bg(p.accent.opacity(0.14)))
                    .tooltip(|w, cx| {
                        Tooltip::new("Drag to resize Desk drawer (double-click to reset)")
                            .build(w, cx)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &gpui_kit::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            if ev.click_count >= 2 {
                                this.diff_drawer_width = 380.0;
                                this.diff_resizing = None;
                            } else {
                                this.diff_resizing = Some((ev.position.x.as_f32(), drawer_w));
                            }
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .w(px(1.0))
                            .h_full()
                            .bg(if is_resizing {
                                p.accent
                            } else {
                                p.line.opacity(0.85)
                            }),
                    ),
            )
            .child(inner)
    }

    /// Right-side Desk drawer (occupies the same slot as the Git diff drawer in Build mode).
    pub(super) fn render_desk_drawer(
        &self,
        p: crate::theme::Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let proj = self.active_project();
        // Reuse cached git status instead of walking the filesystem synchronously on every frame.
        let is_git_repo = self.git_status.as_ref().is_some_and(|s| s.is_repo);
        let proj_name = proj
            .as_ref()
            .map(|pr| pr.name.clone())
            .unwrap_or_else(|| "Workspace".into());
        let speech = self.backend.app.speech.clone();
        let settings = speech.settings();
        let active_model = speech.resolve_active_target(Some(&settings.language));
        let active_meeting = speech.active_meeting();
        let is_recording = active_meeting.as_ref().is_some_and(|m| m.recording);
        let is_paused = active_meeting.as_ref().is_some_and(|m| m.paused);
        let transcribing_progress = speech.transcribing_progress();
        let busy_msg = self
            .desk_busy
            .clone()
            .or_else(|| self.desk_inspecting_doc.clone())
            .or_else(|| {
                transcribing_progress
                    .as_ref()
                    .map(|(f, _)| format!("Transcribing {f}…"))
            });

        let (min_w, max_w) =
            self.active_drawer_width_bounds(window.viewport_size().width.as_f32());
        let drawer_w = self.diff_drawer_width.clamp(min_w, max_w);
        let filter_query = self
            .desk_filter_input
            .read(cx)
            .value()
            .trim()
            .to_ascii_lowercase();

        let mut body = v_flex().w_full().p_3p5().gap_3();

        // 1. Gentle git-repo organization banner (dismissible)
        if is_git_repo && !self.desk_git_warning_dismissed {
            body = body.child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(crate::design::radius::MD)
                    .bg(p.warn.opacity(0.10))
                    .border_1()
                    .border_color(p.warn.opacity(0.45))
                    .child(
                        h_flex()
                            .justify_between()
                            .items_start()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.warn)
                                    .child(format!("Desk mode in code repo ({proj_name})")),
                            )
                            .child(
                                Button::new("desk-dismiss-git-warn")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .tooltip("Dismiss")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.desk_git_warning_dismissed = true;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div().text_xs().text_color(p.text.opacity(0.88)).child(
                            "Transcripts are saved to meetings/ and automatically ignored by Git so they won't clutter commits. For non-code work, keep an Office project in ~/Documents.",
                        ),
                    )
                    .child(
                        h_flex().gap_2().child(
                            Button::new("desk-new-office-project")
                                .xsmall()
                                .label("New Office project in ~/Documents")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_new_project_modal_with_kind(
                                        ProjectKind::Office,
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                    ),
            );
        }

        // Error / Notice / Busy status strips
        if let Some(err) = &self.desk_error {
            let needs_speech = !self.backend.app.speech.has_installed_model();
            body = body.child(
                h_flex()
                    .p_2p5()
                    .gap_2()
                    .items_start()
                    .justify_between()
                    .rounded(crate::design::radius::MD)
                    .bg(p.bad.opacity(0.12))
                    .border_1()
                    .border_color(p.bad.opacity(0.45))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1p5()
                            .child(div().text_xs().text_color(p.bad).child(err.clone()))
                            .when(needs_speech, |col| {
                                col.child(
                                    h_flex().child(
                                        Button::new("desk-err-open-speech")
                                            .xsmall()
                                            .label("Open Speech Settings")
                                            .on_click(|_, _, cx| {
                                                open_settings(Some(SettingsTab::Speech), cx);
                                            }),
                                    ),
                                )
                            }),
                    )
                    .child(
                        Button::new("desk-error-dismiss")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip("Dismiss")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.desk_error = None;
                                cx.notify();
                            })),
                    ),
            );
        }
        if let Some(notice) = &self.desk_notice {
            body = body.child(
                h_flex()
                    .p_2p5()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded(crate::design::radius::MD)
                    .bg(p.good.opacity(0.10))
                    .border_1()
                    .border_color(p.good.opacity(0.35))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(p.good)
                            .child(notice.clone()),
                    )
                    .child(
                        Button::new("desk-notice-dismiss")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip("Dismiss")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.desk_notice = None;
                                cx.notify();
                            })),
                    ),
            );
        }
        if let Some((tr_label, tr_progress)) = &transcribing_progress {
            let pct = ((*tr_progress * 100.0).round() as u32).min(100);
            let fill = tr_progress.clamp(0.03, 1.0);
            body = body.child(
                v_flex()
                    .p_2p5()
                    .gap_1p5()
                    .rounded(crate::design::radius::MD)
                    .bg(p.accent.opacity(0.10))
                    .border_1()
                    .border_color(p.accent.opacity(0.35))
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(p.accent)
                                    .truncate()
                                    .child(format!("Transcribing {tr_label}… {pct}%")),
                            )
                            .child(
                                Button::new("desk-cancel-transcription")
                                    .xsmall()
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.backend.app.speech.cancel_transcription();
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(4.0))
                            .rounded_full()
                            .bg(p.line)
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui_kit::relative(fill))
                                    .rounded_full()
                                    .bg(p.accent),
                            ),
                    ),
            );
        } else if let Some(busy) = &busy_msg {
            body = body.child(
                h_flex()
                    .p_2p5()
                    .gap_2()
                    .items_center()
                    .rounded(crate::design::radius::MD)
                    .bg(p.accent.opacity(0.10))
                    .border_1()
                    .border_color(p.accent.opacity(0.35))
                    .text_xs()
                    .text_color(p.accent)
                    .child(busy.clone()),
            );
        }

        let selected_detail = (!is_recording)
            .then(|| self.desk_selected_meeting.clone())
            .flatten();

        // When viewing a specific meeting/transcript inline, render the dedicated player +
        // timestamped transcript viewer with prominent Summarize & Re-transcribe actions.
        if let Some(detail) = selected_detail {
            body = body.child(self.render_desk_meeting_detail(
                &detail,
                active_model.is_some(),
                busy_msg.is_some(),
                p,
                cx,
            ));

            let open_md_path = detail.path.clone();
            let detail_header = h_flex()
                .w_full()
                .px_3()
                .py_2()
                .justify_between()
                .items_center()
                .gap_2()
                .border_b_1()
                .border_color(p.line)
                .child(
                    h_flex()
                        .id("desk-back-to-meetings")
                        .cursor_pointer()
                        .px_1p5()
                        .py(px(3.0))
                        .gap_1()
                        .items_center()
                        .rounded(crate::design::radius::SM)
                        .hover(move |d| d.bg(p.hover))
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(p.text)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.close_desk_meeting(cx);
                        }))
                        .child(
                            Icon::new(IconName::ArrowLeft)
                                .size(px(12.5))
                                .text_color(p.muted),
                        )
                        .child("All meetings"),
                )
                .child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(
                            Button::new("desk-detail-open-external")
                                .ghost()
                                .xsmall()
                                .label("Open .md")
                                .on_click(move |_, _, _| {
                                    let _ = superviser_backend::files::open_local_markdown_file(
                                        &open_md_path,
                                    );
                                }),
                        )
                        .child(
                            Button::new("desk-drawer-close-detail")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .tooltip("Close details")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.pause_desk_audio();
                                    this.show_desk_drawer = false;
                                    this.focus_composer(window, cx);
                                    cx.notify();
                                })),
                        ),
                );
            return self.wrap_desk_drawer_shell(drawer_w, detail_header, Vec::new(), body, p, cx);
        }

        // Desk tab bar (Meetings | Docs | Slides) — users can switch to Docs & Slides mid-call!
        let active_tab = self.desk_tab;
        let render_desk_tab_btn = |tab: DeskDrawerTab, label: String, id: &'static str, cx: &mut Context<Self>| {
            let selected = active_tab == tab;
            div()
                .id(id)
                .flex_1()
                .cursor_pointer()
                .px_2()
                .py(px(5.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(crate::design::radius::SM)
                .bg(if selected { p.selected } else { p.bg.opacity(0.0) })
                .border_1()
                .border_color(if selected {
                    p.accent.opacity(0.45)
                } else {
                    p.line.opacity(0.0)
                })
                .hover(move |d| d.bg(if selected { p.selected } else { p.hover }))
                .text_xs()
                .font_weight(if selected {
                    gpui_kit::FontWeight::SEMIBOLD
                } else {
                    gpui_kit::FontWeight::MEDIUM
                })
                .text_color(if selected { p.accent } else { p.muted })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.desk_tab = tab;
                    this.desk_notice = None;
                    cx.notify();
                    this.refresh_desk_files(cx);
                }))
                .child(label)
        };
        let tab_bar = h_flex()
            .w_full()
            .px_2p5()
            .py_1p5()
            .gap_1()
            .border_b_1()
            .border_color(p.line)
            .bg(p.surface_subtle.opacity(0.6))
            .child(render_desk_tab_btn(
                DeskDrawerTab::Meetings,
                if self.desk_meetings.is_empty() {
                    "Meetings".to_string()
                } else {
                    format!("Meetings ({})", self.desk_meetings.len())
                },
                "desk-tab-meetings",
                cx,
            ))
            .child(render_desk_tab_btn(
                DeskDrawerTab::Documents,
                if self.desk_documents.is_empty() {
                    "Docs".to_string()
                } else {
                    format!("Docs ({})", self.desk_documents.len())
                },
                "desk-tab-docs",
                cx,
            ))
            .child(render_desk_tab_btn(
                DeskDrawerTab::Slides,
                if self.desk_presentations.is_empty() {
                    "Slides".to_string()
                } else {
                    format!("Slides ({})", self.desk_presentations.len())
                },
                "desk-tab-slides",
                cx,
            ));

        // Compact persistent live-recording strip shown when browsing Docs or Slides mid-call.
        let mut sub_bars: Vec<Div> = vec![tab_bar];
        if is_recording
            && active_tab != DeskDrawerTab::Meetings
            && let Some(live) = active_meeting.as_ref()
        {
            let elapsed_str = format_timestamp(live.elapsed_secs as f32);
            sub_bars.push(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .bg(if is_paused {
                        p.warn.opacity(0.12)
                    } else {
                        p.bad.opacity(0.12)
                    })
                    .border_b_1()
                    .border_color(if is_paused {
                        p.warn.opacity(0.35)
                    } else {
                        p.bad.opacity(0.35)
                    })
                    .child(
                        h_flex()
                            .id("desk-live-banner-return")
                            .flex_1()
                            .min_w_0()
                            .cursor_pointer()
                            .gap_1p5()
                            .items_center()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.desk_tab = DeskDrawerTab::Meetings;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .size(px(7.0))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(if is_paused { p.warn } else { p.bad }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(if is_paused { p.warn } else { p.bad })
                                    .truncate()
                                    .child(if is_paused {
                                        format!("Paused {elapsed_str}")
                                    } else {
                                        format!("Recording {elapsed_str}")
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_shrink_0()
                            .child(
                                Button::new("desk-live-banner-pause")
                                    .xsmall()
                                    .ghost()
                                    .label(if is_paused { "Resume" } else { "Pause" })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_meeting_pause(cx);
                                    })),
                            )
                            .child(
                                Button::new("desk-live-banner-stop")
                                    .xsmall()
                                    .danger()
                                    .label("Stop")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.stop_meeting_recording(window, cx);
                                    })),
                            ),
                    ),
            );
        }

        // Compact Desk filter bar (hidden while inspecting a single document, which has its own search).
        if !(active_tab == DeskDrawerTab::Documents && self.desk_inspected_doc.is_some()) {
            sub_bars.push(
                h_flex()
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .gap_1p5()
                    .items_center()
                    .border_b_1()
                    .border_color(p.line.opacity(0.75))
                    .bg(p.panel)
                    .child(
                        Icon::new(IconName::Search)
                            .size(px(12.0))
                            .flex_shrink_0()
                            .text_color(p.muted),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.desk_filter_input).small()),
                    )
                    .when(!filter_query.is_empty(), |row| {
                        row.child(
                            Button::new("desk-filter-clear")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .tooltip("Clear filter")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.desk_filter_input
                                        .update(cx, |s, cx| s.set_value("", window, cx));
                                    cx.notify();
                                })),
                        )
                    }),
            );
        }

        if active_tab == DeskDrawerTab::Documents {
            body = body.child(self.render_desk_documents_tab(&filter_query, p, cx));
            return self.wrap_desk_drawer_shell(
                drawer_w,
                self.render_desk_drawer_header(p, cx),
                sub_bars,
                body,
                p,
                cx,
            );
        }

        if active_tab == DeskDrawerTab::Slides {
            body = body.child(self.render_desk_slides_tab(&filter_query, p, cx));
            return self.wrap_desk_drawer_shell(
                drawer_w,
                self.render_desk_drawer_header(p, cx),
                sub_bars,
                body,
                p,
                cx,
            );
        }

        // 2. Active speech model + in-drawer language switcher strip
        let current_lang = settings.language.clone();
        let ent_lang = cx.entity();
        let lang_dropdown = Popover::new("desk-lang-dropdown")
            .anchor(Anchor::BottomRight)
            .arrow(false)
            .trigger(DeskCompactDropdownTrigger {
                id: "desk-lang-dropdown-trigger".into(),
                icon: IconName::Globe,
                label: language_label(&current_lang).into(),
                bg: p.bg,
                hover_bg: p.hover,
                border: p.line,
                text: p.text,
                muted: p.muted,
                selected: false,
            })
            .content(move |_, _, cx| {
                let pop_state = cx.entity().downgrade();
                let ent = ent_lang.clone();
                let cur = current_lang.clone();
                v_flex()
                    .w(px(195.0))
                    .max_h(px(260.0))
                    .overflow_y_scrollbar()
                    .gap_0p5()
                    .children(LANGUAGES.iter().enumerate().map(|(i, opt)| {
                        let is_sel = cur.eq_ignore_ascii_case(opt.code);
                        let code = opt.code.to_string();
                        let ent_pick = ent.clone();
                        let pop_pick = pop_state.clone();
                        h_flex()
                            .id(("desk-lang-opt", i))
                            .w_full()
                            .cursor_pointer()
                            .px_2p5()
                            .py_1()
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
                                    let _ = this.backend.app.speech.update_settings(|s| {
                                        s.language = code.clone();
                                    });
                                    cx.notify();
                                });
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.text)
                                    .truncate()
                                    .child(opt.label),
                            )
                            .when(is_sel, |r| {
                                r.child(
                                    Icon::new(IconName::Check)
                                        .size(px(11.5))
                                        .flex_shrink_0()
                                        .text_color(p.accent),
                                )
                            })
                    }))
            });

        // 2. Unified Live Meeting Recorder card (merged speech language, model icon & icon-only source picker)
        let active_source = settings.capture_source;
        let ent_src = cx.entity();
        let source_dropdown = Popover::new("desk-record-source-dropdown")
            .anchor(Anchor::BottomLeft)
            .arrow(false)
            .trigger(DeskSourceDropdownTrigger {
                source: active_source,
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
                    (CaptureSource::MicOnly, "Mic only", "System default mic"),
                    (
                        CaptureSource::MicAndSystem,
                        "Mic + System",
                        "Your mic + system audio",
                    ),
                    (
                        CaptureSource::SystemOnly,
                        "System only",
                        "System audio playback only",
                    ),
                ];
                v_flex()
                    .w(px(232.0))
                    .gap_0p5()
                    .children(sources.into_iter().enumerate().map(|(i, (src, label, hint))| {
                        let is_sel = active_source == src;
                        let disabled = src.includes_system() && !sys_ok;
                        let ent_pick = ent.clone();
                        let pop_pick = pop_state.clone();
                        let has_mic = !matches!(src, CaptureSource::SystemOnly);
                        let has_sys = src.includes_system();
                        h_flex()
                            .id(("desk-src-opt", i))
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
                            .when(!disabled, |d| {
                                d.on_click(move |_, window, cx| {
                                    if let Some(pop) = pop_pick.upgrade() {
                                        pop.update(cx, |s, cx| s.dismiss(window, cx));
                                    }
                                    ent_pick.update(cx, |this, cx| {
                                        let _ = this.backend.app.speech.update_settings(|s| {
                                            s.capture_source = src;
                                        });
                                        cx.notify();
                                    });
                                })
                            })
                            .child(
                                h_flex()
                                    .gap_0p5()
                                    .items_center()
                                    .flex_shrink_0()
                                    .when(has_mic, |r| {
                                        r.child(
                                            Icon::new(IconName::Mic)
                                                .size(px(12.5))
                                                .text_color(if disabled { p.muted } else { p.text }),
                                        )
                                    })
                                    .when(has_sys, |r| {
                                        r.child(
                                            Icon::new(IconName::Volume2)
                                                .size(px(12.5))
                                                .text_color(if disabled { p.muted } else { p.text }),
                                        )
                                    }),
                            )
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

        let speech_models_tip = match &active_model {
            Some(m) => format!("Speech model: {} — manage speech models", m.name),
            None => "No speech model installed — open Speech models".to_string(),
        };

        let mut recorder_card = v_flex()
            .p_3()
            .gap_2p5()
            .rounded(crate::design::radius::MD)
            .bg(p.surface_subtle)
            .border_1()
            .border_color(if is_recording {
                p.bad.opacity(0.55)
            } else {
                p.line
            })
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1p5()
                            .items_center()
                            .child(
                                div()
                                    .size(px(8.0))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(if is_recording {
                                        if is_paused { p.warn } else { p.bad }
                                    } else {
                                        p.muted.opacity(0.45)
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .truncate()
                                    .child(if is_recording {
                                        if is_paused {
                                            "Recording paused"
                                        } else {
                                            "Live meeting recording"
                                        }
                                    } else {
                                        "Record meeting"
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .flex_shrink_0()
                            .when_some(active_meeting.as_ref().filter(|m| m.recording), |row, m| {
                                row.child(
                                    div()
                                        .text_xs()
                                        .font_family(crate::design::font::MONO)
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(if is_paused { p.warn } else { p.bad })
                                        .child(format_timestamp(m.elapsed_secs as f32)),
                                )
                            })
                            .when(!is_recording, |row| row.child(lang_dropdown))
                            .child(
                                Button::new("desk-open-speech-settings")
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::Cpu)
                                    .tooltip(speech_models_tip)
                                    .on_click(|_, _, cx| {
                                        open_settings(Some(SettingsTab::Speech), cx);
                                    }),
                            ),
                    ),
            );

        if active_model.is_none() {
            recorder_card = recorder_card.child(
                h_flex()
                    .px_2()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded(crate::design::radius::SM)
                    .bg(p.warn.opacity(0.10))
                    .border_1()
                    .border_color(p.warn.opacity(0.30))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.0))
                            .text_color(p.text)
                            .child("Install a speech model to record meetings."),
                    )
                    .child(
                        Button::new("desk-install-speech-model")
                            .xsmall()
                            .label("Models")
                            .on_click(|_, _, cx| {
                                open_settings(Some(SettingsTab::Speech), cx);
                            }),
                    ),
            );
        }

        // Keep meeting title editable before AND during recording (live edits sync to markdown).
        recorder_card = recorder_card.child(Input::new(&self.desk_meeting_title_input));

        recorder_card = recorder_card.child(
            h_flex()
                .gap_2()
                .items_center()
                .flex_wrap()
                .child(
                    Button::new("desk-record-toggle")
                        .small()
                        .when(is_recording, |b| b.danger())
                        .when(!is_recording, |b| b.primary().icon(IconName::CircleDot))
                        .disabled(active_model.is_none() || self.desk_busy.is_some())
                        .label(if is_recording {
                            "Stop & view transcript"
                        } else {
                            "Record"
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_meeting_recording(window, cx);
                        })),
                )
                .when(!is_recording, |row| row.child(source_dropdown))
                .when(is_recording, |row| {
                    row.child(
                        Button::new("desk-pause-live")
                            .small()
                            .icon(if is_paused {
                                IconName::Play
                            } else {
                                IconName::Pause
                            })
                            .label(if is_paused { "Resume" } else { "Pause" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_meeting_pause(cx);
                            })),
                    )
                    .child(
                        Button::new("desk-summarize-live")
                            .small()
                            .ghost()
                            .label("Summarize so far")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.trigger_meeting_summary(None, window, cx);
                            })),
                    )
                }),
        );

        // Audio level meters + warning + live transcript + scratchpad while recording
        if let Some(live) = active_meeting.as_ref() {
            if let Some(warn) = &live.warning {
                recorder_card = recorder_card.child(
                    div()
                        .text_xs()
                        .text_color(p.warn)
                        .child(warn.clone()),
                );
            }

            if live.recording {
                let mic_w = (live.mic_level * 100.0).clamp(2.0, 100.0);
                let sys_w = (live.system_level * 100.0).clamp(2.0, 100.0);
                recorder_card = recorder_card.child(
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(div().w(px(46.0)).text_xs().text_color(p.muted).child("You"))
                                .child(
                                    div()
                                        .flex_1()
                                        .h(px(5.0))
                                        .rounded_full()
                                        .bg(p.line)
                                        .child(
                                            div()
                                                .h_full()
                                                .w(gpui_kit::relative(mic_w / 100.0))
                                                .rounded_full()
                                                .bg(p.good),
                                        ),
                                ),
                        )
                        .when(live.source.includes_system(), |col| {
                            col.child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .w(px(46.0))
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("System"),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .h(px(5.0))
                                            .rounded_full()
                                            .bg(p.line)
                                            .child(
                                                div()
                                                    .h_full()
                                                    .w(gpui_kit::relative(sys_w / 100.0))
                                                    .rounded_full()
                                                    .bg(rgb(if cx.theme().mode == ThemeMode::Dark {
                                                        0x60a5fa
                                                    } else {
                                                        0x2563eb
                                                    })),
                                            ),
                                    ),
                            )
                        }),
                );
            }
        }

        body = body.child(recorder_card);

        // Separate, spacious Meeting Notes & Terms card + Live Transcript card while recording
        // so user notes never feel cramped or mixed into the transcription stream.
        if let Some(live) = active_meeting.as_ref() {
            let notes_card = v_flex()
                .p_3()
                .gap_2()
                .rounded(crate::design::radius::MD)
                .bg(p.surface_subtle)
                .border_1()
                .border_color(p.line)
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("Meeting notes & terms"),
                        )
                        .child(
                            div()
                                .px_1p5()
                                .py(px(1.5))
                                .rounded_full()
                                .bg(p.accent.opacity(0.12))
                                .text_size(px(10.0))
                                .text_color(p.accent)
                                .child("Guides spelling & summary"),
                        ),
                )
                .child(
                    div().text_size(px(11.0)).text_color(p.muted).child(
                        "Names, acronyms, and notes written here are fed live into the speech & summary models to self-correct spelling.",
                    ),
                )
                .child(crate::ui::textarea_with_wrapped_placeholder(
                    "desk-meeting-notes-placeholder",
                    &self.desk_meeting_notes_input,
                    "Jot down attendee names, acronyms, technical terms, or highlights — guides speech spelling and summaries…",
                    p,
                    cx,
                ));
            body = body.child(notes_card);

            let mut seg_list = v_flex()
                .p_2p5()
                .gap_1p5()
                .max_h(px(240.0))
                .overflow_y_scrollbar()
                .rounded(crate::design::radius::SM)
                .bg(p.bg)
                .border_1()
                .border_color(p.line);
            if live.segments.is_empty() {
                seg_list = seg_list.child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .child(if is_paused {
                            "Recording is paused — click Resume to continue transcribing."
                        } else {
                            "Listening… speech segments appear here as you speak."
                        }),
                );
            } else {
                const LIVE_FEED_LIMIT: usize = 100;
                if live.segments.len() > LIVE_FEED_LIMIT {
                    seg_list = seg_list.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(p.muted)
                            .child(format!(
                                "Showing latest {LIVE_FEED_LIMIT} of {} segments (full transcript is saved live to disk).",
                                live.segments.len()
                            )),
                    );
                }
                let is_dark = cx.theme().mode == ThemeMode::Dark;
                for seg in live.segments.iter().rev().take(LIVE_FEED_LIMIT).rev() {
                    let spk_label = seg.display_speaker();
                    let badge_color = speaker_badge_color(spk_label, is_dark, &p);
                    seg_list = seg_list.child(
                        v_flex()
                            .gap_0p5()
                            .pb_1()
                            .border_b_1()
                            .border_color(p.line.opacity(0.45))
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        div()
                                            .px_1()
                                            .py(px(0.5))
                                            .rounded(px(4.0))
                                            .bg(badge_color.opacity(0.14))
                                            .text_size(px(10.0))
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(badge_color)
                                            .child(spk_label.to_string()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .font_family(crate::design::font::MONO)
                                            .text_color(p.muted)
                                            .child(seg.timestamp_label()),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text)
                                    .child(seg.text.clone()),
                            ),
                    );
                }
            }
            let live_transcript_card = v_flex()
                .p_3()
                .gap_2()
                .rounded(crate::design::radius::MD)
                .bg(p.surface_subtle)
                .border_1()
                .border_color(p.line)
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child("Live transcript"),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(p.muted)
                                .child(format!("{} segments", live.segments.len())),
                        ),
                )
                .child(seg_list);
            body = body.child(live_transcript_card);
        }

        // 4. Connected Meetings & Transcripts list (`meetings/*.md` + paired `.wav`/audio)
        let mut meetings_card = v_flex()
            .p_3()
            .gap_2()
            .rounded(crate::design::radius::MD)
            .bg(p.surface_subtle)
            .border_1()
            .border_color(p.line)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child(format!("Meetings & transcripts ({})", self.desk_meetings.len())),
                    )
                    .child(
                        Button::new("desk-refresh-meetings")
                            .xsmall()
                            .ghost()
                            .label("Refresh")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_desk_files(cx);
                            })),
                    ),
            );

        if !filter_query.is_empty() {
            let proj_name = self
                .active_project()
                .map(|pr| pr.name.clone())
                .unwrap_or_else(|| "project".to_string());
            let total_matches: usize = self
                .desk_meeting_search_hits
                .iter()
                .map(|h| h.total_matches)
                .sum();
            let raw_query = self.desk_filter_input.read(cx).value().trim().to_string();
            let is_dark = cx.theme().mode == ThemeMode::Dark;

            meetings_card = meetings_card.child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded(crate::design::radius::SM)
                    .bg(p.bg)
                    .border_1()
                    .border_color(p.line.opacity(0.75))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(10.5))
                            .text_color(p.muted)
                            .truncate()
                            .child(format!("Locked to {proj_name}/meetings/")),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(10.5))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(if self.desk_meeting_searching {
                                p.muted
                            } else {
                                p.accent
                            })
                            .child(if self.desk_meeting_searching {
                                "Searching…".to_string()
                            } else {
                                format!(
                                    "{} hit{}",
                                    total_matches,
                                    if total_matches == 1 { "" } else { "s" }
                                )
                            }),
                    ),
            );

            if self.desk_meeting_search_hits.is_empty() && !self.desk_meeting_searching {
                meetings_card = meetings_card.child(
                    div().text_xs().text_color(p.muted).child(format!(
                        "No meetings in {proj_name}/meetings/ match \"{raw_query}\"."
                    )),
                );
            } else {
                let mut hit_list = v_flex().gap_1p5();
                for (hidx, hit) in self.desk_meeting_search_hits.iter().enumerate() {
                    let open_path = hit.path.clone();
                    let open_query = raw_query.clone();
                    let has_audio = hit.audio_path.is_some();
                    let mut meta_parts: Vec<String> = Vec::new();
                    if let Some(dur) = &hit.duration_label {
                        meta_parts.push(dur.clone());
                    }
                    meta_parts.push(hit.filename.clone());
                    let meta_line = meta_parts.join("  ·  ");

                    let mut snippets_col = v_flex().gap_1().pt_0p5();
                    for (sidx, snip) in hit.snippets.iter().take(3).enumerate() {
                        let snip_path = hit.path.clone();
                        let snip_query = raw_query.clone();
                        let snip_seek = if has_audio { snip.start_secs } else { None };
                        let spk_color = snip
                            .speaker
                            .as_deref()
                            .map(|s| speaker_badge_color(s, is_dark, &p));
                        snippets_col = snippets_col.child(
                            h_flex()
                                .id(("desk-search-snip", hidx * 16 + sidx))
                                .cursor_pointer()
                                .px_1p5()
                                .py_1()
                                .gap_1p5()
                                .items_start()
                                .rounded(px(4.0))
                                .bg(p.surface_subtle)
                                .hover(move |d| d.bg(p.hover))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.open_desk_meeting_with_search(
                                        snip_path.clone(),
                                        Some(snip_query.clone()),
                                        snip_seek,
                                        window,
                                        cx,
                                    );
                                }))
                                .when_some(snip.timestamp_label.clone(), |row, ts| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(px(10.0))
                                            .font_family(crate::design::font::MONO)
                                            .text_color(if has_audio { p.accent } else { p.muted })
                                            .child(ts),
                                    )
                                })
                                .when_some(
                                    snip.speaker.clone().zip(spk_color),
                                    |row, (spk, col)| {
                                        row.child(
                                            div()
                                                .flex_shrink_0()
                                                .px_1()
                                                .rounded(px(3.0))
                                                .bg(col.opacity(0.14))
                                                .text_size(px(10.0))
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(col)
                                                .child(spk),
                                        )
                                    },
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(11.0))
                                        .text_color(p.text)
                                        .truncate()
                                        .child(snip.line.clone()),
                                ),
                        );
                    }

                    hit_list = hit_list.child(
                        v_flex()
                            .id(("desk-meeting-hit", hidx))
                            .cursor_pointer()
                            .p_2p5()
                            .gap_1()
                            .rounded(crate::design::radius::SM)
                            .bg(p.bg)
                            .border_1()
                            .border_color(p.line)
                            .hover(move |d| d.bg(p.hover))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_desk_meeting_with_search(
                                    open_path.clone(),
                                    Some(open_query.clone()),
                                    None,
                                    window,
                                    cx,
                                );
                            }))
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        Icon::new(if has_audio {
                                            IconName::FilePlay
                                        } else {
                                            IconName::FileText
                                        })
                                        .size(px(13.0))
                                        .flex_shrink_0()
                                        .text_color(if has_audio { p.accent } else { p.muted }),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .truncate()
                                            .child(hit.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .px_1p5()
                                            .py(px(1.0))
                                            .rounded_full()
                                            .bg(p.accent.opacity(0.14))
                                            .text_size(px(10.0))
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(p.accent)
                                            .child(format!(
                                                "{} match{}",
                                                hit.total_matches,
                                                if hit.total_matches == 1 { "" } else { "es" }
                                            )),
                                    ),
                            )
                            .when(!meta_line.is_empty(), |col| {
                                col.child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(meta_line),
                                )
                            })
                            .when(!hit.snippets.is_empty(), |col| col.child(snippets_col)),
                    );
                }
                meetings_card = meetings_card.child(hit_list);
            }
        } else if self.desk_meetings.is_empty() {
            meetings_card = meetings_card.child(
                div().text_xs().text_color(p.muted).child(
                    "No recordings or transcripts yet. Record a meeting above or transcribe an audio file below.",
                ),
            );
        } else {
            let filtered_meetings: Vec<&superviser_backend::MeetingFileSummary> =
                self.desk_meetings.iter().collect();
            let mut list = v_flex().gap_1p5();
            let meeting_limit = if self.desk_show_all_meetings {
                filtered_meetings.len()
            } else {
                20
            };
            for (idx, m) in filtered_meetings.iter().take(meeting_limit).enumerate() {
                let fname = m.filename.clone();
                let open_inline_path = m.path.clone();
                let delete_path_arm = m.path.clone();
                let delete_path_confirm = m.path.clone();
                let is_confirming_del =
                    self.desk_confirm_delete_meeting.as_ref() == Some(&m.path);
                let has_audio = m.audio_path.is_some();
                let deletes_in_meetings_audio = m
                    .audio_path
                    .as_ref()
                    .is_some_and(|ap| ap.parent() == m.path.parent());
                let mut meta_parts: Vec<String> = Vec::new();
                if let Some(dur) = &m.duration_label {
                    meta_parts.push(dur.clone());
                }
                if let Some(model) = &m.model_name {
                    meta_parts.push(model.clone());
                }
                let meta_line = meta_parts.join("  ·  ");

                list = list.child(
                    v_flex()
                        .id(("desk-meeting-row", idx))
                        .cursor_pointer()
                        .p_2p5()
                        .gap_1()
                        .rounded(crate::design::radius::SM)
                        .bg(p.bg)
                        .border_1()
                        .border_color(if is_confirming_del {
                            p.bad.opacity(0.55)
                        } else {
                            p.line
                        })
                        .hover(move |d| d.bg(p.hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_desk_meeting(open_inline_path.clone(), window, cx);
                        }))
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    Icon::new(if has_audio {
                                        IconName::FilePlay
                                    } else {
                                        IconName::FileText
                                    })
                                    .size(px(13.0))
                                    .flex_shrink_0()
                                    .text_color(if has_audio { p.accent } else { p.muted }),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .truncate()
                                        .child(m.title.clone()),
                                ),
                        )
                        .when(!meta_line.is_empty(), |col| {
                            col.child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(meta_line),
                            )
                        })
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .justify_between()
                                .flex_wrap()
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .when(has_audio, |row| {
                                            row.child(
                                                h_flex()
                                                    .px_1p5()
                                                    .py(px(1.5))
                                                    .gap_1()
                                                    .items_center()
                                                    .rounded_full()
                                                    .bg(p.accent.opacity(0.12))
                                                    .text_size(px(10.0))
                                                    .text_color(p.accent)
                                                    .child(
                                                        Icon::new(IconName::Volume2)
                                                            .size(px(10.0))
                                                            .text_color(p.accent),
                                                    )
                                                    .child("Audio"),
                                            )
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .flex_shrink_0()
                                        .child(
                                            div()
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation();
                                                })
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "desk-sum-{idx}"
                                                    )))
                                                    .xsmall()
                                                    .label("Summarize")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            cx.stop_propagation();
                                                            this.trigger_meeting_summary(
                                                                Some(fname.clone()),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                    cx.stop_propagation();
                                                })
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "desk-del-arm-{idx}"
                                                    )))
                                                    .ghost()
                                                    .xsmall()
                                                    .icon(IconName::Trash)
                                                    .tooltip(if deletes_in_meetings_audio {
                                                        "Delete transcript and recording"
                                                    } else {
                                                        "Delete transcript"
                                                    })
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            if this
                                                                .desk_confirm_delete_meeting
                                                                .as_ref()
                                                                == Some(&delete_path_arm)
                                                            {
                                                                this.desk_confirm_delete_meeting =
                                                                    None;
                                                            } else {
                                                                this.desk_confirm_delete_meeting =
                                                                    Some(delete_path_arm.clone());
                                                            }
                                                            cx.notify();
                                                        },
                                                    )),
                                                ),
                                        ),
                                ),
                        )
                        .when(!m.preview.is_empty(), |col| {
                            col.child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(m.preview.clone()),
                            )
                        })
                        .when(is_confirming_del, |col| {
                            col.child(
                                h_flex()
                                    .mt_1()
                                    .px_2()
                                    .py_1()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .rounded(crate::design::radius::SM)
                                    .bg(p.bad.opacity(0.10))
                                    .border_1()
                                    .border_color(p.bad.opacity(0.35))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(11.0))
                                            .text_color(p.bad)
                                            .child(if deletes_in_meetings_audio {
                                                "Delete transcript & recording?"
                                            } else {
                                                "Delete transcript?"
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .flex_shrink_0()
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "desk-del-confirm-{idx}"
                                                )))
                                                .xsmall()
                                                .danger()
                                                .label("Delete")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.delete_desk_meeting(
                                                        delete_path_confirm.clone(),
                                                        cx,
                                                    );
                                                })),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "desk-del-cancel-{idx}"
                                                )))
                                                .xsmall()
                                                .ghost()
                                                .label("Cancel")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.desk_confirm_delete_meeting = None;
                                                    cx.notify();
                                                })),
                                            ),
                                    ),
                            )
                        }),
                );
            }
            meetings_card = meetings_card.child(list);
            if filtered_meetings.len() > meeting_limit {
                let remaining = filtered_meetings.len() - meeting_limit;
                meetings_card = meetings_card.child(
                    Button::new("desk-meetings-show-all")
                        .xsmall()
                        .ghost()
                        .label(format!("Show {remaining} more meetings"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.desk_show_all_meetings = true;
                            cx.notify();
                        })),
                );
            }
        }
        body = body.child(meetings_card);

        // 5. Transcribe External Audio File section (excludes in-app recordings in `meetings/`)
        let mut audio_card = v_flex()
            .p_3()
            .gap_2()
            .rounded(crate::design::radius::MD)
            .bg(p.surface_subtle)
            .border_1()
            .border_color(p.line)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child("Transcribe audio file"),
                    )
                    .child(
                        Button::new("desk-pick-audio-btn")
                            .xsmall()
                            .disabled(active_model.is_none() || busy_msg.is_some())
                            .label("Choose file…")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.choose_and_transcribe_audio(window, cx);
                            })),
                    ),
            );

        let filtered_audio: Vec<&superviser_backend::ProjectAudioFile> = self
            .desk_audio_files
            .iter()
            .filter(|af| {
                filter_query.is_empty() || af.rel_path.to_ascii_lowercase().contains(&filter_query)
            })
            .collect();
        if filtered_audio.is_empty() {
            audio_card = audio_card.child(
                div().text_xs().text_color(p.muted).child(if self.desk_audio_files.is_empty() {
                    "Import any .mp3, .m4a, .wav, .flac, .ogg, .mp4, or .mov file to transcribe locally."
                } else {
                    "No project audio files match the current filter."
                }),
            );
        } else {
            let mut list = v_flex().gap_1();
            let audio_limit = if self.desk_show_all_audio || !filter_query.is_empty() {
                filtered_audio.len()
            } else {
                8
            };
            for (idx, af) in filtered_audio.iter().take(audio_limit).enumerate() {
                let path = af.path.clone();
                let rel = af.rel_path.clone();
                list = list.child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded(crate::design::radius::SM)
                        .bg(p.bg)
                        .border_1()
                        .border_color(p.line)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(p.text)
                                .truncate()
                                .child(rel),
                        )
                        .child(
                            Button::new(SharedString::from(format!("desk-tr-file-{idx}")))
                                .xsmall()
                                .disabled(active_model.is_none() || busy_msg.is_some())
                                .label("Transcribe")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.transcribe_audio_path(path.clone(), window, cx);
                                })),
                        ),
                );
            }
            audio_card = audio_card.child(list);
            if filtered_audio.len() > audio_limit {
                let remaining = filtered_audio.len() - audio_limit;
                audio_card = audio_card.child(
                    Button::new("desk-audio-show-all")
                        .xsmall()
                        .ghost()
                        .label(format!("Show {remaining} more audio files"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.desk_show_all_audio = true;
                            cx.notify();
                        })),
                );
            }
        }
        body = body.child(audio_card);

        self.wrap_desk_drawer_shell(
            drawer_w,
            self.render_desk_drawer_header(p, cx),
            sub_bars,
            body,
            p,
            cx,
        )
    }

    fn render_desk_drawer_header(&self, p: crate::theme::Palette, cx: &mut Context<Self>) -> Div {
        h_flex()
            .w_full()
            .px_3p5()
            .py_2p5()
            .justify_between()
            .items_center()
            .border_b_1()
            .border_color(p.line)
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(p.text)
                    .child("Desk  ·  Meetings, Docs & Slides"),
            )
            .child(
                Button::new("desk-drawer-close")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .tooltip("Close Desk (⌘⇧J)")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.pause_desk_audio();
                        this.show_desk_drawer = false;
                        this.focus_composer(window, cx);
                        cx.notify();
                    })),
            )
    }

    /// Documents tab inside the Desk drawer: lists readable PDF, DOCX, PPTX, Excel/ODS, and CSV
    /// files in the workspace with inline outline/search inspector, one-click Import, page-cited
    /// Summarize, Make Slides, and Open actions.
    fn render_desk_documents_tab(
        &self,
        filter_query: &str,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        // Inline zero-token Document Outline & Search Inspector when a document is selected.
        if let Some(inspected) = self.desk_inspected_doc.as_ref() {
            let rel_sum = inspected.rel_path.clone();
            let rel_slides = inspected.rel_path.clone();
            let open_path = inspected.path.clone();
            let preview_target = superviser_docs::is_previewable_document(&inspected.path)
                .then(|| (inspected.path.clone(), inspected.rel_path.clone()));
            let doc_query = self
                .desk_doc_search_input
                .read(cx)
                .value()
                .trim()
                .to_string();

            let mut panel = v_flex()
                .p_3()
                .gap_2p5()
                .rounded(crate::design::radius::MD)
                .bg(p.surface_subtle)
                .border_1()
                .border_color(p.line)
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .child(
                            h_flex()
                                .id("desk-doc-back")
                                .cursor_pointer()
                                .px_1p5()
                                .py(px(2.0))
                                .gap_1()
                                .items_center()
                                .rounded(crate::design::radius::SM)
                                .hover(move |d| d.bg(p.hover))
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(p.text)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.desk_inspected_doc = None;
                                    cx.notify();
                                }))
                                .child(
                                    Icon::new(IconName::ArrowLeft)
                                        .size(px(12.0))
                                        .text_color(p.muted),
                                )
                                .child("All documents"),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .when_some(preview_target, |row, (path, rel)| {
                                    row.child(
                                        Button::new("desk-doc-insp-preview")
                                            .xsmall()
                                            .ghost()
                                            .icon(IconName::Eye)
                                            .label("Preview")
                                            .tooltip("Show the rendered document")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.open_document_preview(
                                                    path.clone(),
                                                    rel.clone(),
                                                    cx,
                                                );
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("desk-doc-insp-open")
                                        .xsmall()
                                        .ghost()
                                        .label("Open ↗")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Err(err) = presenter::open_path_in_os(&open_path) {
                                                this.desk_error = Some(err);
                                                cx.notify();
                                            }
                                        })),
                                ),
                        ),
                )
                .child(
                    v_flex()
                        .gap_0p5()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .truncate()
                                .child(inspected.summary.title.clone().unwrap_or_else(|| {
                                    inspected.summary.filename.clone()
                                })),
                        )
                        .child(div().text_xs().text_color(p.muted).child(format!(
                            "{}  ·  {} {}  ·  {}",
                            inspected.summary.kind.label(),
                            inspected.summary.unit_count,
                            inspected.summary.unit_kind.plural(),
                            inspected.rel_path,
                        ))),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .flex_wrap()
                        .child(
                            Button::new("desk-doc-insp-sum")
                                .xsmall()
                                .primary()
                                .icon(IconName::Sparkles)
                                .label("Summarize")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.trigger_document_summary(rel_sum.clone(), window, cx);
                                })),
                        )
                        .child(
                            Button::new("desk-doc-insp-slides")
                                .xsmall()
                                .icon(IconName::Presentation)
                                .label("Make slides")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.trigger_make_presentation_from_doc(
                                        rel_slides.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        ),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&self.desk_doc_search_input).small()),
                        )
                        .when(!doc_query.is_empty(), |row| {
                            row.child(
                                Button::new("desk-doc-search-clear")
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::Close)
                                    .tooltip("Clear search")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.desk_doc_search_input
                                            .update(cx, |s, cx| s.set_value("", window, cx));
                                        this.search_inspected_desk_document(cx);
                                    })),
                            )
                        }),
                );

            if !doc_query.is_empty() {
                if inspected.searching {
                    panel = panel.child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Searching document…"),
                    );
                } else if inspected.hits.is_empty() {
                    panel = panel.child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(format!("No matches for \"{doc_query}\".")),
                    );
                } else {
                    let mut hit_list = v_flex().gap_1p5();
                    for (hi, hit) in inspected.hits.iter().enumerate() {
                        let rel_ask = inspected.rel_path.clone();
                        let rel_quote = inspected.rel_path.clone();
                        let cite_lbl = hit.short_cite.clone();
                        let cite_quote = hit.short_cite.clone();
                        let snippet_quote = hit.snippet.clone();
                        let open_doc = inspected.path.clone();
                        let open_page = (inspected.summary.kind == DocumentKind::Pdf)
                            .then_some(hit.index);
                        hit_list = hit_list.child(
                            v_flex()
                                .p_2()
                                .gap_1()
                                .rounded(crate::design::radius::SM)
                                .bg(p.bg)
                                .border_1()
                                .border_color(p.line)
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.accent)
                                                .child(format!(
                                                    "{} ({} match{})",
                                                    hit.label,
                                                    hit.match_count,
                                                    if hit.match_count == 1 { "" } else { "es" }
                                                )),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_1()
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "desk-doc-hit-quote-{hi}"
                                                    )))
                                                    .xsmall()
                                                    .ghost()
                                                    .label("Quote")
                                                    .tooltip("Quote this exact excerpt into the composer")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            let clean = snippet_quote
                                                                .replace('\n', " ")
                                                                .trim()
                                                                .to_string();
                                                            this.insert_composer_text_non_destructive(
                                                                format!(
                                                                    "> \"{clean}\" (`{rel_quote}`, {cite_quote})\n\n"
                                                                ),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "desk-doc-hit-ask-{hi}"
                                                    )))
                                                    .xsmall()
                                                    .ghost()
                                                    .label("Ask")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.insert_composer_text_non_destructive(
                                                                format!(
                                                                    "Regarding `{rel_ask}` ({cite_lbl}): "
                                                                ),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                                )
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "desk-doc-hit-open-{hi}"
                                                    )))
                                                    .xsmall()
                                                    .ghost()
                                                    .label("Open")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            if let Err(err) =
                                                                presenter::open_path_in_os_at_page(
                                                                    &open_doc, open_page,
                                                                )
                                                            {
                                                                this.desk_error = Some(err);
                                                                cx.notify();
                                                            }
                                                        },
                                                    )),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.text)
                                        .child(hit.snippet.clone()),
                                ),
                        );
                    }
                    panel = panel.child(hit_list);
                }
            } else {
                let mut outline_list = v_flex().gap_1p5();
                for (oi, item) in inspected.summary.outline.iter().take(80).enumerate() {
                    let rel_ask = inspected.rel_path.clone();
                    let cite_lbl = item.short_cite.clone();
                    let open_doc = inspected.path.clone();
                    let open_page =
                        (inspected.summary.kind == DocumentKind::Pdf).then_some(item.index);
                    outline_list = outline_list.child(
                        v_flex()
                            .p_2()
                            .gap_1()
                            .rounded(crate::design::radius::SM)
                            .bg(p.bg)
                            .border_1()
                            .border_color(p.line)
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .truncate()
                                            .child(if item.title.is_empty() {
                                                item.label.clone()
                                            } else {
                                                format!("{} · {}", item.label, item.title)
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .flex_shrink_0()
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "desk-doc-out-ask-{oi}"
                                                )))
                                                .xsmall()
                                                .ghost()
                                                .label(format!("Ask {}", item.short_cite))
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.insert_composer_text_non_destructive(
                                                            format!(
                                                                "Regarding `{rel_ask}` ({cite_lbl}): "
                                                            ),
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "desk-doc-out-open-{oi}"
                                                )))
                                                .xsmall()
                                                .ghost()
                                                .label("↗")
                                                .tooltip("Open at this page")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Err(err) =
                                                        presenter::open_path_in_os_at_page(
                                                            &open_doc, open_page,
                                                        )
                                                    {
                                                        this.desk_error = Some(err);
                                                        cx.notify();
                                                    }
                                                })),
                                            ),
                                    ),
                            )
                            .when(!item.preview.is_empty(), |col| {
                                col.child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(item.preview.clone()),
                                )
                            }),
                    );
                }
                panel = panel.child(outline_list);
            }
            return panel;
        }

        let mut card = v_flex()
            .p_3()
            .gap_2p5()
            .rounded(crate::design::radius::MD)
            .bg(p.surface_subtle)
            .border_1()
            .border_color(p.line)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child(format!("Workspace documents ({})", self.desk_documents.len())),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                Button::new("desk-import-doc")
                                    .xsmall()
                                    .icon(IconName::Upload)
                                    .label("Import…")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.choose_and_import_document(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("desk-refresh-docs")
                                    .xsmall()
                                    .ghost()
                                    .label("Refresh")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_desk_files(cx);
                                    })),
                            ),
                    ),
            )
            .child(
                div().text_xs().text_color(p.muted).child(
                    "Reads PDF, Word (.docx), PowerPoint (.pptx), Excel/ODS, and CSV locally. Click a document to browse its outline and search.",
                ),
            );

        let filtered_docs: Vec<&superviser_backend::ProjectDocumentSummary> = self
            .desk_documents
            .iter()
            .filter(|doc| {
                filter_query.is_empty()
                    || doc.rel_path.to_ascii_lowercase().contains(filter_query)
                    || doc.kind.label().to_ascii_lowercase().contains(filter_query)
            })
            .collect();
        if filtered_docs.is_empty() {
            let folder_root = self.active_project().map(|pr| pr.main().to_path_buf());
            card = card.child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(crate::design::radius::SM)
                    .bg(p.bg)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        div().text_xs().text_color(p.muted).child(if self.desk_documents.is_empty() {
                            "Drop any .pdf, .docx, .pptx, .xlsx, or .csv file into the window or project folder."
                        } else {
                            "No workspace documents match the current filter."
                        }),
                    )
                    .when(self.desk_documents.is_empty(), |col| {
                        col.when_some(folder_root, |col, root| {
                            col.child(
                                Button::new("desk-docs-open-folder")
                                    .xsmall()
                                    .label("Open project folder")
                                    .on_click(move |_, _, _| {
                                        open_folder_in_file_manager(&root);
                                    }),
                            )
                        })
                    }),
            );
        } else {
            let mut list = v_flex().gap_1p5();
            let doc_limit = if self.desk_show_all_docs || !filter_query.is_empty() {
                filtered_docs.len()
            } else {
                40
            };
            for (idx, doc) in filtered_docs.iter().take(doc_limit).enumerate() {
                let rel_sum = doc.rel_path.clone();
                let rel_slides = doc.rel_path.clone();
                let rel_inspect = doc.rel_path.clone();
                let inspect_path = doc.path.clone();
                let open_path = doc.path.clone();
                let preview_target = superviser_docs::is_previewable_document(&doc.path)
                    .then(|| (doc.path.clone(), doc.rel_path.clone()));
                let icon = match doc.kind {
                    DocumentKind::Pptx => IconName::Presentation,
                    DocumentKind::Spreadsheet | DocumentKind::Csv => IconName::FileSpreadsheet,
                    DocumentKind::Pdf | DocumentKind::Docx => IconName::FileText,
                };
                let size_str = attachments::format_bytes(doc.size_bytes as usize);
                list = list.child(
                    v_flex()
                        .id(("desk-doc-row", idx))
                        .cursor_pointer()
                        .p_2p5()
                        .gap_1p5()
                        .rounded(crate::design::radius::SM)
                        .bg(p.bg)
                        .border_1()
                        .border_color(p.line)
                        .hover(move |d| d.bg(p.hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.inspect_desk_document(
                                inspect_path.clone(),
                                rel_inspect.clone(),
                                window,
                                cx,
                            );
                        }))
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            Icon::new(icon)
                                                .size(px(13.0))
                                                .flex_shrink_0()
                                                .text_color(p.accent),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.text)
                                                .truncate()
                                                .child(doc.rel_path.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .px_1p5()
                                        .py(px(1.5))
                                        .rounded_full()
                                        .bg(p.surface_subtle)
                                        .border_1()
                                        .border_color(p.line)
                                        .text_size(px(10.0))
                                        .text_color(p.muted)
                                        .flex_shrink_0()
                                        .child(format!("{} · {size_str}", doc.kind.label())),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .flex_wrap()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .child(
                                    Button::new(SharedString::from(format!("desk-doc-sum-{idx}")))
                                        .xsmall()
                                        .icon(IconName::Sparkles)
                                        .label("Summarize")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.trigger_document_summary(
                                                rel_sum.clone(),
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .when_some(preview_target, |row, (path, rel)| {
                                    row.child(
                                        Button::new(SharedString::from(format!(
                                            "desk-doc-preview-{idx}"
                                        )))
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::Eye)
                                        .label("Preview")
                                        .tooltip("Show the rendered document")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.open_document_preview(
                                                path.clone(),
                                                rel.clone(),
                                                cx,
                                            );
                                        })),
                                    )
                                })
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "desk-doc-slides-{idx}"
                                    )))
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::Presentation)
                                    .label("Make slides")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.trigger_make_presentation_from_doc(
                                            rel_slides.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "desk-doc-open-{idx}"
                                    )))
                                    .xsmall()
                                    .ghost()
                                    .label("Open")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        if let Err(err) = presenter::open_path_in_os(&open_path) {
                                            this.desk_error = Some(err);
                                            cx.notify();
                                        }
                                    })),
                                ),
                        ),
                );
            }
            card = card.child(list);
            if filtered_docs.len() > doc_limit {
                let remaining = filtered_docs.len() - doc_limit;
                card = card.child(
                    Button::new("desk-docs-show-all")
                        .xsmall()
                        .ghost()
                        .label(format!("Show {remaining} more documents"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.desk_show_all_docs = true;
                            cx.notify();
                        })),
                );
            }
        }
        card
    }

    /// Slides tab inside the Desk drawer: lists saved `presentations/*.deck.json` decks with
    /// one-click full-screen GPUI Presentation Mode, 16:9 vector PDF export, and safe deletion.
    fn render_desk_slides_tab(
        &self,
        filter_query: &str,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut card = v_flex()
            .p_3()
            .gap_2p5()
            .rounded(crate::design::radius::MD)
            .bg(p.surface_subtle)
            .border_1()
            .border_color(p.line)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child(format!("Presentations ({})", self.desk_presentations.len())),
                    )
                    .child(
                        Button::new("desk-refresh-slides")
                            .xsmall()
                            .ghost()
                            .label("Refresh")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_desk_files(cx);
                            })),
                    ),
            )
            .child(
                div().text_xs().text_color(p.muted).child(
                    "Interactive slide decks with charts, KPIs, tables, speaker notes, and 16:9 PDF export.",
                ),
            );

        let filtered_decks: Vec<&superviser_backend::ProjectPresentationSummary> = self
            .desk_presentations
            .iter()
            .filter(|deck| {
                filter_query.is_empty()
                    || deck.title.to_ascii_lowercase().contains(filter_query)
                    || deck
                        .subtitle
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(filter_query))
            })
            .collect();
        if filtered_decks.is_empty() {
            card = card.child(
                div()
                    .p_3()
                    .rounded(crate::design::radius::SM)
                    .bg(p.bg)
                    .border_1()
                    .border_color(p.line)
                    .text_xs()
                    .text_color(p.muted)
                    .child(if self.desk_presentations.is_empty() {
                        "No slide decks yet. Ask the assistant in chat to create a presentation from your notes, meetings, or documents."
                    } else {
                        "No slide decks match the current filter."
                    }),
            );
        } else {
            let mut list = v_flex().gap_2();
            let slides_limit = if self.desk_show_all_slides || !filter_query.is_empty() {
                filtered_decks.len()
            } else {
                25
            };
            for (idx, deck) in filtered_decks.iter().take(slides_limit).enumerate() {
                let present_path = deck.path.clone();
                let present_row_path = deck.path.clone();
                let pdf_deck_path = deck.path.clone();
                let del_arm_path = deck.path.clone();
                let del_confirm_path = deck.path.clone();
                let is_confirming_del =
                    self.desk_confirm_delete_deck.as_ref() == Some(&deck.path);
                let has_pdf = deck.pdf_path.is_some();

                list = list.child(
                    v_flex()
                        .id(("desk-slide-row", idx))
                        .cursor_pointer()
                        .p_2p5()
                        .gap_1p5()
                        .rounded(crate::design::radius::SM)
                        .bg(p.bg)
                        .border_1()
                        .border_color(if is_confirming_del {
                            p.bad.opacity(0.55)
                        } else {
                            p.line
                        })
                        .hover(move |d| d.bg(p.hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_presentation_deck(present_row_path.clone(), window, cx);
                        }))
                        .child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            Icon::new(IconName::Presentation)
                                                .size(px(13.5))
                                                .flex_shrink_0()
                                                .text_color(p.accent),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.text)
                                                .truncate()
                                                .child(deck.title.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .px_1p5()
                                        .py(px(1.5))
                                        .rounded_full()
                                        .bg(p.surface_subtle)
                                        .border_1()
                                        .border_color(p.line)
                                        .text_size(px(10.0))
                                        .text_color(p.muted)
                                        .flex_shrink_0()
                                        .child(format!(
                                            "{} slide{} · {}",
                                            deck.slide_count,
                                            if deck.slide_count == 1 { "" } else { "s" },
                                            deck.theme.label()
                                        )),
                                ),
                        )
                        .when_some(deck.subtitle.clone(), |col, sub| {
                            col.child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(sub),
                            )
                        })
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "desk-deck-present-{idx}"
                                    )))
                                    .xsmall()
                                    .primary()
                                    .icon(IconName::Play)
                                    .label("Present")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.open_presentation_deck(present_path.clone(), window, cx);
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "desk-deck-pdf-{idx}"
                                    )))
                                    .xsmall()
                                    .icon(IconName::Download)
                                    .label(if has_pdf { "Open PDF" } else { "Export PDF" })
                                    .on_click(cx.listener({
                                        let existing_pdf = deck.pdf_path.clone();
                                        move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.open_or_export_desk_deck_pdf(
                                                pdf_deck_path.clone(),
                                                existing_pdf.clone(),
                                                cx,
                                            );
                                        }
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "desk-deck-del-arm-{idx}"
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Trash)
                                    .tooltip("Delete presentation")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        if this.desk_confirm_delete_deck.as_ref()
                                            == Some(&del_arm_path)
                                        {
                                            this.desk_confirm_delete_deck = None;
                                        } else {
                                            this.desk_confirm_delete_deck =
                                                Some(del_arm_path.clone());
                                        }
                                        cx.notify();
                                    })),
                                ),
                        )
                        .when(is_confirming_del, |col| {
                            col.child(
                                h_flex()
                                    .mt_1()
                                    .px_2()
                                    .py_1()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .rounded(crate::design::radius::SM)
                                    .bg(p.bad.opacity(0.10))
                                    .border_1()
                                    .border_color(p.bad.opacity(0.35))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(11.0))
                                            .text_color(p.bad)
                                            .child(if has_pdf {
                                                "Delete deck & PDF?"
                                            } else {
                                                "Delete deck?"
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .flex_shrink_0()
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "desk-deck-del-confirm-{idx}"
                                                )))
                                                .xsmall()
                                                .danger()
                                                .label("Delete")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.delete_desk_deck(
                                                        del_confirm_path.clone(),
                                                        cx,
                                                    );
                                                })),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "desk-deck-del-cancel-{idx}"
                                                )))
                                                .xsmall()
                                                .ghost()
                                                .label("Cancel")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.desk_confirm_delete_deck = None;
                                                    cx.notify();
                                                })),
                                            ),
                                    ),
                            )
                        }),
                );
            }
            card = card.child(list);
            if filtered_decks.len() > slides_limit {
                let remaining = filtered_decks.len() - slides_limit;
                card = card.child(
                    Button::new("desk-slides-show-all")
                        .xsmall()
                        .ghost()
                        .label(format!("Show {remaining} more decks"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.desk_show_all_slides = true;
                            cx.notify();
                        })),
                );
            }
        }
        card
    }

    /// Renders the inline meeting detail view: header, Summarize & Re-transcribe actions,
    /// inline cross-platform audio player (when paired audio exists), user notes, and
    /// clickable timestamped transcript lines synced to playback.
    fn render_desk_meeting_detail(
        &self,
        detail: &MeetingDetail,
        has_model: bool,
        busy: bool,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut meta_parts: Vec<String> = Vec::new();
        if let Some(m) = &detail.model_name {
            meta_parts.push(m.clone());
        }
        if let Some(l) = &detail.language {
            meta_parts.push(l.clone());
        }
        if let Some(c) = &detail.capture_source {
            meta_parts.push(c.clone());
        } else if let Some(d) = &detail.duration_label {
            meta_parts.push(d.clone());
        }
        let meta_line = meta_parts.join("  ·  ");

        let fname_for_sum = detail.filename.clone();
        let playback = self.backend.app.speech.playback_state();
        let active_playback = detail.audio_path.as_ref().and_then(|ap| {
            playback
                .as_ref()
                .filter(|st| &st.path == ap)
                .cloned()
        });
        let is_playing_this = active_playback.as_ref().is_some_and(|st| st.playing);
        let cur_secs = active_playback
            .as_ref()
            .map(|st| st.position_secs)
            .unwrap_or(0.0);
        let total_secs = active_playback
            .as_ref()
            .map(|st| st.duration_secs)
            .unwrap_or(0.0);
        let progress = active_playback
            .as_ref()
            .map(|st| st.progress)
            .unwrap_or(0.0);

        let mut col = v_flex().w_full().gap_3();

        // 1. Header + inline editable title + primary actions card
        let title_draft = self
            .desk_detail_title_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let notes_draft = self
            .desk_detail_notes_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let notes_dirty = notes_draft != detail.notes.trim();
        let title_for_reset = detail.title.clone();

        let mut header_card = v_flex()
            .p_3()
            .gap_2()
            .rounded(crate::design::radius::MD)
            .bg(p.surface_subtle)
            .border_1()
            .border_color(p.line);

        if self.desk_editing_title {
            header_card = header_card.child(
                v_flex()
                    .gap_1p5()
                    .child(Input::new(&self.desk_detail_title_input))
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Button::new("desk-detail-title-save")
                                    .xsmall()
                                    .primary()
                                    .disabled(title_draft.is_empty())
                                    .icon(IconName::Check)
                                    .label("Save title")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_desk_meeting_metadata(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("desk-detail-title-cancel")
                                    .xsmall()
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.desk_detail_title_input.update(cx, |s, cx| {
                                            s.set_value(title_for_reset.clone(), window, cx);
                                        });
                                        this.desk_editing_title = false;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        } else {
            let title_for_edit = detail.title.clone();
            header_card = header_card.child(
                h_flex()
                    .justify_between()
                    .items_start()
                    .gap_1p5()
                    .child(
                        div()
                            .id("desk-detail-title-display")
                            .flex_1()
                            .min_w_0()
                            .cursor_pointer()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .tooltip(|w, cx| Tooltip::new("Click to rename recording").build(w, cx))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.desk_detail_title_input.update(cx, |s, cx| {
                                    s.set_value(title_for_edit.clone(), window, cx);
                                    s.focus(window, cx);
                                });
                                this.desk_editing_title = true;
                                cx.notify();
                            }))
                            .child(detail.title.clone()),
                    )
                    .child({
                        let title_for_btn = detail.title.clone();
                        Button::new("desk-detail-title-edit-btn")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Pencil)
                            .tooltip("Rename recording")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.desk_detail_title_input.update(cx, |s, cx| {
                                    s.set_value(title_for_btn.clone(), window, cx);
                                    s.focus(window, cx);
                                });
                                this.desk_editing_title = true;
                                cx.notify();
                            }))
                    }),
            );
        }

        if !meta_line.is_empty() {
            header_card = header_card.child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child(meta_line),
            );
        }

        let selected_template = self.desk_summary_template;
        let ent_tpl = cx.entity();
        let template_dropdown = Popover::new("desk-summary-template-dropdown")
            .anchor(Anchor::BottomLeft)
            .arrow(false)
            .trigger(DeskCompactDropdownTrigger {
                id: "desk-summary-template-trigger".into(),
                icon: IconName::FileText,
                label: selected_template.short_label().into(),
                bg: p.bg,
                hover_bg: p.hover,
                border: p.line,
                text: p.text,
                muted: p.muted,
                selected: false,
            })
            .content(move |_, _, cx| {
                let pop_state = cx.entity().downgrade();
                let ent = ent_tpl.clone();
                v_flex()
                    .w(px(210.0))
                    .gap_0p5()
                    .children(
                        MeetingSummaryTemplate::ALL
                            .iter()
                            .copied()
                            .enumerate()
                            .map(|(i, tpl)| {
                                let is_sel = selected_template == tpl;
                                let ent_pick = ent.clone();
                                let pop_pick = pop_state.clone();
                                h_flex()
                                    .id(("desk-tpl-opt", i))
                                    .w_full()
                                    .cursor_pointer()
                                    .px_2p5()
                                    .py_1()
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
                                            this.desk_summary_template = tpl;
                                            cx.notify();
                                        });
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(p.text)
                                            .child(tpl.label()),
                                    )
                                    .when(is_sel, |r| {
                                        r.child(
                                            Icon::new(IconName::Check)
                                                .size(px(11.5))
                                                .flex_shrink_0()
                                                .text_color(p.accent),
                                        )
                                    })
                            }),
                    )
            });

        let mut actions = h_flex()
            .gap_1p5()
            .items_center()
            .flex_wrap()
            .child(
                Button::new("desk-detail-summarize")
                    .small()
                    .primary()
                    .icon(IconName::Sparkles)
                    .label("Summarize")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.trigger_meeting_summary(Some(fname_for_sum.clone()), window, cx);
                    })),
            )
            .child(template_dropdown);

        let is_confirming_detail_del =
            self.desk_confirm_delete_meeting.as_ref() == Some(&detail.path);
        let detail_deletes_audio = detail
            .audio_path
            .as_ref()
            .is_some_and(|ap| ap.parent() == detail.path.parent());
        let detail_del_arm_path = detail.path.clone();
        let detail_del_confirm_path = detail.path.clone();

        if let Some(audio_path) = detail.audio_path.clone() {
            let transcript_path = detail.path.clone();
            actions = actions.child(
                Button::new("desk-detail-retranscribe")
                    .small()
                    .disabled(!has_model || busy)
                    .icon(IconName::RefreshCw)
                    .label("Re-transcribe")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.retranscribe_selected_meeting(
                            transcript_path.clone(),
                            audio_path.clone(),
                            window,
                            cx,
                        );
                    })),
            );
        }
        actions = actions.child(
            Button::new("desk-detail-delete-arm")
                .small()
                .ghost()
                .disabled(busy)
                .icon(IconName::Trash)
                .tooltip(if detail_deletes_audio {
                    "Delete transcript and recording"
                } else {
                    "Delete transcript"
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.desk_confirm_delete_meeting.as_ref() == Some(&detail_del_arm_path) {
                        this.desk_confirm_delete_meeting = None;
                    } else {
                        this.desk_confirm_delete_meeting = Some(detail_del_arm_path.clone());
                    }
                    cx.notify();
                })),
        );
        header_card = header_card.child(actions);

        if is_confirming_detail_del {
            header_card = header_card.child(
                h_flex()
                    .px_2p5()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .rounded(crate::design::radius::SM)
                    .bg(p.bad.opacity(0.10))
                    .border_1()
                    .border_color(p.bad.opacity(0.35))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(p.bad)
                            .child(if detail_deletes_audio {
                                "Permanently delete transcript and audio recording?"
                            } else {
                                "Permanently delete this transcript?"
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_shrink_0()
                            .child(
                                Button::new("desk-detail-delete-confirm")
                                    .xsmall()
                                    .danger()
                                    .label("Delete")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.delete_desk_meeting(
                                            detail_del_confirm_path.clone(),
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("desk-detail-delete-cancel")
                                    .xsmall()
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.desk_confirm_delete_meeting = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }
        col = col.child(header_card);

        // 2. Inline Audio Player card (whenever a paired recording or source audio file exists)
        if let Some(audio_path) = detail.audio_path.clone() {
            let toggle_path = audio_path.clone();
            let audio_name = audio_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("recording.wav")
                .to_string();
            let time_label = if total_secs > 0.0 {
                format!(
                    "{} / {}",
                    format_timestamp(cur_secs),
                    format_timestamp(total_secs)
                )
            } else if let Some(dur) = &detail.duration_label {
                format!("00:00 / {dur}")
            } else {
                "Ready to play".to_string()
            };

            let est_duration_secs = if total_secs > 0.0 {
                total_secs
            } else {
                detail
                    .duration_label
                    .as_deref()
                    .and_then(parse_duration_label_secs)
                    .or_else(|| detail.lines.last().and_then(|l| l.start_secs).map(|s| s + 5.0))
                    .unwrap_or(0.0)
            };
            let current_rate = active_playback
                .as_ref()
                .map(|st| st.rate)
                .unwrap_or_else(|| self.backend.app.speech.playback_rate());
            let rate_label = if (current_rate - 1.0).abs() < 0.05 {
                "1×".to_string()
            } else if (current_rate - 1.25).abs() < 0.05 {
                "1.25×".to_string()
            } else if (current_rate - 1.5).abs() < 0.05 {
                "1.5×".to_string()
            } else if (current_rate - 2.0).abs() < 0.05 {
                "2×".to_string()
            } else {
                format!("{current_rate:.2}×")
            };

            const SEEK_SEGMENTS: usize = 48;
            let filled_segments = ((progress * SEEK_SEGMENTS as f32).round() as usize)
                .min(SEEK_SEGMENTS);

            let seek_bar = h_flex()
                .w_full()
                .h(px(14.0))
                .gap(px(1.0))
                .items_center()
                .children((0..SEEK_SEGMENTS).map(|i| {
                    let is_filled = i < filled_segments;
                    let frac = (i as f32) / (SEEK_SEGMENTS as f32);
                    let seek_audio = audio_path.clone();
                    let dur_known = est_duration_secs;
                    div()
                        .id(("desk-audio-seg", i))
                        .flex_1()
                        .h(px(6.0))
                        .rounded(px(2.0))
                        .cursor_pointer()
                        .bg(if is_filled { p.accent } else { p.line })
                        .hover(move |d| d.bg(p.accent.opacity(0.75)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if dur_known > 0.0 {
                                this.play_meeting_at(seek_audio.clone(), frac * dur_known, cx);
                            } else {
                                this.toggle_meeting_audio(seek_audio.clone(), cx);
                            }
                        }))
                }));

            let player_card = v_flex()
                .p_3()
                .gap_2()
                .rounded(crate::design::radius::MD)
                .bg(p.surface_subtle)
                .border_1()
                .border_color(if is_playing_this {
                    p.accent.opacity(0.55)
                } else {
                    p.line
                })
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    h_flex()
                                        .id("desk-player-play-toggle")
                                        .size(px(30.0))
                                        .flex_shrink_0()
                                        .cursor_pointer()
                                        .items_center()
                                        .justify_center()
                                        .rounded_full()
                                        .bg(p.accent)
                                        .hover(move |d| d.bg(p.accent.opacity(0.85)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_meeting_audio(toggle_path.clone(), cx);
                                        }))
                                        .child(
                                            Icon::new(if is_playing_this {
                                                IconName::Pause
                                            } else {
                                                IconName::Play
                                            })
                                            .size(px(13.5))
                                            .text_color(p.accent_text),
                                        ),
                                )
                                .child(
                                    Button::new("desk-player-back10")
                                        .ghost()
                                        .xsmall()
                                        .disabled(active_playback.is_none())
                                        .icon(IconName::RotateCcw)
                                        .tooltip("Back 10 seconds")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let _ =
                                                this.backend.app.speech.seek_audio_relative(-10.0);
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("desk-player-fwd10")
                                        .ghost()
                                        .xsmall()
                                        .disabled(active_playback.is_none())
                                        .icon(IconName::RotateCw)
                                        .tooltip("Forward 10 seconds")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let _ =
                                                this.backend.app.speech.seek_audio_relative(10.0);
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    h_flex()
                                        .id("desk-player-speed-cycle")
                                        .cursor_pointer()
                                        .px_1p5()
                                        .py(px(2.0))
                                        .rounded(px(5.0))
                                        .bg(p.bg)
                                        .border_1()
                                        .border_color(p.line)
                                        .hover(move |d| d.bg(p.hover))
                                        .text_size(px(10.5))
                                        .font_family(crate::design::font::MONO)
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(if (current_rate - 1.0).abs() > 0.05 {
                                            p.accent
                                        } else {
                                            p.muted
                                        })
                                        .tooltip(|w, cx| {
                                            Tooltip::new("Cycle playback speed (1×, 1.25×, 1.5×, 2×, 0.75×)")
                                                .build(w, cx)
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let next = if current_rate < 0.9 {
                                                1.0
                                            } else if current_rate < 1.15 {
                                                1.25
                                            } else if current_rate < 1.4 {
                                                1.5
                                            } else if current_rate < 1.8 {
                                                2.0
                                            } else {
                                                0.75
                                            };
                                            this.backend.app.speech.set_playback_rate(next);
                                            cx.notify();
                                        }))
                                        .child(rate_label),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_family(crate::design::font::MONO)
                                .text_color(if is_playing_this { p.accent } else { p.muted })
                                .child(time_label),
                        ),
                )
                .child(seek_bar)
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(p.muted)
                        .truncate()
                        .child(format!("Audio: {audio_name} · Click scrubber or any timestamp to jump")),
                );
            col = col.child(player_card);
        }

        // 2b. Durable Meeting Summary card (whenever `## Summary` is saved in the meeting file)
        if !detail.summary.trim().is_empty() {
            let summary_copy = detail.summary.clone();
            col = col.child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(crate::design::radius::MD)
                    .bg(p.accent.opacity(0.06))
                    .border_1()
                    .border_color(p.accent.opacity(0.32))
                    .child(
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
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child("Saved summary"),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child({
                                        let copied_sum =
                                            self.desk_copied_target == Some(DeskCopyTarget::Summary);
                                        Button::new("desk-detail-copy-summary")
                                            .xsmall()
                                            .ghost()
                                            .icon(if copied_sum {
                                                IconName::Check
                                            } else {
                                                IconName::Copy
                                            })
                                            .label(if copied_sum { "Copied" } else { "Copy" })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.copy_desk_meeting_text(
                                                    DeskCopyTarget::Summary,
                                                    summary_copy.clone(),
                                                    "Copied summary to clipboard.",
                                                    cx,
                                                );
                                            }))
                                    })
                                    .child(if self.desk_confirm_clear_summary {
                                        h_flex()
                                            .gap_1()
                                            .items_center()
                                            .child(
                                                Button::new("desk-detail-clear-summary-confirm")
                                                    .xsmall()
                                                    .danger()
                                                    .label("Remove")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.clear_desk_meeting_summary(window, cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("desk-detail-clear-summary-cancel")
                                                    .xsmall()
                                                    .ghost()
                                                    .label("Cancel")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.desk_confirm_clear_summary = false;
                                                        cx.notify();
                                                    })),
                                            )
                                            .into_any_element()
                                    } else {
                                        Button::new("desk-detail-clear-summary")
                                            .xsmall()
                                            .ghost()
                                            .icon(IconName::Trash)
                                            .tooltip("Remove saved summary")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.desk_confirm_clear_summary = true;
                                                cx.notify();
                                            }))
                                            .into_any_element()
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_xs()
                            .text_color(p.text)
                            .child(
                                TextView::markdown("desk-meeting-summary-md", detail.summary.clone())
                                    .selectable(true),
                            ),
                    ),
            );
        }

        // 3. Spacious, dedicated Meeting Notes & Terms card (visually separate from Transcript;
        //    used by both Re-transcribe and Summarize to self-correct names, acronyms, and terms)
        col = col.child(
            v_flex()
                .p_3()
                .gap_2()
                .rounded(crate::design::radius::MD)
                .bg(p.surface_subtle)
                .border_1()
                .border_color(if notes_dirty {
                    p.accent.opacity(0.55)
                } else {
                    p.line
                })
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child("Meeting notes & terms"),
                                )
                                .when(notes_dirty, |row| {
                                    row.child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(p.accent)
                                            .child("Unsaved"),
                                    )
                                }),
                        )
                        .child(
                            Button::new("desk-detail-notes-save")
                                .xsmall()
                                .disabled(!notes_dirty)
                                .label(if notes_dirty { "Save note" } else { "Saved" })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_desk_meeting_metadata(window, cx);
                                })),
                        ),
                )
                .child(
                    div().text_size(px(11.0)).text_color(p.muted).child(
                        "Add attendee names, acronyms, or notes — Re-transcribe and Summarize use them to self-correct spelling.",
                    ),
                )
                .child(crate::ui::textarea_with_wrapped_placeholder(
                    "desk-detail-notes-placeholder",
                    &self.desk_detail_notes_input,
                    "Add attendee names, acronyms, terms, or context — used by Summarize and Re-transcribe to self-correct spelling…",
                    p,
                    cx,
                )),
        );

        // 4. Inline Timestamped Transcript Viewer (with search, copy, speaker rename & line edit)
        let tx_query = self
            .desk_transcript_search_input
            .read(cx)
            .value()
            .trim()
            .to_ascii_lowercase();
        let matching_indices: Vec<usize> = detail
            .lines
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                tx_query.is_empty()
                    || l.text.to_ascii_lowercase().contains(&tx_query)
                    || l.speaker
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&tx_query))
            })
            .map(|(i, _)| i)
            .collect();

        let mut transcript_card = v_flex()
            .p_3()
            .gap_2()
            .rounded(crate::design::radius::MD)
            .bg(p.surface_subtle)
            .border_1()
            .border_color(p.line)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("Transcript"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(p.muted)
                                    .child(if tx_query.is_empty() {
                                        format!("{} segments", detail.lines.len())
                                    } else {
                                        format!(
                                            "{} of {} matching",
                                            matching_indices.len(),
                                            detail.lines.len()
                                        )
                                    }),
                            ),
                    )
                    .when(!detail.lines.is_empty(), |row| {
                        let copied_tr =
                            self.desk_copied_target == Some(DeskCopyTarget::Transcript);
                        row.child(
                            Button::new("desk-detail-copy-transcript")
                                .xsmall()
                                .ghost()
                                .icon(if copied_tr {
                                    IconName::Check
                                } else {
                                    IconName::Copy
                                })
                                .label(if copied_tr {
                                    "Copied"
                                } else {
                                    "Copy"
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let Some(detail) = this.desk_selected_meeting.as_ref() else {
                                        return;
                                    };
                                    let full_transcript_copy = detail
                                        .lines
                                        .iter()
                                        .map(|l| match (&l.timestamp_label, &l.speaker) {
                                            (Some(ts), Some(sp)) => format!("[{ts}] {sp}: {}", l.text),
                                            (Some(ts), None) => format!("[{ts}] {}", l.text),
                                            (None, Some(sp)) => format!("{sp}: {}", l.text),
                                            (None, None) => l.text.clone(),
                                        })
                                        .collect::<Vec<_>>()
                                        .join("\n");
                                    this.copy_desk_meeting_text(
                                        DeskCopyTarget::Transcript,
                                        full_transcript_copy,
                                        "Copied transcript to clipboard.",
                                        cx,
                                    );
                                })),
                        )
                    }),
            );

        if !detail.lines.is_empty() {
            transcript_card = transcript_card.child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.desk_transcript_search_input).small()),
                    )
                    .when(!tx_query.is_empty(), |row| {
                        row.child(
                            Button::new("desk-tx-search-clear")
                                .xsmall()
                                .ghost()
                                .icon(IconName::Close)
                                .tooltip("Clear search")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.desk_transcript_search_input
                                        .update(cx, |s, cx| s.set_value("", window, cx));
                                    cx.notify();
                                })),
                        )
                    }),
            );
        }

        // Inline speaker rename bar when the user clicked any speaker badge.
        if let Some(old_spk) = self.desk_renaming_speaker.clone() {
            transcript_card = transcript_card.child(
                v_flex()
                    .p_2()
                    .gap_1p5()
                    .rounded(crate::design::radius::SM)
                    .bg(p.accent.opacity(0.08))
                    .border_1()
                    .border_color(p.accent.opacity(0.4))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(p.text)
                            .child(format!("Rename all \"{old_spk}\" segments to:")),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&self.desk_speaker_rename_input).small()),
                            )
                            .child(
                                Button::new("desk-spk-rename-apply")
                                    .xsmall()
                                    .primary()
                                    .label("Apply")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.commit_desk_speaker_rename(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("desk-spk-rename-cancel")
                                    .xsmall()
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.desk_renaming_speaker = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        if detail.lines.is_empty() {
            transcript_card = transcript_card.child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child("No speech segments were recorded in this transcript."),
            );
        } else if matching_indices.is_empty() {
            transcript_card = transcript_card.child(
                div()
                    .text_xs()
                    .text_color(p.muted)
                    .child("No transcript lines match your search."),
            );
        } else {
            // Find the segment currently matching playback position (if playing/loaded).
            let active_seg_idx = active_playback.as_ref().and_then(|st| {
                let mut found = None;
                for (i, l) in detail.lines.iter().enumerate() {
                    if let Some(start) = l.start_secs
                        && start <= st.position_secs + 0.35
                    {
                        found = Some(i);
                    }
                }
                found
            });

            let mut seg_col = v_flex().gap_1p5();
            for i in matching_indices {
                let line = &detail.lines[i];
                let is_active = active_seg_idx == Some(i) && active_playback.is_some();
                let is_editing_this = self.desk_editing_segment == Some(i);
                let audio_for_seek = detail.audio_path.clone();
                let start_secs = line.start_secs;
                let can_seek = audio_for_seek.is_some() && start_secs.is_some();
                let text_for_edit = line.text.clone();

                let is_dark = cx.theme().mode == ThemeMode::Dark;
                let speaker_color = match line.speaker.as_deref() {
                    Some(label) => speaker_badge_color(label, is_dark, &p),
                    None => p.muted,
                };

                let mut seg_row = v_flex()
                    .p_2()
                    .gap_1()
                    .rounded(crate::design::radius::SM)
                    .bg(if is_active {
                        p.accent.opacity(0.11)
                    } else {
                        p.bg
                    })
                    .border_1()
                    .border_color(if is_active || is_editing_this {
                        p.accent.opacity(0.45)
                    } else {
                        p.line
                    });

                let mut meta_row = h_flex().justify_between().items_center().gap_1p5();
                let mut left_meta = h_flex().gap_1p5().items_center();
                if let Some(ts) = &line.timestamp_label {
                    let ts_chip = h_flex()
                        .id(("desk-ts-jump", i))
                        .px_1p5()
                        .py(px(1.5))
                        .rounded(px(4.0))
                        .bg(if is_active {
                            p.accent.opacity(0.22)
                        } else {
                            p.surface_subtle
                        })
                        .border_1()
                        .border_color(if is_active {
                            p.accent.opacity(0.5)
                        } else {
                            p.line
                        })
                        .text_size(px(10.5))
                        .font_family(crate::design::font::MONO)
                        .text_color(if can_seek { p.accent } else { p.muted })
                        .when_some(audio_for_seek.clone().zip(start_secs), |d, (ap, secs)| {
                            d.cursor_pointer()
                                .hover(move |h| h.bg(p.accent.opacity(0.24)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.play_meeting_at(ap.clone(), secs, cx);
                                }))
                        })
                        .child(ts.clone());
                    left_meta = left_meta.child(ts_chip);
                }
                if let Some(spk) = &line.speaker {
                    let spk_for_rename = spk.clone();
                    left_meta = left_meta.child(
                        div()
                            .id(("desk-spk-badge", i))
                            .cursor_pointer()
                            .px_1p5()
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .hover(move |d| d.bg(speaker_color.opacity(0.14)))
                            .text_size(px(11.0))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(speaker_color)
                            .tooltip(|w, cx| {
                                Tooltip::new("Click to rename this speaker everywhere")
                                    .build(w, cx)
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.desk_renaming_speaker = Some(spk_for_rename.clone());
                                this.desk_speaker_rename_input.update(cx, |s, cx| {
                                    s.set_value(spk_for_rename.clone(), window, cx);
                                    s.focus(window, cx);
                                });
                                cx.notify();
                            }))
                            .child(spk.clone()),
                    );
                }
                meta_row = meta_row.child(left_meta).child(
                    Button::new(SharedString::from(format!("desk-seg-edit-btn-{i}")))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Pencil)
                        .tooltip("Edit transcript line")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.desk_editing_segment = Some(i);
                            this.desk_segment_edit_input.update(cx, |s, cx| {
                                s.set_value(text_for_edit.clone(), window, cx);
                                s.focus(window, cx);
                            });
                            cx.notify();
                        })),
                );
                seg_row = seg_row.child(meta_row);

                if is_editing_this {
                    seg_row = seg_row.child(
                        v_flex()
                            .gap_1p5()
                            .child(Input::new(&self.desk_segment_edit_input).small())
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "desk-seg-save-{i}"
                                        )))
                                        .xsmall()
                                        .primary()
                                        .label("Save")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.commit_desk_segment_edit(window, cx);
                                        })),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "desk-seg-cancel-{i}"
                                        )))
                                        .xsmall()
                                        .ghost()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.desk_editing_segment = None;
                                            cx.notify();
                                        })),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(p.muted)
                                            .child("Clear text & Save to delete line"),
                                    ),
                            ),
                    );
                } else {
                    seg_row = seg_row.child(
                        div()
                            .text_xs()
                            .text_color(p.text)
                            .child(line.text.clone()),
                    );
                }
                seg_col = seg_col.child(seg_row);
            }
            transcript_card = transcript_card.child(seg_col);
        }

        col = col.child(transcript_card);
        col
    }
}
