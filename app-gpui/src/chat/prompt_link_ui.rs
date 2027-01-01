//! Prompt links in the Chat window: opening a `superviser://` link as a draft (never sent), the
//! "review before sending" banner, and copying links from the composer or a sent message.
//!
//! A link only ever puts text in the composer and, for new drafts, picks a known project and an
//! installed model. It never sends and never touches permissions, approvals, sandbox, isolation,
//! branch, worktree, tools, MCP servers, or the harness.

use super::*;
use crate::prompt_link::{
    self, ProjectCandidate, ProjectMatch, PromptLink, PromptLinkError, PromptLinkTarget,
};
use crate::theme::Palette;
use gpui_kit::AnyElement;

/// How long a thread link waits for the thread list to load (e.g. when the link launched the app).
const THREAD_WAIT: Duration = Duration::from_secs(15);
const THREAD_POLL: Duration = Duration::from_millis(300);
/// Sending is refused this long after a link fills the composer, so an Enter typed in another
/// app just as the link brings Chat to the front can't send the link's draft.
const SEND_GRACE: Duration = Duration::from_millis(1500);

#[derive(Default)]
pub(super) struct PromptLinkState {
    /// Bumped per incoming link so a slow thread lookup never applies over a newer link.
    generation: u64,
    notice: Option<PromptLinkNotice>,
    /// When a link last put text in the composer (see [`SEND_GRACE`]).
    prefilled_at: Option<std::time::Instant>,
}

#[derive(Clone)]
struct PromptLinkNotice {
    /// The draft the link went into; the banner only shows while that draft is on screen.
    project_id: Option<String>,
    session_id: Option<String>,
    warnings: Vec<String>,
    /// The link's prompt, held back because the composer already had a draft.
    pending_prompt: Option<String>,
}

fn quoted(s: &str) -> String {
    const MAX: usize = 60;
    let mut out: String = s.chars().take(MAX).collect();
    if s.chars().count() > MAX {
        out.push('…');
    }
    format!("“{out}”")
}

impl ChatWindow {
    /// Opens a parsed prompt link as a draft for the user to review.
    pub fn open_prompt_link(
        &mut self,
        link: Result<PromptLink, PromptLinkError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prompt_link.generation = self.prompt_link.generation.wrapping_add(1);
        let link = match link {
            Ok(link) => link,
            Err(e) => {
                self.show_toast(e.to_string(), None, cx);
                return;
            }
        };
        let mut warnings = Vec::new();
        if link.hidden_removed > 0 {
            warnings.push(format!(
                "Removed {} hidden character{} from this link.",
                link.hidden_removed,
                if link.hidden_removed == 1 { "" } else { "s" }
            ));
        }
        match link.target {
            PromptLinkTarget::New { project, model } => {
                self.open_new_prompt_link(link.prompt, project, model, warnings, window, cx);
            }
            PromptLinkTarget::Thread { id } => {
                self.open_thread_prompt_link(id, link.prompt, warnings, window, cx);
            }
        }
    }

