//! Rendered previews of office documents (Word, OpenDocument text, RTF, PowerPoint, spreadsheets,
//! CSV, EPUB) via `superviser_docs::render_document_preview_cached`:
//! - a Document preview modal, opened from Desk mode's Docs tab or the file quick-view, and
//! - inline in the Files viewer for documents that would otherwise show as binary.
//!
//! Pages render in the shared embedded WebView (served from memory on the `aspreview`
//! protocol with a no-script, no-fetch CSP). Where the WebView isn't available (Linux), a plain
//! text rendering of the same document is shown instead.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use gpui_kit::AnyElement;
use superviser_docs::{
    DocumentPreview, is_previewable_document, preview_page_html, render_document_preview_cached,
};

use super::*;

/// Characters of plain text shown by the non-WebView fallback.
const MAX_FALLBACK_TEXT_CHARS: usize = 60_000;

static NEXT_RENDER_ID: AtomicU64 = AtomicU64::new(1);

/// A finished rendering plus lazily built light/dark pages. The page cells are shared between
/// clones because `render` works on a per-frame clone of the modal state.
#[derive(Clone, Debug)]
pub(super) struct ReadyDocPreview {
    pub(super) preview: Arc<DocumentPreview>,
    id: u64,
    light: Arc<OnceLock<Arc<str>>>,
    dark: Arc<OnceLock<Arc<str>>>,
}

impl ReadyDocPreview {
    /// `page` is the already-built page for the `dark` theme (built off the UI thread).
    fn new(rendered: RenderedDoc) -> Self {
        let (preview, dark, page) = rendered;
        let ready = Self {
            preview,
            id: NEXT_RENDER_ID.fetch_add(1, Ordering::Relaxed),
            light: Arc::new(OnceLock::new()),
            dark: Arc::new(OnceLock::new()),
        };
        let _ = if dark { &ready.dark } else { &ready.light }.set(page);
        ready
    }

    fn web_source(&self, dark: bool) -> html_preview::WebPreviewSource {
        let cell = if dark { &self.dark } else { &self.light };
        let html = cell
            .get_or_init(|| Arc::from(preview_page_html(&self.preview, dark)))
            .clone();
        html_preview::WebPreviewSource::Document {
            key: format!("{}-{}", self.id, if dark { "d" } else { "l" }),
            html,
        }
    }

