//! Threads an agent started with `thread_create` stay linked to the thread that started them,
//! in the same project or another one (see `superviser_backend::thread_family`):
//! "↳ from …" and child counts in the sidebar and header, a notice in the parent when a child
//! waits for an approval or answer, and notes when a child finishes or fails.

use gpui_kit::AnyElement;
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use superviser_backend::thread_family::{ChatParentLink, ChildOutcome};

use super::*;

/// The chat engine behind a harness key (`"builtin"`, `"claude"`, …).
pub(super) fn engine_for_harness(key: &str) -> ChatEngine {
    match key {
        "antigravity" => ChatEngine::Subscription(SubscriptionProvider::Antigravity),
        "claude" => ChatEngine::Subscription(SubscriptionProvider::Claude),
        "codex" => ChatEngine::Subscription(SubscriptionProvider::Codex),
        "opencode-go" => ChatEngine::Subscription(SubscriptionProvider::OpenCodeGo),
        "opencode" => ChatEngine::OpenCode,
        "entropy" => ChatEngine::EntropySidecar,
        _ => ChatEngine::Builtin,
    }
}

/// Shortens a title for a one-line label.
pub(super) fn short_title(title: &str, max: usize) -> String {
    let t = title.trim();
    if t.chars().count() <= max {
        return t.to_string();
    }
    let mut out: String = t.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// "2 threads" / "1 thread".
pub(super) fn child_count_label(n: usize) -> String {
    format!("{n} thread{}", if n == 1 { "" } else { "s" })
}

/// A child thread waiting on the user, for the notice in its parent.
#[derive(Clone)]
pub(super) struct ChildAttention {
    pub project_id: String,
    pub session_id: String,
    pub title: String,
    pub question: bool,
}

impl ChatWindow {
    /// A thread's title from the loaded list, else its custom title.
    pub(super) fn thread_title_for(&self, project_id: &str, session_id: &str) -> Option<String> {
        self.sessions
            .iter()
            .find(|s| s.project_id == project_id && s.id == session_id)
            .map(|s| self.display_session_title(s))
            .or_else(|| self.backend.app.chat_title(project_id, session_id))
    }

    /// The engine of a listed thread, else the given harness's, else built-in.
    fn engine_for_thread(&self, project_id: &str, session_id: &str, harness: &str) -> ChatEngine {
        self.sessions
            .iter()
            .find(|s| s.project_id == project_id && s.id == session_id)
            .map(|s| s.engine)
            .or_else(|| {
                (!harness.is_empty()).then(|| engine_for_harness(harness))
            })
            .or_else(|| {
                self.backend
                    .app
                    .threads
                    .mirrored_harness(project_id, session_id)
                    .map(|h| engine_for_harness(&h))
            })
            .unwrap_or(ChatEngine::Builtin)
    }

    /// Opens a thread that may live in another project.
    pub(super) fn open_linked_thread(
        &mut self,
        project_id: String,
        session_id: String,
        harness: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let engine = self.engine_for_thread(&project_id, &session_id, harness);
        self.open_session(project_id, session_id, engine, window, cx);
    }

    /// The thread that started `(project, session)` and its title.
    pub(super) fn thread_parent_of(
        &self,
        project_id: &str,
        session_id: &str,
    ) -> Option<(ChatParentLink, String)> {
        let link = self.backend.app.chat_parent(project_id, session_id)?;
        let title = self
            .thread_title_for(&link.project_id, &link.session_id)
            .unwrap_or_else(|| "another thread".into());
        Some((link, title))
    }

    fn active_thread_key(&self) -> Option<(String, String)> {
        self.selected_project.clone().zip(self.active_session.clone())
    }

    /// Children of the thread on screen (any depth) that wait for an approval or an answer.
    pub(super) fn child_threads_needing_attention(&self) -> Vec<ChildAttention> {
        let Some((pid, sid)) = self.active_thread_key() else {
            return Vec::new();
        };
        self.backend
            .app
            .chat_descendants(&pid, &sid)
            .into_iter()
            .filter_map(|(cp, cs)| {
                let approval = self
                    .pending_approvals_by_session
                    .get(&cs)
                    .is_some_and(|l| !l.is_empty());
                let question = self.pending_user_questions_by_session.contains_key(&cs);
                (approval || question).then(|| ChildAttention {
                    title: self
                        .thread_title_for(&cp, &cs)
                        .unwrap_or_else(|| "child thread".into()),
                    project_id: cp,
                    session_id: cs,
                    question: question && !approval,
                })
            })
            .collect()
    }

    /// Stops the running turns of every thread started (directly or not) by `(pid, sid)`.
    pub(super) fn stop_child_threads(&self, project_id: &str, session_id: &str) {
        if self.backend.app.chat_children(project_id, session_id).is_empty() {
            return;
        }
        let app = self.backend.app.clone();
        let pid = project_id.to_string();
        let sid = session_id.to_string();
        self.backend.tokio.spawn(async move {
            let n = superviser_backend::thread_family::stop_descendant_turns(&app, &pid, &sid).await;
            if n > 0 {
                tracing::info!("stopped {n} child thread turn(s) with {pid}/{sid}");
            }
        });
    }

    /// A child thread's turn ended: tell the parent, when it is on screen.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_child_settled(
        &mut self,
        parent_project_id: String,
        parent_session_id: String,
        child_project_id: String,
        child_session_id: String,
        title: String,
        outcome: ChildOutcome,
        detail: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.refresh_sessions(cx);
        let on_screen = self.selected_project.as_deref() == Some(parent_project_id.as_str())
            && self.active_session.as_deref() == Some(parent_session_id.as_str());
        if !on_screen {
            return;
        }
        let mut text = format!("Child thread “{}” {}", short_title(&title, 60), outcome.verb());
        if let Some(d) = detail.filter(|d| !d.trim().is_empty()) {
            text.push_str(": ");
            text.push_str(&short_title(&d, 160));
        } else {
            text.push('.');
        }
        let engine = self.engine_for_thread(&child_project_id, &child_session_id, "");
        self.git_notice = Some(GitNotice {
            text,
            url: None,
            is_error: outcome == ChildOutcome::Failed,
            thread_link: Some((child_project_id, child_session_id, engine)),
            thread_link_label: Some("Open Thread →".into()),
        });
        cx.notify();
    }

    /// In a parent thread: a notice for each child waiting on an approval or an answer.
    pub(super) fn render_child_attention_banner(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let waiting = self.child_threads_needing_attention();
        if waiting.is_empty() {
            return None;
        }
        Some(
            v_flex()
                .id("child-attention-banner")
                .flex_shrink_0()
                .px_4()
                .py_1p5()
                .gap_1()
                .bg(p.warn.opacity(0.10))
                .border_t_1()
                .border_b_1()
                .border_color(p.warn.opacity(0.55))
                .children(waiting.into_iter().enumerate().map(|(i, child)| {
                    let what = if child.question {
                        "has a question for you"
                    } else {
                        "is waiting for your approval"
                    };
                    let pid = child.project_id.clone();
                    let sid = child.session_id.clone();
                    h_flex()
                        .w_full()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    Icon::new(IconName::TriangleAlert)
                                        .size(px(12.0))
                                        .flex_shrink_0()
                                        .text_color(p.warn),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .text_color(p.text)
                                        .child(format!(
                                            "Child thread “{}” {what}.",
                                            crate::broadcast::shown(&short_title(&child.title, 60))
                                        )),
                                ),
                        )
                        .child(
                            Button::new(("child-attention-open", i))
                                .xsmall()
                                .label("Open →")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_linked_thread(pid.clone(), sid.clone(), "", window, cx);
                                })),
                        )
                        .into_any_element()
                }))
                .into_any_element(),
        )
    }

    /// Header chips for the thread on screen: "↳ from <parent>" and its child threads.
    pub(super) fn render_thread_family_header(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some((pid, sid)) = self.active_thread_key() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some((link, title)) = self.thread_parent_of(&pid, &sid) {
            let project_note = (link.project_id != pid)
                .then(|| {
                    self.backend
                        .app
                        .project(&link.project_id)
                        .map(|proj| format!(" in {}", proj.name))
                })
                .flatten()
                .unwrap_or_default();
            let tip = format!("Started by “{title}”{project_note}. Click to open it.");
            let label = format!("↳ from {}", crate::broadcast::shown(&short_title(&title, 28)));
            out.push(
                Button::new("header-thread-parent")
                    .ghost()
                    .xsmall()
                    .label(label)
                    .tooltip(tip)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_linked_thread(
                            link.project_id.clone(),
                            link.session_id.clone(),
                            &link.harness,
                            window,
                            cx,
                        );
                    }))
                    .into_any_element(),
            );
        }
        let children = self.backend.app.chat_children(&pid, &sid);
        if !children.is_empty() {
            let items: Vec<(String, String, String)> = children
                .into_iter()
                .map(|(cp, cs)| {
                    let mut title = self
                        .thread_title_for(&cp, &cs)
                        .unwrap_or_else(|| "child thread".into());
                    if cp != pid
                        && let Some(proj) = self.backend.app.project(&cp)
                    {
                        title = format!("{title} · {}", proj.name);
                    }
                    (cp, cs, title)
                })
                .collect();
            let view = cx.entity().downgrade();
            out.push(
                Button::new("header-thread-children")
                    .ghost()
                    .xsmall()
                    .icon(IconName::GitBranch)
                    .label(child_count_label(items.len()))
                    .tooltip("Threads started from this one")
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                        for (cp, cs, title) in &items {
                            let view = view.clone();
                            let (cp, cs) = (cp.clone(), cs.clone());
                            menu = menu.item(
                                PopupMenuItem::new(short_title(
                                    &crate::broadcast::shown(title),
                                    60,
                                ))
                                .icon(IconName::MessageSquare)
                                .on_click(move |_, window, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        this.open_linked_thread(
                                            cp.clone(),
                                            cs.clone(),
                                            "",
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                            );
                        }
                        menu
                    })
                    .into_any_element(),
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_read_naturally() {
        assert_eq!(child_count_label(1), "1 thread");
        assert_eq!(child_count_label(3), "3 threads");
        assert_eq!(short_title("  Fix the CI  ", 40), "Fix the CI");
        assert_eq!(short_title("abcdefghij", 5), "abcd…");
        assert_eq!(engine_for_harness("claude"), ChatEngine::Subscription(SubscriptionProvider::Claude));
        assert_eq!(engine_for_harness("builtin"), ChatEngine::Builtin);
        assert_eq!(engine_for_harness(""), ChatEngine::Builtin);
    }
}