    fn open_new_prompt_link(
        &mut self,
        prompt: String,
        project: Option<String>,
        model: Option<String>,
        mut warnings: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let projects = self.backend.app.settings.lock_or_recover().projects.clone();
        if projects.is_empty() {
            self.show_toast("Add a project folder to open prompt links.".into(), None, cx);
            return;
        }
        let fallback = self
            .selected_project
            .clone()
            .filter(|pid| projects.iter().any(|p| &p.id == pid))
            .unwrap_or_else(|| projects[0].id.clone());
        let name_of = |pid: &str| {
            projects
                .iter()
                .find(|p| p.id == pid)
                .map(|p| p.name.clone())
                .unwrap_or_default()
        };
        let project_id = match project {
            None => fallback,
            Some(query) => {
                let candidates = project_candidates(&projects);
                match prompt_link::resolve_project(&query, &candidates) {
                    ProjectMatch::Found(i) => projects[i].id.clone(),
                    ProjectMatch::NotFound => {
                        warnings.push(format!(
                            "No project matches {}, so the draft opened in {}.",
                            quoted(&query),
                            name_of(&fallback)
                        ));
                        fallback
                    }
                    ProjectMatch::Ambiguous => {
                        warnings.push(format!(
                            "Several projects match {}, so the draft opened in {}.",
                            quoted(&query),
                            name_of(&fallback)
                        ));
                        fallback
                    }
                }
            }
        };
        self.start_new_chat_in_project(project_id, window, cx);

        if let Some(query) = model {
            if self.engine.is_subscription() {
                warnings.push(format!(
                    "This chat uses {}, so the link's model {} wasn't applied.",
                    self.engine.short_label(),
                    quoted(&query)
                ));
            } else {
                let installed: Vec<(String, String)> = self
                    .backend
                    .app
                    .installed()
                    .into_iter()
                    .filter(|m| self.backend.app.fit(&m.model).is_some())
                    .map(|m| (m.id, m.model.name))
                    .collect();
                let pairs: Vec<(&str, &str)> = installed
                    .iter()
                    .map(|(id, name)| (id.as_str(), name.as_str()))
                    .collect();
                match prompt_link::resolve_model(&query, &pairs) {
                    Some(i) => self.select_model(installed[i].0.clone(), cx),
                    None => {
                        if self.selected_model.is_none() {
                            self.selected_model = Self::default_model(&self.backend);
                        }
                        let using = self
                            .selected_model
                            .as_deref()
                            .map(|id| self.model_name(id))
                            .unwrap_or_else(|| "the default model".into());
                        warnings.push(format!(
                            "Model {} isn't available here, so the draft uses {using}.",
                            quoted(&query)
                        ));
                    }
                }
            }
        }
        self.prefill_from_prompt_link(prompt, warnings, window, cx);
    }

