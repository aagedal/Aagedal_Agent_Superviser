//! Host-side Git/PR status & panels, projects popout, new-chat modal, and shortcuts help.

use super::*;

pub(super) fn pr_watch_color(watch: &PrWatchRecord, p: crate::theme::Palette) -> Hsla {
    match watch.status {
        PrWatchStatus::Merged => p.good,
        PrWatchStatus::Closed | PrWatchStatus::Stopped => p.muted,
        PrWatchStatus::Error => p.bad,
        PrWatchStatus::Fixing => p.warn,
        PrWatchStatus::Watching => {
            if let Some(snap) = &watch.last_snapshot {
                if (snap.has_conflicts() && watch.policy.watch_conflicts)
                    || (snap.is_changes_requested() && watch.policy.watch_reviews)
                    || snap.ci_summary == CiSummary::Failing
                {
                    return p.bad;
                }
                match snap.ci_summary {
                    CiSummary::Passing => p.good,
                    CiSummary::Pending => p.warn,
                    CiSummary::Failing => p.bad,
                    CiSummary::None => p.accent,
                }
            } else {
                p.accent
            }
        }
    }
}

pub(super) fn pr_watch_harness_to_engine(harness: PrWatchHarness) -> ChatEngine {
    match harness {
        PrWatchHarness::Builtin => ChatEngine::Builtin,
        PrWatchHarness::Acp { backend } => match backend.subscription_provider() {
            Some(p) => ChatEngine::Subscription(p),
            None if backend == superviser_backend::AcpBackend::Entropy => {
                ChatEngine::EntropySidecar
            }
            None => ChatEngine::OpenCode,
        },
    }
}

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
            self.git_pr_snapshot = None;
            self.git_branches.clear();
            self.git_last_refreshed = None;
            cx.notify();
            return;
        };
        self.git_last_refreshed = Some((root.clone(), Instant::now()));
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
                let same_branch = this
                    .git_status
                    .as_ref()
                    .is_some_and(|prev| prev.branch == st.branch);
                // Preserve known PR info on the same branch during fast local refreshes.
                if !should_check_pr && same_branch
                    && let Some(prev) = &this.git_status
                {
                    st.open_pr = prev.open_pr.clone();
                } else if !same_branch || !st.is_repo {
                    this.git_pr_snapshot = None;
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
                        let snap = git::pr_snapshot(&root, None).await.ok();
                        let pr = match &snap {
                            Some(s) => Some(s.to_info()),
                            None => git::current_pr(&root).await,
                        };
                        let _ = pr_tx.send((pr, snap));
                    });
                    if let Ok((pr, snap)) = pr_rx.await {
                        let _ = this.update(cx, |this, cx| {
                            if this.git_gen != mine {
                                return;
                            }
                            if let Some(gs) = &mut this.git_status {
                                gs.open_pr = pr;
                            }
                            this.git_pr_snapshot = snap;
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
        self.git_op_gen = self.git_op_gen.wrapping_add(1);
        let op_gen = self.git_op_gen;
        self.git_busy = Some("Initializing Git…".into());
        self.git_notice = None;
        cx.notify();
        let origin_project = self.selected_project.clone();
        let origin_root = root.clone();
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
                if this.git_op_gen == op_gen {
                    this.git_busy = None;
                }
                let same_target = this.selected_project == origin_project
                    && this.project_root().as_deref() == Some(origin_root.as_path());
                if same_target {
                    match res {
                        Ok(Ok(msg)) => {
                            this.git_notice = Some(GitNotice::new(msg, None, false));
                            this.refresh_git(true, cx);
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice::new(err, None, true));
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
        self.git_op_gen = self.git_op_gen.wrapping_add(1);
        let op_gen = self.git_op_gen;
        self.git_busy = Some(if create_new {
            format!("Creating `{branch}`…")
        } else {
            format!("Switching to `{branch}`…")
        });
        self.git_notice = None;
        cx.notify();
        let origin_project = self.selected_project.clone();
        let origin_root = root.clone();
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
                if this.git_op_gen == op_gen {
                    this.git_busy = None;
                }
                let same_target = this.selected_project == origin_project
                    && this.project_root().as_deref() == Some(origin_root.as_path());
                if same_target {
                    match res {
                        Ok(Ok(name)) => {
                            if let (Some(pid), Some(sid)) =
                                (this.selected_project.clone(), this.active_session.clone())
                                && let Some(mut wt) = this.backend.app.chat_worktree(&pid, &sid)
                                && wt.path == origin_root
                            {
                                wt.branch = name.clone();
                                let _ = this.backend.app.set_chat_worktree(&pid, &sid, Some(wt));
                                this.refresh_sessions(cx);
                            }
                            this.git_notice = Some(GitNotice::new(
                                if create_new {
                                    format!("Created and switched to `{name}`.")
                                } else {
                                    format!("Switched to branch `{name}`.")
                                },
                                None,
                                false,
                            ));
                            this.refresh_git(true, cx);
                            this.refresh_workspace_files(cx);
                            if this.show_diff_drawer {
                                this.refresh_diff_drawer(cx);
                            }
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice::new(err, None, true));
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
        self.git_op_gen = self.git_op_gen.wrapping_add(1);
        let op_gen = self.git_op_gen;
        self.git_busy = Some("Pulling…".into());
        self.git_notice = None;
        cx.notify();
        let origin_project = self.selected_project.clone();
        let origin_root = root.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::pull_ff(&root).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.git_op_gen == op_gen {
                    this.git_busy = None;
                }
                let same_target = this.selected_project == origin_project
                    && this.project_root().as_deref() == Some(origin_root.as_path());
                if same_target {
                    match res {
                        Ok(Ok(msg)) => {
                            this.git_notice = Some(GitNotice::new(msg, None, false));
                            this.refresh_git(true, cx);
                            if this.show_diff_drawer {
                                this.refresh_diff_drawer(cx);
                            }
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice::new(err, None, true));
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
        self.git_op_gen = self.git_op_gen.wrapping_add(1);
        let op_gen = self.git_op_gen;
        self.git_busy = Some(format!("Discarding {rel_path}…"));
        self.git_notice = None;
        cx.notify();
        let origin_project = self.selected_project.clone();
        let origin_root = root.clone();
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
                if this.git_op_gen == op_gen {
                    this.git_busy = None;
                }
                let same_target = this.selected_project == origin_project
                    && this.project_root().as_deref() == Some(origin_root.as_path());
                if same_target {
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
                            this.git_notice = Some(GitNotice::new(
                                format!("Discarded changes in {display_path}."),
                                None,
                                false,
                            ));
                            this.refresh_git(false, cx);
                            if this.show_diff_drawer {
                                this.refresh_diff_drawer(cx);
                            }
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice::new(err, None, true));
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
        self.git_op_gen = self.git_op_gen.wrapping_add(1);
        let op_gen = self.git_op_gen;
        self.git_busy = Some("Drafting, committing, pushing & opening PR…".into());
        self.git_notice = None;
        self.git_panel = None;
        cx.notify();

        let app = self.backend.app.clone();
        let preferred = self.selected_model.clone();
        let origin_project = self.selected_project.clone();
        let origin_root = root.clone();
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
                if this.git_op_gen == op_gen {
                    this.git_busy = None;
                }
                let same_target = this.selected_project == origin_project
                    && this.project_root().as_deref() == Some(origin_root.as_path());
                if same_target {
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
                            this.git_notice = Some(GitNotice::new(ship.summary, url, false));
                            this.refresh_git(true, cx);
                            if this.show_diff_drawer {
                                this.refresh_diff_drawer(cx);
                            }
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice::new(err, None, true));
                            this.refresh_git(false, cx);
                        }
                        Err(_) => {
                            this.git_notice = Some(GitNotice::new(
                                "One-click ship task failed unexpectedly.",
                                None,
                                true,
                            ));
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

    pub(super) fn toggle_git_setup_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.git_panel, Some(GitPanel::Setup { .. })) {
            self.git_panel = None;
            self.focus_composer(window, cx);
            cx.notify();
            return;
        }
        self.git_notice = None;
        let name_input = cx.new(|cx| InputState::new(window, cx).placeholder("Your name (e.g. Alex Rivera)"));
        let email_input = cx.new(|cx| InputState::new(window, cx).placeholder("you@example.com"));
        let name_sub = cx.subscribe_in(
            &name_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.save_git_identity(window, cx);
                }
            },
        );
        let email_sub = cx.subscribe_in(
            &email_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.save_git_identity(window, cx);
                }
            },
        );
        self.git_panel = Some(GitPanel::Setup {
            status: None,
            checking: true,
            name_input,
            email_input,
            _name_sub: name_sub,
            _email_sub: email_sub,
        });
        cx.notify();
        self.refresh_git_setup_status(window, cx);
    }

    pub(super) fn refresh_git_setup_status(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(GitPanel::Setup { checking, .. }) = &mut self.git_panel {
            *checking = true;
            cx.notify();
        }
        let origin_project = self.selected_project.clone();
        let root = self.project_root();
        let origin_root = root.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let setup = git::setup_status(root.as_deref()).await;
            let _ = tx.send(setup);
        });
        let win_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let Ok(setup) = rx.await else {
                return;
            };
            let _ = cx.update_window(win_handle, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    if let Some(GitPanel::Setup {
                        status,
                        checking,
                        name_input,
                        email_input,
                        ..
                    }) = &mut this.git_panel
                    {
                        if name_input.read(cx).value().trim().is_empty()
                            && let Some(ref name) = setup.git_user_name
                        {
                            name_input.update(cx, |s, cx| s.set_value(name.clone(), window, cx));
                        }
                        if email_input.read(cx).value().trim().is_empty()
                            && let Some(ref email) = setup.git_user_email
                        {
                            email_input.update(cx, |s, cx| s.set_value(email.clone(), window, cx));
                        }
                        *status = Some(setup.clone());
                        *checking = false;
                    }
                    let same_target = this.selected_project == origin_project
                        && this.project_root() == origin_root;
                    if same_target
                        && let Some(gs) = &mut this.git_status
                    {
                        gs.gh_available = setup.gh_installed;
                        gs.gh_authenticated = setup.gh_authenticated;
                        gs.git_identity_configured = setup.has_identity();
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    pub(super) fn save_git_identity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.git_busy.is_some() {
            return;
        }
        let (name, email) = match &self.git_panel {
            Some(GitPanel::Setup {
                name_input,
                email_input,
                ..
            }) => (
                name_input.read(cx).value().trim().to_string(),
                email_input.read(cx).value().trim().to_string(),
            ),
            _ => return,
        };
        if name.is_empty() || !email.contains('@') {
            self.git_notice = Some(GitNotice::new(
                "Enter both your name and a valid email address for Git commits.",
                None,
                true,
            ));
            cx.notify();
            return;
        }
        self.git_op_gen = self.git_op_gen.wrapping_add(1);
        let op_gen = self.git_op_gen;
        self.git_busy = Some("Saving Git identity…".into());
        self.git_notice = None;
        cx.notify();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::set_global_identity(&name, &email)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        let win_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = cx.update_window(win_handle, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    if this.git_op_gen == op_gen {
                        this.git_busy = None;
                    }
                    match res {
                        Ok(Ok(())) => {
                            this.git_notice = Some(GitNotice::new(
                                "Saved your Git name and email globally (~/.gitconfig).",
                                None,
                                false,
                            ));
                            this.refresh_git_setup_status(window, cx);
                            this.refresh_git(false, cx);
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice::new(err, None, true));
                        }
                        Err(_) => {
                            this.git_notice = Some(GitNotice::new(
                                "Saving Git identity failed unexpectedly.",
                                None,
                                true,
                            ));
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    pub(super) fn launch_gh_login(&mut self, cx: &mut Context<Self>) {
        let paths = self.backend.app.paths.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || git::launch_gh_login(&paths))
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("login task failed: {e}")))
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Err(err)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.git_notice = Some(GitNotice::new(
                        format!("Couldn't open GitHub login in Terminal: {err}"),
                        None,
                        true,
                    ));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn launch_gh_install(&mut self, cx: &mut Context<Self>) {
        let paths = self.backend.app.paths.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || git::launch_gh_install(&paths))
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("install task failed: {e}")))
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Err(err)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.git_notice = Some(GitNotice::new(
                        format!("Couldn't start Homebrew install: {err}"),
                        None,
                        true,
                    ));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn launch_git_install(&mut self, cx: &mut Context<Self>) {
        if let Err(err) = git::launch_git_install() {
            self.git_notice = Some(GitNotice::new(
                format!("Couldn't launch Git installer: {err:#}"),
                None,
                true,
            ));
            cx.notify();
        }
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
            self.git_notice = Some(GitNotice::new(
                "Enter a repository name first.",
                None,
                true,
            ));
            cx.notify();
            return;
        }
        self.git_op_gen = self.git_op_gen.wrapping_add(1);
        let op_gen = self.git_op_gen;
        self.git_busy = Some(format!("Publishing `{repo_name}` to GitHub…"));
        self.git_notice = None;
        cx.notify();
        let origin_project = self.selected_project.clone();
        let origin_root = root.clone();
        let gh_account = self
            .selected_project
            .as_deref()
            .and_then(|pid| self.backend.app.project(pid))
            .map(|p| p.gh_account)
            .filter(|a| !a.is_empty());
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::publish_to_github_with_account(
                &root,
                &repo_name,
                private,
                gh_account.as_deref(),
            )
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.git_op_gen == op_gen {
                    this.git_busy = None;
                }
                let same_target = this.selected_project == origin_project
                    && this.project_root().as_deref() == Some(origin_root.as_path());
                if same_target {
                    match res {
                        Ok(Ok(url_or_msg)) => {
                            this.git_panel = None;
                            this.focus_composer(window, cx);
                            let url = url_or_msg
                                .starts_with("https://")
                                .then(|| url_or_msg.clone());
                            this.git_notice = Some(GitNotice::new(
                                "Published repository to GitHub.",
                                url,
                                false,
                            ));
                            this.refresh_git(true, cx);
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice::new(err, None, true));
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
            watch_after: true,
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
        let initial_msg = message_input.read(cx).value().to_string();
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
                            let cur = message_input.read(cx).value().to_string();
                            if cur == initial_msg || cur.trim().is_empty() {
                                message_input.update(cx, |state, cx| {
                                    state.set_value(msg, window, cx);
                                });
                            }
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice::new(err, None, true));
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
        let initial_title = title_input.read(cx).value().to_string();
        let initial_body = body_input.read(cx).value().to_string();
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
                            let cur_title = title_input.read(cx).value().to_string();
                            if cur_title == initial_title || cur_title.trim().is_empty() {
                                title_input.update(cx, |state, cx| {
                                    state.set_value(draft.title, window, cx);
                                });
                            }
                            let cur_body = body_input.read(cx).value().to_string();
                            if cur_body == initial_body || cur_body.trim().is_empty() {
                                body_input.update(cx, |state, cx| {
                                    state.set_value(draft.body, window, cx);
                                });
                            }
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice::new(err, None, true));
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
                // Intersect `selected_files` with the current `dirty_files` list so stale
                // selections can never trigger `git add -A` on unchecked or newly dirty files.
                let dirty_paths: Vec<String> = self
                    .git_status
                    .as_ref()
                    .map(|s| s.dirty_files.iter().map(|f| f.path.clone()).collect())
                    .unwrap_or_default();
                let active_selected: Vec<String> = dirty_paths
                    .iter()
                    .filter(|p| selected_files.contains(*p))
                    .cloned()
                    .collect();
                let sel: Option<Vec<String>> =
                    if !dirty_paths.is_empty() && active_selected.len() == dirty_paths.len() {
                        None
                    } else {
                        Some(active_selected)
                    };
                (message_input.read(cx).value().trim().to_string(), sel)
            }
            _ => return,
        };
        if let Some(ref paths) = selected_paths
            && paths.is_empty()
        {
            self.git_notice = Some(GitNotice::new(
                "Select at least one file to commit.",
                None,
                true,
            ));
            cx.notify();
            return;
        }
        if message.is_empty() {
            self.git_notice = Some(GitNotice::new(
                "Enter a commit message first.",
                None,
                true,
            ));
            cx.notify();
            return;
        }
        self.git_op_gen = self.git_op_gen.wrapping_add(1);
        let op_gen = self.git_op_gen;
        self.git_busy = Some(if also_push {
            "Committing & pushing…".into()
        } else {
            "Committing…".into()
        });
        self.git_notice = None;
        cx.notify();

        let origin_project = self.selected_project.clone();
        let origin_root = root.clone();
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
        cx.spawn_in(window, async move |this, cx| {
            let res = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.git_op_gen == op_gen {
                    this.git_busy = None;
                }
                let same_target = this.selected_project == origin_project
                    && this.project_root().as_deref() == Some(origin_root.as_path());
                match res {
                    Ok(Ok(text)) => {
                        if same_target {
                            this.git_panel = None;
                            this.focus_composer(window, cx);
                            this.git_notice = Some(GitNotice::new(text, None, false));
                            this.refresh_git(also_push, cx);
                            if this.show_diff_drawer {
                                this.refresh_diff_drawer(cx);
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        if same_target {
                            this.git_notice = Some(GitNotice::new(err, None, true));
                            this.refresh_git(false, cx);
                        }
                    }
                    Err(_) => {
                        if same_target {
                            this.git_notice = Some(GitNotice::new(
                                "Git commit task failed unexpectedly.",
                                None,
                                true,
                            ));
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
        self.git_op_gen = self.git_op_gen.wrapping_add(1);
        let op_gen = self.git_op_gen;
        self.git_busy = Some("Pushing…".into());
        self.git_notice = None;
        cx.notify();

        let origin_project = self.selected_project.clone();
        let origin_root = root.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::push(&root).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.git_op_gen == op_gen {
                    this.git_busy = None;
                }
                let same_target = this.selected_project == origin_project
                    && this.project_root().as_deref() == Some(origin_root.as_path());
                match res {
                    Ok(Ok(p)) => {
                        if same_target {
                            let suffix = if p.set_upstream { " (upstream set)" } else { "" };
                            this.git_notice = Some(GitNotice::new(
                                format!("Pushed {} to {}{suffix}", p.branch, p.remote),
                                None,
                                false,
                            ));
                            this.refresh_git(true, cx);
                        }
                    }
                    Ok(Err(err)) => {
                        if same_target {
                            this.git_notice = Some(GitNotice::new(err, None, true));
                            this.refresh_git(false, cx);
                        }
                    }
                    Err(_) => {
                        if same_target {
                            this.git_notice = Some(GitNotice::new(
                                "Git push task failed unexpectedly.",
                                None,
                                true,
                            ));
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
        let (title, body, draft, watch_after) = match &self.git_panel {
            Some(GitPanel::Pr {
                title_input,
                body_input,
                draft,
                watch_after,
                ..
            }) => (
                title_input.read(cx).value().trim().to_string(),
                body_input.read(cx).value().trim().to_string(),
                *draft,
                *watch_after,
            ),
            _ => return,
        };
        if title.is_empty() {
            self.git_notice = Some(GitNotice::new(
                "Enter a pull request title first.",
                None,
                true,
            ));
            cx.notify();
            return;
        }
        self.git_op_gen = self.git_op_gen.wrapping_add(1);
        let op_gen = self.git_op_gen;
        self.git_busy = Some("Creating PR…".into());
        self.git_notice = None;
        cx.notify();

        let origin_project = self.selected_project.clone();
        let origin_root = root.clone();
        let origin_session = self.active_session.clone().unwrap_or_default();
        let origin_harness = self.current_pr_watch_harness();
        let origin_model = self.current_pr_watch_model();
        let origin_worktree = self.active_chat_worktree().map(|w| w.path);
        let gh_account = self
            .selected_project
            .as_deref()
            .and_then(|pid| self.backend.app.project(pid))
            .map(|p| p.gh_account)
            .filter(|a| !a.is_empty());
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::create_pr_with_account(
                &root,
                &title,
                &body,
                draft,
                gh_account.as_deref(),
            )
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.git_op_gen == op_gen {
                    this.git_busy = None;
                }
                let same_target = this.selected_project == origin_project
                    && this.project_root().as_deref() == Some(origin_root.as_path());
                match res {
                    Ok(Ok(pr)) => {
                        if same_target {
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
                            this.git_notice = Some(GitNotice::new(label, url, false));
                            this.refresh_git(true, cx);
                        }
                        if watch_after
                            && let Some(pid) = origin_project.clone()
                        {
                            this.start_pr_watch_for(
                                pid,
                                origin_session.clone(),
                                origin_root.clone(),
                                origin_worktree.clone(),
                                origin_harness,
                                origin_model.clone(),
                                None,
                                false,
                                cx,
                            );
                        }
                    }
                    Ok(Err(err)) => {
                        if same_target {
                            this.git_notice = Some(GitNotice::new(err, None, true));
                            this.refresh_git(false, cx);
                        }
                    }
                    Err(_) => {
                        if same_target {
                            this.git_notice = Some(GitNotice::new(
                                "Pull request task failed unexpectedly.",
                                None,
                                true,
                            ));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // --- PR Watch controller helpers ---

    pub(super) fn current_pr_watch_harness(&self) -> PrWatchHarness {
        match self.engine.acp_backend() {
            Some(backend) => PrWatchHarness::Acp { backend },
            None => PrWatchHarness::Builtin,
        }
    }

    pub(super) fn current_pr_watch_model(&self) -> Option<String> {
        match self.engine {
            ChatEngine::Builtin | ChatEngine::OpenCode | ChatEngine::EntropySidecar => {
                self.selected_model.clone()
            }
            ChatEngine::Subscription(p) => self
                .resolved_cloud_model(p)
                .map(|r| r.raw_model_id)
                .or_else(|| self.provider_selected_model.get(&p).cloned()),
        }
    }

    /// Returns the PR watch relevant to the currently open project / branch / thread, if any.
    pub(super) fn active_pr_watch(&self) -> Option<PrWatchRecord> {
        let pid = self.selected_project.as_deref()?;
        if let Some(pr) = self.git_status.as_ref().and_then(|gs| gs.open_pr.as_ref())
            && pr.number > 0
            && let Some(w) = self.backend.app.pr_watcher.for_pr(pid, pr.number)
        {
            return Some(w);
        }
        if let Some(br) = self.git_status.as_ref().and_then(|gs| gs.branch.as_deref())
            && let Some(w) = self.backend.app.pr_watcher.for_branch(pid, br)
        {
            return Some(w);
        }
        if let Some(sid) = self.active_session.as_deref()
            && let Some(w) = self.backend.app.pr_watcher.active_for_session(pid, sid)
        {
            return Some(w);
        }
        None
    }

    pub(super) fn toggle_pr_watch_panel(&mut self, cx: &mut Context<Self>) {
        if matches!(self.git_panel, Some(GitPanel::PrWatch { .. })) {
            self.git_panel = None;
            cx.notify();
            return;
        }
        if let Some(w) = self.active_pr_watch() {
            let wid = w.id.clone();
            self.git_panel = Some(GitPanel::PrWatch {
                watch_id: Some(wid.clone()),
            });
            cx.notify();
            self.poll_pr_watch_now(wid, cx);
        } else {
            self.start_pr_watch(None, true, cx);
        }
    }

    pub(super) fn start_pr_watch(
        &mut self,
        policy_override: Option<PrWatchPolicy>,
        open_panel: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(project_id) = self.selected_project.clone() else {
            return;
        };
        let Some(root) = self.project_root() else {
            return;
        };
        let session_id = self.active_session.clone().unwrap_or_default();
        let harness = self.current_pr_watch_harness();
        let model_id = self.current_pr_watch_model();
        let worktree_path = self.active_chat_worktree().map(|w| w.path);
        self.start_pr_watch_for(
            project_id,
            session_id,
            root,
            worktree_path,
            harness,
            model_id,
            policy_override,
            open_panel,
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn start_pr_watch_for(
        &mut self,
        project_id: String,
        session_id: String,
        root: PathBuf,
        worktree_path: Option<PathBuf>,
        harness: PrWatchHarness,
        model_id: Option<String>,
        policy_override: Option<PrWatchPolicy>,
        open_panel: bool,
        cx: &mut Context<Self>,
    ) {
        if self.pr_watch_busy {
            return;
        }
        let default_policy = {
            let s = self.backend.app.settings.lock_or_recover();
            PrWatchPolicy {
                fix_target: s.pr_watch_default_fix_target,
                merge_method: s.pr_watch_default_merge_method,
                max_fix_attempts: s.pr_watch_default_max_fix_attempts,
                ..PrWatchPolicy::default()
            }
        };

        self.pr_watch_busy = true;
        cx.notify();
        let origin_project = Some(project_id.clone());
        let origin_root = root.clone();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = git::pr_snapshot(&root, None)
                .await
                .map(|snap| {
                    let policy = policy_override.unwrap_or_else(|| {
                        app.pr_watcher
                            .for_pr(&project_id, snap.number)
                            .map(|w| w.policy)
                            .unwrap_or(default_policy)
                    });
                    app.pr_watcher.upsert_watch(StartWatchRequest {
                        project_id,
                        session_id,
                        harness,
                        model_id,
                        worktree_path,
                        snapshot: snap,
                        policy,
                    })
                })
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.pr_watch_busy = false;
                let same_target = this.selected_project == origin_project
                    && this.project_root().as_deref() == Some(origin_root.as_path());
                if same_target {
                    match res {
                        Ok(Ok(rec)) => {
                            if let Some(gs) = &mut this.git_status
                                && let Some(snap) = &rec.last_snapshot
                            {
                                gs.open_pr = Some(snap.to_info());
                            }
                            if open_panel {
                                this.git_panel = Some(GitPanel::PrWatch {
                                    watch_id: Some(rec.id.clone()),
                                });
                            }
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice::new(
                                format!("Couldn't watch PR: {err}"),
                                None,
                                true,
                            ));
                        }
                        Err(_) => {}
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn stop_pr_watch(&mut self, watch_id: String, cx: &mut Context<Self>) {
        if let Some(removed) = self.backend.app.pr_watcher.unwatch(&watch_id) {
            if matches!(self.git_panel, Some(GitPanel::PrWatch { .. })) {
                self.git_panel = None;
            }
            self.git_notice = Some(GitNotice::new(
                format!("Stopped watching PR #{}.", removed.pr_number),
                None,
                false,
            ));
            cx.notify();
        }
    }

    pub(super) fn update_pr_watch_policy(
        &mut self,
        watch_id: String,
        policy: PrWatchPolicy,
        cx: &mut Context<Self>,
    ) {
        let _ = self.backend.app.set_pr_watch_defaults(
            policy.fix_target,
            policy.merge_method,
            policy.max_fix_attempts,
        );
        self.backend.app.pr_watcher.update_policy(&watch_id, policy);
        cx.notify();
    }

    pub(super) fn poll_pr_watch_now(&mut self, watch_id: String, cx: &mut Context<Self>) {
        if self.pr_watch_busy {
            return;
        }
        let origin_project = self.selected_project.clone();
        let origin_root = self.project_root();
        self.pr_watch_busy = true;
        cx.notify();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = PrWatcher::poll_now(&app, &watch_id)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.pr_watch_busy = false;
                let same_target = this.selected_project == origin_project
                    && this.project_root() == origin_root;
                if same_target && let Ok(Err(err)) = res {
                    this.git_notice = Some(GitNotice::new(
                        format!("PR refresh failed: {err}"),
                        None,
                        true,
                    ));
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn run_pr_watch_fix(
        &mut self,
        watch_id: String,
        target: PrFixTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pr_watch_busy {
            return;
        }
        let Some(watch) = self.backend.app.pr_watcher.get(&watch_id) else {
            return;
        };
        let pid = watch.project_id.clone();
        let eng = pr_watch_harness_to_engine(watch.harness);
        let origin_project = self.selected_project.clone();
        let origin_root = self.project_root();
        self.pr_watch_busy = true;
        cx.notify();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = PrWatcher::trigger_manual_fix(&app, &watch_id, Some(target))
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.pr_watch_busy = false;
                let same_target = this.selected_project == origin_project
                    && this.project_root() == origin_root;
                match res {
                    Ok(Ok(target_sid)) => {
                        this.refresh_sessions(cx);
                        if same_target
                            && (target == PrFixTarget::NewThread
                                || this.active_session.as_deref() != Some(target_sid.as_str()))
                        {
                            this.git_panel = None;
                            this.open_session(pid, target_sid, eng, window, cx);
                        }
                    }
                    Ok(Err(err)) => {
                        if same_target {
                            this.git_notice = Some(GitNotice::new(
                                format!("Couldn't start PR fix: {err}"),
                                None,
                                true,
                            ));
                        }
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn run_pr_watch_merge(&mut self, watch_id: String, cx: &mut Context<Self>) {
        if self.pr_watch_busy {
            return;
        }
        let origin_project = self.selected_project.clone();
        let origin_root = self.project_root();
        self.pr_watch_busy = true;
        cx.notify();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = PrWatcher::trigger_manual_merge(&app, &watch_id)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.pr_watch_busy = false;
                let same_target = this.selected_project == origin_project
                    && this.project_root() == origin_root;
                if same_target {
                    match res {
                        Ok(Ok(msg)) => {
                            this.confirm_git_merge = None;
                            this.git_notice = Some(GitNotice::new(
                                if msg.trim().is_empty() {
                                    "Pull request merged.".to_string()
                                } else {
                                    msg
                                },
                                None,
                                false,
                            ));
                            this.refresh_git(true, cx);
                        }
                        Ok(Err(err)) => {
                            this.git_notice = Some(GitNotice::new(
                                format!("Merge failed: {err}"),
                                None,
                                true,
                            ));
                        }
                        Err(_) => {}
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Quiet top bar shown for non-Git project folders so users can initialize Git in one click
    /// with a beginner-friendly explainer.
    pub(super) fn render_git_init_button(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let busy = self.git_busy.is_some();
        h_flex()
            .flex_shrink_0()
            .gap_1p5()
            .items_center()
            .when_some(self.git_busy.clone(), |row, msg| {
                row.child(div().text_xs().text_color(p.accent).child(msg))
            })
            .child(
                Button::new("git-init-repo-btn")
                    .ghost()
                    .xsmall()
                    .disabled(busy)
                    .icon(IconName::GitBranch)
                    .label("Init Git")
                    .tooltip("Initialize a local Git repository for checkpoints, diffs, and undo")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.run_git_init(cx);
                    })),
            )
    }

    /// Shared branch-switcher popover body (used both in the composer footer and floating info panel).
    pub(super) fn render_branch_switcher_popover_content(
        id_prefix: &'static str,
        branches: &[git::BranchInfo],
        new_branch_input: Entity<InputState>,
        entity_branch: Entity<Self>,
        pop_state: gpui_kit::WeakEntity<gpui_kit::component::popover::PopoverState>,
        p: crate::theme::Palette,
        cx: &App,
    ) -> Div {
        let ent_create = entity_branch.clone();
        let ent_refresh = entity_branch.clone();
        let input_ref = new_branch_input.clone();
        let input_submit = new_branch_input;
        let pop_create = pop_state.clone();
        v_flex()
            .w(px(280.0))
            .gap_2()
            .child(
                v_flex()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child("Git branches"),
                            )
                            .child(
                                Button::new(SharedString::from(format!("{id_prefix}-refresh")))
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
                        div()
                            .text_size(px(11.0))
                            .text_color(p.muted)
                            .child(
                                "Separate timelines for edits — switch or create one to keep main untouched.",
                            ),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-scroll")))
                    .max_h(px(200.0))
                    .overflow_y_scrollbar()
                    .child(
                        v_flex()
                            .gap_0p5()
                            .when(branches.is_empty(), |col| {
                                col.child(
                                    div()
                                        .px_2()
                                        .py_2()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("No branches yet — commit or create one below."),
                                )
                            })
                            .children(branches.iter().enumerate().map(
                        |(i, br)| {
                            let bname = br.name.clone();
                            let is_cur = br.is_current;
                            let ent = entity_branch.clone();
                            let pop_pick = pop_state.clone();
                            h_flex()
                                .id((SharedString::from(format!("{id_prefix}-item")), i))
                                .w_full()
                                .cursor_pointer()
                                .px_2()
                                .py_1()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .rounded(crate::design::radius::SM)
                                .when(is_cur, |row| row.bg(p.chip))
                                .hover(move |row| row.bg(p.hover))
                                .on_click(move |_, window, cx| {
                                    if let Some(pop) = pop_pick.upgrade() {
                                        pop.update(cx, |s, cx| s.dismiss(window, cx));
                                    }
                                    if !is_cur {
                                        ent.update(cx, |this, cx| {
                                            this.run_checkout_branch(bname.clone(), false, cx);
                                        });
                                    }
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .font_family(crate::design::font::MONO)
                                        .text_color(if is_cur { p.accent } else { p.text })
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
                        },
                    ))),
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
                            .child(div().flex_1().min_w_0().child(Input::new(&input_ref).small()))
                            .child({
                                let can_create = !input_ref.read(cx).value().trim().is_empty();
                                Button::new(SharedString::from(format!("{id_prefix}-create")))
                                    .xsmall()
                                    .primary()
                                    .disabled(!can_create)
                                    .label("Create")
                                    .on_click(move |_, window, cx| {
                                        let name =
                                            input_submit.read(cx).value().trim().to_string();
                                        if !name.is_empty() {
                                            input_submit.update(cx, |s, cx| {
                                                s.set_value("", window, cx);
                                            });
                                            if let Some(pop) = pop_create.upgrade() {
                                                pop.update(cx, |s, cx| s.dismiss(window, cx));
                                            }
                                            ent_create.update(cx, |this, cx| {
                                                this.run_checkout_branch(name, true, cx);
                                            });
                                        }
                                    })
                            }),
                    ),
            )
    }

    pub(super) fn render_git_header_controls(
        &self,
        st: &GitStatus,
        p: crate::theme::Palette,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let dirty = st.dirty_count();
        let git_busy = self.git_busy.is_some();
        let can_commit = dirty > 0 && !git_busy;
        let can_push = st.has_remote && !st.detached && !git_busy;
        let push_actionable = st.ahead > 0 || (st.upstream.is_none() && st.has_remote);
        let push_highlighted = dirty == 0 && push_actionable && can_push;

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
            && st.gh_authenticated
            && open_pr.is_none()
            && (dirty > 0 || st.ahead > 0 || st.upstream.is_none());
        let has_diff_stats = st.total_added > 0 || st.total_removed > 0;
        let diff_added = st.total_added;
        let diff_removed = st.total_removed;

        h_flex()
            .flex_shrink_0()
            .gap_1p5()
            .items_center()
            .when(dirty > 0, |row| {
                        let diff_open = self.show_diff_drawer;
                        let diff_tip = if diff_open {
                            "Hide Diff Review (⌘⇧D)".to_string()
                        } else {
                            format!(
                                "{dirty} changed file{} · Open Diff Review (⌘⇧D)",
                                if dirty == 1 { "" } else { "s" }
                            )
                        };
                        row.child(
                            h_flex()
                                .id("git-open-diff-dirty")
                                .cursor_pointer()
                                .px_1p5()
                                .py(px(2.0))
                                .gap_1()
                                .items_center()
                                .rounded(crate::design::radius::SM)
                                .when(diff_open, |d| d.bg(p.selected))
                                .hover(move |d| d.bg(p.hover))
                                .tooltip(move |w, cx| Tooltip::new(diff_tip.clone()).build(w, cx))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if this.show_diff_drawer {
                                        this.show_diff_drawer = false;
                                        this.focus_composer(window, cx);
                                        cx.notify();
                                    } else {
                                        this.toggle_diff_drawer(Some(DiffScope::WorkingTree), cx);
                                    }
                                }))
                                .child(
                                    Icon::new(IconName::FileDiff)
                                        .size(px(12.5))
                                        .flex_shrink_0()
                                        .text_color(if diff_open { p.text } else { p.muted }),
                                )
                                .when(has_diff_stats, |pill| {
                                    pill.child(
                                        h_flex()
                                            .gap_1()
                                            .text_size(px(11.0))
                                            .font_family(crate::design::font::MONO)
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
                                .when(!has_diff_stats, |pill| {
                                    pill.child(
                                        div().text_xs().text_color(p.muted).child("Diff"),
                                    )
                                }),
                        )
                    })
                    .when(dirty == 0, |row| {
                        let diff_open = self.show_diff_drawer;
                        row.child(
                            Button::new("git-open-diff-clean")
                                .when(diff_open, |b| b.primary())
                                .when(!diff_open, |b| b.ghost())
                                .xsmall()
                                .icon(IconName::FileDiff)
                                .label("Diff")
                                .tooltip(if diff_open {
                                    "Hide Diff Review (⌘⇧D)"
                                } else {
                                    "Open Diff Review (⌘⇧D)"
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if this.show_diff_drawer {
                                        this.show_diff_drawer = false;
                                        this.focus_composer(window, cx);
                                        cx.notify();
                                    } else {
                                        this.toggle_diff_drawer(None, cx);
                                    }
                                })),
                        )
                    })
                    .when(st.ahead > 0 && !(st.has_remote && push_actionable), |row| {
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
                    })
                    .when(!st.has_remote, |row| {
                        let github_ready =
                            st.gh_available && st.gh_authenticated && st.git_identity_configured;
                        if github_ready {
                            row.child(
                                Button::new("git-publish-btn")
                                    .xsmall()
                                    .disabled(git_busy)
                                    .label("Publish")
                                    .tooltip("Create a GitHub repository and push this branch via gh")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_publish_panel(window, cx);
                                    })),
                            )
                        } else {
                            let setup_tip = if !st.git_identity_configured {
                                "Set your Git name & email and sign in to GitHub so you can publish repositories"
                            } else if !st.gh_available {
                                "Install GitHub CLI (gh) and sign in to publish this repository to GitHub"
                            } else {
                                "Sign in to GitHub CLI (gh) to publish this repository and open pull requests"
                            };
                            row.child(
                                Button::new("git-setup-btn")
                                    .xsmall()
                                    .ghost()
                                    .disabled(git_busy)
                                    .icon(IconName::Wrench)
                                    .label("Set up Git")
                                    .tooltip(setup_tip)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_git_setup_panel(window, cx);
                                    })),
                            )
                        }
                    })
                    .when(can_one_click_ship, |row| {
                        if self.confirm_git_ship {
                            row.child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        Button::new("git-one-click-ship-confirm")
                                            .xsmall()
                                            .primary()
                                            .disabled(git_busy)
                                            .label("Confirm & open PR")
                                            .tooltip("Stage all changes, commit, push, and open a GitHub PR")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.confirm_git_ship = false;
                                                this.run_one_click_ship(false, window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("git-one-click-ship-cancel")
                                            .xsmall()
                                            .ghost()
                                            .label("Cancel")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_git_ship = false;
                                                cx.notify();
                                            })),
                                    ),
                            )
                        } else {
                            row.child(
                                Button::new("git-one-click-ship")
                                    .xsmall()
                                    .primary()
                                    .disabled(git_busy)
                                    .label("Commit & PR")
                                    .tooltip("AI ship: branches off main if needed, writes commit & PR messages, commits, pushes, and opens a GitHub PR")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_git_ship = true;
                                        cx.notify();
                                    })),
                            )
                        }
                    })
                    .when(dirty > 0, |row| {
                        row.child(
                            Button::new("git-commit-btn")
                                .xsmall()
                                .when(!can_one_click_ship, |b| b.primary())
                                .disabled(!can_commit)
                                .label(commit_label)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_commit_panel(window, cx);
                                })),
                        )
                    })
                    .when(st.has_remote && push_actionable, |row| {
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
                    })
                    .when(st.has_remote, |row| {
                        let active_watch = self.active_pr_watch();
                        let watch_panel_open = matches!(self.git_panel, Some(GitPanel::PrWatch { .. }));
                        match open_pr {
                            Some(pr) => {
                                let url = pr.url.clone();
                                let label = if pr.number > 0 {
                                    format!("PR #{} ↗", pr.number)
                                } else {
                                    "Open PR ↗".into()
                                };
                                let row = row.child(
                                    Button::new("git-pr-btn")
                                        .ghost()
                                        .xsmall()
                                        .label(label)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Err(e) = files::open_url(&url) {
                                                this.git_notice = Some(GitNotice::new(
                                                    format!("Couldn't open PR link: {e}"),
                                                    None,
                                                    true,
                                                ));
                                                cx.notify();
                                            }
                                        })),
                                );
                                if let Some(watch) = active_watch {
                                    let dot_color = pr_watch_color(&watch, p);
                                    let badge_text = watch.badge_label();
                                    let tip = format!(
                                        "PR #{} watch: {} · On failure: {} ({}) · On pass: {}",
                                        watch.pr_number,
                                        badge_text,
                                        watch.policy.on_ci_failure.label(),
                                        watch.policy.fix_target.label(),
                                        watch.policy.on_ci_pass.label(),
                                    );
                                    row.child(
                                        h_flex()
                                            .id("git-pr-watch-pill")
                                            .h(px(22.0))
                                            .px_2()
                                            .gap_1p5()
                                            .items_center()
                                            .rounded(px(6.0))
                                            .cursor_pointer()
                                            .bg(if watch_panel_open {
                                                dot_color.opacity(0.22)
                                            } else {
                                                dot_color.opacity(0.13)
                                            })
                                            .border_1()
                                            .border_color(dot_color.opacity(0.45))
                                            .hover(move |d| d.bg(dot_color.opacity(0.24)))
                                            .tooltip(move |w, cx| {
                                                Tooltip::new(tip.clone()).build(w, cx)
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_pr_watch_panel(cx);
                                            }))
                                            .child(
                                                div()
                                                    .size(px(6.5))
                                                    .rounded_full()
                                                    .bg(dot_color),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(dot_color)
                                                    .child(badge_text),
                                            ),
                                    )
                                } else if st.gh_available {
                                    row.child(
                                        Button::new("git-pr-watch-btn")
                                            .ghost()
                                            .xsmall()
                                            .disabled(self.pr_watch_busy)
                                            .label(if self.pr_watch_busy {
                                                "Watching…"
                                            } else {
                                                "Watch"
                                            })
                                            .tooltip("Watch this PR for CI failures, reviews, conflicts, auto-fix, or auto-merge")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_pr_watch_panel(cx);
                                            })),
                                    )
                                } else {
                                    row
                                }
                            }
                            None if dirty > 0 || push_actionable => row.child(
                                Button::new("git-pr-btn")
                                    .ghost()
                                    .xsmall()
                                    .disabled(!can_pr)
                                    .label("PR")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_pr_panel(window, cx);
                                    })),
                            ),
                            None => row,
                        }
                    })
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
                let all_files: Vec<_> = files_list.to_vec();
                let all_paths_for_sel: Vec<String> =
                    files_list.iter().map(|f| f.path.clone()).collect();
                let selected_count = files_list
                    .iter()
                    .filter(|f| selected_files.contains(&f.path))
                    .count();
                let can_push = st.is_some_and(|s| s.has_remote && !s.detached);
                let missing_identity = st.is_some_and(|s| !s.git_identity_configured);
                let confirm_path = confirm_discard.clone();
                let msg_empty = message_input.read(cx).value().trim().is_empty();

                v_flex()
                    .flex_shrink_0()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .bg(p.panel)
                    .border_b_1()
                    .border_color(p.line)
                    .when(missing_identity, |col| {
                        col.child(
                            h_flex()
                                .px_2p5()
                                .py_1p5()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .rounded(crate::design::radius::SM)
                                .bg(p.warn.opacity(0.12))
                                .border_1()
                                .border_color(p.warn.opacity(0.45))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.text)
                                        .child("Git needs your name & email before saving your first commit."),
                                )
                                .child(
                                    Button::new("git-commit-setup-link")
                                        .xsmall()
                                        .label("Set up Git →")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.toggle_git_setup_panel(window, cx);
                                        })),
                                ),
                        )
                    })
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
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .flex_shrink_0()
                                    .when(files_list.len() > 1, |r| {
                                        r.child(
                                            Button::new("git-commit-sel-all")
                                                .ghost()
                                                .xsmall()
                                                .disabled(selected_count == files_list.len())
                                                .label("All")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    if let Some(GitPanel::Commit {
                                                        selected_files,
                                                        ..
                                                    }) = &mut this.git_panel
                                                    {
                                                        *selected_files =
                                                            all_paths_for_sel.iter().cloned().collect();
                                                        cx.notify();
                                                    }
                                                })),
                                        )
                                        .child(
                                            Button::new("git-commit-sel-none")
                                                .ghost()
                                                .xsmall()
                                                .disabled(selected_count == 0)
                                                .label("None")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if let Some(GitPanel::Commit {
                                                        selected_files,
                                                        ..
                                                    }) = &mut this.git_panel
                                                    {
                                                        selected_files.clear();
                                                        cx.notify();
                                                    }
                                                })),
                                        )
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Click files to include/exclude, or discard"),
                                    ),
                            ),
                    )
                    .when(!all_files.is_empty(), |col| {
                        col.child(
                            div()
                                .id("git-commit-files-scroll")
                                .w_full()
                                .max_h(px(140.0))
                                .overflow_y_scrollbar()
                                .child(
                                    h_flex()
                                        .flex_wrap()
                                        .gap_1()
                                        .children(all_files.into_iter().enumerate().map(|(fi, f)| {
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
                                                        .font_family(crate::design::font::MONO)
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
                                                    .disabled(busy)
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
                                                    .label("Cancel")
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
                                })),
                                ),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().min_w_0().child(Input::new(message_input).small()))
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
                                    .disabled(busy || self.git_drafting || selected_count == 0 || msg_empty)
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
                                        .disabled(busy || self.git_drafting || selected_count == 0 || msg_empty)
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
                let vis_segment = |id: &'static str,
                                   icon: IconName,
                                   label: &'static str,
                                   active: bool,
                                   target_private: bool,
                                   tip: &'static str| {
                    h_flex()
                        .id(id)
                        .h(px(24.0))
                        .px_2()
                        .gap_1()
                        .items_center()
                        .justify_center()
                        .rounded(crate::design::radius::SM)
                        .cursor_pointer()
                        .bg(if active {
                            p.accent
                        } else {
                            hsla(0.0, 0.0, 0.0, 0.0)
                        })
                        .text_color(if active { p.accent_text } else { p.muted })
                        .when(!active, |el| {
                            el.hover(move |d| d.bg(p.hover).text_color(p.text))
                        })
                        .tooltip(move |w, cx| Tooltip::new(tip).build(w, cx))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(GitPanel::Publish { private, .. }) = &mut this.git_panel
                                && *private != target_private
                            {
                                *private = target_private;
                                cx.notify();
                            }
                        }))
                        .child(
                            Icon::new(icon)
                                .size(px(11.5))
                                .flex_shrink_0()
                                .text_color(if active { p.accent_text } else { p.muted }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .child(label),
                        )
                };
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
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Publish local repository to GitHub"),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .p(px(2.0))
                                    .gap(px(2.0))
                                    .items_center()
                                    .rounded(crate::design::radius::MD)
                                    .bg(p.chip)
                                    .border_1()
                                    .border_color(p.line.opacity(0.75))
                                    .child(vis_segment(
                                        "git-pub-vis-private",
                                        IconName::Lock,
                                        "Private",
                                        is_private,
                                        true,
                                        "Only you and invited collaborators can see this GitHub repository",
                                    ))
                                    .child(vis_segment(
                                        "git-pub-vis-public",
                                        IconName::Globe,
                                        "Public",
                                        !is_private,
                                        false,
                                        "Anyone on the internet can see this GitHub repository",
                                    )),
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
                                    .child(if is_private {
                                        "Creates a private GitHub repo (`gh repo create --private --source=. --remote=origin --push`)."
                                    } else {
                                        "Creates a public GitHub repo (`gh repo create --public --source=. --remote=origin --push`)."
                                    }),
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
            GitPanel::Setup {
                status,
                checking,
                name_input,
                email_input,
                ..
            } => {
                let is_checking = *checking;
                let has_remote = st.is_some_and(|s| s.has_remote);
                let step_badge = |ok: bool, ok_text: String, pending_text: &'static str| {
                    h_flex()
                        .flex_shrink_0()
                        .px_1p5()
                        .py(px(1.5))
                        .gap_1()
                        .items_center()
                        .rounded(crate::design::radius::SM)
                        .bg(if ok {
                            p.good.opacity(0.14)
                        } else {
                            p.warn.opacity(0.14)
                        })
                        .child(
                            Icon::new(if ok {
                                IconName::CircleCheck
                            } else {
                                IconName::CircleDot
                            })
                            .size(px(11.0))
                            .text_color(if ok { p.good } else { p.warn }),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(if ok { p.good } else { p.warn })
                                .child(if ok { ok_text } else { pending_text.into() }),
                        )
                };

                v_flex()
                    .flex_shrink_0()
                    .px_4()
                    .py_3()
                    .gap_2p5()
                    .bg(p.panel)
                    .border_b_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_start()
                            .gap_2()
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child("Set up Git & GitHub"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Complete these quick steps to save commits, publish repos, and open pull requests."),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        Button::new("git-setup-recheck")
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::RefreshCw)
                                            .disabled(is_checking)
                                            .label(if is_checking {
                                                "Checking…"
                                            } else {
                                                "Check again"
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.refresh_git_setup_status(window, cx);
                                                this.refresh_git(false, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("git-setup-close")
                                            .ghost()
                                            .xsmall()
                                            .label("Close")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.git_panel = None;
                                                this.focus_composer(window, cx);
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .when(status.is_none(), |col| {
                        col.child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Checking local Git and GitHub CLI setup…"),
                        )
                    })
                    .when_some(status.as_ref(), |col, setup| {
                        let id_ok = setup.git_installed && setup.has_identity();
                        let id_summary = match (&setup.git_user_name, &setup.git_user_email) {
                            (Some(n), Some(e)) => format!("{n} <{e}>"),
                            _ => "Ready".into(),
                        };
                        let gh_ok = setup.gh_installed;
                        let auth_ok = setup.gh_installed && setup.gh_authenticated;
                        let auth_summary = match &setup.gh_username {
                            Some(u) => format!("Signed in as @{u}"),
                            None => "Signed in".into(),
                        };
                        let all_ready = setup.ready_for_github();
                        let has_brew = setup.brew_installed;

                        col
                            // Step 1: Git & Author Identity
                            .child(
                                v_flex()
                                    .p_2p5()
                                    .gap_1p5()
                                    .rounded(crate::design::radius::MD)
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line.opacity(0.85))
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
                                                    .child("1. Git & author identity"),
                                            )
                                            .child(step_badge(
                                                id_ok,
                                                id_summary,
                                                if setup.git_installed {
                                                    "Needs name & email"
                                                } else {
                                                    "Git not installed"
                                                },
                                            )),
                                    )
                                    .when(!setup.git_installed, |box_| {
                                        box_.child(
                                            h_flex()
                                                .justify_between()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child("Install Apple Command Line Tools to get Git on this Mac."),
                                                )
                                                .child(
                                                    Button::new("git-setup-install-git")
                                                        .xsmall()
                                                        .primary()
                                                        .label("Install Git")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.launch_git_install(cx);
                                                        })),
                                                ),
                                        )
                                    })
                                    .when(setup.git_installed && !setup.has_identity(), |box_| {
                                        box_.child(
                                            div()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child("Git stamps every commit with your name and email (saved to ~/.gitconfig)."),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .child(Input::new(name_input).small()),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .child(Input::new(email_input).small()),
                                                )
                                                .child(
                                                    Button::new("git-setup-save-id")
                                                        .small()
                                                        .primary()
                                                        .disabled(busy)
                                                        .label("Save")
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.save_git_identity(window, cx);
                                                            },
                                                        )),
                                                ),
                                        )
                                    }),
                            )
                            // Step 2: GitHub CLI (gh)
                            .child(
                                h_flex()
                                    .p_2p5()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .rounded(crate::design::radius::MD)
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line.opacity(0.85))
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.text)
                                                    .child("2. GitHub CLI (gh)"),
                                            )
                                            .when(!gh_ok, |t| {
                                                t.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child("Used on the host (outside the sandbox) to publish repos and open PRs."),
                                                )
                                            }),
                                    )
                                    .child(if gh_ok {
                                        step_badge(true, "Installed".into(), "").into_any_element()
                                    } else {
                                        h_flex()
                                            .flex_shrink_0()
                                            .gap_1p5()
                                            .items_center()
                                            .when(has_brew, |r| {
                                                r.child(
                                                    Button::new("git-setup-install-gh-brew")
                                                        .xsmall()
                                                        .primary()
                                                        .label("Install via Homebrew…")
                                                        .tooltip("Opens Terminal to run `brew install gh && gh auth login`")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.launch_gh_install(cx);
                                                        })),
                                                )
                                            })
                                            .child(
                                                Button::new("git-setup-download-gh")
                                                    .xsmall()
                                                    .when(!has_brew, |b| b.primary())
                                                    .when(has_brew, |b| b.ghost())
                                                    .label("cli.github.com ↗")
                                                    .on_click(|_, _, _| {
                                                        let _ = files::open_url(
                                                            "https://cli.github.com",
                                                        );
                                                    }),
                                            )
                                            .into_any_element()
                                    }),
                            )
                            // Step 3: Sign in to GitHub
                            .child(
                                h_flex()
                                    .p_2p5()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .rounded(crate::design::radius::MD)
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line.opacity(0.85))
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.text)
                                                    .child("3. Sign in to GitHub"),
                                            )
                                            .when(!auth_ok, |t| {
                                                t.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child("Opens Terminal for browser sign-in (`gh auth login --web`). Token stays in Keychain."),
                                                )
                                            }),
                                    )
                                    .child(if auth_ok {
                                        step_badge(true, auth_summary, "").into_any_element()
                                    } else {
                                        Button::new("git-setup-gh-login")
                                            .xsmall()
                                            .primary()
                                            .disabled(!gh_ok)
                                            .icon(IconName::LogIn)
                                            .label("Sign in in Terminal…")
                                            .tooltip(if gh_ok {
                                                "Opens macOS Terminal to run `gh auth login --web`"
                                            } else {
                                                "Install GitHub CLI (step 2) first"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.launch_gh_login(cx);
                                            }))
                                            .into_any_element()
                                    }),
                            )
                            .when(all_ready, |col| {
                                col.child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(p.good)
                                                .child("Git & GitHub are ready to use!"),
                                        )
                                        .when(!has_remote, |r| {
                                            r.child(
                                                Button::new("git-setup-go-publish")
                                                    .small()
                                                    .primary()
                                                    .label("Publish to GitHub →")
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.toggle_publish_panel(window, cx);
                                                        },
                                                    )),
                                            )
                                        }),
                                )
                            })
                    })
            }
            GitPanel::Pr {
                title_input,
                body_input,
                draft,
                watch_after,
                ..
            } => {
                let is_draft = *draft;
                let will_watch = *watch_after;
                let will_push = st.is_some_and(|s| s.upstream.is_none() || s.ahead > 0);
                let gh_installed = st.is_some_and(|s| s.gh_available);
                let gh_authed = st.is_some_and(|s| s.gh_authenticated);
                let gh_ok = gh_installed && gh_authed;
                let pr_title_empty = title_input.read(cx).value().trim().is_empty();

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
                                    )
                                    .child(
                                        Button::new("git-pr-watch-after-toggle")
                                            .xsmall()
                                            .when(will_watch, |b| b.primary())
                                            .label(if will_watch {
                                                "Watch CI: On"
                                            } else {
                                                "Watch CI: Off"
                                            })
                                            .tooltip("Automatically start watching CI & review status after creating this PR")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if let Some(GitPanel::Pr { watch_after, .. }) =
                                                    &mut this.git_panel
                                                {
                                                    *watch_after = !*watch_after;
                                                    cx.notify();
                                                }
                                            })),
                                    ),
                            ),
                    )
                    .when(!gh_ok, |col| {
                        col.child(
                            h_flex()
                                .justify_between()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(p.warn)
                                        .child(if !gh_installed {
                                            "GitHub CLI (gh) is not installed yet. Set up Git to install and sign in."
                                        } else {
                                            "GitHub CLI is installed, but you are not signed in yet."
                                        }),
                                )
                                .child(
                                    Button::new("git-pr-setup-link")
                                        .xsmall()
                                        .label("Set up Git →")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.toggle_git_setup_panel(window, cx);
                                        })),
                                ),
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
                                            .disabled(busy || self.git_drafting || !gh_ok || pr_title_empty)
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
            GitPanel::PrWatch { watch_id } => {
                let watch = watch_id
                    .as_deref()
                    .and_then(|id| self.backend.app.pr_watcher.get(id))
                    .or_else(|| self.active_pr_watch());
                let Some(watch) = watch else {
                    return v_flex()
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
                                        .text_color(p.muted)
                                        .child("No active PR watch for this branch."),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .child(
                                            Button::new("prw-start-empty")
                                                .xsmall()
                                                .primary()
                                                .disabled(self.pr_watch_busy)
                                                .label("Start watching")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.start_pr_watch(None, true, cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("prw-close-empty")
                                                .xsmall()
                                                .ghost()
                                                .label("Close")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.git_panel = None;
                                                    this.focus_composer(window, cx);
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        );
                };

                let wid = watch.id.clone();
                let pr_url = watch.pr_url.clone();
                let policy = watch.policy.clone();
                let dot_color = pr_watch_color(&watch, p);
                let snap = watch.last_snapshot.clone();
                let is_open = snap.as_ref().is_none_or(|s| s.is_open());
                let can_merge = is_open
                    && snap
                        .as_ref()
                        .is_none_or(|s| !s.is_draft && !s.has_conflicts());
                let fix_thread_link = watch.last_fix_thread_id.clone().map(|sid| {
                    (
                        watch.project_id.clone(),
                        sid,
                        pr_watch_harness_to_engine(watch.harness),
                    )
                });
                let short_sha = snap
                    .as_ref()
                    .map(|s| s.short_sha().to_string())
                    .filter(|s| !s.is_empty());

                let wid_refresh = wid.clone();
                let wid_stop = wid.clone();
                let wid_fail_notify = wid.clone();
                let wid_fail_fix = wid.clone();
                let wid_target_cur = wid.clone();
                let wid_target_new = wid.clone();
                let wid_push = wid.clone();
                let wid_pass_notify = wid.clone();
                let wid_pass_agent = wid.clone();
                let wid_pass_merge = wid.clone();
                let wid_reviews = wid.clone();
                let wid_conflicts = wid.clone();
                let wid_req_appr = wid.clone();
                let wid_del_br = wid.clone();
                let wid_reset = wid.clone();
                let wid_fix_cur = wid.clone();
                let wid_fix_new = wid.clone();
                let wid_merge_now = wid.clone();

                let p_fail_notify = policy.clone();
                let p_fail_fix = policy.clone();
                let p_target_cur = policy.clone();
                let p_target_new = policy.clone();
                let p_push = policy.clone();
                let p_pass_notify = policy.clone();
                let p_pass_agent = policy.clone();
                let p_pass_merge = policy.clone();
                let p_reviews = policy.clone();
                let p_conflicts = policy.clone();
                let p_req_appr = policy.clone();
                let p_del_br = policy.clone();

                let (sys_notif_on, notif_unfocused, notif_other_thread) = {
                    let s = self.backend.app.settings.lock_or_recover();
                    (
                        s.pr_system_notifications,
                        s.pr_notify_when_unfocused,
                        s.pr_notify_in_other_thread,
                    )
                };

                let checks_preview: Vec<_> = snap
                    .as_ref()
                    .map(|s| s.checks.iter().take(8).cloned().collect())
                    .unwrap_or_default();
                let extra_checks = snap
                    .as_ref()
                    .map(|s| s.checks.len().saturating_sub(checks_preview.len()))
                    .unwrap_or(0);

                v_flex()
                    .flex_shrink_0()
                    .px_4()
                    .py_3()
                    .gap_2p5()
                    .bg(p.panel)
                    .border_b_1()
                    .border_color(p.line)
                    // Row 1: Header
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .size(px(8.0))
                                            .flex_shrink_0()
                                            .rounded_full()
                                            .bg(dot_color),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .truncate()
                                            .child(format!(
                                                "PR #{} · {}",
                                                watch.pr_number, watch.pr_title
                                            )),
                                    )
                                    .when_some(short_sha, |row, sha| {
                                        row.child(
                                            div()
                                                .flex_shrink_0()
                                                .px_1p5()
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(p.chip)
                                                .text_size(px(10.0))
                                                .text_color(p.muted)
                                                .child(format!(
                                                    "{} → {} · {sha}",
                                                    watch.head_ref, watch.base_ref
                                                )),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        Button::new("prw-open-gh")
                                            .xsmall()
                                            .ghost()
                                            .label("GitHub ↗")
                                            .on_click(move |_, _, _| {
                                                let _ = files::open_url(&pr_url);
                                            }),
                                    )
                                    .child(
                                        Button::new("prw-refresh")
                                            .xsmall()
                                            .ghost()
                                            .disabled(self.pr_watch_busy)
                                            .label(if self.pr_watch_busy {
                                                "Checking…"
                                            } else {
                                                "Refresh"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.poll_pr_watch_now(wid_refresh.clone(), cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("prw-stop")
                                            .xsmall()
                                            .ghost()
                                            .label("Unwatch")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.stop_pr_watch(wid_stop.clone(), cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("prw-close")
                                            .xsmall()
                                            .ghost()
                                            .label("Close")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.git_panel = None;
                                                this.focus_composer(window, cx);
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    // Row 2: Live CI checks, review & conflict status
                    .child(
                        h_flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded(px(5.0))
                                    .bg(dot_color.opacity(0.14))
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(dot_color)
                                    .child(watch.badge_label()),
                            )
                            .when_some(snap.as_ref().filter(|s| !s.review_decision.is_empty()), |row, s| {
                                let (rc, rl) = match s.review_decision.as_str() {
                                    "APPROVED" => (p.good, "Approved"),
                                    "CHANGES_REQUESTED" => (p.bad, "Changes requested"),
                                    _ => (p.muted, "Review pending"),
                                };
                                row.child(
                                    div()
                                        .px_2()
                                        .py(px(2.0))
                                        .rounded(px(5.0))
                                        .bg(rc.opacity(0.12))
                                        .text_xs()
                                        .text_color(rc)
                                        .child(rl),
                                )
                            })
                            .when(snap.as_ref().is_some_and(|s| s.has_conflicts()), |row| {
                                row.child(
                                    div()
                                        .px_2()
                                        .py(px(2.0))
                                        .rounded(px(5.0))
                                        .bg(p.bad.opacity(0.14))
                                        .text_xs()
                                        .text_color(p.bad)
                                        .child("Merge conflicts"),
                                )
                            })
                            .children(checks_preview.into_iter().enumerate().map(|(ci, chk)| {
                                let cc = match chk.state {
                                    PrCheckState::Passing => p.good,
                                    PrCheckState::Failing | PrCheckState::Cancelled => p.bad,
                                    PrCheckState::Pending => p.warn,
                                    PrCheckState::Neutral | PrCheckState::Skipped => p.muted,
                                };
                                h_flex()
                                    .id(("prw-check", ci))
                                    .items_center()
                                    .gap_1()
                                    .px_1p5()
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(p.chip)
                                    .text_size(px(10.5))
                                    .text_color(p.text)
                                    .child(div().size(px(5.5)).rounded_full().bg(cc))
                                    .child(chk.name)
                            }))
                            .when(extra_checks > 0, |row| {
                                row.child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(format!("+{extra_checks} more")),
                                )
                            }),
                    )
                    // Optional status / error / fix-thread link
                    .when(
                        watch.last_event_summary.is_some()
                            || watch.last_error.is_some()
                            || fix_thread_link.is_some(),
                        |col| {
                            col.child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(if watch.last_error.is_some() {
                                                p.bad
                                            } else {
                                                p.muted
                                            })
                                            .truncate()
                                            .child(
                                                watch
                                                    .last_error
                                                    .clone()
                                                    .or_else(|| watch.last_event_summary.clone())
                                                    .unwrap_or_default(),
                                            ),
                                    )
                                    .when_some(fix_thread_link, |row, (pid, sid, eng)| {
                                        row.child(
                                            Button::new("prw-open-fix-thread")
                                                .xsmall()
                                                .ghost()
                                                .label("Open fix thread →")
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.git_panel = None;
                                                    this.open_session(
                                                        pid.clone(),
                                                        sid.clone(),
                                                        eng,
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                        )
                                    }),
                            )
                        },
                    )
                    // Row 3: Failure automation & fix thread target
                    .child(
                        h_flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(p.muted)
                                    .child("On failure:"),
                            )
                            .child(
                                Button::new("prw-fail-notify")
                                    .xsmall()
                                    .when(policy.on_ci_failure == PrFailureAction::NotifyOnly, |b| b.primary())
                                    .label("Notify only")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = p_fail_notify.clone();
                                        next.on_ci_failure = PrFailureAction::NotifyOnly;
                                        this.update_pr_watch_policy(wid_fail_notify.clone(), next, cx);
                                    })),
                            )
                            .child(
                                Button::new("prw-fail-fix")
                                    .xsmall()
                                    .when(policy.on_ci_failure == PrFailureAction::AutoFix, |b| b.primary())
                                    .label("Auto-fix")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = p_fail_fix.clone();
                                        next.on_ci_failure = PrFailureAction::AutoFix;
                                        this.update_pr_watch_policy(wid_fail_fix.clone(), next, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .pl_2()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(p.muted)
                                    .child("Fix in:"),
                            )
                            .child(
                                Button::new("prw-target-cur")
                                    .xsmall()
                                    .when(policy.fix_target == PrFixTarget::CurrentThread, |b| b.primary())
                                    .label("Current thread")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = p_target_cur.clone();
                                        next.fix_target = PrFixTarget::CurrentThread;
                                        this.update_pr_watch_policy(wid_target_cur.clone(), next, cx);
                                    })),
                            )
                            .child(
                                Button::new("prw-target-new")
                                    .xsmall()
                                    .when(policy.fix_target == PrFixTarget::NewThread, |b| b.primary())
                                    .label("New thread")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = p_target_new.clone();
                                        next.fix_target = PrFixTarget::NewThread;
                                        this.update_pr_watch_policy(wid_target_new.clone(), next, cx);
                                    })),
                            )
                            .child(
                                Button::new("prw-auto-push")
                                    .xsmall()
                                    .when(policy.auto_push_fixes, |b| b.primary())
                                    .label(if policy.auto_push_fixes {
                                        "Push fixes: Auto"
                                    } else {
                                        "Push fixes: Ask"
                                    })
                                    .tooltip("Whether `pr_push_fix` pushes automatically during auto-fix turns or asks for approval first")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = p_push.clone();
                                        next.auto_push_fixes = !next.auto_push_fixes;
                                        this.update_pr_watch_policy(wid_push.clone(), next, cx);
                                    })),
                            )
                            .when(watch.fix_attempts > 0, |row| {
                                row.child(
                                    Button::new("prw-reset-attempts")
                                        .xsmall()
                                        .ghost()
                                        .label(format!(
                                            "Attempts {}/{} (Reset)",
                                            watch.fix_attempts, policy.max_fix_attempts
                                        ))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.backend.app.pr_watcher.reset_attempts(&wid_reset);
                                            cx.notify();
                                        })),
                                )
                            }),
                    )
                    // Row 4: CI Pass & Merge controls
                    .child(
                        h_flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(p.muted)
                                    .child("On CI pass:"),
                            )
                            .child(
                                Button::new("prw-pass-notify")
                                    .xsmall()
                                    .when(policy.on_ci_pass == PrSuccessAction::NotifyOnly, |b| b.primary())
                                    .label("Notify only")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = p_pass_notify.clone();
                                        next.on_ci_pass = PrSuccessAction::NotifyOnly;
                                        this.update_pr_watch_policy(wid_pass_notify.clone(), next, cx);
                                    })),
                            )
                            .child(
                                Button::new("prw-pass-agent")
                                    .xsmall()
                                    .when(policy.on_ci_pass == PrSuccessAction::NotifyAgent, |b| b.primary())
                                    .label("Notify agent")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = p_pass_agent.clone();
                                        next.on_ci_pass = PrSuccessAction::NotifyAgent;
                                        this.update_pr_watch_policy(wid_pass_agent.clone(), next, cx);
                                    })),
                            )
                            .child(
                                Button::new("prw-pass-merge")
                                    .xsmall()
                                    .when(policy.on_ci_pass == PrSuccessAction::AutoMerge, |b| b.primary())
                                    .label("Auto-merge")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = p_pass_merge.clone();
                                        next.on_ci_pass = PrSuccessAction::AutoMerge;
                                        this.update_pr_watch_policy(wid_pass_merge.clone(), next, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .pl_2()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(p.muted)
                                    .child("Merge:"),
                            )
                            .children(PrMergeMethod::ALL.iter().copied().enumerate().map(|(mi, method)| {
                                let wid_m = wid.clone();
                                let p_m = policy.clone();
                                Button::new(("prw-method", mi))
                                    .xsmall()
                                    .when(policy.merge_method == method, |b| b.primary())
                                    .label(method.label())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = p_m.clone();
                                        next.merge_method = method;
                                        this.update_pr_watch_policy(wid_m.clone(), next, cx);
                                    }))
                            })),
                    )
                    // Row 5: Signals & manual actions
                    .child(
                        h_flex()
                            .flex_wrap()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        Button::new("prw-sig-reviews")
                                            .xsmall()
                                            .ghost()
                                            .label(if policy.watch_reviews {
                                                "✓ Reviews"
                                            } else {
                                                "Reviews"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let mut next = p_reviews.clone();
                                                next.watch_reviews = !next.watch_reviews;
                                                this.update_pr_watch_policy(wid_reviews.clone(), next, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("prw-sig-conflicts")
                                            .xsmall()
                                            .ghost()
                                            .label(if policy.watch_conflicts {
                                                "✓ Conflicts"
                                            } else {
                                                "Conflicts"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let mut next = p_conflicts.clone();
                                                next.watch_conflicts = !next.watch_conflicts;
                                                this.update_pr_watch_policy(wid_conflicts.clone(), next, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("prw-sig-req-appr")
                                            .xsmall()
                                            .ghost()
                                            .label(if policy.require_approval_for_merge {
                                                "✓ Require approval"
                                            } else {
                                                "Require approval"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let mut next = p_req_appr.clone();
                                                next.require_approval_for_merge =
                                                    !next.require_approval_for_merge;
                                                this.update_pr_watch_policy(wid_req_appr.clone(), next, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("prw-sig-del-br")
                                            .xsmall()
                                            .ghost()
                                            .label(if policy.delete_branch_on_merge {
                                                "✓ Delete branch"
                                            } else {
                                                "Delete branch"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let mut next = p_del_br.clone();
                                                next.delete_branch_on_merge =
                                                    !next.delete_branch_on_merge;
                                                this.update_pr_watch_policy(wid_del_br.clone(), next, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("prw-sig-os-notif")
                                            .xsmall()
                                            .ghost()
                                            .label(if sys_notif_on {
                                                "✓ OS alerts"
                                            } else {
                                                "OS alerts: Off"
                                            })
                                            .tooltip("Send OS desktop notifications for failing CI, ready PRs, or merges when the app is unfocused or you're in another thread (off by default)")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let _ = this.backend.app.set_pr_notification_settings(
                                                    !sys_notif_on,
                                                    notif_unfocused,
                                                    notif_other_thread,
                                                );
                                                cx.notify();
                                            })),
                                    )
                                    .when(sys_notif_on, |row| {
                                        row.child(
                                            Button::new("prw-sig-notif-unfocused")
                                                .xsmall()
                                                .ghost()
                                                .label(if notif_unfocused {
                                                    "✓ Unfocused"
                                                } else {
                                                    "Unfocused"
                                                })
                                                .tooltip("Notify when Agent Superviser is not the focused window")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let _ = this.backend.app.set_pr_notification_settings(
                                                        sys_notif_on,
                                                        !notif_unfocused,
                                                        notif_other_thread,
                                                    );
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new("prw-sig-notif-other-thread")
                                                .xsmall()
                                                .ghost()
                                                .label(if notif_other_thread {
                                                    "✓ Other threads"
                                                } else {
                                                    "Other threads"
                                                })
                                                .tooltip("Notify when viewing a different chat thread or project")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let _ = this.backend.app.set_pr_notification_settings(
                                                        sys_notif_on,
                                                        notif_unfocused,
                                                        !notif_other_thread,
                                                    );
                                                    cx.notify();
                                                })),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        Button::new("prw-fix-cur-now")
                                            .xsmall()
                                            .disabled(
                                                self.pr_watch_busy
                                                    || !is_open
                                                    || watch.session_id.is_empty(),
                                            )
                                            .label("Fix here")
                                            .tooltip(if watch.session_id.is_empty() {
                                                "No originating thread bound to this watch — use Fix in new thread"
                                            } else {
                                                "Dispatch a PR fix turn into the watched thread now"
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.run_pr_watch_fix(
                                                    wid_fix_cur.clone(),
                                                    PrFixTarget::CurrentThread,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new("prw-fix-new-now")
                                            .xsmall()
                                            .disabled(self.pr_watch_busy || !is_open)
                                            .label("Fix in new thread")
                                            .tooltip("Spawn a fresh thread on this branch to fix CI / reviews / conflicts")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.run_pr_watch_fix(
                                                    wid_fix_new.clone(),
                                                    PrFixTarget::NewThread,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child({
                                        let confirming_merge = self.confirm_git_merge.as_deref()
                                            == Some(wid_merge_now.as_str());
                                        if confirming_merge {
                                            h_flex()
                                                .gap_1()
                                                .items_center()
                                                .child(
                                                    Button::new("prw-merge-confirm")
                                                        .xsmall()
                                                        .danger()
                                                        .disabled(self.pr_watch_busy || !can_merge)
                                                        .label(format!(
                                                            "Confirm {}",
                                                            policy.merge_method.label()
                                                        ))
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.confirm_git_merge = None;
                                                            this.run_pr_watch_merge(
                                                                wid_merge_now.clone(),
                                                                cx,
                                                            );
                                                        })),
                                                )
                                                .child(
                                                    Button::new("prw-merge-cancel")
                                                        .xsmall()
                                                        .ghost()
                                                        .label("Cancel")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.confirm_git_merge = None;
                                                            cx.notify();
                                                        })),
                                                )
                                                .into_any_element()
                                        } else {
                                            Button::new("prw-merge-now")
                                                .xsmall()
                                                .primary()
                                                .disabled(self.pr_watch_busy || !can_merge)
                                                .label(format!("Merge ({})", policy.merge_method.label()))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.confirm_git_merge = Some(wid_merge_now.clone());
                                                    cx.notify();
                                                }))
                                                .into_any_element()
                                        }
                                    }),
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
            .occlude()
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(cx.listener(|this, _, window, cx| {
                this.close_projects_popout(window, cx);
            }))
            .child(
                v_flex()
                    .id("projects-popout-card")
                    .absolute()
                    .top(px(116.0))
                    .left(px(12.0))
                    .w(px(264.0))
                    .max_h(px(420.0))
                    .p_2()
                    .gap_1()
                    .rounded(crate::design::radius::LG)
                    .bg(p.panel)
                    .shadow(crate::design::shadow::popover(is_dark))
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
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
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_new_project_modal(window, cx);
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
                            .when(selected == 1, |d| d.bg(p.selected))
                            .when(selected != 1 && all_active, |d| d.bg(p.chip.opacity(0.6)))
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
                        v_flex()
                            .id("popout-projects-scroll")
                            .flex_1()
                            .min_h_0()
                            .max_h(px(280.0))
                            .w_full()
                            .gap_0p5()
                            .overflow_y_scroll()
                            .track_scroll(&self.projects_popout_scroll)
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
                            .children(projects.into_iter().enumerate().map(|(i, proj)| {
                                let row_idx = i + 2;
                                let pid = proj.id.clone();
                                let is_filtered =
                                    self.filter_project.as_deref() == Some(proj.id.as_str());
                                let (bg, fg) = project_badge_colors(&proj.id, is_dark);
                                let mono = project_monogram(&proj.name);
                                div()
                                    .id(("popout-proj", i))
                                    .w_full()
                                    .px_2()
                                    .py_1p5()
                                    .rounded(crate::design::radius::SM)
                                    .cursor_pointer()
                                    .when(selected == row_idx, |d| d.bg(p.selected))
                                    .when(selected != row_idx && is_filtered, |d| {
                                        d.bg(p.chip.opacity(0.6))
                                    })
                                    .hover(|d| d.bg(p.hover))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.filter_project = Some(pid.clone());
                                        this.refresh_sidebar_search(cx);
                                        this.close_projects_popout(window, cx);
                                    }))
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
            )
    }

    pub(super) fn render_new_chat_modal(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let query = self.new_chat_search.read(cx).value().to_string();
        let trimmed_query = query.trim().to_string();
        let projects = self.ordered_projects(&query);
        let add_idx = projects.len();
        let selected = self.new_chat_selected.min(add_idx);
        let create_label = if trimmed_query.is_empty() {
            "Add new project…".to_string()
        } else {
            format!("Create project \"{trimmed_query}\"…")
        };
        let create_prefill = trimmed_query.clone();

        let view_close_nc = cx.entity().downgrade();
        crate::ui::modal_backdrop("new-chat-modal-backdrop", is_dark, move |window, cx| {
            if let Some(view) = view_close_nc.upgrade() {
                view.update(cx, |this, cx| this.close_new_chat_modal(window, cx));
            }
        })
        .items_start()
        .pt(px(72.0))
        .child(
            v_flex()
                .id("new-chat-modal-card")
                .w(px(520.0))
                .max_w_full()
                .max_h(px(460.0))
                .rounded(crate::design::radius::XL)
                .bg(p.panel)
                .shadow(crate::design::shadow::dialog(is_dark))
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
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
                        v_flex()
                            .id("new-chat-modal-list")
                            .flex_1()
                            .min_h_0()
                            .max_h(px(320.0))
                            .w_full()
                            .gap_0p5()
                            .overflow_y_scroll()
                            .track_scroll(&self.new_chat_modal_scroll)
                            .px_2()
                            .pb_2()
                            .when(projects.is_empty() && !query.trim().is_empty(), |col| {
                                col.child(
                                    div()
                                        .px_2p5()
                                        .py_3()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("No matching projects"),
                                )
                            })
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
                                            .when(selected == i, |d| d.bg(p.selected))
                                            .hover(|d| d.bg(p.hover))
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
                                                                .font_family(crate::design::font::MONO)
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
                                            .when(selected == add_idx, |d| d.bg(p.selected))
                                            .hover(|d| d.bg(p.hover))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.open_new_project_modal_with_initial_name(
                                                    &create_prefill,
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_2()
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
                                                                    .bg(p.chip)
                                                                    .text_xs()
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::BOLD,
                                                                    )
                                                                    .child("+"),
                                                            )
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .text_sm()
                                                                    .truncate()
                                                                    .child(create_label),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .text_xs()
                                                            .font_family(crate::design::font::MONO)
                                                            .text_color(p.muted)
                                                            .child("⌘⇧O"),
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
                            .gap_3()
                            .items_center()
                            .bg(p.bg)
                            .border_t_1()
                            .border_color(p.line)
                            .text_xs()
                            .text_color(p.muted)
                            .child("↑ ↓ / Tab Navigate")
                            .child("↵ Select")
                            .child("⌘1–9 Quick pick")
                            .child("⌘⇧O New project")
                            .child("Esc Close"),
                    ),
            )
    }

    pub(super) fn render_new_project_modal(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let typed = self.new_project_name_input.read(cx).value().to_string();
        let kind = self.new_project_kind;
        let root_display = kind.default_root_display();
        let preview_path = if typed.trim().is_empty() {
            format!(
                "{root_display}/{}",
                if kind == superviser_core::project::ProjectKind::Office {
                    "my-workspace"
                } else {
                    "my-project"
                }
            )
        } else {
            match superviser_core::project::sanitize_project_folder_name(&typed) {
                Ok(clean) => format!("{root_display}/{clean}"),
                Err(_) => format!("{root_display}/…"),
            }
        };
        let can_create = superviser_core::project::sanitize_project_folder_name(&typed).is_ok();
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let (warning_state, error_msg) = match self.active_modal.as_ref() {
            Some(ActiveModal::NewProject {
                error,
                pending_core_folder_warning,
            }) => (pending_core_folder_warning.clone(), error.clone()),
            _ => (None, None),
        };

        div()
            .id("new-project-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .bg(gpui_kit::black().opacity(0.45))
            .flex()
            .items_start()
            .justify_center()
            .pt(px(84.0))
            .px_4()
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(cx.listener(|this, _, window, cx| {
                this.close_new_project_modal(window, cx);
            }))
            .child(
                v_flex()
                    .id("new-project-card")
                    .w(px(520.0))
                    .max_w_full()
                    .rounded(crate::design::radius::XL)
                    .bg(p.panel)
                    .shadow(crate::design::shadow::dialog(is_dark))
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(|_, _, cx| cx.stop_propagation())
                    // Header
                    .child(
                        h_flex()
                            .w_full()
                            .px_4()
                            .py_3()
                            .gap_3()
                            .justify_between()
                            .items_start()
                            .border_b_1()
                            .border_color(p.line)
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child("New project"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Pick Develop (~/Developer) for code or Office (~/Documents) for meetings & docs."),
                                    ),
                            )
                            .child(
                                div().flex_shrink_0().child(
                                    Button::new("new-project-close")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Close)
                                        .tooltip("Close (Esc)")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_new_project_modal(window, cx);
                                        })),
                                ),
                            ),
                    )
                    // Body
                    .child(
                        v_flex()
                            .w_full()
                            .p_4()
                            .gap_3()
                            // Project kind selector: Develop (~/Developer) vs Office (~/Documents)
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        v_flex()
                                            .id("modal-proj-kind-develop")
                                            .flex_1()
                                            .p_2p5()
                                            .gap_0p5()
                                            .cursor_pointer()
                                            .rounded(px(8.0))
                                            .border_1()
                                            .border_color(
                                                if kind == superviser_core::project::ProjectKind::Develop {
                                                    p.accent
                                                } else {
                                                    p.line
                                                },
                                            )
                                            .bg(
                                                if kind == superviser_core::project::ProjectKind::Develop {
                                                    p.accent.opacity(0.10)
                                                } else {
                                                    p.surface_subtle
                                                },
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.new_project_kind =
                                                    superviser_core::project::ProjectKind::Develop;
                                                this.new_project_name_input
                                                    .update(cx, |s, cx| s.focus(window, cx));
                                                cx.notify();
                                            }))
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                            .text_color(p.text)
                                                            .child("Develop  ·  ~/Developer"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_family(crate::design::font::MONO)
                                                            .text_color(p.muted)
                                                            .child("⌘1"),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("Code repos, Git & Build mode"),
                                            ),
                                    )
                                    .child(
                                        v_flex()
                                            .id("modal-proj-kind-office")
                                            .flex_1()
                                            .p_2p5()
                                            .gap_0p5()
                                            .cursor_pointer()
                                            .rounded(px(8.0))
                                            .border_1()
                                            .border_color(
                                                if kind == superviser_core::project::ProjectKind::Office {
                                                    p.accent
                                                } else {
                                                    p.line
                                                },
                                            )
                                            .bg(
                                                if kind == superviser_core::project::ProjectKind::Office {
                                                    p.accent.opacity(0.10)
                                                } else {
                                                    p.surface_subtle
                                                },
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.new_project_kind =
                                                    superviser_core::project::ProjectKind::Office;
                                                this.new_project_name_input
                                                    .update(cx, |s, cx| s.focus(window, cx));
                                                cx.notify();
                                            }))
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                            .text_color(p.text)
                                                            .child("Office  ·  ~/Documents"),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_family(crate::design::font::MONO)
                                                            .text_color(p.muted)
                                                            .child("⌘2"),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("Meetings, notes & Desk mode"),
                                            ),
                                    ),
                            )
                            // Isolation quick-select: Linux VM (default when available) vs macOS Sandbox
                            .child({
                                let iso = self.new_project_isolation;
                                let vm_avail = superviser_core::sandbox::backend(
                                    superviser_core::sandbox::Isolation::LinuxVm,
                                )
                                .available();
                                let vm_ok = vm_avail.is_ok();
                                let vm_unavail_hint = vm_avail.err();
                                let can_auto_install =
                                    !vm_ok && superviser_core::sandbox::container::can_auto_install();
                                let install_status = self.backend.app.container_install_status();
                                let install_err = match &install_status {
                                    superviser_backend::ContainerInstallStatus::Failed { error } => {
                                        Some(error.clone())
                                    }
                                    _ => None,
                                };
                                let install_active = install_status.is_active();
                                let install_label = install_status.label();
                                v_flex()
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .gap_2()
                                            .justify_between()
                                            .items_center()
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.text)
                                                    .child("Isolation"),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_right()
                                                    .text_size(px(11.0))
                                                    .text_color(p.muted)
                                                    .truncate()
                                                    .child(if iso == superviser_core::sandbox::Isolation::LinuxVm {
                                                        "Container isolation · mac_compiler available for host builds"
                                                    } else {
                                                        "Hardened Seatbelt ($HOME read-allowlist) · native macOS tools"
                                                    }),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .child(
                                                v_flex()
                                                    .id("modal-proj-iso-linux")
                                                    .flex_1()
                                                    .p_2()
                                                    .gap_0p5()
                                                    .rounded(px(8.0))
                                                    .border_1()
                                                    .border_color(
                                                        if iso == superviser_core::sandbox::Isolation::LinuxVm {
                                                            p.accent
                                                        } else {
                                                            p.line
                                                        },
                                                    )
                                                    .bg(
                                                        if iso == superviser_core::sandbox::Isolation::LinuxVm {
                                                            p.accent.opacity(0.10)
                                                        } else {
                                                            p.surface_subtle
                                                        },
                                                    )
                                                    .when(!vm_ok && !can_auto_install, |d| d.opacity(0.55))
                                                    .when(vm_ok, |d| {
                                                        d.cursor_pointer().on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.new_project_isolation =
                                                                    superviser_core::sandbox::Isolation::LinuxVm;
                                                                this.new_project_name_input
                                                                    .update(cx, |s, cx| s.focus(window, cx));
                                                                cx.notify();
                                                            },
                                                        ))
                                                    })
                                                    .child(
                                                        h_flex()
                                                            .w_full()
                                                            .items_center()
                                                            .justify_between()
                                                            .gap_1()
                                                            .child(
                                                                h_flex()
                                                                    .gap_1()
                                                                    .items_center()
                                                                    .child(
                                                                        Icon::new(IconName::Container)
                                                                            .size(px(12.0))
                                                                            .text_color(if iso == superviser_core::sandbox::Isolation::LinuxVm {
                                                                                p.accent
                                                                            } else {
                                                                                p.muted
                                                                            }),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .text_xs()
                                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                                            .text_color(p.text)
                                                                            .child("Linux VM"),
                                                                    ),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .font_family(crate::design::font::MONO)
                                                                    .text_color(p.muted)
                                                                    .child("⌘3"),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(11.0))
                                                            .text_color(p.muted)
                                                            .child(if vm_ok {
                                                                "Strongest privacy (default)".into()
                                                            } else if can_auto_install {
                                                                "Needs Apple container (1-click install)".into()
                                                            } else {
                                                                vm_unavail_hint
                                                                    .unwrap_or_else(|| "Unavailable on this Mac".into())
                                                            }),
                                                    )
                                                    .when(can_auto_install, |card| {
                                                        card.child(
                                                            h_flex()
                                                                .pt_1()
                                                                .child(
                                                                    Button::new("modal-proj-install-vm")
                                                                        .xsmall()
                                                                        .primary()
                                                                        .disabled(install_active)
                                                                        .label(install_label.clone())
                                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                                            this.open_linux_vm_installer(cx);
                                                                        })),
                                                                ),
                                                        )
                                                        .when_some(install_err.clone(), |c, err| {
                                                            c.child(
                                                                div()
                                                                    .text_size(px(10.0))
                                                                    .text_color(p.bad)
                                                                    .child(err),
                                                            )
                                                        })
                                                    }),
                                            )
                                            .child(
                                                v_flex()
                                                    .id("modal-proj-iso-macos")
                                                    .flex_1()
                                                    .p_2()
                                                    .gap_0p5()
                                                    .cursor_pointer()
                                                    .rounded(px(8.0))
                                                    .border_1()
                                                    .border_color(
                                                        if iso == superviser_core::sandbox::Isolation::MacosSandbox {
                                                            p.accent
                                                        } else {
                                                            p.line
                                                        },
                                                    )
                                                    .bg(
                                                        if iso == superviser_core::sandbox::Isolation::MacosSandbox {
                                                            p.accent.opacity(0.10)
                                                        } else {
                                                            p.surface_subtle
                                                        },
                                                    )
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.new_project_isolation =
                                                            superviser_core::sandbox::Isolation::MacosSandbox;
                                                        this.new_project_name_input
                                                            .update(cx, |s, cx| s.focus(window, cx));
                                                        cx.notify();
                                                    }))
                                                    .child(
                                                        h_flex()
                                                            .w_full()
                                                            .items_center()
                                                            .justify_between()
                                                            .gap_1()
                                                            .child(
                                                                h_flex()
                                                                    .gap_1()
                                                                    .items_center()
                                                                    .child(
                                                                        Icon::new(IconName::ShieldCheck)
                                                                            .size(px(12.0))
                                                                            .text_color(if iso == superviser_core::sandbox::Isolation::MacosSandbox {
                                                                                p.accent
                                                                            } else {
                                                                                p.muted
                                                                            }),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .text_xs()
                                                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                                            .text_color(p.text)
                                                                            .child("macOS Sandbox"),
                                                                    ),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .font_family(crate::design::font::MONO)
                                                                    .text_color(p.muted)
                                                                    .child("⌘4"),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(11.0))
                                                            .text_color(p.muted)
                                                            .child("Xcode, Swift & macOS builds"),
                                                    ),
                                            ),
                                    )
                            })
                            // Primary option: create new folder in ~/Developer or ~/Documents
                            .child(
                                v_flex()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child("Project name"),
                                    )
                                    .child(Input::new(&self.new_project_name_input))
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
                                                    .font_family(crate::design::font::MONO)
                                                    .text_color(p.muted)
                                                    .truncate()
                                                    .child(preview_path),
                                            )
                                            .child(
                                                Button::new("new-project-create-btn")
                                                    .primary()
                                                    .small()
                                                    .disabled(!can_create)
                                                    .label(format!("Create in {root_display}"))
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.submit_new_project_in_developer(
                                                                window, cx,
                                                            );
                                                        },
                                                    )),
                                            ),
                                    ),
                            )
                            // Core home folder warning (shown if user picked ~, ~/Desktop, ~/Movies, etc.)
                            .when_some(warning_state, |col, (folder, warning)| {
                                let folder_confirm = folder.clone();
                                col.child(
                                    v_flex()
                                        .p_3()
                                        .gap_2()
                                        .rounded(px(8.0))
                                        .bg(p.warn.opacity(0.12))
                                        .border_1()
                                        .border_color(p.warn)
                                        .child(
                                            h_flex()
                                                .items_start()
                                                .gap_2()
                                                .child(
                                                    Icon::new(IconName::TriangleAlert)
                                                        .size(px(15.0))
                                                        .flex_shrink_0()
                                                        .text_color(p.warn),
                                                )
                                                .child(
                                                    v_flex()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .gap_1()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                )
                                                                .text_color(p.text)
                                                                .child(format!(
                                                                    "Core folder selected: {}",
                                                                    folder.display()
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(p.text.opacity(0.9))
                                                                .child(warning),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            h_flex()
                                                .justify_end()
                                                .gap_2()
                                                .child(
                                                    Button::new("new-project-pick-other")
                                                        .ghost()
                                                        .xsmall()
                                                        .label("Pick another folder…")
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.choose_existing_project_folder_in_modal(
                                                                    window, cx,
                                                                );
                                                            },
                                                        )),
                                                )
                                                .child(
                                                    Button::new("new-project-use-anyway")
                                                        .danger()
                                                        .xsmall()
                                                        .label("Use anyway")
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.confirm_add_project_folder(
                                                                    folder_confirm.clone(),
                                                                    window,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                ),
                                        ),
                                )
                            })
                            .when_some(error_msg, |col, err| {
                                col.child(
                                    div()
                                        .px_2p5()
                                        .py_1p5()
                                        .rounded(px(6.0))
                                        .bg(p.bad.opacity(0.12))
                                        .border_1()
                                        .border_color(p.bad)
                                        .text_xs()
                                        .text_color(p.bad)
                                        .child(err),
                                )
                            })
                            // Secondary option: use an existing folder
                            .child(
                                h_flex()
                                    .pt_3()
                                    .border_t_1()
                                    .border_color(p.line)
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("Already have a project folder?"),
                                    )
                                    .child(
                                        Button::new("new-project-existing-btn")
                                            .ghost()
                                            .small()
                                            .icon(IconName::FolderOpen)
                                            .label("Choose existing folder… (⌘O)")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.choose_existing_project_folder_in_modal(
                                                    window, cx,
                                                );
                                            })),
                                    ),
                            ),
                    )
                    // Keyboard hints footer
                    .child(
                        h_flex()
                            .w_full()
                            .px_4()
                            .py_2()
                            .gap_x_3()
                            .gap_y_1()
                            .flex_wrap()
                            .items_center()
                            .bg(p.bg)
                            .border_t_1()
                            .border_color(p.line)
                            .text_xs()
                            .text_color(p.muted)
                            .child("Tab Develop / Office")
                            .child("↵ Create")
                            .child("⌘O Existing folder")
                            .child("Esc Close"),
                    ),
            )
    }

    pub(super) fn render_shortcuts_help(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let sections: &[(&str, &[(&str, &str)])] = &[
            (
                "Navigation & Layout",
                &[
                    ("⌘K", "Command Palette (> commands, # threads, @ projects, ! models)"),
                    ("Ctrl+Tab / Ctrl+⇧Tab", "MRU quick-switch between recent threads"),
                    ("⌘1–⌘9", "Jump directly to visible sidebar thread 1–9"),
                    ("⌘N / ⌘⇧N", "New chat (pick or create project) / quick in current project"),
                    ("⌘B", "Show or hide sidebar (drag edge to resize)"),
                    ("⌘F", "Search threads in sidebar"),
                    ("⌘L", "Focus message composer"),
                    ("⌘[ / ⌘]  or  ⌘⌥↑ / ⌘⌥↓", "Previous / next visible chat"),
                    ("↑ / ↓  (in chat list)", "Move between chats (↵ open, p pin, a archive, r rename)"),
                    ("⌘I / ⌘O / ⌘⇧D / ⌘⇧J", "Toggle Workspace Dock / Files Viewer / Diff / Desk"),
                    ("⌘J / ⌘\\", "Toggle integrated Terminal / Split Thread View"),
                    ("⌘⇧P / ⌘⇧M / ⌘⇧R", "Projects filter / model selector / reasoning effort"),
                    ("⌃⇧, / ⌃⇧.", "Lower / raise reasoning effort one level"),
                    ("⌘, / ⌘⇧T / ⌘⌥L", "Open Settings / Automations / Learn"),
                ],
            ),
            (
                "Composer, Modes & Approvals",
                &[
                    ("↵ / ⇧↵", "Send message / Insert a new line"),
                    ("⌘↵  (draft / idle)", "Start in background / send & jump to next thread"),
                    ("⌘S  (in composer)", "Stash draft prompt (or open stash when empty)"),
                    ("↑ / ↓  (empty composer)", "Cycle previous prompts in this thread"),
                    ("⇧Tab", "Cycle Build / Plan / Desk mode (Local harness)"),
                    ("↑ / ↓ / Tab / ↵", "Navigate / commands, @context/@file/@thread & #PR"),
                    ("↵  (while busy)", "Steer mid-turn (Local) or queue follow-up (Cloud/ACP)"),
                    ("⌥↵ / ⌥↑  (while busy)", "Queue follow-up / pop last queued follow-up to composer"),
                    ("⌘V / ⌘⇧I", "Paste or attach screenshots & images"),
                    ("⌘⇧V", "Toggle voice dictation into composer"),
                    ("⌘⇧L", "Toggle hands-free Voice Live assistant"),
                    ("⌘Y", "Voice Live: confirm \"Was this for me?\" and send the held utterance"),
                    ("⌘↵ / ⌘⇧↵", "Allow once / Allow always pending tool approval"),
                    ("⌘⇧⌫", "Deny pending tool approval"),
                    ("⌘.  or  Esc ×2", "Stop active generation"),
                ],
            ),
            (
                "Transcript, Git & Sub-agents",
                &[
                    ("⌘⇧C", "Copy last assistant reply"),
                    ("⌘⇧U", "Rename current thread"),
                    ("⌘⇧A", "Archive current chat (undoable)"),
                    ("⌘⇧G", "Toggle Git commit panel"),
                    ("⌘↵ / ⌘⇧↵  (in Git)", "Commit & Push / Commit only (also saves skill & slide)"),
                    ("⌘⌥F", "Find in current chat transcript (↵ / ⇧↵ step matches)"),
                    ("⌘⇧[ / ⌘⇧]", "Previous / next turn in transcript"),
                    ("⌘⇧E / ⌘⌥T", "Expand/collapse all tool cards / thinking blocks"),
                    ("⌘⇧↓ / ⌘⇧↑", "Inspect sub-agent (full view on 2nd press) / step back"),
                    ("⌘⌥[ / ⌘⌥] / ⌘⇧K", "Cycle sibling sub-agents / stop inspected sub-agent"),
                    ("⌥PgUp / ⌥PgDn", "Scroll transcript while composer is focused"),
                    ("PgUp / PgDn / Home / End", "Scroll transcript (outside text inputs)"),
                    ("⌘/  /  Esc", "Toggle shortcuts overlay / dismiss active layer"),
                ],
            ),
        ];

        let view_close = cx.entity().downgrade();
        crate::ui::modal_backdrop("shortcuts-help-backdrop", is_dark, move |window, cx| {
            if let Some(view) = view_close.upgrade() {
                view.update(cx, |this, cx| {
                    this.active_modal = None;
                    this.focus_composer(window, cx);
                    cx.notify();
                });
            }
        })
        .child(
            v_flex()
                .id("shortcuts-help-modal")
                .w(px(640.0))
                .max_w_full()
                .max_h_full()
                .rounded(crate::design::radius::XL)
                .bg(p.panel)
                .shadow(crate::design::shadow::dialog(is_dark))
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(|_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .px_4()
                        .py_3()
                        .justify_between()
                        .items_center()
                        .border_b_1()
                        .border_color(p.line)
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    Icon::new(IconName::Keyboard)
                                        .size(px(15.0))
                                        .text_color(p.accent),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .child("Keyboard Shortcuts"),
                                ),
                        )
                        .child(
                            Button::new("shortcuts-help-close")
                                .ghost()
                                .xsmall()
                                .label("Close (Esc)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.active_modal = None;
                                    this.focus_composer(window, cx);
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    div()
                        .id("shortcuts-help-scroll")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p_4()
                        .child(
                            v_flex()
                                .w_full()
                                .gap_4()
                                .children(sections.iter().map(|(heading, rows)| {
                                    v_flex()
                                        .w_full()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.accent)
                                                .child(*heading),
                                        )
                                        .children(rows.iter().map(|(keys, desc)| {
                                            h_flex()
                                                .w_full()
                                                .py_1()
                                                .justify_between()
                                                .items_center()
                                                .gap_3()
                                                .border_b_1()
                                                .border_color(p.line.opacity(0.35))
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_xs()
                                                        .text_color(p.text)
                                                        .child(*desc),
                                                )
                                                .child(crate::ui::kbd_badge(*keys, p))
                                        }))
                                })),
                        ),
                ),
        )
    }

    pub(super) fn render_image_lightbox(
        &self,
        attached: &AttachedImage,
        p: crate::theme::Palette,
        window: &Window,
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
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let source_path = attached.attachment.source_path.clone();
        let active_root = self.project_root();
        let in_project_rel = active_root.as_deref().and_then(|r| {
            source_path
                .as_deref()
                .and_then(|sp| self.cached_project_relative_image_path(sp, r))
        });
        let attached_for_copy = attached.clone();
        let vp = window.viewport_size();
        let card_max_w = (f32::from(vp.width) - 64.0).clamp(320.0, 1040.0);
        let card_max_h = (f32::from(vp.height) - 64.0).clamp(280.0, 760.0);
        let img_max_w = (card_max_w - 64.0).max(240.0);
        let img_max_h = (card_max_h - 140.0).max(160.0);
        let view_close_img = cx.entity().downgrade();

        crate::ui::modal_backdrop("image-lightbox-backdrop", is_dark, move |window, cx| {
            if let Some(view) = view_close_img.upgrade() {
                view.update(cx, |this, cx| {
                    this.active_modal = None;
                    this.focus_composer(window, cx);
                    cx.notify();
                });
            }
        })
        .p_6()
        .child(
            v_flex()
                .id("image-lightbox-card")
                .max_w(px(card_max_w))
                .max_h(px(card_max_h))
                .rounded(crate::design::radius::XL)
                .bg(p.panel)
                .shadow(crate::design::shadow::dialog(is_dark))
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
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
                            h_flex()
                                .flex_shrink_0()
                                .gap_1p5()
                                .items_center()
                                .when(active_root.is_some() && in_project_rel.is_none(), |row| {
                                    row.child(
                                        Button::new("image-lightbox-copy-to-project")
                                            .primary()
                                            .xsmall()
                                            .icon(IconName::FolderOpen)
                                            .label("Copy to project")
                                            .tooltip("Copy into assets/ so the agent can embed this image in presentations, docs, or code")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.copy_attached_image_to_project(
                                                    attached_for_copy.clone(),
                                                    true,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                })
                                .when_some(in_project_rel.clone(), |row, rel| {
                                    let rel_ref = rel.clone();
                                    row.child(
                                        div()
                                            .px_2()
                                            .py(px(2.0))
                                            .rounded(crate::design::radius::XS)
                                            .bg(p.good.opacity(0.14))
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(p.good)
                                            .child(format!("In project · {rel}")),
                                    )
                                    .child(
                                        Button::new("image-lightbox-insert-ref")
                                            .xsmall()
                                            .ghost()
                                            .label("Insert @path")
                                            .tooltip("Insert @path into the composer")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.insert_composer_text_non_destructive(
                                                    format!("@{rel_ref} "),
                                                    window,
                                                    cx,
                                                );
                                                this.active_modal = None;
                                                this.focus_composer(window, cx);
                                                cx.notify();
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("image-lightbox-close")
                                        .ghost()
                                        .xsmall()
                                        .label("Close (Esc)")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.active_modal = None;
                                            this.focus_composer(window, cx);
                                            cx.notify();
                                        })),
                                ),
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
                                    .max_w(px(img_max_w))
                                    .max_h(px(img_max_h))
                                    .object_fit(ObjectFit::Contain)
                                    .rounded(crate::design::radius::SM)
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
                                        .font_family(crate::design::font::MONO)
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(path),
                                ),
                        )
                    }),
            )
    }
}
