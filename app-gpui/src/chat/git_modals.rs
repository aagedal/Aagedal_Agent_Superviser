//! Host-side Git/PR status & panels, projects popout, new-chat modal, and shortcuts help.

use super::*;

impl ChatWindow {
    // --- Host-side Git & GitHub PR actions (outside the agent's sandbox) ---

    /// Effective working root for the active chat (its linked Git worktree when attached,
    /// otherwise the selected project's main folder).
    pub(super) fn project_root(&self) -> Option<std::path::PathBuf> {
        let pid = self.selected_project.as_deref()?;
        self.backend
            .app
            .effective_chat_root(pid, self.active_session.as_deref())
    }

    /// Returns the linked Git worktree attached to the currently open chat, if any.
    pub(super) fn active_chat_worktree(&self) -> Option<ChatWorktree> {
        let pid = self.selected_project.as_deref()?;
        let sid = self.active_session.as_deref()?;
        self.backend.app.chat_worktree(pid, sid)
    }

    pub(super) fn refresh_git(&mut self, check_pr: bool, cx: &mut Context<Self>) {
        let Some(root) = self.project_root() else {
            self.git_status = None;
            self.git_branches.clear();
            cx.notify();
            return;
        };
        self.git_gen += 1;
        let mine = self.git_gen;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let root_task = root.clone();
        self.backend.tokio.spawn(async move {
            let st = git::status(&root_task).await;
            let branches = if st.is_repo {
                git::list_branches(&root_task).await.unwrap_or_default()
            } else {
                Vec::new()
            };
            let _ = tx.send((st, branches));
        });
        cx.spawn(async move |this, cx| {
            let Ok((mut st, branches)) = rx.await else {
                return;
            };
            let should_check_pr =
                check_pr && st.is_repo && st.has_remote && st.gh_available && !st.detached;
            let _ = this.update(cx, |this, cx| {
                if this.git_gen != mine {
                    return;
                }
                // Preserve known PR info on the same branch during fast local refreshes.
                if !should_check_pr
                    && let Some(prev) = &this.git_status
                    && prev.branch == st.branch
                {
                    st.open_pr = prev.open_pr.clone();
                }
                this.git_branches = branches;
                this.git_status = if st.is_repo { Some(st) } else { None };
                cx.notify();
            });
            if should_check_pr {
                let (pr_tx, pr_rx) = tokio::sync::oneshot::channel();
                let tokio_handle = this
                    .update(cx, |this, _| this.backend.tokio.handle().clone())
                    .ok();
                if let Some(handle) = tokio_handle {
                    handle.spawn(async move {
                        let pr = git::current_pr(&root).await;
                        let _ = pr_tx.send(pr);
                    });
                    if let Ok(pr) = pr_rx.await {
                        let _ = this.update(cx, |this, cx| {
                            if this.git_gen != mine {
                                return;
                            }
                            if let Some(gs) = &mut this.git_status {
                                gs.open_pr = pr;
                            }
                            cx.notify();
                        });
                    }
                }
            }
        })
        .detach();
    }