    fn open_thread_prompt_link(
        &mut self,
        thread_id: String,
        prompt: String,
        warnings: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.try_open_thread_prompt_link(&thread_id, &prompt, &warnings, window, cx) {
            return;
        }
        // The thread list may still be loading (e.g. the link launched the app), so look again
        // for a little while before giving up.
        let generation = self.prompt_link.generation;
        let deadline = Instant::now() + THREAD_WAIT;
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(THREAD_POLL).await;
                let done = this
                    .update_in(cx, |this, window, cx| {
                        if this.prompt_link.generation != generation {
                            return true;
                        }
                        if this.try_open_thread_prompt_link(
                            &thread_id, &prompt, &warnings, window, cx,
                        ) {
                            return true;
                        }
                        if Instant::now() >= deadline {
                            this.show_toast(
                                "Couldn't find the thread this prompt link points to.".into(),
                                None,
                                cx,
                            );
                            return true;
                        }
                        false
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
            }
        })
        .detach();
    }

    fn try_open_thread_prompt_link(
        &mut self,
        thread_id: &str,
        prompt: &str,
        warnings: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.open_thread_by_id(thread_id, window, cx) {
            return false;
        }
        if prompt.is_empty() {
            // A bare thread link only opens the thread.
            if !warnings.is_empty() {
                self.show_toast(warnings.join(" "), None, cx);
            }
            return true;
        }
        self.prefill_from_prompt_link(prompt.to_string(), warnings.to_vec(), window, cx);
        true
    }

    /// Copies a `superviser://thread/<id>` link. Pasting it into a composer attaches the thread
    /// as a reference; opening it elsewhere opens the thread.
    pub(super) fn copy_thread_link(&mut self, thread_id: &str, cx: &mut Context<Self>) {
        let url = prompt_link::build_thread_open_link(thread_id);
        if prompt_link::thread_open_link_id(&url).is_none() {
            self.show_toast("This thread can't be copied as a link.".into(), None, cx);
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(url));
        self.show_toast("Thread copied".into(), None, cx);
    }

    /// A pasted thread link for a listed thread becomes a thread reference in the composer.
    pub(super) fn attach_pasted_thread_link(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let Some(id) = prompt_link::thread_open_link_id(text) else {
            return false;
        };
        let Some(s) = self.sessions.iter().find(|s| s.id == id) else {
            return false;
        };
        let thread = ReferencedThread {
            project_id: s.project_id.clone(),
            project_name: s.project_name.clone(),
            session_id: s.id.clone(),
            title: self.display_session_title(s),
            harness: s.engine.harness_key().to_string(),
            worktree_branch: s.worktree_branch.clone(),
        };
        self.attach_referenced_thread(thread, cx);
        true
    }

    /// Opens a listed thread by id (unless it's already open); `false` if it isn't listed.
    fn open_thread_by_id(&mut self, thread_id: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((project_id, session_id, engine)) = self
            .sessions
            .iter()
            .find(|s| s.id == thread_id)
            .map(|s| (s.project_id.clone(), s.id.clone(), s.engine))
        else {
            return false;
        };
        let already_open = self.selected_project.as_deref() == Some(project_id.as_str())
            && self.active_session.as_deref() == Some(session_id.as_str())
            && self.engine == engine;
        if !already_open {
            self.open_session(project_id, session_id, engine, window, cx);
        }
        true
    }

    /// A click on a desktop notification about a thread: open it, waiting a little for the
    /// thread list when the click launched the app.
    pub fn open_thread_from_notification(
        &mut self,
        thread_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.open_thread_by_id(&thread_id, window, cx) {
            return;
        }
        let deadline = Instant::now() + THREAD_WAIT;
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(THREAD_POLL).await;
                let done = this
                    .update_in(cx, |this, window, cx| {
                        this.open_thread_by_id(&thread_id, window, cx)
                            || Instant::now() >= deadline
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
            }
        })
        .detach();
    }

    /// Puts the link's prompt in the composer, or holds it for confirmation when the composer
    /// already has a different draft. Never sends.
    fn prefill_from_prompt_link(
        &mut self,
        prompt: String,
        warnings: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.composer.read(cx).value().to_string();
        let pending_prompt = if current.trim().is_empty() || current.trim() == prompt.trim() {
            self.set_composer_from_prompt_link(prompt, window, cx);
            None
        } else {
            Some(prompt)
        };
        self.prompt_link.notice = Some(PromptLinkNotice {
            project_id: self.selected_project.clone(),
            session_id: self.active_session.clone(),
            warnings,
            pending_prompt,
        });
        self.focus_composer(window, cx);
        cx.notify();
    }

    fn set_composer_from_prompt_link(
        &mut self,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prompt_history_idx = None;
        self.prompt_history_draft = None;
        self.prompt_link.prefilled_at = Some(std::time::Instant::now());
        self.composer
            .update(cx, |s, cx| s.set_value(prompt, window, cx));
    }

    /// True right after a link filled the composer; `send_current` then ignores the send.
    pub(super) fn prompt_link_send_held(&self) -> bool {
        self.prompt_link
            .prefilled_at
            .is_some_and(|at| at.elapsed() < SEND_GRACE)
    }

    fn replace_draft_from_prompt_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self
            .prompt_link
            .notice
            .as_mut()
            .and_then(|n| n.pending_prompt.take())
        else {
            return;
        };
        self.set_composer_from_prompt_link(prompt, window, cx);
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// The notice for the draft on screen. It hides once that draft is sent or cleared.
    fn visible_prompt_link_notice(&self, cx: &App) -> Option<&PromptLinkNotice> {
        self.prompt_link.notice.as_ref().filter(|n| {
            n.project_id == self.selected_project
                && n.session_id == self.active_session
                && (n.pending_prompt.is_some()
                    || !self.composer.read(cx).value().trim().is_empty())
        })
    }

    /// The "opened from a prompt link" banner above the composer.
    pub(super) fn render_prompt_link_banner(
        &self,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let notice = self.visible_prompt_link_notice(cx)?;
        let has_warnings = !notice.warnings.is_empty();
        let tone = if has_warnings { p.warn } else { p.accent };
        let headline = if notice.pending_prompt.is_some() {
            "A prompt link wants to replace your draft. It won't be sent."
        } else {
            "Opened from a prompt link. Review it before sending."
        };
        let actions = if notice.pending_prompt.is_some() {
            h_flex()
                .flex_shrink_0()
                .gap_1()
                .items_center()
                .child(
                    Button::new("prompt-link-replace")
                        .primary()
                        .xsmall()
                        .label("Replace draft")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.replace_draft_from_prompt_link(window, cx);
                        })),
                )
                .child(
                    Button::new("prompt-link-keep")
                        .ghost()
                        .xsmall()
                        .label("Keep my draft")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.prompt_link.notice = None;
                            cx.notify();
                        })),
                )
        } else {
            h_flex().flex_shrink_0().child(
                Button::new("prompt-link-dismiss")
                    .ghost()
                    .xsmall()
                    .label("×")
                    .tooltip("Dismiss")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.prompt_link.notice = None;
                        cx.notify();
                    })),
            )
        };
        Some(
            h_flex()
                .id("prompt-link-banner")
                .flex_shrink_0()
                .px_4()
                .py_2()
                .gap_2()
                .items_center()
                .justify_between()
                .bg(tone.opacity(0.12))
                .border_t_1()
                .border_b_1()
                .border_color(tone.opacity(0.7))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1p5()
                        .items_start()
                        .child(
                            Icon::new(if has_warnings {
                                IconName::TriangleAlert
                            } else {
                                IconName::Link2
                            })
                            .size(px(13.0))
                            .flex_shrink_0()
                            .mt(px(1.0))
                            .text_color(tone),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .text_xs()
                                .child(div().text_color(p.text).child(headline))
                                .children(notice.warnings.iter().map(|w| {
                                    div().text_color(p.muted).child(w.clone())
                                })),
                        ),
                )
                .child(actions)
                .into_any_element(),
        )
    }

    /// The `project` value for a link from the current chat: a unique name, else the id.
    fn prompt_link_project_value(&self) -> Option<String> {
        let pid = self.selected_project.as_deref()?;
        let projects = self.backend.app.settings.lock_or_recover().projects.clone();
        let candidates = project_candidates(&projects);
        let index = projects.iter().position(|p| p.id == pid)?;
        Some(prompt_link::project_link_value(index, &candidates).to_string())
    }

    /// Copies a `superviser://new` link for the composer's draft, optionally with the current
    /// project and (local) model.
    pub(super) fn copy_prompt_link_from_draft(&mut self, with_context: bool, cx: &mut Context<Self>) {
        let draft = self.composer.read(cx).value().to_string();
        let project = with_context.then(|| self.prompt_link_project_value()).flatten();
        // Subscription harnesses pick models their own way, so only local model ids go in links.
        let model = (with_context && !self.engine.is_subscription())
            .then(|| self.selected_model.clone())
            .flatten();
        match prompt_link::build_new_link(&draft, project.as_deref(), model.as_deref()) {
            Ok(url) => {
                cx.write_to_clipboard(ClipboardItem::new_string(url));
                let message = match (project.is_some(), model.is_some()) {
                    (true, true) => "Copied prompt link with project and model",
                    (true, false) => "Copied prompt link with project",
                    (false, true) => "Copied prompt link with model",
                    (false, false) => "Copied prompt link",
                };
                self.show_toast(message.into(), None, cx);
            }
            Err(e) => self.show_toast(e.to_string(), None, cx),
        }
    }

    /// Copies a `superviser://thread/<id>` link that puts the composer's draft in this thread.
    pub(super) fn copy_thread_prompt_link_from_draft(&mut self, cx: &mut Context<Self>) {
        let Some(thread_id) = self.active_session.clone() else {
            return;
        };
        let draft = self.composer.read(cx).value().to_string();
        match prompt_link::build_thread_link(&thread_id, &draft) {
            // Only hand out links this app will accept again.
            Ok(url) if prompt_link::parse(&url).is_ok() => {
                cx.write_to_clipboard(ClipboardItem::new_string(url));
                self.show_toast("Copied prompt link to this thread".into(), None, cx);
            }
            Ok(_) => self.show_toast("This thread can't be opened from a link.".into(), None, cx),
            Err(e) => self.show_toast(e.to_string(), None, cx),
        }
    }

    /// Copies a `superviser://new` link that opens `text` (a sent message) as a new draft.
    pub(super) fn copy_prompt_link_for_message(
        &mut self,
        text: &str,
        copied_id: usize,
        cx: &mut Context<Self>,
    ) {
        match prompt_link::build_new_link(text, None, None) {
            Ok(url) => {
                cx.write_to_clipboard(ClipboardItem::new_string(url));
                self.mark_block_copied(copied_id, cx);
            }
            Err(e) => self.show_toast(e.to_string(), None, cx),
        }
    }
}

fn project_candidates(projects: &[Project]) -> Vec<ProjectCandidate<'_>> {
    projects
        .iter()
        .map(|p| ProjectCandidate {
            id: &p.id,
            name: &p.name,
            folders: p.folders.iter().map(|f| f.path.as_path()).collect(),
        })
        .collect()
}