    /// One-line description, e.g. "Presentation · 12 slides".
    pub(super) fn summary(&self) -> String {
        let fmt = self.preview.format;
        match fmt.unit_noun(self.preview.unit_count) {
            Some(noun) => format!("{} · {} {noun}", fmt.label(), self.preview.unit_count),
            None => fmt.label().to_string(),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum DocPreviewStatus {
    Loading,
    Ready(ReadyDocPreview),
    Failed(String),
}

impl DocPreviewStatus {
    fn ready(&self) -> Option<&ReadyDocPreview> {
        match self {
            Self::Ready(r) => Some(r),
            _ => None,
        }
    }
}

/// State of the Document preview modal (`ActiveModal::DocumentPreview`).
#[derive(Clone, Debug)]
pub(super) struct DocPreviewModal {
    pub(super) path: PathBuf,
    pub(super) rel_path: String,
    pub(super) status: DocPreviewStatus,
    gen_id: u64,
}

/// Inline document preview state for the file shown in the Files viewer.
#[derive(Clone, Debug)]
pub(super) struct ViewedDocPreview {
    pub(super) status: DocPreviewStatus,
    /// Show the raw text instead (only offered for text-based formats such as CSV and RTF).
    pub(super) show_source: bool,
}

/// Whether the Files viewer / quick view should render `path` as a document preview.
pub(super) fn wants_document_preview(path: &str) -> bool {
    is_previewable_document(Path::new(path))
}

/// A rendering plus its page for one theme: `(preview, dark, page)`.
type RenderedDoc = (Arc<DocumentPreview>, bool, Arc<str>);

/// Renders `path` (cached by path + mtime) and builds its page for the current theme off the
/// UI thread.
fn render_off_thread(
    chat: &ChatWindow,
    path: PathBuf,
    cx: &Context<ChatWindow>,
) -> tokio::sync::oneshot::Receiver<Result<RenderedDoc, String>> {
    let dark = cx.theme().mode == ThemeMode::Dark;
    let (tx, rx) = tokio::sync::oneshot::channel();
    chat.backend.tokio.spawn_blocking(move || {
        let res = render_document_preview_cached(&path)
            .map(|preview| {
                let page: Arc<str> = Arc::from(preview_page_html(&preview, dark));
                (preview, dark, page)
            })
            .map_err(|e| format!("{e:#}"));
        let _ = tx.send(res);
    });
    rx
}

impl ChatWindow {
    /// Absolute path for a project-relative path in the active chat's root.
    fn doc_preview_abs_path(&self, path: &str) -> Option<PathBuf> {
        let p = Path::new(path);
        if p.is_absolute() {
            return Some(p.to_path_buf());
        }
        self.project_root().map(|root| root.join(p))
    }

    /// Opens the Document preview modal for `path` and renders it off the UI thread.
    pub(super) fn open_document_preview(
        &mut self,
        path: PathBuf,
        rel_path: String,
        cx: &mut Context<Self>,
    ) {
        let gen_id = NEXT_RENDER_ID.fetch_add(1, Ordering::Relaxed);
        self.active_modal = Some(ActiveModal::DocumentPreview(Box::new(DocPreviewModal {
            path: path.clone(),
            rel_path,
            status: DocPreviewStatus::Loading,
            gen_id,
        })));
        cx.notify();
        let rx = render_off_thread(self, path, cx);
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                if let Some(ActiveModal::DocumentPreview(modal)) = this.active_modal.as_mut()
                    && modal.gen_id == gen_id
                {
                    modal.status = match res {
                        Ok(rendered) => DocPreviewStatus::Ready(ReadyDocPreview::new(rendered)),
                        Err(e) => DocPreviewStatus::Failed(e),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Opens the Document preview modal for a project-relative path (file quick-view links).
    pub(super) fn open_project_document_preview(
        &mut self,
        rel_path: String,
        cx: &mut Context<Self>,
    ) {
        match self.doc_preview_abs_path(&rel_path) {
            Some(abs) => self.open_document_preview(abs, rel_path, cx),
            None => self.show_toast("Open a project to preview documents.".into(), None, cx),
        }
    }

    /// Starts rendering the inline preview for the file now open in the Files viewer, when it is
    /// a previewable document. Binary formats show the preview; text formats start on source.
    pub(super) fn start_viewed_file_doc_preview(&mut self, cx: &mut Context<Self>) {
        let Some(viewed) = self.viewed_file.as_ref() else {
            return;
        };
        if !wants_document_preview(&viewed.path) {
            return;
        }
        let rel = viewed.path.clone();
        let show_source = !viewed.is_binary;
        let Some(abs) = self.doc_preview_abs_path(&rel) else {
            return;
        };
        if let Some(v) = self.viewed_file.as_mut() {
            v.doc_preview = Some(ViewedDocPreview {
                status: DocPreviewStatus::Loading,
                show_source,
            });
        }
        let req_gen = self.file_viewer_gen;
        let rx = render_off_thread(self, abs, cx);
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.file_viewer_gen != req_gen {
                    return;
                }
                if let Some(v) = this.viewed_file.as_mut()
                    && v.path == rel
                    && let Some(doc) = v.doc_preview.as_mut()
                {
                    doc.status = match res {
                        Ok(rendered) => DocPreviewStatus::Ready(ReadyDocPreview::new(rendered)),
                        Err(e) => DocPreviewStatus::Failed(e),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Whether a document preview should own the embedded WebView this frame. Called from
    /// `render` so the shared host isn't hidden underneath an active document preview.
    pub(super) fn doc_preview_webview_wanted(
        &self,
        show_unified_right_dock: bool,
        any_modal_over_preview: bool,
    ) -> bool {
        if !html_preview::NativeHtmlPreview::is_supported() {
            return false;
        }
        if let Some(ActiveModal::DocumentPreview(modal)) = self.active_modal.as_ref() {
            return modal.status.ready().is_some();
        }
        show_unified_right_dock
            && !any_modal_over_preview
            && self.active_right_dock_tab() == file_viewer::RightDockTab::Files
            && self.viewed_file.as_ref().is_some_and(|v| {
                v.doc_preview
                    .as_ref()
                    .is_some_and(|d| !d.show_source && d.status.ready().is_some())
            })
    }

    /// The rendered page (WebView) or its plain-text fallback.
    fn render_doc_preview_surface(
        &self,
        ready: &ReadyDocPreview,
        p: crate::theme::Palette,
        is_dark: bool,
        id: &'static str,
    ) -> AnyElement {
        if html_preview::NativeHtmlPreview::is_supported() {
            if !self.doc_preview_webview_active {
                return div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .bg(p.bg)
                    .into_any_element();
            }
            let source = ready.web_source(is_dark);
            let host = self.html_preview_host.clone();
            let tokio_handle = self.backend.tokio.handle().clone();
            let bus = self.backend.app.bus.clone();
            let data_dir = Some(self.backend.app.paths.data.join("webview"));
            return div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .bg(p.bg)
                .child(
                    canvas(
                        move |bounds, _, _| bounds,
                        move |bounds, _, window, cx| {
                            html_preview::NativeHtmlPreview::sync_or_defer(
                                &host,
                                window,
                                cx,
                                bounds,
                                &source,
                                tokio_handle.clone(),
                                bus.clone(),
                                data_dir.clone(),
                            );
                        },
                    )
                    .size_full(),
                )
                .into_any_element();
        }
        let preview = &ready.preview;
        let mut text = preview.plain_text.clone();
        if text.chars().count() > MAX_FALLBACK_TEXT_CHARS {
            text = text.chars().take(MAX_FALLBACK_TEXT_CHARS).collect();
            text.push_str("\n\n…");
        }
        if text.trim().is_empty() {
            text = "No text to show.".to_string();
        }
        div()
            .id(id)
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .p_4()
            .child(
                v_flex()
                    .gap_2()
                    .children(
                        preview
                            .notices
                            .iter()
                            .map(|n| div().text_xs().text_color(p.muted).child(n.clone())),
                    )
                    .child(div().text_sm().text_color(p.text).child(text)),
            )
            .into_any_element()
    }

    fn render_doc_status_message(
        &self,
        msg: String,
        p: crate::theme::Palette,
        error: bool,
    ) -> AnyElement {
        v_flex()
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                div()
                    .max_w(px(520.0))
                    .text_sm()
                    .text_color(if error { p.bad } else { p.muted })
                    .child(msg),
            )
            .into_any_element()
    }

    /// Inline preview body for the Files viewer, or `None` to show the normal text/binary view.
    pub(super) fn render_viewed_file_doc_preview(
        &self,
        p: crate::theme::Palette,
        is_dark: bool,
    ) -> Option<AnyElement> {
        let doc = self.viewed_file.as_ref()?.doc_preview.as_ref()?;
        if doc.show_source {
            return None;
        }
        Some(match &doc.status {
            DocPreviewStatus::Loading => {
                self.render_doc_status_message("Rendering preview…".into(), p, false)
            }
            DocPreviewStatus::Failed(e) => {
                self.render_doc_status_message(format!("Couldn't preview this file: {e}"), p, true)
            }
            DocPreviewStatus::Ready(ready) => {
                self.render_doc_preview_surface(ready, p, is_dark, "files-doc-preview-fallback")
            }
        })
    }

    /// Preview/Source toggle for text-based documents in the Files viewer header.
    pub(super) fn render_viewed_file_doc_toggle(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let viewed = self.viewed_file.as_ref()?;
        let doc = viewed.doc_preview.as_ref()?;
        if viewed.is_binary {
            return None;
        }
        let show_source = doc.show_source;
        Some(
            Button::new("file-viewer-doc-toggle")
                .ghost()
                .xsmall()
                .icon(if show_source {
                    IconName::Eye
                } else {
                    IconName::Code
                })
                .label(if show_source { "Preview" } else { "Source" })
                .tooltip(if show_source {
                    "Show the rendered document"
                } else {
                    "Show the raw text"
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(doc) = this
                        .viewed_file
                        .as_mut()
                        .and_then(|v| v.doc_preview.as_mut())
                    {
                        doc.show_source = !doc.show_source;
                    }
                    cx.notify();
                }))
                .into_any_element(),
        )
    }

    /// Full-window Document preview modal.
    pub(super) fn render_document_preview_modal(
        &self,
        modal: &DocPreviewModal,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let file_name = modal
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| modal.rel_path.clone());
        let ready = modal.status.ready();
        let title = ready
            .and_then(|r| r.preview.title.clone())
            .unwrap_or_else(|| file_name.clone());
        let meta = match ready {
            Some(r) => format!("{}  ·  {}", r.summary(), modal.rel_path),
            None => modal.rel_path.clone(),
        };
        let open_path = modal.path.clone();
        let body = match &modal.status {
            DocPreviewStatus::Loading => {
                self.render_doc_status_message(format!("Rendering {file_name}…"), p, false)
            }
            DocPreviewStatus::Failed(e) => self.render_doc_status_message(
                format!("Couldn't preview this document: {e}"),
                p,
                true,
            ),
            DocPreviewStatus::Ready(ready) => {
                self.render_doc_preview_surface(ready, p, is_dark, "doc-preview-modal-fallback")
            }
        };

        div()
            .id("doc-preview-modal-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .bg(hsla(0.0, 0.0, 0.0, if is_dark { 0.56 } else { 0.36 }))
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .on_click(cx.listener(|this, _, window, cx| {
                this.active_modal = None;
                this.focus_composer(window, cx);
                cx.notify();
            }))
            .child(
                v_flex()
                    .id("doc-preview-modal-card")
                    .size_full()
                    .max_w(px(1100.0))
                    .rounded(px(12.0))
                    .bg(p.bg)
                    .border_1()
                    .border_color(p.line)
                    .shadow_lg()
                    .overflow_hidden()
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .w_full()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .border_b_1()
                            .border_color(p.line)
                            .bg(p.surface_subtle)
                            .child(
                                Icon::new(IconName::FileText)
                                    .size(px(14.0))
                                    .flex_shrink_0()
                                    .text_color(p.accent),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .truncate()
                                            .child(title),
                                    )
                                    .child(
                                        div().text_xs().text_color(p.muted).truncate().child(meta),
                                    ),
                            )
                            .child(
                                Button::new("doc-preview-open")
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::ExternalLink)
                                    .label("Open")
                                    .tooltip("Open in the default app")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(err) = presenter::open_path_in_os(&open_path) {
                                            this.show_toast(err, None, cx);
                                        }
                                    })),
                            )
                            .child(
                                Button::new("doc-preview-close")
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::Close)
                                    .tooltip("Close (Esc)")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.active_modal = None;
                                        this.focus_composer(window, cx);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(body),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use superviser_docs::PreviewFormat;

    fn ready(format: PreviewFormat, units: usize) -> ReadyDocPreview {
        let preview = Arc::new(DocumentPreview {
            format,
            title: None,
            body_html: "<p>x</p>".into(),
            unit_count: units,
            notices: Vec::new(),
            plain_text: "x".into(),
        });
        ReadyDocPreview::new((preview, false, Arc::from("light page")))
    }

    #[test]
    fn summary_names_units_with_plurals() {
        assert_eq!(
            ready(PreviewFormat::Slides, 1).summary(),
            "Presentation · 1 slide"
        );
        assert_eq!(
            ready(PreviewFormat::Spreadsheet, 3).summary(),
            "Spreadsheet · 3 sheets"
        );
        assert_eq!(ready(PreviewFormat::Word, 0).summary(), "Word document");
    }

    #[test]
    fn web_source_reuses_prebuilt_page_and_keys_by_theme() {
        let r = ready(PreviewFormat::Word, 0);
        let clone = r.clone();
        let html_preview::WebPreviewSource::Document {
            key: light_key,
            html,
        } = r.web_source(false)
        else {
            panic!("document source")
        };
        assert_eq!(&*html, "light page");
        let html_preview::WebPreviewSource::Document {
            key: dark_key,
            html: dark,
        } = clone.web_source(true)
        else {
            panic!("document source")
        };
        assert_ne!(light_key, dark_key);
        assert!(dark.contains(superviser_docs::PREVIEW_PAGE_CSP));
        // The dark page built through the clone is shared with the original.
        let html_preview::WebPreviewSource::Document {
            html: dark_again, ..
        } = r.web_source(true)
        else {
            panic!("document source")
        };
        assert!(Arc::ptr_eq(&dark, &dark_again));
    }

    #[test]
    fn previews_office_formats_but_not_pdf_or_code() {
        assert!(wants_document_preview("docs/plan.docx"));
        assert!(wants_document_preview("deck.PPSX"));
        assert!(wants_document_preview("notes.rtf"));
        assert!(!wants_document_preview("report.pdf"));
        assert!(!wants_document_preview("src/main.rs"));
    }
}