    pub(super) fn run_git_init(&mut self, cx: &mut Context<Self>) {
        if self.git_busy.is_some() {
            return;
        }
        let Some(root) = self.project_root() else {
            return;
        };
        self.git_busy = Some("Initializing Git…".into());
        self.git_notice = None;
        cx.notify();
        let origin_project = self.selected_project.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::init_repo(&root, true, true)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.git_busy = None;
                if this.selected_project == origin_project {
                    match res {
                        Ok(Ok(msg)) => {
                            this.git_notice = Some(GitNotice {
                                text: msg,
                                url: None,
                                is_error: false,
                            });
                            this.refresh_git(true, cx);
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice {
                                text: err,
                                url: None,
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn run_checkout_branch(
        &mut self,
        branch: String,
        create_new: bool,
        cx: &mut Context<Self>,
    ) {
        if self.git_busy.is_some() {
            return;
        }
        let Some(root) = self.project_root() else {
            return;
        };
        self.git_busy = Some(if create_new {
            format!("Creating `{branch}`…")
        } else {
            format!("Switching to `{branch}`…")
        });
        self.git_notice = None;
        cx.notify();
        let origin_project = self.selected_project.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::checkout_branch(&root, &branch, create_new)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.git_busy = None;
                if this.selected_project == origin_project {
                    match res {
                        Ok(Ok(name)) => {
                            this.git_notice = Some(GitNotice {
                                text: if create_new {
                                    format!("Created and switched to `{name}`.")
                                } else {
                                    format!("Switched to branch `{name}`.")
                                },
                                url: None,
                                is_error: false,
                            });
                            this.refresh_git(true, cx);
                            if this.show_diff_drawer {
                                this.refresh_diff_drawer(cx);
                            }
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice {
                                text: err,
                                url: None,
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn run_git_pull(&mut self, cx: &mut Context<Self>) {
        if self.git_busy.is_some() {
            return;
        }
        let Some(root) = self.project_root() else {
            return;
        };
        self.git_busy = Some("Pulling…".into());
        self.git_notice = None;
        cx.notify();
        let origin_project = self.selected_project.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::pull_ff(&root).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.git_busy = None;
                if this.selected_project == origin_project {
                    match res {
                        Ok(Ok(msg)) => {
                            this.git_notice = Some(GitNotice {
                                text: msg,
                                url: None,
                                is_error: false,
                            });
                            this.refresh_git(true, cx);
                            if this.show_diff_drawer {
                                this.refresh_diff_drawer(cx);
                            }
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice {
                                text: err,
                                url: None,
                                is_error: true,
                            });
                            this.refresh_git(false, cx);
                        }
                        Err(_) => {}
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn run_discard_file(&mut self, rel_path: String, cx: &mut Context<Self>) {
        if self.git_busy.is_some() {
            return;
        }
        let Some(root) = self.project_root() else {
            return;
        };
        self.git_busy = Some(format!("Discarding {rel_path}…"));
        self.git_notice = None;
        cx.notify();
        let origin_project = self.selected_project.clone();
        let display_path = rel_path.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::discard_file(&root, &rel_path)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.git_busy = None;
                if this.selected_project == origin_project {
                    match res {
                        Ok(Ok(())) => {
                            if let Some(GitPanel::Commit {
                                selected_files,
                                confirm_discard,
                                ..
                            }) = &mut this.git_panel
                            {
                                selected_files.remove(&display_path);
                                *confirm_discard = None;
                            }
                            this.git_notice = Some(GitNotice {
                                text: format!("Discarded changes in {display_path}."),
                                url: None,
                                is_error: false,
                            });
                            this.refresh_git(false, cx);
                            if this.show_diff_drawer {
                                this.refresh_diff_drawer(cx);
                            }
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice {
                                text: err,
                                url: None,
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn run_one_click_ship(
        &mut self,
        draft_pr: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.git_busy.is_some() {
            return;
        }
        let Some(root) = self.project_root() else {
            return;
        };
        self.git_busy = Some("Drafting, committing, pushing & opening PR…".into());
        self.git_notice = None;
        self.git_panel = None;
        cx.notify();

        let app = self.backend.app.clone();
        let preferred = self.selected_model.clone();
        let origin_project = self.selected_project.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::commit_push_and_pr(&app, &root, preferred.as_deref(), draft_pr)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.git_busy = None;
                if this.selected_project == origin_project {
                    match res {
                        Ok(Ok(ship)) => {
                            this.focus_composer(window, cx);
                            let url = ship
                                .pr
                                .as_ref()
                                .map(|p| p.url.clone())
                                .filter(|u| !u.is_empty());
                            if let (Some(gs), Some(pr)) = (&mut this.git_status, ship.pr) {
                                gs.open_pr = Some(pr);
                            }
                            this.git_notice = Some(GitNotice {
                                text: ship.summary,
                                url,
                                is_error: false,
                            });
                            this.refresh_git(true, cx);
                            if this.show_diff_drawer {
                                this.refresh_diff_drawer(cx);
                            }
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice {
                                text: err,
                                url: None,
                                is_error: true,
                            });
                            this.refresh_git(false, cx);
                        }
                        Err(_) => {
                            this.git_notice = Some(GitNotice {
                                text: "One-click ship task failed unexpectedly.".into(),
                                url: None,
                                is_error: true,
                            });
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn toggle_publish_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.git_panel, Some(GitPanel::Publish { .. })) {
            self.git_panel = None;
            self.focus_composer(window, cx);
            cx.notify();
            return;
        }
        self.git_notice = None;
        let default_name = self
            .selected_project
            .as_deref()
            .and_then(|pid| self.backend.app.project(pid))
            .map(|pr| git::slugify_branch_name(&pr.name))
            .unwrap_or_else(|| "my-project".into());
        let repo_name_input = cx.new(|cx| {
            let mut s = InputState::new(window, cx).placeholder("GitHub repository name");
            s.set_value(default_name, window, cx);
            s
        });
        let sub = cx.subscribe_in(
            &repo_name_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.submit_publish_github(window, cx);
                }
            },
        );
        repo_name_input.update(cx, |s, cx| s.focus(window, cx));
        self.git_panel = Some(GitPanel::Publish {
            repo_name_input,
            private: true,
            _sub: sub,
        });
        cx.notify();
    }

    pub(super) fn submit_publish_github(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.git_busy.is_some() {
            return;
        }
        let Some(root) = self.project_root() else {
            return;
        };
        let (repo_name, private) = match &self.git_panel {
            Some(GitPanel::Publish {
                repo_name_input,
                private,
                ..
            }) => (repo_name_input.read(cx).value().trim().to_string(), *private),
            _ => return,
        };
        if repo_name.is_empty() {
            self.git_notice = Some(GitNotice {
                text: "Enter a repository name first.".into(),
                url: None,
                is_error: true,
            });
            cx.notify();
            return;
        }
        self.git_busy = Some(format!("Publishing `{repo_name}` to GitHub…"));
        self.git_notice = None;
        cx.notify();
        let origin_project = self.selected_project.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::publish_to_github(&root, &repo_name, private)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.git_busy = None;
                if this.selected_project == origin_project {
                    match res {
                        Ok(Ok(url_or_msg)) => {
                            this.git_panel = None;
                            this.focus_composer(window, cx);
                            let url = url_or_msg
                                .starts_with("https://")
                                .then(|| url_or_msg.clone());
                            this.git_notice = Some(GitNotice {
                                text: "Published repository to GitHub.".into(),
                                url,
                                is_error: false,
                            });
                            this.refresh_git(true, cx);
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice {
                                text: err,
                                url: None,
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn toggle_commit_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.git_panel, Some(GitPanel::Commit { .. })) {
            self.git_panel = None;
            self.focus_composer(window, cx);
            cx.notify();
            return;
        }
        self.git_notice = None;
        let selected_files: HashSet<String> = self
            .git_status
            .as_ref()
            .map(|s| s.dirty_files.iter().map(|f| f.path.clone()).collect())
            .unwrap_or_default();
        let message_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Commit message (e.g. Fix login redirect)")
        });
        let sub = cx.subscribe_in(
            &message_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { secondary, .. } = event {
                    let can_push = *secondary
                        && this
                            .git_status
                            .as_ref()
                            .is_some_and(|s| s.has_remote && !s.detached);
                    this.submit_commit(can_push, window, cx);
                }
            },
        );
        message_input.update(cx, |s, cx| s.focus(window, cx));
        self.git_panel = Some(GitPanel::Commit {
            message_input,
            selected_files,
            confirm_discard: None,
            _sub: sub,
        });
        cx.notify();
    }

    pub(super) fn toggle_pr_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.git_panel, Some(GitPanel::Pr { .. })) {
            self.git_panel = None;
            self.focus_composer(window, cx);
            cx.notify();
            return;
        }
        self.git_notice = None;
        let title_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Pull request title")
        });
        let body_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Short summary of what changed (optional)")
                .rows(3)
                .auto_grow(2, 6)
        });
        let body_for_title = body_input.clone();
        let sub = cx.subscribe_in(
            &title_input,
            window,
            move |_this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    body_for_title.update(cx, |s, cx| s.focus(window, cx));
                }
            },
        );
        title_input.update(cx, |s, cx| s.focus(window, cx));
        self.git_panel = Some(GitPanel::Pr {
            title_input,
            body_input,
            draft: false,
            _sub: sub,
        });
        cx.notify();
        // Automatically pre-fill title & summary from branch commits (uses model if loaded).
        self.draft_pr_with_ai(window, cx);
    }

    pub(super) fn draft_commit_with_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.git_drafting {
            return;
        }
        let Some(root) = self.project_root() else {
            return;
        };
        let Some(GitPanel::Commit { message_input, .. }) = &self.git_panel else {
            return;
        };
        let message_input = message_input.clone();
        let target_id = message_input.entity_id();
        self.git_drafting = true;
        self.git_notice = None;
        cx.notify();

        let app = self.backend.app.clone();
        let preferred = self.selected_model.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::generate_commit_message(&app, &root, preferred.as_deref())
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.git_drafting = false;
                let still_same_panel = matches!(
                    &this.git_panel,
                    Some(GitPanel::Commit { message_input: cur, .. }) if cur.entity_id() == target_id
                );
                if still_same_panel {
                    match res {
                        Ok(Ok(msg)) => {
                            message_input.update(cx, |state, cx| {
                                state.set_value(msg, window, cx);
                            });
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice {
                                text: err,
                                url: None,
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn draft_pr_with_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.git_drafting {
            return;
        }
        let Some(root) = self.project_root() else {
            return;
        };
        let Some(GitPanel::Pr {
            title_input,
            body_input,
            ..
        }) = &self.git_panel
        else {
            return;
        };
        let title_input = title_input.clone();
        let body_input = body_input.clone();
        let target_id = title_input.entity_id();
        self.git_drafting = true;
        cx.notify();

        let app = self.backend.app.clone();
        let preferred = self.selected_model.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::generate_pr_draft(&app, &root, preferred.as_deref())
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.git_drafting = false;
                let still_same_panel = matches!(
                    &this.git_panel,
                    Some(GitPanel::Pr { title_input: cur, .. }) if cur.entity_id() == target_id
                );
                if still_same_panel {
                    match res {
                        Ok(Ok(draft)) => {
                            title_input.update(cx, |state, cx| {
                                state.set_value(draft.title, window, cx);
                            });
                            body_input.update(cx, |state, cx| {
                                state.set_value(draft.body, window, cx);
                            });
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice {
                                text: err,
                                url: None,
                                is_error: true,
                            });
                        }
                        Err(_) => {}
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn submit_commit(
        &mut self,
        also_push: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.git_busy.is_some() {
            return;
        }
        let Some(root) = self.project_root() else {
            return;
        };
        let (message, selected_paths) = match &self.git_panel {
            Some(GitPanel::Commit {
                message_input,
                selected_files,
                ..
            }) => {
                let total = self.git_status.as_ref().map_or(0, |s| s.dirty_files.len());
                let sel: Option<Vec<String>> =
                    if selected_files.len() >= total && total > 0 {
                        None
                    } else {
                        Some(selected_files.iter().cloned().collect())
                    };
                (message_input.read(cx).value().trim().to_string(), sel)
            }
            _ => return,
        };
        if let Some(ref paths) = selected_paths
            && paths.is_empty()
        {
            self.git_notice = Some(GitNotice {
                text: "Select at least one file to commit.".into(),
                url: None,
                is_error: true,
            });
            cx.notify();
            return;
        }
        if message.is_empty() {
            self.git_notice = Some(GitNotice {
                text: "Enter a commit message first.".into(),
                url: None,
                is_error: true,
            });
            cx.notify();
            return;
        }
        self.git_busy = Some(if also_push {
            "Committing & pushing…".into()
        } else {
            "Committing…".into()
        });
        self.git_notice = None;
        cx.notify();

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res: Result<String, String> = async {
                let c = git::commit_selected(&root, &message, selected_paths.as_deref())
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                if also_push {
                    let p = git::push(&root).await.map_err(|e| format!("{e:#}"))?;
                    Ok(format!("Committed {} and pushed to {}/{}", c.hash, p.remote, p.branch))
                } else {
                    Ok(format!("Committed {} — {}", c.hash, c.summary))
                }
            }
            .await;
            let _ = tx.send(res);
        });
        let origin_project = self.selected_project.clone();
        cx.spawn_in(window, async move |this, cx| {
            let res = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.git_busy = None;
                let same_project = this.selected_project == origin_project;
                match res {
                    Ok(Ok(text)) => {
                        if same_project {
                            this.git_panel = None;
                            this.focus_composer(window, cx);
                            this.git_notice = Some(GitNotice {
                                text,
                                url: None,
                                is_error: false,
                            });
                            this.refresh_git(also_push, cx);
                        }
                    }
                    Ok(Err(err)) => {
                        if same_project {
                            this.git_notice = Some(GitNotice {
                                text: err,
                                url: None,
                                is_error: true,
                            });
                            this.refresh_git(false, cx);
                        }
                    }
                    Err(_) => {
                        if same_project {
                            this.git_notice = Some(GitNotice {
                                text: "Git commit task failed unexpectedly.".into(),
                                url: None,
                                is_error: true,
                            });
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn run_git_push(&mut self, cx: &mut Context<Self>) {
        if self.git_busy.is_some() {
            return;
        }
        let Some(root) = self.project_root() else {
            return;
        };
        self.git_busy = Some("Pushing…".into());
        self.git_notice = None;
        cx.notify();

        let origin_project = self.selected_project.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::push(&root).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.git_busy = None;
                let same_project = this.selected_project == origin_project;
                match res {
                    Ok(Ok(p)) => {
                        if same_project {
                            let suffix = if p.set_upstream { " (upstream set)" } else { "" };
                            this.git_notice = Some(GitNotice {
                                text: format!("Pushed {} to {}{suffix}", p.branch, p.remote),
                                url: None,
                                is_error: false,
                            });
                            this.refresh_git(true, cx);
                        }
                    }
                    Ok(Err(err)) => {
                        if same_project {
                            this.git_notice = Some(GitNotice {
                                text: err,
                                url: None,
                                is_error: true,
                            });
                            this.refresh_git(false, cx);
                        }
                    }
                    Err(_) => {
                        if same_project {
                            this.git_notice = Some(GitNotice {
                                text: "Git push task failed unexpectedly.".into(),
                                url: None,
                                is_error: true,
                            });
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn submit_pr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.git_busy.is_some() {
            return;
        }
        let Some(root) = self.project_root() else {
            return;
        };
        let (title, body, draft) = match &self.git_panel {
            Some(GitPanel::Pr {
                title_input,
                body_input,
                draft,
                ..
            }) => (
                title_input.read(cx).value().trim().to_string(),
                body_input.read(cx).value().trim().to_string(),
                *draft,
            ),
            _ => return,
        };
        if title.is_empty() {
            self.git_notice = Some(GitNotice {
                text: "Enter a pull request title first.".into(),
                url: None,
                is_error: true,
            });
            cx.notify();
            return;
        }
        self.git_busy = Some("Creating PR…".into());
        self.git_notice = None;
        cx.notify();

        let origin_project = self.selected_project.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::create_pr(&root, &title, &body, draft)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.git_busy = None;
                let same_project = this.selected_project == origin_project;
                match res {
                    Ok(Ok(pr)) => {
                        if same_project {
                            this.git_panel = None;
                            this.focus_composer(window, cx);
                            let label = if pr.number > 0 {
                                format!("Created PR #{}: {}", pr.number, pr.title)
                            } else {
                                format!("Created PR: {}", pr.title)
                            };
                            let url = (!pr.url.is_empty()).then_some(pr.url.clone());
                            if let Some(gs) = &mut this.git_status {
                                gs.open_pr = Some(pr);
                            }
                            this.git_notice = Some(GitNotice {
                                text: label,
                                url,
                                is_error: false,
                            });
                            this.refresh_git(true, cx);
                        }
                    }
                    Ok(Err(err)) => {
                        if same_project {
                            this.git_notice = Some(GitNotice {
                                text: err,
                                url: None,
                                is_error: true,
                            });
                            this.refresh_git(false, cx);
                        }
                    }
                    Err(_) => {
                        if same_project {
                            this.git_notice = Some(GitNotice {
                                text: "Pull request task failed unexpectedly.".into(),
                                url: None,
                                is_error: true,
                            });
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Quiet top bar shown for non-Git project folders so users can initialize Git in one click
    /// with a beginner-friendly explainer.
    pub(super) fn render_git_init_bar(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let busy = self.git_busy.is_some();
        h_flex()
            .flex_shrink_0()
            .px_4()
            .py(px(5.0))
            .gap_2()
            .items_center()
            .justify_between()
            .bg(p.bg)
            .border_b_1()
            .border_color(p.line)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Not a Git repository"),
                    )
                    .child(crate::learn::inline_explainer_popover(
                        "git-init-bar-exp",
                        "Why use Git?",
                        &crate::learn::GIT_SOURCE_CONTROL_CONCEPT,
                        None,
                        px(11.5),
                        gpui_kit::FontWeight::NORMAL,
                        p.muted,
                        p.muted.opacity(0.55),
                        p,
                    ))
                    .when_some(self.git_busy.clone(), |row, msg| {
                        row.child(div().text_xs().text_color(p.accent).child(msg))
                    }),
            )
            .child(
                Button::new("git-init-repo-btn")
                    .xsmall()
                    .disabled(busy)
                    .icon(IconName::GitBranch)
                    .label("Initialize Git")
                    .tooltip("Create a local Git repository (main branch + starter .gitignore)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.run_git_init(cx);
                    })),
            )
    }

    pub(super) fn render_git_bar(
        &self,
        st: &GitStatus,
        p: crate::theme::Palette,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let dirty = st.dirty_count();
        let branch_label = if st.detached {
            "detached HEAD".to_string()
        } else {
            st.branch.clone().unwrap_or_else(|| "HEAD".into())
        };
        let git_busy = self.git_busy.is_some();
        let can_commit = dirty > 0 && !git_busy;
        let can_push = st.has_remote && !st.detached && !git_busy;
        let push_highlighted = dirty == 0 && (st.ahead > 0 || st.upstream.is_none()) && can_push;

        let commit_label = if dirty > 0 {
            format!("Commit ({dirty})")
        } else {
            "Commit".into()
        };
        let push_label = if st.ahead > 0 {
            format!("Push ↑{}", st.ahead)
        } else if st.upstream.is_none() && st.has_remote {
            "Push branch".into()
        } else {
            "Push".into()
        };
        let open_pr = st.open_pr.clone();
        let can_pr = st.has_remote && !st.detached && !git_busy;
        let can_one_click_ship = can_pr
            && st.gh_available
            && open_pr.is_none()
            && (dirty > 0 || st.ahead > 0 || st.upstream.is_none());
        let active_wt = self.active_chat_worktree();
        let branches = self.git_branches.clone();
        let new_branch_input = self.new_branch_input.clone();
        let entity_branch = cx.entity().clone();
        let has_diff_stats = st.total_added > 0 || st.total_removed > 0;
        let diff_added = st.total_added;
        let diff_removed = st.total_removed;

        let branch_trigger = GitBranchTrigger {
            label: format!("⎇ {branch_label}").into(),
            text_color: p.text,
            bg_color: p.chip,
            hover_bg: p.accent.opacity(0.16),
            border_color: p.line,
            selected: false,
        };

        h_flex()
            .flex_shrink_0()
            .px_4()
            .py(px(5.0))
            .gap_2()
            .items_center()
            .justify_between()
            .bg(p.bg)
            .border_b_1()
            .border_color(p.line)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .min_w_0()
                    .child(
                        Popover::new("git-branch-switcher-pop")
                            .anchor(Anchor::BottomLeft)
                            .arrow(true)
                            .trigger(branch_trigger)
                            .content(move |_, _, _| {
                                let ent_create = entity_branch.clone();
                                let ent_refresh = entity_branch.clone();
                                let input_ref = new_branch_input.clone();
                                let input_submit = new_branch_input.clone();
                                v_flex()
                                    .w(px(280.0))
                                    .gap_2()
                                    .child(
                                        h_flex()
                                            .justify_between()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.text)
                                                    .child("Branches"),
                                            )
                                            .child(
                                                Button::new("git-branch-refresh")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Refresh")
                                                    .on_click(move |_, _, cx| {
                                                        ent_refresh.update(cx, |this, cx| {
                                                            this.refresh_git(true, cx);
                                                        });
                                                    }),
                                            ),
                                    )
                                    .child(
                                        v_flex()
                                            .max_h(px(200.0))
                                            .gap_0p5()
                                            .children(branches.iter().enumerate().map(|(i, br)| {
                                                let bname = br.name.clone();
                                                let is_cur = br.is_current;
                                                let ent = entity_branch.clone();
                                                h_flex()
                                                    .id(("git-br-item", i))
                                                    .w_full()
                                                    .cursor_pointer()
                                                    .px_2()
                                                    .py_1()
                                                    .gap_2()
                                                    .items_center()
                                                    .justify_between()
                                                    .rounded(px(5.0))
                                                    .when(is_cur, |row| row.bg(p.chip))
                                                    .hover(move |row| row.bg(p.chip))
                                                    .on_click(move |_, _, cx| {
                                                        if !is_cur {
                                                            ent.update(cx, |this, cx| {
                                                                this.run_checkout_branch(
                                                                    bname.clone(),
                                                                    false,
                                                                    cx,
                                                                );
                                                            });
                                                        }
                                                    })
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .text_xs()
                                                            .font_family("Menlo")
                                                            .text_color(if is_cur {
                                                                p.accent
                                                            } else {
                                                                p.text
                                                            })
                                                            .truncate()
                                                            .child(br.name.clone()),
                                                    )
                                                    .when(is_cur, |row| {
                                                        row.child(
                                                            Icon::new(IconName::Check)
                                                                .size(px(11.0))
                                                                .text_color(p.accent),
                                                        )
                                                    })
                                            })),
                                    )
                                    .child(
                                        v_flex()
                                            .pt_1p5()
                                            .gap_1()
                                            .border_t_1()
                                            .border_color(p.line)
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(p.muted)
                                                    .child("Create & switch to new branch"),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .child(Input::new(&input_ref).small()),
                                                    )
                                                    .child(
                                                        Button::new("git-create-branch-btn")
                                                            .xsmall()
                                                            .primary()
                                                            .label("Create")
                                                            .on_click(move |_, window, cx| {
                                                                let name = input_submit
                                                                    .read(cx)
                                                                    .value()
                                                                    .trim()
                                                                    .to_string();
                                                                if !name.is_empty() {
                                                                    input_submit.update(
                                                                        cx,
                                                                        |s, cx| {
                                                                            s.set_value(
                                                                                "", window, cx,
                                                                            );
                                                                        },
                                                                    );
                                                                    ent_create.update(
                                                                        cx,
                                                                        |this, cx| {
                                                                            this.run_checkout_branch(
                                                                                name, true, cx,
                                                                            );
                                                                        },
                                                                    );
                                                                }
                                                            }),
                                                    ),
                                            ),
                                    )
                            }),
                    )
                    .when_some(active_wt, |row, wt| {
                        let wt_tip = format!(
                            "Isolated Git worktree for this chat ({})",
                            wt.path.display()
                        );
                        row.child(
                            div()
                                .id("git-bar-wt-badge")
                                .px_1p5()
                                .py(px(1.5))
                                .rounded(px(4.0))
                                .bg(p.accent.opacity(0.14))
                                .border_1()
                                .border_color(p.accent.opacity(0.35))
                                .text_size(px(10.5))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(p.accent)
                                .tooltip(move |w, cx| Tooltip::new(wt_tip.clone()).build(w, cx))
                                .child("Worktree"),
                        )
                    })
                    .when(dirty > 0, |row| {
                        row.child(
                            h_flex()
                                .id("git-open-diff-dirty")
                                .cursor_pointer()
                                .px_1p5()
                                .py(px(2.0))
                                .gap_1p5()
                                .items_center()
                                .rounded(px(5.0))
                                .hover(move |d| d.bg(p.chip))
                                .tooltip(|w, cx| {
                                    Tooltip::new("Review working-tree and per-chat diffs (⌘⇧D)")
                                        .build(w, cx)
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_diff_drawer(Some(DiffScope::WorkingTree), cx);
                                }))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.text)
                                        .child(format!("{dirty} changed")),
                                )
                                .when(has_diff_stats, |pill| {
                                    pill.child(
                                        h_flex()
                                            .gap_1()
                                            .text_size(px(11.0))
                                            .font_family("Menlo")
                                            .child(
                                                div()
                                                    .text_color(p.good)
                                                    .child(format!("+{diff_added}")),
                                            )
                                            .child(
                                                div()
                                                    .text_color(p.bad)
                                                    .child(format!("-{diff_removed}")),
                                            ),
                                    )
                                })
                                .child(div().text_xs().text_color(p.muted).child("▸")),
                        )
                    })
                    .when(dirty == 0 && st.ahead == 0 && st.behind == 0, |row| {
                        row.child(div().text_xs().text_color(p.muted).child("Clean"))
                            .child(
                                Button::new("git-open-diff-clean")
                                    .ghost()
                                    .xsmall()
                                    .label("Diff")
                                    .tooltip("Open Diff Review Drawer (⌘⇧D)")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_diff_drawer(None, cx);
                                    })),
                            )
                    })
                    .when(st.ahead > 0, |row| {
                        row.child(
                            div()
                                .text_xs()
                                .text_color(p.good)
                                .child(format!("↑{}", st.ahead)),
                        )
                    })
                    .when(st.behind > 0, |row| {
                        row.child(
                            Button::new("git-pull-btn")
                                .xsmall()
                                .ghost()
                                .disabled(git_busy)
                                .label(format!("Pull ↓{}", st.behind))
                                .tooltip("Fast-forward pull upstream commits (git pull --ff-only)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.run_git_pull(cx);
                                })),
                        )
                    })
                    .when_some(self.git_busy.clone(), |row, msg| {
                        row.child(div().text_xs().text_color(p.accent).child(msg))
                    }),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_1()
                    .items_center()
                    .when(!st.has_remote && st.gh_available, |row| {
                        row.child(
                            Button::new("git-publish-btn")
                                .xsmall()
                                .disabled(git_busy)
                                .label("Publish to GitHub")
                                .tooltip("Create a GitHub repository and push this branch via gh")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_publish_panel(window, cx);
                                })),
                        )
                    })
                    .when(can_one_click_ship, |row| {
                        row.child(
                            Button::new("git-one-click-ship")
                                .xsmall()
                                .primary()
                                .disabled(git_busy)
                                .label("Commit, Push & PR")
                                .tooltip("One-click AI ship: branches off main if needed, writes commit & PR messages, commits, pushes, and opens a GitHub PR")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.run_one_click_ship(false, window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("git-commit-btn")
                            .xsmall()
                            .when(dirty > 0 && !can_one_click_ship, |b| b.primary())
                            .disabled(!can_commit)
                            .label(commit_label)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_commit_panel(window, cx);
                            })),
                    )
                    .when(st.has_remote, |row| {
                        row.child(
                            Button::new("git-push-btn")
                                .xsmall()
                                .when(push_highlighted && !can_one_click_ship, |b| b.primary())
                                .disabled(!can_push)
                                .label(push_label)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.run_git_push(cx);
                                })),
                        )
                        .child(match open_pr {
                            Some(pr) => {
                                let url = pr.url.clone();
                                let label = if pr.number > 0 {
                                    format!("PR #{} ↗", pr.number)
                                } else {
                                    "Open PR ↗".into()
                                };
                                Button::new("git-pr-btn")
                                    .xsmall()
                                    .label(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(e) = files::open_url(&url) {
                                            this.git_notice = Some(GitNotice {
                                                text: format!("Couldn't open PR link: {e}"),
                                                url: None,
                                                is_error: true,
                                            });
                                            cx.notify();
                                        }
                                    }))
                            }
                            None => Button::new("git-pr-btn")
                                .xsmall()
                                .disabled(!can_pr)
                                .label("PR")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_pr_panel(window, cx);
                                })),
                        })
                    }),
            )
    }

    pub(super) fn render_git_panel(
        &self,
        panel: &GitPanel,
        st: Option<&GitStatus>,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let has_model = self.loaded_explain_model().is_some();
        let busy = self.git_busy.is_some();

        match panel {
            GitPanel::Commit {
                message_input,
                selected_files,
                confirm_discard,
                ..
            } => {
                let files_list = st.map(|s| s.dirty_files.as_slice()).unwrap_or(&[]);
                let shown: Vec<_> = files_list.iter().take(12).cloned().collect();
                let extra = files_list.len().saturating_sub(shown.len());
                let selected_count = files_list
                    .iter()
                    .filter(|f| selected_files.contains(&f.path))
                    .count();
                let can_push = st.is_some_and(|s| s.has_remote && !s.detached);
                let confirm_path = confirm_discard.clone();

                v_flex()
                    .flex_shrink_0()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .bg(p.panel)
                    .border_b_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child(format!(
                                        "Commit {selected_count} of {} changed file{}",
                                        files_list.len(),
                                        if files_list.len() == 1 { "" } else { "s" }
                                    )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Click files to include/exclude, or discard individual files"),
                            ),
                    )
                    .when(!shown.is_empty(), |col| {
                        col.child(
                            h_flex()
                                .flex_wrap()
                                .gap_1()
                                .children(shown.into_iter().enumerate().map(|(fi, f)| {
                                    let is_checked = selected_files.contains(&f.path);
                                    let path_toggle = f.path.clone();
                                    let path_disc = f.path.clone();
                                    let path_disc_ok = f.path.clone();
                                    let asking_discard =
                                        confirm_path.as_deref() == Some(f.path.as_str());
                                    h_flex()
                                        .px_1p5()
                                        .py(px(2.0))
                                        .gap_1()
                                        .items_center()
                                        .rounded(px(5.0))
                                        .border_1()
                                        .border_color(if asking_discard {
                                            p.bad.opacity(0.75)
                                        } else if is_checked {
                                            p.accent.opacity(0.45)
                                        } else {
                                            p.line
                                        })
                                        .bg(if is_checked { p.chip } else { p.bg })
                                        .child(
                                            h_flex()
                                                .id(("git-file-sel", fi))
                                                .cursor_pointer()
                                                .gap_1()
                                                .items_center()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(GitPanel::Commit {
                                                        selected_files,
                                                        ..
                                                    }) = &mut this.git_panel
                                                    {
                                                        if !selected_files.remove(&path_toggle) {
                                                            selected_files
                                                                .insert(path_toggle.clone());
                                                        }
                                                        cx.notify();
                                                    }
                                                }))
                                                .child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .text_color(if is_checked {
                                                            p.accent
                                                        } else {
                                                            p.muted
                                                        })
                                                        .child(if is_checked { "☑" } else { "☐" }),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_family("Menlo")
                                                        .text_color(if is_checked {
                                                            p.text
                                                        } else {
                                                            p.muted
                                                        })
                                                        .child(format!("{} {}", f.status, f.path)),
                                                ),
                                        )
                                        .when(!asking_discard, |chip| {
                                            chip.child(
                                                div()
                                                    .id(("git-file-disc-ask", fi))
                                                    .cursor_pointer()
                                                    .px_1()
                                                    .rounded(px(3.0))
                                                    .text_size(px(10.5))
                                                    .text_color(p.muted)
                                                    .hover(move |d| {
                                                        d.bg(p.bad.opacity(0.14)).text_color(p.bad)
                                                    })
                                                    .tooltip(|w, cx| {
                                                        Tooltip::new("Discard changes in this file")
                                                            .build(w, cx)
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        if let Some(GitPanel::Commit {
                                                            confirm_discard,
                                                            ..
                                                        }) = &mut this.git_panel
                                                        {
                                                            *confirm_discard =
                                                                Some(path_disc.clone());
                                                            cx.notify();
                                                        }
                                                    }))
                                                    .child("↺"),
                                            )
                                        })
                                        .when(asking_discard, |chip| {
                                            chip.child(
                                                Button::new(("git-file-disc-ok", fi))
                                                    .danger()
                                                    .xsmall()
                                                    .label("Discard")
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.run_discard_file(
                                                            path_disc_ok.clone(),
                                                            cx,
                                                        );
                                                    })),
                                            )
                                            .child(
                                                Button::new(("git-file-disc-no", fi))
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Keep")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if let Some(GitPanel::Commit {
                                                            confirm_discard,
                                                            ..
                                                        }) = &mut this.git_panel
                                                        {
                                                            *confirm_discard = None;
                                                            cx.notify();
                                                        }
                                                    })),
                                            )
                                        })
                                }))
                                .when(extra > 0, |row| {
                                    row.child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(format!("+{extra} more")),
                                    )
                                }),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().child(Input::new(message_input).small()))
                            .when(has_model, |row| {
                                row.child(
                                    Button::new("git-ai-commit")
                                        .small()
                                        .disabled(self.git_drafting || busy)
                                        .label(if self.git_drafting {
                                            "Drafting…"
                                        } else {
                                            "Draft message"
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.draft_commit_with_ai(window, cx);
                                        })),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("git-commit-cancel")
                                    .small()
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.git_panel = None;
                                        this.focus_composer(window, cx);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("git-commit-only")
                                    .small()
                                    .disabled(busy || selected_count == 0)
                                    .label("Commit")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_commit(false, window, cx);
                                    })),
                            )
                            .when(can_push, |row| {
                                row.child(
                                    Button::new("git-commit-push")
                                        .small()
                                        .primary()
                                        .disabled(busy || selected_count == 0)
                                        .label("Commit & Push")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_commit(true, window, cx);
                                        })),
                                )
                            }),
                    )
            }
            GitPanel::Publish {
                repo_name_input,
                private,
                ..
            } => {
                let is_private = *private;
                v_flex()
                    .flex_shrink_0()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .bg(p.panel)
                    .border_b_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Publish local repository to GitHub"),
                            )
                            .child(
                                Button::new("git-pub-vis-toggle")
                                    .xsmall()
                                    .when(is_private, |b| b.primary())
                                    .label(if is_private { "Private repo" } else { "Public repo" })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(GitPanel::Publish { private, .. }) =
                                            &mut this.git_panel
                                        {
                                            *private = !*private;
                                            cx.notify();
                                        }
                                    })),
                            ),
                    )
                    .child(Input::new(repo_name_input).small())
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Runs `gh repo create --source=. --remote=origin --push`."),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new("git-pub-cancel")
                                            .small()
                                            .ghost()
                                            .label("Cancel")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.git_panel = None;
                                                this.focus_composer(window, cx);
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("git-pub-submit")
                                            .small()
                                            .primary()
                                            .disabled(busy)
                                            .label("Publish & Push")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_publish_github(window, cx);
                                            })),
                                    ),
                            ),
                    )
            }
            GitPanel::Pr {
                title_input,
                body_input,
                draft,
                ..
            } => {
                let is_draft = *draft;
                let will_push = st.is_some_and(|s| s.upstream.is_none() || s.ahead > 0);
                let gh_ok = st.is_some_and(|s| s.gh_available);

                v_flex()
                    .flex_shrink_0()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .bg(p.panel)
                    .border_b_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Create Pull Request"),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .when(has_model, |row| {
                                        row.child(
                                            Button::new("git-ai-pr")
                                                .xsmall()
                                                .disabled(self.git_drafting || busy)
                                                .label(if self.git_drafting {
                                                    "Drafting…"
                                                } else {
                                                    "Draft with AI"
                                                })
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.draft_pr_with_ai(window, cx);
                                                })),
                                        )
                                    })
                                    .child(
                                        Button::new("git-pr-draft-toggle")
                                            .xsmall()
                                            .when(is_draft, |b| b.primary())
                                            .label(if is_draft {
                                                "Draft PR: On"
                                            } else {
                                                "Draft PR: Off"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let Some(GitPanel::Pr { draft, .. }) =
                                                    &mut this.git_panel
                                                {
                                                    *draft = !*draft;
                                                    cx.notify();
                                                }
                                            })),
                                    ),
                            ),
                    )
                    .when(!gh_ok, |col| {
                        col.child(
                            div()
                                .text_xs()
                                .text_color(p.warn)
                                .child("GitHub CLI (`gh`) not found on PATH. Install it with `brew install gh` and run `gh auth login`."),
                        )
                    })
                    .child(Input::new(title_input).small())
                    .child(Textarea::new(body_input))
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(if will_push {
                                        "Pushes this branch first, then opens the PR via gh."
                                    } else {
                                        "Opens a pull request on GitHub via gh."
                                    }),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new("git-pr-cancel")
                                            .small()
                                            .ghost()
                                            .label("Cancel")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.git_panel = None;
                                                this.focus_composer(window, cx);
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("git-pr-submit")
                                            .small()
                                            .primary()
                                            .disabled(busy || !gh_ok)
                                            .label(if is_draft {
                                                "Create Draft PR"
                                            } else {
                                                "Create PR"
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_pr(window, cx);
                                            })),
                                    ),
                            ),
                    )
            }
        }
    }

    pub(super) fn render_projects_popout(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let query = self.projects_popout_search.read(cx).value().to_string();
        let projects = self.ordered_projects(&query);
        let selected = self.projects_popout_selected;
        let all_active = self.filter_project.is_none();

        div()
            .id("projects-popout-backdrop")
            .absolute()
            .inset_0()
            .on_click(cx.listener(|this, _, window, cx| {
                this.close_projects_popout(window, cx);
            }))
            .child(
                v_flex()
                    .id("projects-popout-card")
                    .absolute()
                    .top(px(76.0))
                    .left(px(12.0))
                    .w(px(264.0))
                    .max_h(px(420.0))
                    .p_2()
                    .gap_1()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .shadow_lg()
                    .on_click(|_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(Input::new(&self.projects_popout_search).small())
                    .child(
                        div()
                            .id("popout-add-project")
                            .w_full()
                            .px_2()
                            .py_1p5()
                            .rounded(px(6.0))
                            .cursor_pointer()
                            .when(selected == 0, |d| d.bg(p.chip))
                            .hover(|d| d.bg(p.chip))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_projects_popout = false;
                                cx.notify();
                                choose_project_folder("Add a project folder", true, cx);
                            }))
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        h_flex()
                                            .size(px(20.0))
                                            .rounded(px(4.0))
                                            .items_center()
                                            .justify_center()
                                            .bg(p.chip)
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::BOLD)
                                            .child("+"),
                                    )
                                    .child(div().text_sm().child("Add project")),
                            ),
                    )
                    .child(
                        div()
                            .id("popout-all-projects")
                            .w_full()
                            .px_2()
                            .py_1p5()
                            .rounded(px(6.0))
                            .cursor_pointer()
                            .when(selected == 1 || all_active, |d| d.bg(p.chip))
                            .hover(|d| d.bg(p.chip))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.filter_project = None;
                                this.refresh_sidebar_search(cx);
                                this.close_projects_popout(window, cx);
                            }))
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                h_flex()
                                                    .size(px(20.0))
                                                    .rounded(px(4.0))
                                                    .items_center()
                                                    .justify_center()
                                                    .bg(p.chip)
                                                    .text_xs()
                                                    .child("▤"),
                                            )
                                            .child(div().text_sm().child("All projects")),
                                    )
                                    .when(all_active, |row| {
                                        row.child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::BOLD)
                                                .text_color(p.accent)
                                                .child("✓"),
                                        )
                                    }),
                            ),
                    )
                    .child(div().w_full().h(px(1.0)).bg(p.line).my(px(2.0)))
                    .child(
                        div()
                            .id("popout-projects-scroll")
                            .flex_1()
                            .min_h_0()
                            .max_h(px(280.0))
                            .overflow_y_scroll()
                            .child(
                                v_flex()
                                    .w_full()
                                    .gap_0p5()
                                    .when(projects.is_empty(), |col| {
                                        col.child(
                                            div()
                                                .px_2()
                                                .py_2()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child("No matching projects"),
                                        )
                                    })
                                    .children(projects.into_iter().enumerate().map(
                                        |(i, proj)| {
                                            let row_idx = i + 2;
                                            let pid = proj.id.clone();
                                            let is_filtered = self.filter_project.as_deref()
                                                == Some(proj.id.as_str());
                                            let (bg, fg) = project_badge_colors(&proj.id, is_dark);
                                            let mono = project_monogram(&proj.name);
                                            div()
                                                .id(("popout-proj", i))
                                                .w_full()
                                                .px_2()
                                                .py_1p5()
                                                .rounded(px(6.0))
                                                .cursor_pointer()
                                                .when(selected == row_idx || is_filtered, |d| {
                                                    d.bg(p.chip)
                                                })
                                                .hover(|d| d.bg(p.chip))
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.filter_project = Some(pid.clone());
                                                        this.refresh_sidebar_search(cx);
                                                        this.close_projects_popout(window, cx);
                                                    },
                                                ))
                                                .child(
                                                    h_flex()
                                                        .w_full()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_2()
                                                        .child(
                                                            h_flex()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .items_center()
                                                                .gap_2()
                                                                .child(
                                                                    h_flex()
                                                                        .size(px(20.0))
                                                                        .flex_shrink_0()
                                                                        .rounded(px(4.0))
                                                                        .items_center()
                                                                        .justify_center()
                                                                        .bg(bg)
                                                                        .text_color(fg)
                                                                        .text_size(px(9.5))
                                                                        .font_weight(
                                                                            gpui_kit::FontWeight::BOLD,
                                                                        )
                                                                        .child(mono),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .flex_1()
                                                                        .min_w_0()
                                                                        .text_sm()
                                                                        .truncate()
                                                                        .child(proj.name),
                                                                ),
                                                        )
                                                        .when(is_filtered, |row| {
                                                            row.child(
                                                                div()
                                                                    .text_xs()
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::BOLD,
                                                                    )
                                                                    .text_color(p.accent)
                                                                    .child("✓"),
                                                            )
                                                        }),
                                                )
                                        },
                                    )),
                            ),
                    ),
            )
    }

    pub(super) fn render_new_chat_modal(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let query = self.new_chat_search.read(cx).value().to_string();
        let projects = self.ordered_projects(&query);
        let selected = self.new_chat_selected;
        let add_idx = projects.len();

        h_flex()
            .id("new-chat-modal-backdrop")
            .absolute()
            .inset_0()
            .bg(gpui_kit::hsla(0.0, 0.0, 0.0, 0.5))
            .items_start()
            .justify_center()
            .pt(px(72.0))
            .on_click(cx.listener(|this, _, window, cx| {
                this.close_new_chat_modal(window, cx);
            }))
            .child(
                v_flex()
                    .id("new-chat-modal-card")
                    .w(px(520.0))
                    .max_h(px(460.0))
                    .rounded(px(12.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .shadow_lg()
                    .overflow_hidden()
                    .on_click(|_, _, cx| {
                        cx.stop_propagation();
                    })
                    // Search header
                    .child(
                        h_flex()
                            .w_full()
                            .px_3()
                            .py_2p5()
                            .gap_2()
                            .items_center()
                            .border_b_1()
                            .border_color(p.line)
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.muted)
                                    .child("New chat"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&self.new_chat_search).small()),
                            ),
                    )
                    // Section label + project rows
                    .child(
                        div()
                            .px_3()
                            .pt_2()
                            .pb_1()
                            .text_xs()
                            .text_color(p.muted)
                            .child("Choose a project for this new chat"),
                    )
                    .child(
                        div()
                            .id("new-chat-modal-list")
                            .flex_1()
                            .min_h_0()
                            .max_h(px(320.0))
                            .overflow_y_scroll()
                            .px_2()
                            .pb_2()
                            .child(
                                v_flex()
                                    .w_full()
                                    .gap_0p5()
                                    .children(projects.into_iter().enumerate().map(|(i, proj)| {
                                        let pid = proj.id.clone();
                                        let is_current = self.selected_project.as_deref()
                                            == Some(proj.id.as_str());
                                        let (bg, fg) = project_badge_colors(&proj.id, is_dark);
                                        let mono = project_monogram(&proj.name);
                                        let env_label = match proj.isolation {
                                            Isolation::MacosSandbox => "macOS sandbox",
                                            Isolation::LinuxVm => "Linux VM",
                                        };
                                        let path_str = proj.main().display().to_string();
                                        let subtitle = if is_current {
                                            format!("Current · {env_label} · {path_str}")
                                        } else {
                                            format!("{env_label} · {path_str}")
                                        };
                                        let shortcut = (i < 9).then(|| format!("⌘{}", i + 1));

                                        div()
                                            .id(("new-chat-proj", i))
                                            .w_full()
                                            .px_2p5()
                                            .py_2()
                                            .rounded(px(8.0))
                                            .cursor_pointer()
                                            .when(selected == i, |d| d.bg(p.chip))
                                            .hover(|d| d.bg(p.chip))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.start_new_chat_in_project(
                                                    pid.clone(),
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_3()
                                                    .child(
                                                        h_flex()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .items_center()
                                                            .gap_2p5()
                                                            .child(
                                                                h_flex()
                                                                    .size(px(24.0))
                                                                    .flex_shrink_0()
                                                                    .rounded(px(5.0))
                                                                    .items_center()
                                                                    .justify_center()
                                                                    .bg(bg)
                                                                    .text_color(fg)
                                                                    .text_size(px(10.5))
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::BOLD,
                                                                    )
                                                                    .child(mono),
                                                            )
                                                            .child(
                                                                v_flex()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .child(
                                                                        div()
                                                                            .text_sm()
                                                                            .font_weight(
                                                                                gpui_kit::FontWeight::MEDIUM,
                                                                            )
                                                                            .truncate()
                                                                            .child(proj.name),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .text_xs()
                                                                            .text_color(p.muted)
                                                                            .truncate()
                                                                            .child(subtitle),
                                                                    ),
                                                            ),
                                                    )
                                                    .when_some(shortcut, |row, sc| {
                                                        row.child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .text_xs()
                                                                .font_family("Menlo")
                                                                .text_color(p.muted)
                                                                .child(sc),
                                                        )
                                                    }),
                                            )
                                    }))
                                    .child(
                                        div()
                                            .id("new-chat-add-project")
                                            .w_full()
                                            .px_2p5()
                                            .py_2()
                                            .mt_1()
                                            .rounded(px(8.0))
                                            .cursor_pointer()
                                            .border_t_1()
                                            .border_color(p.line)
                                            .when(selected == add_idx, |d| d.bg(p.chip))
                                            .hover(|d| d.bg(p.chip))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.show_new_chat_modal = false;
                                                cx.notify();
                                                choose_project_folder(
                                                    "Add a project folder",
                                                    true,
                                                    cx,
                                                );
                                            }))
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .justify_between()
                                                    .child(
                                                        h_flex()
                                                            .items_center()
                                                            .gap_2p5()
                                                            .child(
                                                                h_flex()
                                                                    .size(px(24.0))
                                                                    .rounded(px(5.0))
                                                                    .items_center()
                                                                    .justify_center()
                                                                    .bg(p.chip)
                                                                    .text_xs()
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::BOLD,
                                                                    )
                                                                    .child("+"),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_sm()
                                                                    .child("Add new project…"),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_family("Menlo")
                                                            .text_color(p.muted)
                                                            .child("⌘⇧O"),
                                                    ),
                                            ),
                                    ),
                            ),
                    )
                    // Keyboard hints footer
                    .child(
                        h_flex()
                            .w_full()
                            .px_3()
                            .py_2()
                            .gap_4()
                            .items_center()
                            .bg(p.bg)
                            .border_t_1()
                            .border_color(p.line)
                            .text_xs()
                            .text_color(p.muted)
                            .child("↑ ↓ Navigate")
                            .child("Enter Select")
                            .child("⌘1–9 Quick pick")
                            .child("Esc Close"),
                    ),
            )
    }

    pub(super) fn render_shortcuts_help(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let rows: &[(&str, &str)] = &[
            ("⌘N", "New chat (choose project)"),
            ("⌘⇧O", "Add project folder…"),
            ("⌘V / Drop / ⌘⇧I", "Paste, drag & drop, or attach screenshots/images"),
            ("⌘F", "Search chats"),
            ("⌘L / ⌘K", "Focus composer"),
            ("⌘[ / ⌘]  or  ⌘⌥↑ / ⌘⌥↓", "Previous / next chat"),
            ("↑ / ↓  (in chat list)", "Move between chats (Enter opens)"),
            ("↑ / ↓ / Tab / Enter", "Navigate / commands & @file workspace autocomplete"),
            ("Enter  (while busy)", "Steer the running agent mid-turn"),
            ("⌥↵  or  Tab  (while busy)", "Queue follow-up message for after this turn"),
            ("⌘⇧↓ / ⌘⇧↑", "Inspect sub-agent (full view on 2nd ⌘⇧↓) / step back"),
            ("⌘⌥[ / ⌘⌥] / ⌘⇧K", "Cycle sibling sub-agents / stop inspected sub-agent"),
            ("⌘⇧D", "Toggle multi-scope Diff Review Drawer"),
            ("⌘⇧E / ⌘⇧T", "Expand/collapse all tool cards / thinking blocks"),
            ("⌘⌥F", "Find in current chat transcript"),
            ("⌘⇧P / ⌘⇧M", "Projects filter popout / model & thinking settings"),
            ("⌘⇧G", "Toggle Git commit panel"),
            ("⌘⇧A", "Archive current chat"),
            ("⌘↵  (in panels)", "Save skill / Commit & Push / Create PR"),
            ("⌘↵ / ⌘⌫  (on prompt)", "Allow / Deny pending tool approval"),
            ("⌘.  or  Esc", "Dismiss panel / stop generation"),
            ("PgUp / PgDn / Home / End", "Scroll message history"),
            ("Tab / ⇧Tab", "Move keyboard focus between controls"),
            ("⌘,", "Open Settings"),
        ];
        v_flex()
            .flex_shrink_0()
            .mx_4()
            .mb_2()
            .p_3()
            .gap_2()
            .rounded(px(8.0))
            .border_1()
            .border_color(p.accent.opacity(0.7))
            .bg(p.panel)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Keyboard shortcuts (⌘/)"),
                    )
                    .child(
                        Button::new("shortcuts-help-close")
                            .ghost()
                            .xsmall()
                            .label("Close (Esc)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_shortcuts_help = false;
                                this.focus_composer(window, cx);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_x_4()
                    .gap_y_1()
                    .children(rows.iter().map(|(keys, desc)| {
                        h_flex()
                            .w(px(320.0))
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .px(px(5.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(p.chip)
                                    .text_xs()
                                    .font_family("Menlo")
                                    .text_color(p.text)
                                    .child(*keys),
                            )
                            .child(div().text_xs().text_color(p.muted).child(*desc))
                    })),
            )
    }

    pub(super) fn render_image_lightbox(
        &self,
        attached: &AttachedImage,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let est_tok = self.estimate_attached_image_tokens(attached);
        let mut meta_parts: Vec<String> = Vec::new();
        if let Some((w, h)) = attached.dimensions {
            meta_parts.push(format!("{w} × {h}"));
        }
        if attached.attachment.size_bytes > 0 {
            meta_parts.push(attachments::format_bytes(attached.attachment.size_bytes));
        }
        meta_parts.push(format!("~{} tokens", format_tokens(est_tok)));
        let meta_line = meta_parts.join(" · ");
        let source_path = attached.attachment.source_path.clone();

        h_flex()
            .id("image-lightbox-backdrop")
            .absolute()
            .inset_0()
            .bg(gpui_kit::hsla(0.0, 0.0, 0.0, 0.76))
            .items_center()
            .justify_center()
            .p_6()
            .on_click(cx.listener(|this, _, window, cx| {
                this.inspected_image = None;
                this.focus_composer(window, cx);
                cx.notify();
            }))
            .child(
                v_flex()
                    .id("image-lightbox-card")
                    .max_w(px(1040.0))
                    .max_h(px(760.0))
                    .rounded(px(12.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .shadow_lg()
                    .overflow_hidden()
                    .on_click(|_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        h_flex()
                            .w_full()
                            .px_4()
                            .py_2p5()
                            .gap_3()
                            .items_center()
                            .justify_between()
                            .border_b_1()
                            .border_color(p.line)
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_baseline()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .truncate()
                                            .child(attached.attachment.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child(meta_line),
                                    ),
                            )
                            .child(
                                Button::new("image-lightbox-close")
                                    .ghost()
                                    .xsmall()
                                    .label("Close (Esc)")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.inspected_image = None;
                                        this.focus_composer(window, cx);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_h(px(240.0))
                            .p_4()
                            .items_center()
                            .justify_center()
                            .bg(p.bg)
                            .child(if let Some(preview) = attached.preview.clone() {
                                img(preview)
                                    .max_w(px(960.0))
                                    .max_h(px(620.0))
                                    .object_fit(ObjectFit::Contain)
                                    .rounded(px(6.0))
                                    .into_any_element()
                            } else {
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Preview unavailable for this image format.")
                                    .into_any_element()
                            }),
                    )
                    .when_some(source_path, |card, path| {
                        card.child(
                            h_flex()
                                .w_full()
                                .px_4()
                                .py_2()
                                .border_t_1()
                                .border_color(p.line)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .font_family("Menlo")
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(path),
                                ),
                        )
                    }),
            )
    }
}
