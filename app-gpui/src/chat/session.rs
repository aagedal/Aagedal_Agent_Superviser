//! Project/session lifecycle, image attachments, send/steer/compact/fork, and permissions.

use super::*;

impl ChatWindow {
    /// Returns `true` when `WorktreeMode::Auto` should isolate a new draft thread into its own
    /// linked worktree (because the main checkout is currently busy in another thread, or has
    /// uncommitted edits while other non-archived threads exist in this project).
    pub(super) fn draft_will_auto_create_worktree(&self, project_id: &str) -> bool {
        if self.chat_mode.is_plan() || self.chat_mode.is_desk() {
            return false;
        }
        if self.backend.app.is_main_checkout_occupied(project_id) {
            return true;
        }
        let main_dirty = self
            .git_status
            .as_ref()
            .is_some_and(|st| st.is_repo && !st.dirty_files.is_empty());
        if main_dirty {
            let has_other_main_thread = self.sessions.iter().any(|s| {
                s.project_id == project_id
                    && s.worktree_branch.is_none()
                    && !self.is_archived(&s.project_id, &s.id)
            });
            if has_other_main_thread {
                return true;
            }
        }
        false
    }

    /// Attaches a sidebar thread reference chip to the composer (via drag-and-drop or click).
    pub(super) fn attach_referenced_thread(
        &mut self,
        thread: ReferencedThread,
        cx: &mut Context<Self>,
    ) {
        if self.active_session.as_deref() == Some(thread.session_id.as_str())
            && self.selected_project.as_deref() == Some(thread.project_id.as_str())
        {
            self.attach_notice = Some("That thread is already the active chat.".into());
            cx.notify();
            return;
        }
        if !self
            .pending_referenced_threads
            .iter()
            .any(|t| t.project_id == thread.project_id && t.session_id == thread.session_id)
        {
            self.pending_referenced_threads.push(thread);
            self.attach_notice = None;
            cx.notify();
        }
    }

    pub(super) fn reset_for_project_switch(
        &mut self,
        project_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.selected_project = project_id;
        self.post_edit_check_override = None;
        self.draft_persistent_shell_override = None;
        self.draft_minimal_context_override = None;
        self.draft_toolset_override = None;
        self.draft_edit_mode_override = None;
        self.draft_web_search_override = None;
        self.draft_web_search_provider_override = None;
        self.git_gen += 1;
        self.git_panel = None;
        self.git_notice = None;
        self.git_status = None;
        self.git_pr_snapshot = None;
        self.clear_repo_prs_cache();
        self.git_branches.clear();
        self.confirm_git_merge = None;
        self.confirm_git_ship = false;
        self.draft_worktree_mode = WorktreeMode::Auto;
        self.diff_gen += 1;
        self.diff_scope = DiffScope::WorkingTree;
        self.show_diff_drawer = false;
        self.diff_report = None;
        self.diff_precomputed_cache.clear();
        self.diff_precompute_in_flight.clear();
        self.diff_loading = false;
        self.diff_error = None;
        self.diff_expanded_files.clear();
        self.expanded_full_diffs.clear();
        self.diff_copied_path = None;
        self.diff_confirm_discard = None;
        self.diff_untruncated_files.clear();
        self.diff_expanded_context.clear();
        self.diff_review_comments.clear();
        self.diff_comment_draft_target = None;
        self.diff_show_filter = false;
        self.file_viewer_gen = self.file_viewer_gen.wrapping_add(1);
        self.viewed_file = None;
        self.file_viewer_loading = None;
        self.file_viewer_error = None;
        self.file_viewer_untruncated = false;
        self.clear_preview_state(false);
        self.skill_editor = None;
        self.skill_notice = None;
        self.confirm_delete_skill = None;
        self.memory_notice = None;
        self.confirm_clear_memory = false;
        self.empty_chat_entered_at = Instant::now();
        self.empty_hint_phase = 0;
        self.desk_git_warning_dismissed = false;
        self.desk_error = None;
        self.desk_notice = None;
        self.desk_busy = None;
        self.desk_inspecting_doc = None;
        self.desk_op_gen = self.desk_op_gen.wrapping_add(1);
        self.desk_doc_inspect_gen = self.desk_doc_inspect_gen.wrapping_add(1);
        self.desk_doc_search_gen = self.desk_doc_search_gen.wrapping_add(1);
        self.desk_meeting_search_gen = self.desk_meeting_search_gen.wrapping_add(1);
        self.desk_meeting_search_hits.clear();
        self.desk_meeting_searching = false;
        self.desk_confirm_delete_meeting = None;
        self.desk_confirm_delete_deck = None;
        self.desk_editing_title = false;
        self.desk_renaming_speaker = None;
        self.desk_editing_segment = None;
        self.desk_selected_meeting = None;
        self.close_external_presentation_stage(cx);
        self.active_presentation = None;
        self.desk_inspected_doc = None;
        self.pause_desk_audio();
        let was_desk = self.chat_mode.is_desk();
        let prefers_desk = self
            .active_project()
            .is_some_and(|pr| pr.prefers_desk_mode());
        if prefers_desk {
            if !was_desk {
                self.info_panel_before_desk = Some(self.show_info_panel);
            }
            self.chat_mode = ChatMode::Desk;
            self.show_desk_drawer = true;
            self.show_diff_drawer = false;
            self.show_info_panel = false;
        } else {
            self.chat_mode = ChatMode::Build;
            self.show_desk_drawer = false;
            if was_desk && let Some(prev) = self.info_panel_before_desk.take() {
                self.show_info_panel = prev;
            }
        }
        if self.chat_mode.is_desk() {
            self.refresh_desk_files(cx);
        }
        self.git_last_refreshed = None;
        self.refresh_project_config_async(cx);
        self.refresh_project_memory(cx);
        self.refresh_workspace_files(cx);
        self.refresh_project_scripts(cx);
        if self
            .selected_project
            .as_deref()
            .is_some_and(|pid| !self.isolation_choices.contains_key(pid))
        {
            self.refresh_isolation_choices(cx);
        }
    }

    pub fn select_project(
        &mut self,
        project_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if project_id.is_empty() {
            return;
        }
        self.save_current_thread_ui_state(cx);
        self.stash_busy_acp_blocks();
        if self.active_presentation.is_some() {
            self.close_presentation(window, cx);
        }
        self.reset_for_project_switch(Some(project_id), cx);
        self.show_chat_after_save(None, false, window, cx);
        self.refresh_sidebar_search(cx);
        self.refresh_sessions(cx);
    }

    pub fn open_thread_by_harness(
        &mut self,
        project_id: String,
        session_id: String,
        harness: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let engine = match harness.trim().to_ascii_lowercase().as_str() {
            "antigravity" => ChatEngine::Subscription(SubscriptionProvider::Antigravity),
            "claude" => ChatEngine::Subscription(SubscriptionProvider::Claude),
            "codex" => ChatEngine::Subscription(SubscriptionProvider::Codex),
            "opencode-go" | "opencode_go" => {
                ChatEngine::Subscription(SubscriptionProvider::OpenCodeGo)
            }
            "opencode" => ChatEngine::OpenCode,
            "entropy" => ChatEngine::EntropySidecar,
            _ => ChatEngine::Builtin,
        };
        self.open_session(project_id, session_id, engine, window, cx);
    }

    pub(super) fn open_session(
        &mut self,
        project_id: String,
        session_id: String,
        session_engine: ChatEngine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.save_current_thread_ui_state(cx);
        self.stash_busy_acp_blocks();
        self.done_sessions.remove(&session_id);
        self.record_mru_session(&project_id, &session_id, session_engine);
        let engine_changed = self.engine != session_engine;
        if engine_changed {
            self.engine = session_engine;
            self.sessions_error = None;
        }
        if let Some(provider) = session_engine.subscription() {
            if let Some(saved_model) = self
                .backend
                .app
                .chat_model(&project_id, &session_id)
                .filter(|m| !m.is_empty())
            {
                self.provider_selected_model.insert(provider, saved_model);
            }
            if engine_changed {
                self.probe_provider_auth(provider, cx);
            }
        }
        if self.selected_project.as_deref() != Some(project_id.as_str()) {
            if self.active_presentation.is_some() {
                self.close_presentation(window, cx);
            }
            self.reset_for_project_switch(Some(project_id.clone()), cx);
        }
        if self.split_thread_pane.as_ref().is_some_and(|pane| {
            pane.project_id == project_id
                && pane.session_id == session_id
                && pane.engine == session_engine
        }) {
            self.split_pane_gen = self.split_pane_gen.wrapping_add(1);
            self.split_thread_pane = None;
        }
        self.show_chat_after_save(Some(session_id), false, window, cx);
    }

    /// Incrementally refreshes only `ChatEngine::Builtin` threads for a single `project_id`,
    /// avoiding cross-project disk rescans and external ACP provider polls after a built-in turn
    /// completes.
    pub(super) fn refresh_builtin_project_sessions(
        &mut self,
        project_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(proj) = self.backend.app.project(&project_id) else {
            self.refresh_sessions(cx);
            return;
        };
        let app = self.backend.app.clone();
        let baseline_gen = self.list_gen;
        let proj_gen = {
            let entry = self
                .builtin_refresh_gen
                .entry(project_id.clone())
                .or_insert(0);
            *entry = entry.wrapping_add(1);
            *entry
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let installed_names: HashMap<String, String> = app
                .installed()
                .into_iter()
                .map(|m| (m.id, m.model.name))
                .collect();
            let app_disk = app.clone();
            let pid_disk = project_id.clone();
            let (archived_for_proj, snoozed_for_proj, updated_builtin) = tokio::task::spawn_blocking(move || {
                let archived_ids: HashSet<String> =
                    app_disk.archived_chats(&pid_disk).into_iter().collect();
                let snoozed_ids: Vec<(String, u64)> = app_disk.snoozed_chats(&pid_disk);
                let mut rows: Vec<SessionMeta> = Vec::new();
                for c in Chat::list_in(&app_disk.paths.data, &pid_disk) {
                    let model_name = app_disk
                        .chat_model(&pid_disk, &c.id)
                        .and_then(|mid| installed_names.get(&mid).cloned());
                    let worktree_branch = app_disk
                        .chat_worktree(&pid_disk, &c.id)
                        .map(|wt| wt.branch);
                    rows.push(SessionMeta {
                        id: c.id,
                        engine: ChatEngine::Builtin,
                        project_id: proj.id.clone(),
                        project_name: proj.name.clone(),
                        isolation: proj.isolation,
                        title: c.title,
                        updated_at: (c.updated > 0).then_some(c.updated),
                        model_name,
                        worktree_branch,
                        parent_id: c.parent_id,
                        forked_at: c.forked_at,
                        message_count: c.message_count,
                    });
                }
                (archived_ids, snoozed_ids, rows)
            })
            .await
            .unwrap_or_default();
            let _ = tx.send((project_id, archived_for_proj, snoozed_for_proj, updated_builtin));
        });

        cx.spawn(async move |this, cx| {
            let Ok((pid, archived_ids, snoozed_ids, updated_builtin)) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                // If a full `refresh_sessions` or a newer per-project refresh / archive superseded
                // this incremental update, drop it so stale state cannot overwrite newer rows.
                if this.list_gen != baseline_gen
                    || this.builtin_refresh_gen.get(&pid).copied() != Some(proj_gen)
                {
                    return;
                }
                this.sessions
                    .retain(|s| !(s.engine == ChatEngine::Builtin && s.project_id == pid));
                this.sessions.extend(updated_builtin);
                let working = &this.working_since_by_session;
                this.sessions.sort_by(|a, b| {
                    let a_busy = working.contains_key(&a.id);
                    let b_busy = working.contains_key(&b.id);
                    b_busy
                        .cmp(&a_busy)
                        .then_with(|| b.updated_at.unwrap_or(0).cmp(&a.updated_at.unwrap_or(0)))
                });
                this.archived.retain(|(p, _)| p != &pid);
                for cid in archived_ids {
                    this.archived.insert((pid.clone(), cid));
                }
                this.snoozed.retain(|(p, _), _| p != &pid);
                for (cid, wake_at) in snoozed_ids {
                    this.snoozed.insert((pid.clone(), cid), wake_at);
                }
                this.sync_session_focus_handles(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn refresh_sessions(&mut self, cx: &mut Context<Self>) {
        let projects = self.backend.app.settings.lock_or_recover().projects.clone();
        if projects.is_empty() {
            self.sessions.clear();
            self.sync_session_focus_handles(cx);
            self.archived.clear();
            self.snoozed.clear();
            self.pinned.clear();
            self.working_since_by_session.clear();
            self.working_phase_by_session.clear();
            self.pending_approvals_by_session.clear();
            self.pending_user_questions_by_session.clear();
            self.starting_note = None;
            self.sessions_error = None;
            cx.notify();
            return;
        }
        self.list_gen += 1;
        let mine = self.list_gen;
        let active_project = self.selected_project.clone();
        if self.engine == ChatEngine::OpenCode
            && active_project
                .as_deref()
                .and_then(|pid| projects.iter().find(|p| p.id == pid))
                .is_some_and(|p| p.isolation == Isolation::LinuxVm)
            && self.sessions.is_empty()
        {
            self.starting_note = Some("Starting the Linux VM…".into());
            cx.notify();
        }

        let app = self.backend.app.clone();
        let active_engine = self.engine;

        // Always load local Builtin threads + every enabled/active subscription harness so
        // switching harness never hides threads from the sidebar.
        let mut sub_providers: Vec<SubscriptionProvider> = app.enabled_subscription_providers();
        if let Some(active_sub) = active_engine.subscription()
            && !sub_providers.contains(&active_sub)
        {
            sub_providers.push(active_sub);
        }
        // Skip spawning ACP processes for non-active providers known to be uninstalled or signed out.
        let sub_providers_to_query: Vec<SubscriptionProvider> = sub_providers
            .into_iter()
            .filter(|&p| {
                if active_engine.subscription() == Some(p) {
                    return true;
                }
                if app
                    .engines
                    .any_running_for(AcpBackend::from_subscription_provider(p))
                {
                    return true;
                }
                match self.provider_probes.get(&p) {
                    Some(probe) => {
                        probe.can_launch() && probe.auth != ProviderAuthState::SignedOut
                    }
                    None => false,
                }
            })
            .collect();

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let installed_names: HashMap<String, String> = app
                .installed()
                .into_iter()
                .map(|m| (m.id, m.model.name))
                .collect();

            // 1. Always collect Local (Builtin Entropy) threads and archived sets from disk on
            // the blocking pool so directory scans never stall Tokio worker threads.
            let app_disk = app.clone();
            let projects_disk = projects.clone();
            let installed_names_disk = installed_names.clone();
            let (archived, mut sessions) = tokio::task::spawn_blocking(move || {
                let mut archived: HashSet<(String, String)> = HashSet::new();
                for proj in &projects_disk {
                    for cid in app_disk.archived_chats(&proj.id) {
                        archived.insert((proj.id.clone(), cid));
                    }
                }
                let mut sessions: Vec<SessionMeta> = Vec::new();
                for proj in &projects_disk {
                    for c in Chat::list_in(&app_disk.paths.data, &proj.id) {
                        let model_name = app_disk
                            .chat_model(&proj.id, &c.id)
                            .and_then(|mid| installed_names_disk.get(&mid).cloned());
                        let worktree_branch = app_disk
                            .chat_worktree(&proj.id, &c.id)
                            .map(|wt| wt.branch);
                        sessions.push(SessionMeta {
                            id: c.id,
                            engine: ChatEngine::Builtin,
                            project_id: proj.id.clone(),
                            project_name: proj.name.clone(),
                            isolation: proj.isolation,
                            title: c.title,
                            updated_at: (c.updated > 0).then_some(c.updated),
                            model_name,
                            worktree_branch,
                            parent_id: c.parent_id,
                            forked_at: c.forked_at,
                            message_count: c.message_count,
                        });
                    }
                }
                (archived, sessions)
            })
            .await
            .unwrap_or_default();
            let mut active_engine_error: Option<String> = None;
            let mut provider_auth_errors: HashMap<SubscriptionProvider, bool> = HashMap::new();

            // 2. If legacy OpenCode or updated Entropy sidecar ACP is active, also include its sessions.
            if matches!(active_engine, ChatEngine::OpenCode | ChatEngine::EntropySidecar) {
                let acp_be = active_engine.acp_backend().unwrap_or(AcpBackend::OpenCode);
                let per_proj = app
                    .engines
                    .sessions_for_projects_with(
                        &app,
                        acp_be,
                        &projects,
                        active_project.as_deref(),
                    )
                    .await;
                for (pid, res) in per_proj {
                    let Some(proj) = projects.iter().find(|p| p.id == pid) else {
                        continue;
                    };
                    match res {
                        Ok(raw) => {
                            for s in raw.as_array().into_iter().flatten() {
                                let Some(id) = s["sessionId"].as_str().map(str::to_string) else {
                                    continue;
                                };
                                let raw_title = s["title"].as_str().unwrap_or("");
                                let title = if raw_title.starts_with("New session - ")
                                    || raw_title.is_empty()
                                {
                                    "New chat".to_string()
                                } else {
                                    raw_title.to_string()
                                };
                                let updated_at = parse_session_timestamp(s);
                                let model_name = app
                                    .chat_model(&pid, &id)
                                    .and_then(|mid| installed_names.get(&mid).cloned());
                                let worktree_branch = app
                                    .chat_worktree(&pid, &id)
                                    .map(|wt| wt.branch);
                                sessions.push(SessionMeta {
                                    id,
                                    engine: active_engine,
                                    project_id: pid.clone(),
                                    project_name: proj.name.clone(),
                                    isolation: proj.isolation,
                                    title,
                                    updated_at,
                                    model_name,
                                    worktree_branch,
                                    parent_id: None,
                                    forked_at: None,
                                    message_count: 0,
                                });
                            }
                        }
                        Err(e) => {
                            if active_project.as_deref() == Some(pid.as_str())
                                || active_engine_error.is_none()
                            {
                                active_engine_error = Some(e);
                            }
                        }
                    }
                }
            }

            // 3. Query all enabled/active subscription harnesses concurrently.
            let mut join_set = tokio::task::JoinSet::new();
            for provider in sub_providers_to_query {
                let app_c = app.clone();
                let projs_c = projects.clone();
                let active_proj_c = active_project.clone();
                join_set.spawn(async move {
                    let backend = AcpBackend::from_subscription_provider(provider);
                    let per_proj = app_c
                        .engines
                        .sessions_for_projects_with(
                            &app_c,
                            backend,
                            &projs_c,
                            active_proj_c.as_deref(),
                        )
                        .await;
                    (provider, per_proj)
                });
            }

            while let Some(Ok((provider, per_proj))) = join_set.join_next().await {
                let mut provider_err: Option<String> = None;
                let mut added_any = false;
                for (pid, res) in per_proj {
                    let Some(proj) = projects.iter().find(|p| p.id == pid) else {
                        continue;
                    };
                    match res {
                        Ok(raw) => {
                            for s in raw.as_array().into_iter().flatten() {
                                let Some(id) = s["sessionId"].as_str().map(str::to_string) else {
                                    continue;
                                };
                                let raw_title = s["title"].as_str().unwrap_or("");
                                let title = if raw_title.starts_with("New session - ")
                                    || raw_title.is_empty()
                                {
                                    "New chat".to_string()
                                } else {
                                    raw_title.to_string()
                                };
                                let updated_at = parse_session_timestamp(s);
                                let model_name = app
                                    .chat_model(&pid, &id)
                                    .filter(|m| !m.is_empty())
                                    .or_else(|| Some(provider.label().into()));
                                let worktree_branch = app
                                    .chat_worktree(&pid, &id)
                                    .map(|wt| wt.branch);
                                added_any = true;
                                sessions.push(SessionMeta {
                                    id,
                                    engine: ChatEngine::Subscription(provider),
                                    project_id: pid.clone(),
                                    project_name: proj.name.clone(),
                                    isolation: proj.isolation,
                                    title,
                                    updated_at,
                                    model_name,
                                    worktree_branch,
                                    parent_id: None,
                                    forked_at: None,
                                    message_count: 0,
                                });
                            }
                        }
                        Err(e) => {
                            if active_project.as_deref() == Some(pid.as_str())
                                || provider_err.is_none()
                            {
                                provider_err = Some(e);
                            }
                        }
                    }
                }
                if let Some(err) = provider_err {
                    let is_auth = superviser_backend::acp::is_auth_required_error(&err);
                    if is_auth {
                        provider_auth_errors.insert(provider, true);
                    }
                    if active_engine == ChatEngine::Subscription(provider) && !added_any {
                        active_engine_error = Some(err);
                    }
                } else {
                    provider_auth_errors.insert(provider, false);
                }
            }

            // Collect live busy state across ALL engines (Builtin + every ACP backend).
            let mut busy_map = app.engines.all_busy();
            for s in &sessions {
                if s.engine == ChatEngine::Builtin
                    && let Some(since) = app.chats.busy_since(&s.id)
                {
                    busy_map.insert(s.id.clone(), since);
                }
            }

            // Keep busy sessions near the top, then most recently updated across all harnesses/projects.
            sessions.sort_by(|a, b| {
                let a_busy = busy_map.contains_key(&a.id);
                let b_busy = busy_map.contains_key(&b.id);
                b_busy
                    .cmp(&a_busy)
                    .then_with(|| b.updated_at.unwrap_or(0).cmp(&a.updated_at.unwrap_or(0)))
            });

            let pinned: HashSet<(String, String)> =
                app.all_pinned_chats().into_iter().collect();
            let snoozed: HashMap<(String, String), u64> = app
                .all_snoozed_chats()
                .into_iter()
                .map(|(p, c, ts)| ((p, c), ts))
                .collect();

            let _ = tx.send((
                sessions,
                archived,
                snoozed,
                pinned,
                busy_map,
                provider_auth_errors,
                active_engine_error,
            ));
        });

        cx.spawn(async move |this, cx| {
            let Ok((
                sessions,
                archived,
                snoozed,
                pinned,
                _snapshot_busy_map,
                provider_auth_errors,
                active_engine_error,
            )) = rx.await
            else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.list_gen != mine {
                    return;
                }
                this.starting_note = None;
                this.sessions = sessions;
                this.sync_session_focus_handles(cx);
                this.archived = archived;
                this.snoozed = snoozed;
                this.pinned = pinned;
                for (provider, needed) in provider_auth_errors {
                    this.provider_auth_needed.insert(provider, needed);
                }
                for &provider in SubscriptionProvider::ALL {
                    let (models, current) = this.backend.app.engines.cached_models(
                        AcpBackend::from_subscription_provider(provider),
                        this.selected_project.as_deref(),
                    );
                    if !models.is_empty() {
                        this.provider_models.insert(provider, models);
                    }
                    if !this.provider_selected_model.contains_key(&provider)
                        && let Some(cur) = current
                    {
                        this.provider_selected_model.insert(provider, cur);
                    }
                }
                this.sessions_error = active_engine_error;
                // Read live busy state synchronously on the UI thread rather than applying
                // Tokio's earlier snapshot, which can resurrect finished spinners or drop newly
                // started turns.
                let mut busy_map = this.backend.app.engines.all_busy();
                for s in &this.sessions {
                    if s.engine == ChatEngine::Builtin
                        && let Some(since) = this.backend.app.chats.busy_since(&s.id)
                    {
                        busy_map.insert(s.id.clone(), since);
                    }
                }
                this.sessions.sort_by(|a, b| {
                    let a_busy = busy_map.contains_key(&a.id);
                    let b_busy = busy_map.contains_key(&b.id);
                    b_busy
                        .cmp(&a_busy)
                        .then_with(|| b.updated_at.unwrap_or(0).cmp(&a.updated_at.unwrap_or(0)))
                });
                let pre_turn_sid = this
                    .sending_pre_turn
                    .then(|| this.active_session.clone())
                    .flatten();
                this.working_since_by_session.retain(|sid, _| {
                    busy_map.contains_key(sid) || pre_turn_sid.as_deref() == Some(sid.as_str())
                });
                this.working_phase_by_session
                    .retain(|sid, _| this.working_since_by_session.contains_key(sid));
                for (sid, since) in busy_map {
                    this.working_since_by_session.entry(sid).or_insert(since);
                }
                // Read live pending built-in approvals on the UI thread (pure in-memory lock)
                // so a stale Tokio snapshot can never resurrect an already-answered prompt.
                let live_pending = this.backend.app.chats.all_pending_approvals();
                let builtin_session_ids: HashSet<String> = this
                    .sessions
                    .iter()
                    .filter(|s| s.engine == ChatEngine::Builtin)
                    .map(|s| s.id.clone())
                    .collect();
                this.pending_approvals_by_session.retain(|sid, list| {
                    if builtin_session_ids.contains(sid) {
                        if let Some(live_items) = live_pending.get(sid) {
                            list.retain(|(call_id, _)| {
                                live_items.iter().any(|item| item.call == *call_id)
                            });
                            !list.is_empty()
                        } else {
                            false
                        }
                    } else {
                        true
                    }
                });
                for (sid, items) in live_pending {
                    for item in items {
                        this.record_pending_approval(
                            &sid,
                            item.call.clone(),
                            builtin_pending_approval(item.call, &item.name, &item.arguments),
                        );
                    }
                }
                if this.engine == ChatEngine::Builtin
                    && let Some(active_sid) = this.active_session.clone()
                {
                    this.reapply_pending_approvals(&active_sid);
                }
                let live_questions = this.backend.app.chats.all_pending_questions_list();
                let live_ids: HashSet<String> = live_questions
                    .iter()
                    .map(|q| q.request_id.clone())
                    .collect();
                this.pending_user_questions_by_session.retain(|_, queue| {
                    queue.retain(|cur| live_ids.contains(&cur.request_id));
                    !queue.is_empty()
                });
                for req in live_questions {
                    let queue = this
                        .pending_user_questions_by_session
                        .entry(req.chat.clone())
                        .or_default();
                    if !queue.iter().any(|cur| cur.request_id == req.request_id) {
                        queue.push_back(ask_user_card::PendingUserQuestion::new(
                            req.chat,
                            req.request_id,
                            req.questions,
                        ));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Stashes the active busy ACP/Subscription transcript before navigating away so switching
    /// back while the turn is still running restores the in-flight conversation instead of blanking.
    pub(super) fn stash_busy_acp_blocks(&mut self) {
        if self.engine.acp_backend().is_some()
            && self.busy
            && !self.blocks.is_empty()
            && let (Some(pid), Some(sid)) = (self.selected_project.clone(), self.active_session.clone())
        {
            let blocks = std::mem::take(&mut self.blocks);
            self.acp_live_blocks.insert((pid, sid), blocks);
        }
    }

    /// Removes any cached transcript snapshot for `session_id` (across all projects/engines)
    /// whenever live events or mutations change that session's messages or metadata.
    pub(super) fn invalidate_session_snapshot(&mut self, session_id: &str) {
        self.session_snapshot_cache
            .retain(|(_, sid, _), _| sid != session_id);
    }

    pub(super) fn save_current_thread_ui_state(&mut self, cx: &App) {
        self.save_active_ask_user_input(cx);
        // Leaving the thread cancels a pending "Send now"; its queue stays, paused after the stop.
        self.send_queued_after_stop = None;
        // Snapshot the loaded transcript into our bounded LRU cache so switching back to this
        // thread renders instantaneously instead of blanking and reloading from disk/ACP.
        // Never cache while loading, busy, compacting, checkpointing, or when the transcript
        // consists solely of error/status notes (e.g. a failed load).
        let has_real_content = self
            .blocks
            .iter()
            .any(|b| !matches!(b, ChatBlock::StatusNote { .. }));
        if self.loading_chat_gen.is_none()
            && !self.busy
            && !self.compacting
            && !self.checkpoint_busy
            && has_real_content
            && let (Some(pid), Some(sid)) = (&self.selected_project, &self.active_session)
        {
            let key = (pid.clone(), sid.clone(), self.engine.harness_key());
            let now = Instant::now();
            insert_bounded_session_snapshot(
                &mut self.session_snapshot_cache,
                key,
                CachedSessionSnapshot {
                    blocks: self.blocks.clone(),
                    builtin_msg_count: self.builtin_msg_count,
                    active_parent_id: self.active_parent_id.clone(),
                    active_goal: self.active_goal.clone(),
                    tasks: self.tasks.clone(),
                    tasks_expanded: self.tasks_expanded,
                    usage: self.usage,
                    last_turn_metrics: self.last_turn_metrics.clone(),
                    session_metrics: self.session_metrics.clone(),
                    turn_stats: self.turn_stats.clone(),
                    subagents: self.subagents.clone(),
                    checkpoints: self.checkpoints.clone(),
                    can_redo: self.can_redo,
                    citations_by_msg: self.citations_by_msg.clone(),
                    cached_at: now,
                    last_accessed: now,
                },
                MAX_CACHED_SESSION_SNAPSHOTS,
            );
        }
        // Save per-thread UI state (draft text, images, referenced threads, active skill,
        // follow-up queue, scroll position) before switching away so nothing leaks or gets wiped.
        let prev_key = (self.selected_project.clone(), self.active_session.clone());
        let prev_draft = self.composer.read(cx).value().to_string();
        let has_prev_state = !prev_draft.is_empty()
            || !self.pending_images.is_empty()
            || !self.pending_referenced_threads.is_empty()
            || !self.pending_pasted_texts.is_empty()
            || !self.pending_quotes.is_empty()
            || !self.pending_secrets.is_empty()
            || self.active_skill.is_some()
            || !self.queued_followups.is_empty()
            || !self.auto_scroll;
        if has_prev_state {
            self.thread_ui_states.insert(
                prev_key,
                ThreadUiState {
                    draft_text: prev_draft,
                    pending_images: std::mem::take(&mut self.pending_images),
                    pending_referenced_threads: std::mem::take(&mut self.pending_referenced_threads),
                    pending_pasted_texts: std::mem::take(&mut self.pending_pasted_texts),
                    pending_quotes: std::mem::take(&mut self.pending_quotes),
                    pending_secrets: std::mem::take(&mut self.pending_secrets),
                    active_skill: self.active_skill.take(),
                    queued_followups: std::mem::take(&mut self.queued_followups),
                    queue_paused: self.queue_paused,
                    scroll_offset_y: (!self.auto_scroll).then(|| self.scroll_handle.offset().y),
                },
            );
        } else {
            self.thread_ui_states.remove(&prev_key);
        }
    }

    pub(super) fn show_chat(&mut self, session_id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.show_chat_after_save(session_id, true, window, cx);
    }

    /// Relocates the currently open built-in Entropy thread to `target_project_id`, preserving
    /// its history, composer draft, pinned/archived status, and sidebar group membership.
    pub(super) fn move_active_thread_to_project(
        &mut self,
        target_project_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.engine != ChatEngine::Builtin {
            self.show_toast(
                "Only built-in Entropy threads can be relocated between projects.".into(),
                None,
                cx,
            );
            return;
        }
        let (Some(from_pid), Some(sid)) =
            (self.selected_project.clone(), self.active_session.clone())
        else {
            return;
        };
        if from_pid == target_project_id {
            return;
        }
        let target_name = self
            .backend
            .app
            .project(&target_project_id)
            .map(|p| p.name)
            .unwrap_or_else(|| target_project_id.clone());

        self.save_current_thread_ui_state(cx);
        let app = self.backend.app.clone();
        let from_bg = from_pid.clone();
        let to_bg = target_project_id.clone();
        let sid_bg = sid.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                superviser_backend::agent::move_chat_to_project(&app, &from_bg, &sid_bg, &to_bg)
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .map_err(|e| format!("{e}"))
            .and_then(|r| r);
            let _ = tx.send(res);
        });

        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update_in(cx, |this, window, cx| match res {
                Ok(()) => {
                    // Migrate UI-side state: draft, pinned/archived, and sidebar thread groups.
                    if let Some(ui) = this
                        .thread_ui_states
                        .remove(&(Some(from_pid.clone()), Some(sid.clone())))
                    {
                        this.thread_ui_states
                            .insert((Some(target_project_id.clone()), Some(sid.clone())), ui);
                    }
                    if this.pinned.remove(&(from_pid.clone(), sid.clone())) {
                        this.pinned
                            .insert((target_project_id.clone(), sid.clone()));
                    }
                    if this.archived.remove(&(from_pid.clone(), sid.clone())) {
                        this.archived
                            .insert((target_project_id.clone(), sid.clone()));
                    }
                    let mut groups_changed = false;
                    for g in &mut this.thread_groups {
                        for entry in &mut g.threads {
                            if entry.0 == from_pid && entry.1 == sid {
                                entry.0 = target_project_id.clone();
                                groups_changed = true;
                            }
                        }
                    }
                    if groups_changed {
                        this.persist_thread_groups();
                    }
                    this.invalidate_session_snapshot(&sid);
                    this.selected_project = Some(target_project_id.clone());
                    this.clear_repo_prs_cache();
                    this.refresh_sessions(cx);
                    this.show_chat_after_save(Some(sid), false, window, cx);
                    this.show_toast(format!("Moved thread to `{target_name}`."), None, cx);
                }
                Err(err) => {
                    this.show_toast(err, None, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn show_chat_after_save(
        &mut self,
        session_id: Option<String>,
        save_prev: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if save_prev {
            self.save_current_thread_ui_state(cx);
        }
        self.renaming_session = None;
        if matches!(self.active_modal, Some(ActiveModal::FileViewer(_))) {
            self.active_modal = None;
        }
        self.file_modal_gen = self.file_modal_gen.wrapping_add(1);

        self.stash_busy_acp_blocks();
        self.chat_gen += 1;
        // Detach any pre-turn cancellation handle for the previous chat so pressing Stop
        // or sending in the newly selected chat cannot cancel the previous chat's dispatch.
        self.active_send_cancel = None;
        self.active_send_loading_model = None;
        self.loading_chat_gen = None;
        self.loading_chat_events.clear();
        let mine = self.chat_gen;
        let my_send = self.last_dispatch_gen;
        self.transcript_find_idx = 0;
        self.last_esc_stop_prompt = None;
        self.active_session = session_id.clone();
        if let Some(sid) = session_id.as_deref()
            && self.split_thread_pane.as_ref().is_some_and(|pane| {
                pane.session_id == sid
                    && pane.engine == self.engine
                    && self.selected_project.as_deref() == Some(pane.project_id.as_str())
            })
        {
            self.split_thread_pane = None;
        }
        if self.engine == ChatEngine::Builtin
            && let Some(sid) = session_id.as_deref()
        {
            let live_for_chat = self.backend.app.chats.pending_questions_for_chat(sid);
            if !live_for_chat.is_empty() {
                let queue = self
                    .pending_user_questions_by_session
                    .entry(sid.to_string())
                    .or_default();
                for req in live_for_chat {
                    if !queue.iter().any(|cur| cur.request_id == req.request_id) {
                        queue.push_back(ask_user_card::PendingUserQuestion::new(
                            req.chat,
                            req.request_id,
                            req.questions,
                        ));
                    }
                }
            }
        }
        self.sync_ask_user_input_for_active(window, cx);
        if let Some(sid) = session_id.as_deref() {
            self.done_sessions.remove(sid);
            self.errored_sessions.remove(sid);
        }
        let next_key = (self.selected_project.clone(), session_id.clone());
        let restored = self.thread_ui_states.remove(&next_key).unwrap_or_default();
        self.composer
            .update(cx, |s, cx| s.set_value(restored.draft_text, window, cx));
        self.pending_images = restored.pending_images;
        self.pending_referenced_threads = restored.pending_referenced_threads;
        self.pending_pasted_texts = restored.pending_pasted_texts;
        self.pending_quotes = restored.pending_quotes;
        self.pending_secrets = restored.pending_secrets;
        self.side_chat_gen = self.side_chat_gen.wrapping_add(1);
        self.side_chat_messages.clear();
        self.side_chat_focus = None;
        self.side_chat_busy = false;
        self.side_chat_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.active_skill = restored.active_skill;
        self.queued_followups = restored.queued_followups;
        self.queue_paused = restored.queue_paused;
        self.pending_restore_scroll_y = restored.scroll_offset_y;
        if let Some(saved_y) = restored.scroll_offset_y {
            self.auto_scroll = false;
            self.last_offset_y = saved_y;
        } else {
            self.auto_scroll = true;
        }
        self.empty_chat_entered_at = Instant::now();
        self.empty_hint_phase = 0;
        self.draft_open = false;
        self.draft_worktree_mode = WorktreeMode::Auto;
        self.active_parent_id = None;
        if self.selected_project.is_some() {
            let cur_root = self.project_root();
            let same_root_fresh = cur_root.as_ref().is_some_and(|r| {
                self.git_last_refreshed.as_ref().is_some_and(|(prev_r, at)| {
                    prev_r == r && at.elapsed() < Duration::from_secs(8)
                })
            });
            let root_changed = cur_root.as_ref().is_some_and(|r| {
                self.git_last_refreshed
                    .as_ref()
                    .is_none_or(|(prev_r, _)| prev_r != r)
            });
            // Always reset thread-scoped diff review state across thread switches so turn-scoped
            // diffs and queued inline review comments never bleed into a different thread.
            self.diff_scope = DiffScope::WorkingTree;
            self.diff_confirm_discard = None;
            self.diff_untruncated_files.clear();
            self.diff_expanded_context.clear();
            self.diff_review_comments.clear();
            self.diff_comment_draft_target = None;
            if root_changed {
                self.file_viewer_gen = self.file_viewer_gen.wrapping_add(1);
                self.viewed_file = None;
                self.file_viewer_loading = None;
                self.file_viewer_error = None;
                self.file_viewer_untruncated = false;
                self.clear_preview_state(false);
            }
            if !same_root_fresh {
                self.refresh_git(root_changed, cx);
            }
            self.refresh_workspace_files_if_needed(cx);
            self.refresh_project_scripts(cx);
            if self.show_diff_drawer {
                self.refresh_diff_drawer(cx);
            } else {
                self.diff_gen += 1;
                self.diff_report = None;
                self.diff_precomputed_cache.clear();
                self.diff_precompute_in_flight.clear();
                self.diff_loading = false;
                self.diff_error = None;
                self.diff_expanded_files.clear();
                self.diff_copied_path = None;
            }
        }
        self.blocks.clear();
        self.block_content_tops.borrow_mut().clear();
        self.minimap_hover_idx = None;
        self.minimap_rail_hovered = false;
        self.minimap_rail_bounds.set(None);
        self.expanded_turn_folds.clear();
        self.expanded_user_prompts.clear();
        self.visible_turn_window = Some(turn_folding::DEFAULT_VISIBLE_TURNS);
        self.clear_file_caches();
        self.builtin_msg_count = 0;
        self.compacting = false;
        self.pending_compact = None;
        self.copied_block = None;
        self.copied_code_key = None;
        self.draft_persistent_shell_override = None;
        self.draft_minimal_context_override = None;
        self.draft_toolset_override = None;
        self.draft_edit_mode_override = None;
        self.active_goal = None;
        self.goal_interrupted_recovery = false;
        self.prompt_context_breakdown = None;
        self.draft_web_search_override = None;
        self.draft_web_search_provider_override = None;
        self.tasks.clear();
        self.tasks_expanded = false;
        self.usage = None;
        self.last_turn_metrics = None;
        self.session_metrics = TurnMetrics::default();
        self.turn_stats.clear();
        self.busy = false;
        self.working_since = None;
        self.working_phase = WorkingPhase::ReadingPrompt;
        self.pending_send = None;
        self.pending_harness_switch = None;
        self.mid_thread_model_warning = None;
        self.pending_handoff = None;
        if matches!(self.active_modal, Some(ActiveModal::ImageInspector(_))) {
            self.active_modal = None;
        }
        self.attach_notice = None;
        self.confirm_delete_chat = None;
        self.file_open_error = None;
        self.expanded_work_groups.clear();
        self.expanded_cli_groups.clear();
        self.expanded_full_diffs.clear();
        self.inspected_subagent = None;
        self.subagent_full_view = false;
        self.subagent_followup_error = None;
        self.patch_previews.clear();
        self.patch_busy.clear();
        self.patch_three_way_ready.clear();
        self.patch_notice.clear();
        self.expanded_patch_preview.clear();
        self.rewind_menu_msg = None;
        self.subagents.clear();
        self.checkpoints.clear();
        self.can_redo = false;
        self.citations_by_msg.clear();
        self.expanded_citation = None;
        self.expanded_citation_full = None;
        self.loading_citation_full = None;
        self.expanded_consulted_msgs.clear();
        self.confirm_discard_subagent_patch = None;
        self.enhance_gen = self.enhance_gen.wrapping_add(1);
        self.enhancing_prompt = false;
        self.pre_enhance_draft = None;
        self.prompt_history_idx = None;
        self.prompt_history_draft = None;
        self.clear_voice_drafts_on_send();
        ux_enhancements::stop_child_process(&mut self.tts_child);
        self.model_explanations
            .retain(|_, v| matches!(v, ModelExplainState::Loading { .. }));
        // Switching chats detaches from any pending draft session creation so buffered events
        // never get stuck intercepting live updates; replay any queued events now that
        // `creating_session` is cleared.
        self.creating_session = false;
        self.sending_pre_turn = false;
        let drained = std::mem::take(&mut self.buffered_events);
        for ev in drained {
            self.handle_app_event(ev, window, cx);
        }

        // Immediately restore known busy state for this session before async load returns.
        if let Some(sid) = session_id.as_deref()
            && let Some(since) = self.working_since_by_session.get(sid).copied()
        {
            self.busy = true;
            self.working_since = Some(since);
            self.working_phase = self
                .working_phase_by_session
                .get(sid)
                .copied()
                .unwrap_or(WorkingPhase::ReadingPrompt);
        }

        // Restore the chat's remembered model if still installed.
        if let (Some(pid), Some(sid)) = (&self.selected_project, &session_id)
            && let Some(own) = self.backend.app.chat_model(pid, sid)
            && self
                .backend
                .app
                .installed()
                .iter()
                .any(|m| m.id == own && self.backend.app.fit(&m.model).is_some())
        {
            self.selected_model = Some(own);
        }

        let (Some(pid), Some(sid)) = (self.selected_project.clone(), session_id) else {
            if self.selected_project.is_some() {
                self.focus_composer(window, cx);
            }
            cx.notify();
            return;
        };
        self.focus_composer(window, cx);

        // Instant switch fast path: if we already have a fresh in-memory snapshot for this
        // non-busy thread, paint it immediately without blanking or waiting on disk / ACP RPCs.
        let cache_key = (pid.clone(), sid.clone(), self.engine.harness_key());
        let live_busy = self.is_backend_session_busy(self.engine, &sid);
        let max_age = if self.engine == ChatEngine::Builtin {
            Duration::from_secs(3600)
        } else {
            Duration::from_secs(90)
        };
        if !live_busy
            && let Some(snap) = self
                .session_snapshot_cache
                .get_mut(&cache_key)
                .filter(|s| s.cached_at.elapsed() < max_age)
                .map(|s| {
                    s.last_accessed = Instant::now();
                    s.clone()
                })
        {
            // Backend confirms this session is not busy; clear any stale optimistic spinner state.
            self.busy = false;
            self.working_since = None;
            self.working_phase = WorkingPhase::ReadingPrompt;
            self.working_since_by_session.remove(&sid);
            self.working_phase_by_session.remove(&sid);
            self.blocks = snap.blocks;
            self.builtin_msg_count = snap.builtin_msg_count;
            self.active_parent_id = snap.active_parent_id;
            self.active_goal = snap.active_goal;
            self.goal_interrupted_recovery = false;
            self.tasks = snap.tasks;
            self.tasks_expanded = snap.tasks_expanded;
            self.usage = snap.usage;
            self.last_turn_metrics = snap.last_turn_metrics;
            self.session_metrics = snap.session_metrics;
            self.turn_stats = snap.turn_stats;
            self.subagents = snap.subagents;
            self.checkpoints = snap.checkpoints;
            self.can_redo = snap.can_redo;
            self.citations_by_msg = snap.citations_by_msg;
            self.reapply_pending_approvals(&sid);
            let restore_y = self.pending_restore_scroll_y.take();
            let should_jump = restore_y.is_none() && self.auto_scroll;
            if should_jump {
                self.jump_to_bottom();
            } else if let Some(saved_y) = restore_y {
                self.auto_scroll = false;
                self.last_offset_y = saved_y;
            }
            let ent_scroll = cx.entity().downgrade();
            window.defer(cx, move |_, cx| {
                if let Some(v) = ent_scroll.upgrade() {
                    v.update(cx, |this, _| {
                        if this.chat_gen != mine {
                            return;
                        }
                        if should_jump {
                            this.jump_to_bottom();
                        } else if let Some(saved_y) = restore_y {
                            let cur = this.scroll_handle.offset();
                            this.scroll_handle.set_offset(point(cur.x, saved_y));
                            this.last_offset_y = this.scroll_handle.offset().y;
                        }
                    });
                }
            });
            cx.notify();
            return;
        }

        self.loading_chat_gen = Some(mine);

        let app = self.backend.app.clone();
        let engine = self.engine;
        let pid_for_ui = pid.clone();
        let sid_for_ui = sid.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            type SessionMeta = (
                Vec<superviser_backend::SubagentRecord>,
                HashSet<usize>,
                bool,
                HashMap<usize, superviser_backend::TurnCitations>,
                HashMap<usize, TurnMetrics>,
            );
            type LoadResult = (
                Option<Instant>,
                Option<Chat>,
                Vec<superviser_backend::agent::PendingToolApproval>,
                superviser_backend::ReconcileReport,
                bool,
                Option<SessionMeta>,
            );
            let res: Result<LoadResult, String> = match engine {
                ChatEngine::OpenCode | ChatEngine::EntropySidecar | ChatEngine::Subscription(_) => async {
                    let backend = engine.acp_backend().unwrap_or(AcpBackend::OpenCode);
                    let proj = app
                        .project(&pid)
                        .ok_or_else(|| "that project no longer exists".to_string())?;
                    let eng = app
                        .engines
                        .get_for_session(&app, &proj, backend, Some(&sid))
                        .await
                        .map_err(|e| format!("{e:#}"))?;
                    let did_load_session = if !eng.is_busy(&sid) {
                        eng.load_session(&sid)
                            .await
                            .map_err(|e| format!("{e:#}"))?;
                        true
                    } else {
                        false
                    };
                    let app_meta = app.clone();
                    let pid_meta = pid.clone();
                    let sid_meta = sid.clone();
                    let meta = tokio::task::spawn_blocking(move || {
                        let subagents = app_meta.subagents.for_session(&pid_meta, &sid_meta);
                        let checkpoints: HashSet<usize> = app_meta
                            .checkpoints
                            .list(&pid_meta, &sid_meta)
                            .into_iter()
                            .map(|c| c.msg_index)
                            .collect();
                        let can_redo = app_meta.checkpoints.can_redo(&pid_meta, &sid_meta);
                        let citations_by_msg: HashMap<usize, superviser_backend::TurnCitations> =
                            app_meta
                                .knowledge
                                .citations
                                .list(&pid_meta, &sid_meta)
                                .into_iter()
                                .map(|t| (t.msg_index, t))
                                .collect();
                        (subagents, checkpoints, can_redo, citations_by_msg, HashMap::new())
                    })
                    .await
                    .ok();
                    Ok((
                        eng.busy_since(&sid),
                        None,
                        Vec::new(),
                        superviser_backend::ReconcileReport::default(),
                        did_load_session,
                        meta,
                    ))
                }
                .await,
                ChatEngine::Builtin => tokio::task::spawn_blocking(move || {
                    match superviser_backend::agent::load_and_reconcile_chat(&app, &pid, &sid) {
                        Ok((chat, reconcile)) => {
                            let busy_since = app.chats.busy_since(&chat.id);
                            let approvals = app.chats.pending_approvals(&chat.id);
                            let subagents = app.subagents.for_session(&pid, &sid);
                            let checkpoints: HashSet<usize> = app
                                .checkpoints
                                .list(&pid, &sid)
                                .into_iter()
                                .map(|c| c.msg_index)
                                .collect();
                            let can_redo = app.checkpoints.can_redo(&pid, &sid);
                            let citations_by_msg: HashMap<usize, superviser_backend::TurnCitations> =
                                app.knowledge
                                    .citations
                                    .list(&pid, &sid)
                                    .into_iter()
                                    .map(|t| (t.msg_index, t))
                                    .collect();
                            let turn_stats: HashMap<usize, TurnMetrics> =
                                app.turn_stats.list(&pid, &sid).into_iter().collect();
                            Ok((
                                busy_since,
                                Some(chat),
                                approvals,
                                reconcile,
                                true,
                                Some((subagents, checkpoints, can_redo, citations_by_msg, turn_stats)),
                            ))
                        }
                        Err(e) => Err(format!("{e:#}")),
                    }
                })
                .await
                .unwrap_or_else(|e| Err(format!("Chat load task failed: {e}"))),
            };
            let _ = tx.send(res);
        });

        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                let _ = this.update_in(cx, |this, window, cx| {
                    if this.chat_gen == mine {
                        this.loading_chat_gen = None;
                        let queued = std::mem::take(&mut this.loading_chat_events);
                        for ev in queued {
                            this.handle_app_event(ev, window, cx);
                        }
                        cx.notify();
                    }
                });
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.chat_gen != mine {
                    return;
                }
                this.loading_chat_gen = None;
                let queued_during_load = std::mem::take(&mut this.loading_chat_events);
                // If the user already sent a message while `show_chat` was still loading,
                // never clobber the active send's busy state, approvals, or optimistic blocks.
                if this.last_dispatch_gen != my_send || this.sending_pre_turn {
                    for ev in queued_during_load {
                        this.handle_app_event(ev, window, cx);
                    }
                    cx.notify();
                    return;
                }
                match result {
                    Ok((
                        busy_since,
                        maybe_chat,
                        backend_approvals,
                        reconcile,
                        did_load_session,
                        loaded_meta,
                    )) => {
                        if let Some((subagents, checkpoints, can_redo, citations_by_msg, turn_stats)) =
                            loaded_meta
                        {
                            this.subagents = subagents;
                            this.checkpoints = checkpoints;
                            this.can_redo = can_redo;
                            this.citations_by_msg = citations_by_msg;
                            this.turn_stats.set_saved(turn_stats);
                        }
                        if let Some(provider) = this.engine.subscription() {
                            this.provider_auth_needed.insert(provider, false);
                        }
                        // Re-check live busy state on the UI thread so a turn that finished
                        // between Tokio's snapshot and this callback cannot stick `busy = true`.
                        let live_busy = this.is_backend_session_busy(engine, &sid_for_ui);
                        let effective_busy_since = if live_busy {
                            busy_since
                                .or_else(|| this.working_since_by_session.get(&sid_for_ui).copied())
                                .or_else(|| Some(Instant::now()))
                        } else {
                            None
                        };
                        if let Some(since) = effective_busy_since {
                            let remembered = this
                                .working_since_by_session
                                .entry(sid_for_ui.clone())
                                .or_insert(since);
                            if since < *remembered {
                                *remembered = since;
                            }
                            this.busy = true;
                            this.working_since = Some(*remembered);
                            this.working_phase = this
                                .working_phase_by_session
                                .get(&sid_for_ui)
                                .copied()
                                .unwrap_or(WorkingPhase::ReadingPrompt);
                            if this.engine == ChatEngine::Builtin {
                                this.clear_session_approvals(&sid_for_ui);
                                for item in backend_approvals {
                                    this.record_pending_approval(
                                        &sid_for_ui,
                                        item.call.clone(),
                                        builtin_pending_approval(
                                            item.call,
                                            &item.name,
                                            &item.arguments,
                                        ),
                                    );
                                }
                            } else {
                                let acp_key = (pid_for_ui.clone(), sid_for_ui.clone());
                                if let Some(saved_blocks) = this.acp_live_blocks.remove(&acp_key) {
                                    this.blocks = saved_blocks;
                                }
                                if let Some(bg_updates) = this.acp_bg_updates.remove(&acp_key) {
                                    for upd in bg_updates {
                                        this.apply_acp_update(&upd);
                                    }
                                }
                            }
                        } else {
                            this.working_since_by_session.remove(&sid_for_ui);
                            this.working_phase_by_session.remove(&sid_for_ui);
                            this.clear_session_approvals(&sid_for_ui);
                            let acp_key = (pid_for_ui.clone(), sid_for_ui.clone());
                            if engine.acp_backend().is_some() && !did_load_session {
                                // Turn finished between `eng.is_busy()` (which skipped `load_session`)
                                // and this UI callback: restore any stashed live blocks & updates,
                                // or reload from the ACP backend if nothing was stashed so the
                                // transcript never renders blank.
                                if let Some(saved_blocks) = this.acp_live_blocks.remove(&acp_key) {
                                    this.blocks = saved_blocks;
                                }
                                if let Some(bg_updates) = this.acp_bg_updates.remove(&acp_key) {
                                    for upd in bg_updates {
                                        this.apply_acp_update(&upd);
                                    }
                                }
                                if this.blocks.is_empty() {
                                    this.busy = false;
                                    this.working_since = None;
                                    this.show_chat(Some(sid_for_ui.clone()), window, cx);
                                    return;
                                }
                            } else {
                                this.acp_live_blocks.remove(&acp_key);
                                this.acp_bg_updates.remove(&acp_key);
                            }
                            this.busy = false;
                            this.working_since = None;
                        }
                        let skip_messages = if let Some(chat) = maybe_chat.as_ref() {
                            this.replay_builtin_chat(chat);
                            let buffered_msgs: Vec<&Value> = queued_during_load
                                .iter()
                                .filter_map(|ev| match ev {
                                    AppEvent::Chat(ChatEvent::Message { message, .. }) => Some(message),
                                    _ => None,
                                })
                                .collect();
                            let max_k = buffered_msgs.len().min(chat.messages.len());
                            let mut matched = 0usize;
                            for k in (1..=max_k).rev() {
                                let tail = &chat.messages[chat.messages.len() - k..];
                                if tail.iter().zip(buffered_msgs[..k].iter()).all(|(a, b)| a == *b) {
                                    matched = k;
                                    break;
                                }
                            }
                            matched
                        } else {
                            0
                        };
                        if !reconcile.is_empty() {
                            let mut parts = Vec::new();
                            if reconcile.repaired_calls > 0 {
                                parts.push(format!(
                                    "{} incomplete tool call{}",
                                    reconcile.repaired_calls,
                                    if reconcile.repaired_calls == 1 { "" } else { "s" }
                                ));
                            }
                            if reconcile.orphaned_subagents > 0 {
                                parts.push(format!(
                                    "{} orphaned sub-agent{}",
                                    reconcile.orphaned_subagents,
                                    if reconcile.orphaned_subagents == 1 { "" } else { "s" }
                                ));
                            }
                            if this.active_goal.is_some() {
                                this.goal_interrupted_recovery = true;
                            }
                            this.blocks.push(ChatBlock::StatusNote {
                                text: format!(
                                    "Recovered interrupted session ({} reconciled for safe resume).",
                                    parts.join(", ")
                                ),
                                is_error: false,
                            });
                        } else {
                            this.goal_interrupted_recovery = false;
                        }
                        // Find the index of the `skip_messages`-th `ChatEvent::Message` so we also
                        // skip earlier `Delta` / `ToolOutput` chunks belonging to already-persisted
                        // messages (preventing a stuck duplicate `live-text` block below them).
                        let skip_stream_until_idx = if skip_messages > 0 {
                            let mut seen = 0usize;
                            let mut cutoff = None;
                            for (idx, ev) in queued_during_load.iter().enumerate() {
                                if matches!(ev, AppEvent::Chat(ChatEvent::Message { .. })) {
                                    seen += 1;
                                    if seen == skip_messages {
                                        cutoff = Some(idx);
                                        break;
                                    }
                                }
                            }
                            cutoff
                        } else {
                            None
                        };
                        for (idx, ev) in queued_during_load.into_iter().enumerate() {
                            if skip_stream_until_idx.is_some_and(|cutoff| idx <= cutoff)
                                && matches!(
                                    ev,
                                    AppEvent::Chat(
                                        ChatEvent::Message { .. }
                                            | ChatEvent::Delta { .. }
                                            | ChatEvent::ToolOutput { .. }
                                    )
                                )
                            {
                                continue;
                            }
                            this.handle_app_event(ev, window, cx);
                        }
                        this.reapply_pending_approvals(&sid_for_ui);
                        let restore_y = this.pending_restore_scroll_y.take();
                        let should_jump = restore_y.is_none() && this.auto_scroll;
                        if should_jump {
                            this.jump_to_bottom();
                        } else if let Some(saved_y) = restore_y {
                            this.auto_scroll = false;
                            this.last_offset_y = saved_y;
                        }
                        let ent_scroll = cx.entity().downgrade();
                        window.defer(cx, move |_, cx| {
                            if let Some(v) = ent_scroll.upgrade() {
                                v.update(cx, |this, _| {
                                    if this.chat_gen != mine {
                                        return;
                                    }
                                    if should_jump {
                                        this.jump_to_bottom();
                                    } else if let Some(saved_y) = restore_y {
                                        let cur = this.scroll_handle.offset();
                                        this.scroll_handle.set_offset(point(cur.x, saved_y));
                                        this.last_offset_y = this.scroll_handle.offset().y;
                                    }
                                });
                            }
                        });
                    }
                    Err(err) => {
                        if let Some(provider) = this.engine.subscription()
                            && superviser_backend::acp::is_auth_required_error(&err)
                        {
                            this.provider_auth_needed.insert(provider, true);
                        }
                        this.blocks.push(ChatBlock::StatusNote {
                            text: err,
                            is_error: true,
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn replay_builtin_chat(&mut self, chat: &Chat) {
        self.blocks.clear();
        self.block_content_tops.borrow_mut().clear();
        self.minimap_hover_idx = None;
        self.minimap_rail_hovered = false;
        self.minimap_rail_bounds.set(None);
        self.expanded_turn_folds.clear();
        self.expanded_user_prompts.clear();
        self.visible_turn_window = Some(turn_folding::DEFAULT_VISIBLE_TURNS);
        self.clear_file_caches();
        self.expanded_work_groups.clear();
        self.expanded_cli_groups.clear();
        self.active_parent_id = chat.parent_id.clone();
        self.active_goal = chat.goal.clone();
        self.tasks = chat.tasks.clone();
        self.tasks_expanded = !self.tasks.is_empty();
        self.builtin_msg_count = chat.messages.len();
        let comp = chat.compaction.as_ref();
        let mut comp_inserted = false;
        for (i, msg) in chat.messages.iter().enumerate() {
            if let Some(c) = comp
                && !comp_inserted
                && i == c.before_index
            {
                let id = self.next_id();
                self.blocks.push(ChatBlock::Compaction {
                    id,
                    before_index: c.before_index,
                    summary: c.summary.clone(),
                    open: false,
                });
                comp_inserted = true;
            }
            self.apply_builtin_message(msg, Some(format!("m{i}")), true, Some(i));
        }
        if let Some(c) = comp
            && !comp_inserted
        {
            let id = self.next_id();
            self.blocks.push(ChatBlock::Compaction {
                id,
                before_index: c.before_index,
                summary: c.summary.clone(),
                open: false,
            });
        }
        self.refresh_estimated_usage(chat);
    }

    pub(super) fn refresh_estimated_usage(&mut self, chat: &Chat) {
        let context_window = self
            .selected_model
            .as_deref()
            .and_then(|mid| {
                self.backend.app.loaded(mid).map(|(_, ctx)| ctx).or_else(|| {
                    self.backend
                        .app
                        .find_installed(mid)
                        .and_then(|m| {
                            self.backend
                                .app
                                .fit_for_model_id(&m.id, &m.model)
                                .map(|f| f.context)
                        })
                })
            })
            .unwrap_or(0);
        if context_window == 0 || chat.messages.is_empty() {
            return;
        }
        let active = entropy::context::active_messages(chat);
        let used = entropy::context::estimate_request_tokens(
            &serde_json::json!({ "role": "system", "content": "" }),
            &active,
            &[],
        );
        self.usage = Some(UsageTelemetry {
            used,
            size: context_window,
            prompt: used,
            estimated: true,
            ..Default::default()
        });
    }

    /// Offloads interactive chat-metadata JSON writes (archive/snooze/pin/title) to Tokio's
    /// blocking pool and surfaces write failures via toast instead of blocking `render()` or
    /// silently dropping errors with `let _ =`.
    pub(super) fn persist_chat_meta_async<F>(
        &self,
        action_label: &'static str,
        op: F,
        cx: &mut Context<Self>,
    ) where
        F: FnOnce(Arc<superviser_backend::App>) -> anyhow::Result<()> + Send + 'static,
    {
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || op(app))
                .await
                .map_err(|e| format!("{e}"))
                .and_then(|r| r.map_err(|e| format!("{e:#}")));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(Err(err)) = rx.await else { return };
            tracing::warn!("failed to save {action_label}: {err}");
            let _ = this.update(cx, |this, cx| {
                this.show_toast(format!("Failed to save {action_label}: {err}"), None, cx);
            });
        })
        .detach();
    }

    pub(super) fn archive_chat(
        &mut self,
        project_id: String,
        chat_id: String,
        archive: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mark_sidebar_user_action();
        self.bump_sidebar_partition_gen();
        self.hovered_sidebar_session = None;
        self.open_sidebar_menu_session = None;
        self.sidebar_list_view.update(cx, |v, cx| v.clear_hover(cx));
        let key = (project_id.clone(), chat_id.clone());
        let entry = self
            .builtin_refresh_gen
            .entry(project_id.clone())
            .or_insert(0);
        *entry = entry.wrapping_add(1);
        let mut clear_pinned = false;
        let mut clear_snoozed = false;
        // Archiving a parent archives the threads it started (in any project) too.
        let children = if archive {
            self.backend.app.chat_descendants(&project_id, &chat_id)
        } else {
            Vec::new()
        };
        let mut child_inbox_clears: Vec<(String, String, bool, bool)> = Vec::new();
        if archive {
            let title = self
                .sessions
                .iter()
                .find(|s| s.project_id == project_id && s.id == chat_id)
                .map(|s| self.display_session_title(s))
                .unwrap_or_else(|| "chat".into());
            self.archived.insert(key.clone());
            // Archiving a pinned or snoozed thread clears those inbox states cleanly.
            clear_pinned = self.pinned.remove(&key);
            clear_snoozed = self.snoozed.remove(&key).is_some();
            self.done_sessions.remove(&chat_id);
            let mut active_archived = self.active_session.as_deref() == Some(chat_id.as_str());
            for (cp, cs) in &children {
                let child_key = (cp.clone(), cs.clone());
                self.archived.insert(child_key.clone());
                let unpin = self.pinned.remove(&child_key);
                let unsnooze = self.snoozed.remove(&child_key).is_some();
                child_inbox_clears.push((cp.clone(), cs.clone(), unpin, unsnooze));
                self.done_sessions.remove(cs);
                if cp != &project_id {
                    let refresh = self.builtin_refresh_gen.entry(cp.clone()).or_insert(0);
                    *refresh = refresh.wrapping_add(1);
                }
                active_archived |= self.active_session.as_deref() == Some(cs.as_str())
                    && self.selected_project.as_deref() == Some(cp.as_str());
            }
            let with_children = if children.is_empty() {
                String::new()
            } else {
                format!(" and {}", thread_family_ui::child_count_label(children.len()))
            };
            let undo = if children.is_empty() {
                ToastUndo::Archive(project_id.clone(), chat_id.clone())
            } else {
                ToastUndo::ArchiveTree(
                    std::iter::once((project_id.clone(), chat_id.clone()))
                        .chain(children.iter().cloned())
                        .collect(),
                )
            };
            self.show_toast_with_undo(
                format!("Archived “{}”{with_children}", thought_preview(&title)),
                Some(undo),
                cx,
            );
            if active_archived {
                self.show_chat(None, window, cx);
            }
        } else {
            self.archived.remove(&key);
        }
        let pid_bg = project_id;
        let cid_bg = chat_id;
        self.persist_chat_meta_async(
            "archived state",
            move |app| {
                app.set_chat_archived(&pid_bg, &cid_bg, archive)?;
                if clear_pinned {
                    app.set_chat_pinned(&pid_bg, &cid_bg, false)?;
                }
                if clear_snoozed {
                    app.set_chat_snoozed(&pid_bg, &cid_bg, None)?;
                }
                for (cp, cs, unpin, unsnooze) in &child_inbox_clears {
                    app.set_chat_archived(cp, cs, true)?;
                    if *unpin {
                        app.set_chat_pinned(cp, cs, false)?;
                    }
                    if *unsnooze {
                        app.set_chat_snoozed(cp, cs, None)?;
                    }
                }
                Ok(())
            },
            cx,
        );
        cx.notify();
    }

    /// Opens the T3 Code-style Snooze duration picker modal for a thread.
    pub(super) fn open_snooze_picker(
        &mut self,
        project_id: String,
        chat_id: String,
        cx: &mut Context<Self>,
    ) {
        let title = self
            .sessions
            .iter()
            .find(|s| s.project_id == project_id && s.id == chat_id)
            .map(|s| self.display_session_title(s))
            .unwrap_or_else(|| "chat".into());
        self.close_all_header_popovers();
        self.hovered_sidebar_session = None;
        self.open_sidebar_menu_session = None;
        self.sidebar_list_view.update(cx, |v, cx| v.clear_hover(cx));
        self.active_modal = Some(ActiveModal::SnoozePicker {
            project_id,
            session_id: chat_id,
            title,
        });
        cx.notify();
    }

    /// Snoozes a thread until `Some(wake_at_unix_secs)`, or wakes/unsnoozes it when `None`.
    pub(super) fn snooze_chat(
        &mut self,
        project_id: String,
        chat_id: String,
        wake_at: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mark_sidebar_user_action();
        self.bump_sidebar_partition_gen();
        self.hovered_sidebar_session = None;
        self.open_sidebar_menu_session = None;
        self.sidebar_list_view.update(cx, |v, cx| v.clear_hover(cx));
        let key = (project_id.clone(), chat_id.clone());
        let entry = self
            .builtin_refresh_gen
            .entry(project_id.clone())
            .or_insert(0);
        *entry = entry.wrapping_add(1);
        let title = self
            .sessions
            .iter()
            .find(|s| s.project_id == project_id && s.id == chat_id)
            .map(|s| self.display_session_title(s))
            .unwrap_or_else(|| "chat".into());
        let mut clear_pinned = false;
        let mut clear_archived = false;
        if let Some(ts) = wake_at {
            self.snoozed.insert(key.clone(), ts);
            clear_pinned = self.pinned.remove(&key);
            clear_archived = self.archived.remove(&key);
            self.done_sessions.remove(&chat_id);
            let until = format_snooze_until(ts, now_unix_secs());
            self.show_toast_with_undo(
                format!("Snoozed “{}” ({until})", thought_preview(&title)),
                Some(ToastUndo::Snooze(project_id.clone(), chat_id.clone())),
                cx,
            );
            if self.active_session.as_deref() == Some(chat_id.as_str()) {
                self.show_chat(None, window, cx);
            }
        } else {
            self.snoozed.remove(&key);
            self.show_toast(
                format!("Woke “{}” back to Active", thought_preview(&title)),
                None,
                cx,
            );
        }
        let pid_bg = project_id;
        let cid_bg = chat_id;
        self.persist_chat_meta_async(
            "snoozed state",
            move |app| {
                app.set_chat_snoozed(&pid_bg, &cid_bg, wake_at)?;
                if clear_pinned {
                    app.set_chat_pinned(&pid_bg, &cid_bg, false)?;
                }
                if clear_archived {
                    app.set_chat_archived(&pid_bg, &cid_bg, false)?;
                }
                Ok(())
            },
            cx,
        );
        cx.notify();
    }

    /// Checks whether any snoozed threads reached their wake deadline and automatically restores
    /// them back into the active inbox. Returns `true` if UI state changed.
    pub(super) fn check_expired_snoozes(&mut self, cx: &mut Context<Self>) -> bool {
        if self.snoozed.is_empty() {
            return false;
        }
        let now = now_unix_secs();
        let expired: Vec<(String, String)> = self
            .snoozed
            .iter()
            .filter(|(_, ts)| **ts <= now)
            .map(|((pid, sid), _)| (pid.clone(), sid.clone()))
            .collect();
        if expired.is_empty() {
            return false;
        }
        // Update UI state immediately and persist the pruned snooze map off the UI thread.
        let mut woke_titles: Vec<String> = Vec::new();
        self.snoozed.retain(|_, &mut ts| ts > now);
        for (pid, sid) in &expired {
            if let Some(s) = self
                .sessions
                .iter()
                .find(|s| &s.project_id == pid && &s.id == sid)
            {
                woke_titles.push(self.display_session_title(s));
            }
        }
        let app = self.backend.app.clone();
        self.backend.tokio.spawn_blocking(move || {
            let _ = app.prune_expired_snoozed_chats(now);
        });
        if woke_titles.len() == 1 {
            self.show_toast(
                format!("Snooze ended: “{}”", thought_preview(&woke_titles[0])),
                None,
                cx,
            );
        } else if woke_titles.len() > 1 {
            self.show_toast(
                format!("{} snoozed threads woke up.", woke_titles.len()),
                None,
                cx,
            );
        }
        true
    }

    pub(super) fn show_toast(
        &mut self,
        message: String,
        undo_archive: Option<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        self.show_toast_with_undo(
            message,
            undo_archive.map(|(p, s)| ToastUndo::Archive(p, s)),
            cx,
        );
    }

    pub(super) fn show_toast_with_undo(
        &mut self,
        message: String,
        undo: Option<ToastUndo>,
        cx: &mut Context<Self>,
    ) {
        let created_at = Instant::now();
        self.toast = Some(ChatToast {
            message,
            undo,
            created_at,
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(6)).await;
            let _ = this.update(cx, |this, cx| {
                if this
                    .toast
                    .as_ref()
                    .is_some_and(|t| t.created_at == created_at)
                {
                    this.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn delete_chat(
        &mut self,
        project_id: String,
        chat_id: String,
        engine: ChatEngine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.invalidate_session_snapshot(&chat_id);
        let pid = project_id;
        self.confirm_delete_chat = None;
        if self.split_thread_pane.as_ref().is_some_and(|pane| {
            pane.project_id == pid && pane.session_id == chat_id && pane.engine == engine
        }) {
            self.split_pane_gen = self.split_pane_gen.wrapping_add(1);
            self.split_thread_pane = None;
        }
        let was_active = self.active_session.as_deref() == Some(chat_id.as_str())
            && self.engine == engine;
        if was_active {
            // Skip saving the deleted thread back into `session_snapshot_cache` / `thread_ui_states`.
            self.show_chat_after_save(None, false, window, cx);
        }
        self.invalidate_session_snapshot(&chat_id);
        let app = self.backend.app.clone();
        let wt_to_remove = app.chat_worktree(&pid, &chat_id);
        let main_root_for_wt = app.project(&pid).map(|p| p.main().to_path_buf());
        let chat_id_for_cleanup = chat_id.clone();
        self.persistent_shell_overrides.remove(&chat_id_for_cleanup);
        self.minimal_context_overrides.remove(&chat_id_for_cleanup);
        self.toolset_overrides.remove(&chat_id_for_cleanup);
        self.edit_mode_overrides.remove(&chat_id_for_cleanup);
        self.web_search_overrides.remove(&chat_id_for_cleanup);
        self.web_search_provider_overrides.remove(&chat_id_for_cleanup);
        self.working_since_by_session.remove(&chat_id_for_cleanup);
        self.working_phase_by_session.remove(&chat_id_for_cleanup);
        self.pending_approvals_by_session.remove(&chat_id_for_cleanup);
        self.pending_user_questions_by_session.remove(&chat_id_for_cleanup);
        self.done_sessions.remove(&chat_id_for_cleanup);
        self.errored_sessions.remove(&chat_id_for_cleanup);
        self.thread_ui_states
            .remove(&(Some(pid.clone()), Some(chat_id_for_cleanup.clone())));
        if self.renaming_session.as_ref().is_some_and(|(p, s)| p == &pid && s == &chat_id_for_cleanup) {
            self.renaming_session = None;
        }
        if self
            .open_sidebar_menu_session
            .as_ref()
            .is_some_and(|(p, s)| p == &pid && s == &chat_id_for_cleanup)
        {
            self.open_sidebar_menu_session = None;
        }
        self.hovered_sidebar_session = None;
        self.sidebar_list_view.update(cx, |v, cx| v.clear_hover(cx));
        let acp_cleanup_key = (pid.clone(), chat_id_for_cleanup);
        self.mark_sidebar_user_action();
        self.archived.remove(&acp_cleanup_key);
        self.pinned.remove(&acp_cleanup_key);
        self.mru_sessions
            .retain(|(p, s, _)| !(p == &acp_cleanup_key.0 && s == &acp_cleanup_key.1));
        self.acp_live_blocks.remove(&acp_cleanup_key);
        self.acp_bg_updates.remove(&acp_cleanup_key);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let worktrees_dir = app.paths.worktrees_dir();
            let res: Result<(), String> = match engine {
                ChatEngine::OpenCode | ChatEngine::EntropySidecar | ChatEngine::Subscription(_) => async {
                    let backend = engine.acp_backend().unwrap_or(AcpBackend::OpenCode);
                    let proj = app
                        .project(&pid)
                        .ok_or_else(|| "that project no longer exists".to_string())?;
                    let eng = app
                        .engines
                        .get_for_session(&app, &proj, backend, Some(&chat_id))
                        .await
                        .map_err(|e| format!("{e:#}"))?;
                    eng.delete_session(&chat_id)
                        .await
                        .map_err(|e| format!("{e:#}"))?;
                    tokio::task::spawn_blocking(move || {
                        app.forget_chat(&pid, &chat_id).map_err(|e| format!("{e:#}"))
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("Chat cleanup task failed: {e}")))
                }
                .await,
                ChatEngine::Builtin => {
                    app.chats.stop_and_delete(&chat_id);
                    tokio::task::spawn_blocking(move || {
                        Chat::delete_in(&app.paths.data, &pid, &chat_id)
                            .and_then(|_| app.forget_chat(&pid, &chat_id))
                            .map_err(|e| format!("{e:#}"))
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("Chat delete task failed: {e}")))
                }
            };
            if res.is_ok()
                && let (Some(wt), Some(main_root)) = (wt_to_remove, main_root_for_wt)
            {
                let _ = git::remove_worktree(&main_root, &worktrees_dir, &wt.path, true).await;
            }
            let _ = tx.send(res);
        });
        let origin_gen = self.chat_gen;
        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(Err(err)) = res {
                    this.sessions_error = Some(format!("Couldn't delete chat: {err}"));
                    if this.chat_gen == origin_gen {
                        this.blocks.push(ChatBlock::StatusNote {
                            text: format!("Couldn't delete chat: {err}"),
                            is_error: true,
                        });
                    }
                }
                this.refresh_sessions(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn alloc_image_id(&mut self) -> usize {
        let id = self.next_image_id;
        self.next_image_id += 1;
        id
    }

    pub(super) fn attach_image_paths(
        &mut self,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        // Too-large or non-image files go into the draft by path when the agent can read them.
        let (paths, diverted_errors) = self.divert_unattachable_paths(paths, window, cx);
        if paths.is_empty() {
            if !diverted_errors.is_empty() {
                self.attach_notice = Some(diverted_errors.join(" · "));
            }
            cx.notify();
            return;
        }
        let remaining = MAX_IMAGES_PER_MESSAGE.saturating_sub(self.pending_images.len());
        if remaining == 0 {
            let mut errors = diverted_errors;
            errors.push(format!("Maximum {MAX_IMAGES_PER_MESSAGE} images per message."));
            self.attach_notice = Some(errors.join(" · "));
            cx.notify();
            return;
        }
        let paths_to_load: Vec<PathBuf> = paths.iter().take(remaining).cloned().collect();
        let hit_limit = paths.len() > remaining;
        let mine = self.chat_gen;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let mut loaded = Vec::new();
                let mut errors = Vec::new();
                for path in &paths_to_load {
                    match ImageAttachment::from_path(path) {
                        Ok(att) => loaded.push(att),
                        Err(e) => errors.push(format!("{e:#}")),
                    }
                }
                if hit_limit {
                    errors.push(format!("Maximum {MAX_IMAGES_PER_MESSAGE} images per message."));
                }
                (loaded, errors)
            })
            .await
            .unwrap_or_else(|e| (Vec::new(), vec![format!("Image load task failed: {e}")]));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok((loaded, mut errors)) = rx.await else {
                return;
            };
            errors.splice(0..0, diverted_errors);
            let _ = this.update_in(cx, |this, window, cx| {
                if this.chat_gen != mine {
                    return;
                }
                let mut added = 0usize;
                for att in loaded {
                    if this.pending_images.len() >= MAX_IMAGES_PER_MESSAGE {
                        errors.push(format!("Maximum {MAX_IMAGES_PER_MESSAGE} images per message."));
                        break;
                    }
                    let id = this.alloc_image_id();
                    if this.backend.app.omni.is_active()
                        && let Some(src) = att.source_path.as_deref()
                    {
                        this.backend.app.omni.push_image(PathBuf::from(src));
                    }
                    this.pending_images
                        .push(AttachedImage::from_attachment(id, att));
                    added += 1;
                }
                this.attach_notice = if errors.is_empty() {
                    None
                } else {
                    Some(errors.join(" · "))
                };
                if added > 0 {
                    this.last_attachment_at = Some(Instant::now());
                    this.focus_composer(window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn attach_clipboard_item(
        &mut self,
        item: &ClipboardItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut attached_any = false;
        let mut errors: Vec<String> = Vec::new();

        // 1. Direct clipboard image (e.g. macOS screenshot via ⌘⌃⇧4 or Copy Image).
        for entry in item.entries() {
            if let ClipboardEntry::Image(gpui_img) = entry {
                if self.pending_images.len() >= MAX_IMAGES_PER_MESSAGE {
                    errors.push(format!("Maximum {MAX_IMAGES_PER_MESSAGE} images per message."));
                    attached_any = true;
                    break;
                }
                let id = self.alloc_image_id();
                let name = format!("Screenshot {id}.{}", gpui_img.format.extension());
                match AttachedImage::from_gpui_image(id, gpui_img, name) {
                    Ok(attached) => {
                        if self.backend.app.omni.is_active()
                            && let Some(root) = self.project_root()
                            && let Ok((dest_abs, _)) =
                                attachments::copy_image_into_project(&attached.attachment, &root)
                        {
                            self.backend.app.omni.push_image(dest_abs);
                        }
                        self.pending_images.push(attached);
                        self.last_attachment_at = Some(Instant::now());
                        attached_any = true;
                    }
                    Err(e) => {
                        errors.push(format!("{e:#}"));
                        attached_any = true;
                    }
                }
            }
        }

        // 2. Copied image files from Finder (⌘C on PNG/JPEG/etc., then ⌘V in chat).
        if !attached_any {
            let image_paths: Vec<PathBuf> = item
                .entries()
                .iter()
                .filter_map(|e| match e {
                    ClipboardEntry::ExternalPaths(paths) => Some(paths.paths()),
                    _ => None,
                })
                .flatten()
                .filter(|p| attachments::is_supported_image_path(p))
                .cloned()
                .collect();
            if !image_paths.is_empty() {
                self.attach_image_paths(&image_paths, window, cx);
                return true;
            }
        }

        // 2a. A copied thread link (Copy thread link, or ⌘C in the command palette) becomes a
        // thread reference chip.
        if !attached_any
            && let Some(pasted) = item.text()
            && self.attach_pasted_thread_link(&pasted, cx)
        {
            self.focus_composer(window, cx);
            return true;
        }

        // 2b. Paste-time secret detection (API keys, tokens, 1Password `op://` refs) so plaintext
        // credentials are converted into masked composer chips instead of entering chat history.
        if !attached_any
            && let Some(pasted) = item.text()
            && let Some((default_name, value, kind_label, is_onepassword_ref)) =
                composer_ux::detect_pasted_secret(&pasted)
        {
            let name = composer_ux::unique_secret_name(&default_name, &self.pending_secrets);
            let id = self.alloc_image_id();
            self.pending_secrets.push(composer_ux::ComposerSecret {
                id,
                name: name.clone(),
                value,
                kind_label,
                is_onepassword_ref,
            });
            self.show_toast(
                format!(
                    "Masked {kind_label} as ${name} (turn-scoped env var, never saved to chat)."
                ),
                None,
                cx,
            );
            self.focus_composer(window, cx);
            cx.notify();
            return true;
        }

        // 3. Large plain-text paste guard (>= 32 KiB becomes a compact attachment chip).
        if !attached_any
            && let Some(pasted) = item.text()
            && pasted.len() >= composer_ux::LARGE_PASTE_THRESHOLD_BYTES
        {
            let id = self.alloc_image_id();
            let att = composer_ux::PastedTextAttachment::from_text(id, pasted);
            let msg = format!(
                "Attached large paste ({}, {} lines) as a file chip.",
                att.size_label(),
                att.line_count
            );
            self.pending_pasted_texts.push(att);
            self.show_toast(msg, None, cx);
            self.focus_composer(window, cx);
            cx.notify();
            return true;
        }

        if attached_any {
            self.attach_notice = if errors.is_empty() {
                None
            } else {
                Some(errors.join(" · "))
            };
            self.focus_composer(window, cx);
            cx.notify();
        }
        attached_any
    }

    pub(super) fn choose_images(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach images".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            if paths.is_empty() {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.attach_image_paths(&paths, window, cx);
            });
        })
        .detach();
    }

    pub(super) fn remove_pending_image(&mut self, id: usize, cx: &mut Context<Self>) {
        self.pending_images.retain(|img| img.id != id);
        if self.pending_images.len() < MAX_IMAGES_PER_MESSAGE {
            self.attach_notice = None;
        }
        cx.notify();
    }

    /// Collision-safely copies an attached image (dragged from outside or pasted from clipboard)
    /// into `<project>/assets/` off the UI thread so sandboxed agents & presentations can access it.
    /// When `insert_ref_if_sent` is true and the image is no longer in `pending_images` (e.g. opened
    /// from an earlier chat message in the lightbox), appends `@assets/...` into the composer.
    pub(super) fn copy_attached_image_to_project(
        &mut self,
        attached: AttachedImage,
        insert_ref_if_sent: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(proj) = self.active_project() else {
            self.attach_notice =
                Some("Select or create a project first to save images into the workspace.".into());
            cx.notify();
            return;
        };
        let origin_project = Some(proj.id.clone());
        let root = proj.main().to_path_buf();
        let img_id = attached.id;
        let att_clone = attached.attachment.clone();
        let win_handle = window.window_handle();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = attachments::copy_image_into_project(&att_clone, &root)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = win_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    if this.selected_project != origin_project {
                        return;
                    }
                    match res {
                        Ok((dest_abs, rel)) => {
                            let dest_str = dest_abs.display().to_string();
                            let mut updated_pending = false;
                            for item in &mut this.pending_images {
                                if item.id == img_id {
                                    Arc::make_mut(&mut item.attachment).source_path =
                                        Some(dest_str.clone());
                                    updated_pending = true;
                                }
                            }
                            if let Some(ActiveModal::ImageInspector(insp)) =
                                this.active_modal.as_mut()
                                && insp.id == img_id
                            {
                                Arc::make_mut(&mut insp.attachment).source_path =
                                    Some(dest_str.clone());
                            }
                            if insert_ref_if_sent && !updated_pending {
                                this.insert_composer_text_non_destructive(
                                    format!("@{rel} "),
                                    window,
                                    cx,
                                );
                            }
                            this.image_rel_cache.borrow_mut().clear();
                            this.refresh_workspace_files(cx);
                            this.show_toast(
                                if insert_ref_if_sent && !updated_pending {
                                    format!("Saved to {rel} and referenced in composer")
                                } else {
                                    format!("Saved to {rel} — agent can now use it")
                                },
                                None,
                                cx,
                            );
                        }
                        Err(e) => {
                            this.attach_notice = Some(format!("Could not copy image to project: {e}"));
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    pub(super) fn copy_all_pending_images_to_project(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.project_root() else {
            return;
        };
        let to_copy: Vec<AttachedImage> = self
            .pending_images
            .iter()
            .filter(|img| {
                img.attachment
                    .source_path
                    .as_deref()
                    .and_then(|sp| attachments::project_relative_image_path(sp, &root))
                    .is_none()
            })
            .cloned()
            .collect();
        for img in to_copy {
            self.copy_attached_image_to_project(img, false, window, cx);
        }
    }

    pub(super) fn send_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.prompt_link_send_held() {
            return;
        }
        let raw = self.composer.read(cx).value().to_string();
        let text = raw.trim().to_string();

        // Handle local slash commands even while busy (plan/check toggles, skills panel / creator, compact, fork).
        if let Some(local_cmd) = parse_local_slash_command(&text) {
            self.composer
                .update(cx, |state, cx| state.set_value("", window, cx));
            self.show_slash_menu = false;
            match local_cmd {
                LocalSlashCommand::Plan => self.toggle_plan_mode(cx),
                LocalSlashCommand::Desk => self.toggle_desk_mode(cx),
                LocalSlashCommand::Voice => self.toggle_voice_live(window, cx),
                LocalSlashCommand::Goal { arg } => self.handle_goal_command(&arg, window, cx),
                LocalSlashCommand::Tools { arg } => self.handle_tools_command(&arg, cx),
                LocalSlashCommand::Minimal { arg } => self.handle_minimal_command(&arg, cx),
                LocalSlashCommand::Context => self.handle_context_command(cx),
                LocalSlashCommand::Check(mode) => self.handle_check_command(mode, cx),
                LocalSlashCommand::Review { arg } => self.handle_review_command(&arg, window, cx),
                LocalSlashCommand::Doctor => self.handle_doctor_command(window, cx),
                LocalSlashCommand::Shell { arg } => self.handle_shell_command(&arg, cx),
                LocalSlashCommand::WebSearch { arg } => self.handle_web_search_command(&arg, cx),
                LocalSlashCommand::Tasks => self.handle_tasks_command(cx),
                LocalSlashCommand::PrWatch { arg } => self.handle_pr_watch_command(&arg, cx),
                LocalSlashCommand::Memory { arg } => self.handle_memory_command(&arg, window, cx),
                LocalSlashCommand::Learn { focus } => self.learn_memory_from_chat(focus, false, cx),
                LocalSlashCommand::Undo => self.undo_latest_checkpoint(cx),
                LocalSlashCommand::Redo => self.redo_checkpoint(cx),
                LocalSlashCommand::Trust { arg } => self.handle_trust_command(&arg, cx),
                LocalSlashCommand::Mcp { arg } => self.handle_mcp_command(&arg, cx),
                LocalSlashCommand::Import { arg } => self.handle_import_command(&arg, cx),
                LocalSlashCommand::Compact { focus } => {
                    self.compact_current_chat_with_focus(focus, window, cx);
                }
                LocalSlashCommand::Export { arg } => self.handle_export_command(&arg, cx),
                LocalSlashCommand::Handoff { goal } => self.handoff_current_chat(&goal, window, cx),
                LocalSlashCommand::EditMode { arg } => self.handle_edit_mode_command(&arg, cx),
                LocalSlashCommand::Agent { arg } => self.handle_agent_command(&arg, window, cx),
                LocalSlashCommand::Fork => self.fork_at(usize::MAX, window, cx),
                LocalSlashCommand::Secret { arg } => {
                    match composer_ux::parse_secret_slash_arg(&arg) {
                        Ok(composer_ux::ParsedSecretSlash::Clear) => {
                            let n = self.pending_secrets.len();
                            self.pending_secrets.clear();
                            self.show_toast(
                                if n == 0 {
                                    "No attached secrets to clear.".into()
                                } else {
                                    format!(
                                        "Cleared {n} attached secret{}.",
                                        if n == 1 { "" } else { "s" }
                                    )
                                },
                                None,
                                cx,
                            );
                        }
                        Ok(composer_ux::ParsedSecretSlash::Attach {
                            name,
                            value,
                            kind_label,
                            is_onepassword_ref,
                        }) => {
                            let existing_idx =
                                self.pending_secrets.iter().position(|s| s.name == name);
                            let id = self.alloc_image_id();
                            let entry = composer_ux::ComposerSecret {
                                id,
                                name: name.clone(),
                                value,
                                kind_label,
                                is_onepassword_ref,
                            };
                            if let Some(idx) = existing_idx {
                                self.pending_secrets[idx] = entry;
                                self.show_toast(
                                    format!("Updated masked secret ${name}."),
                                    None,
                                    cx,
                                );
                            } else {
                                self.pending_secrets.push(entry);
                                self.show_toast(
                                    format!(
                                        "Attached masked {kind_label} as ${name} (never saved to chat)."
                                    ),
                                    None,
                                    cx,
                                );
                            }
                        }
                        Err(msg) => {
                            self.show_toast(msg, None, cx);
                        }
                    }
                    self.focus_composer(window, cx);
                    cx.notify();
                }
                LocalSlashCommand::SideChat { question } => {
                    self.open_side_chat(None, (!question.is_empty()).then_some(question), window, cx);
                }
                LocalSlashCommand::Clear => self.handle_clear_session_divider(cx),
                LocalSlashCommand::NewSkill { name_hint, goal_hint } => {
                    self.open_skill_editor(None, &name_hint, &goal_hint, window, cx);
                }
                LocalSlashCommand::Skills { open_always } => {
                    self.refresh_skills();
                    self.show_skills_panel = !self.show_skills_panel || open_always;
                    self.show_memory_panel = false;
                    self.skill_editor = None;
                    cx.notify();
                }
            }
            return;
        }

        if self.compacting {
            return;
        }
        let is_steer = self.busy
            && self.engine == ChatEngine::Builtin
            && self.active_session.is_some()
            && !self.creating_session
            && !self.sending_pre_turn;
        if self.busy && !is_steer {
            // Queue the follow-up whenever mid-turn steering isn't active (Cloud/ACP engines,
            // or while a new turn/session is still starting up).
            self.queue_followup_current(window, cx);
            return;
        }

        // Resolve slash-activated or pill-activated skill. Ignore absolute filesystem paths
        // (e.g. `/Users/me/file.txt` or `/etc/hosts`) whose first token contains another `/`.
        let slash_cmd_candidate = text.strip_prefix('/').and_then(|after_slash| {
            let (cmd_raw, rest) = match after_slash.split_once(char::is_whitespace) {
                Some((c, r)) => (c.trim(), r.trim()),
                None => (after_slash.trim(), ""),
            };
            (!cmd_raw.is_empty() && !cmd_raw.contains('/')).then_some((cmd_raw, rest))
        });
        let (display_text, prompt_text) = if let Some((cmd_raw, rest)) = slash_cmd_candidate {
            let slug = skills::slugify(cmd_raw);
            let matched = self
                .skills
                .iter()
                .find(|s| s.name == slug)
                .cloned()
                .or_else(|| {
                    let prefix_matches: Vec<&Skill> = self
                        .skills
                        .iter()
                        .filter(|s| s.name.starts_with(&slug))
                        .collect();
                    (prefix_matches.len() == 1).then(|| prefix_matches[0].clone())
                });
            let Some(skill) = matched else {
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!(
                        "Unknown command `/{cmd_raw}`. Try `/plan`, `/desk`, `/goal`, `/tools`, `/minimal`, `/edit-mode`, `/handoff`, `/agent`, `/context`, `/check`, `/shell`, `/web-search`, `/tasks`, `/watch-pr`, `/memory`, `/learn`, `/undo`, `/redo`, `/trust`, `/mcp`, `/import`, `/compact`, `/fork`, `/skills`, or `/new-skill`."
                    ),
                    is_error: false,
                });
                self.scroll_if_following();
                cx.notify();
                return;
            };
            let display = if rest.is_empty() {
                format!("/{}", skill.name)
            } else {
                format!("/{} {rest}", skill.name)
            };
            let prompt = skills::format_skill_prompt(&skill, rest);
            (display, prompt)
        } else if let Some(skill) = self.active_skill.clone() {
            let display = if text.is_empty() {
                format!("/{}", skill.name)
            } else {
                format!("/{} {text}", skill.name)
            };
            let prompt = skills::format_skill_prompt(&skill, &text);
            (display, prompt)
        } else {
            if text.is_empty()
                && self.pending_images.is_empty()
                && self.pending_pasted_texts.is_empty()
                && self.pending_quotes.is_empty()
            {
                return;
            }
            (text.clone(), text)
        };

        let Some(_pid) = self.selected_project.clone() else {
            return;
        };
        let model_id = if let Some(provider) = self.engine.subscription() {
            self.resolved_cloud_model(provider)
                .map(|r| r.raw_model_id)
                .or_else(|| self.provider_selected_model.get(&provider).cloned())
                .unwrap_or_default()
        } else {
            let Some(mid) = self.selected_model.clone() else {
                self.show_model_popover = true;
                self.show_toast("Select or load a local model first.".into(), None, cx);
                cx.notify();
                return;
            };
            mid
        };

        let (display_text, prompt_text) = side_chat::prepend_assistant_quotes(
            &display_text,
            &prompt_text,
            &self.pending_quotes,
        );
        let (display_text, prompt_text) = composer_ux::append_pasted_attachments(
            &display_text,
            &prompt_text,
            &self.pending_pasted_texts,
        );
        let (display_text, prompt_text) = composer_ux::append_secret_markers(
            &display_text,
            &prompt_text,
            &self.pending_secrets,
        );
        let prompt_text = self.augment_prompt_with_referenced_prs(&raw, &prompt_text);
        if !self.pending_secrets.is_empty() && self.engine != ChatEngine::Builtin {
            self.show_toast(
                "Composer secrets are only injected into built-in local Entropy turns. Remove them or switch to Built-in."
                    .into(),
                None,
                cx,
            );
            return;
        }
        if is_steer && !self.pending_secrets.is_empty() {
            self.show_toast(
                "Turn-scoped secrets take effect on a fresh turn — press ⌥↵ to queue for the next turn."
                    .into(),
                None,
                cx,
            );
            return;
        }
        if display_text.trim().is_empty() && self.pending_images.is_empty() {
            return;
        }

        if is_steer {
            // T3 Code-style "type to redirect": if the agent is paused waiting for a tool
            // approval, sending a message automatically declines that request and redirects it.
            let _ = self.respond_pending_permission(false, cx);
            self.active_skill = None;
            self.show_slash_menu = false;
            self.attach_notice = None;
            let images = std::mem::take(&mut self.pending_images);
            let referenced_threads = std::mem::take(&mut self.pending_referenced_threads);
            let pasted_texts = std::mem::take(&mut self.pending_pasted_texts);
            let quotes = std::mem::take(&mut self.pending_quotes);
            self.composer
                .update(cx, |state, cx| state.set_value("", window, cx));
            self.dispatch_steer(
                raw,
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
            raw,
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

    /// Retries the most recent user turn in the active transcript without touching the user's
    /// current composer draft text, pending attachments, referenced threads, or active skill.
    pub(super) fn retry_last_turn(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.compacting {
            return;
        }
        let Some((text, images)) = self.blocks.iter().rev().find_map(|b| match b {
            ChatBlock::User { text, images, .. }
                if !text.trim().is_empty() || !images.is_empty() =>
            {
                Some((text.clone(), images.clone()))
            }
            _ => None,
        }) else {
            return;
        };
        let model_id = if let Some(provider) = self.engine.subscription() {
            self.resolved_cloud_model(provider)
                .map(|r| r.raw_model_id)
                .or_else(|| self.provider_selected_model.get(&provider).cloned())
                .unwrap_or_default()
        } else {
            let Some(mid) = self.selected_model.clone() else {
                self.show_model_popover = true;
                self.show_toast("Select or load a local model first.".into(), None, cx);
                cx.notify();
                return;
            };
            mid
        };
        self.send_or_prompt_room(
            text.clone(),
            text.clone(),
            text,
            images,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            model_id,
            false,
            window,
            cx,
        );
    }

    /// Checks whether a local model needs memory room before dispatching a turn; returns `true`
    /// if the send was dispatched immediately or `false` if it paused on `pending_send` / error.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_or_prompt_room(
        &mut self,
        raw_text: String,
        display_text: String,
        prompt_text: String,
        images: Vec<AttachedImage>,
        referenced_threads: Vec<ReferencedThread>,
        pasted_texts: Vec<composer_ux::PastedTextAttachment>,
        quotes: Vec<side_chat::AssistantQuote>,
        active_skill: Option<Skill>,
        model_id: String,
        from_composer: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        // Check if a local model needs room before clearing composer / sending. Models on paired
        // machines are loaded (or refused) there.
        if !self.engine.is_subscription()
            && !superviser_backend::peers::is_remote_model_id(&model_id)
        {
            let loaded = self.backend.app.models();
            let is_running = loaded
                .iter()
                .any(|m| m.id == model_id && matches!(m.state, LoadState::Running { .. }));
            let is_loading = loaded
                .iter()
                .any(|m| m.id == model_id && matches!(m.state, LoadState::Loading { .. }));

            if !is_running && !is_loading {
                match self.backend.app.room_for(&model_id) {
                    Ok(room) if !room.fits => {
                        let model_name = self.model_name(&model_id);
                        let unload_names: Vec<String> = room
                            .unload
                            .iter()
                            .map(|id| {
                                loaded
                                    .iter()
                                    .find(|m| &m.id == id)
                                    .map(|m| m.name.clone())
                                    .unwrap_or_else(|| id.clone())
                            })
                            .collect();
                        if let Some(prev) = self.pending_send.take() {
                            self.restore_pending_send_if_queued(prev);
                        }
                        let secrets = if from_composer {
                            self.pending_secrets.clone()
                        } else {
                            self.queued_dispatch_secrets.take().unwrap_or_default()
                        };
                        self.pending_send = Some(PendingSend {
                            raw_text,
                            display_text,
                            prompt_text,
                            images,
                            referenced_threads,
                            pasted_texts,
                            quotes,
                            secrets,
                            active_skill,
                            model_id,
                            model_name,
                            unload_ids: room.unload,
                            unload_names,
                            from_composer,
                        });
                        cx.notify();
                        return false;
                    }
                    Err(e) => {
                        self.blocks.push(ChatBlock::StatusNote {
                            text: format!("{e:#}"),
                            is_error: true,
                        });
                        cx.notify();
                        return false;
                    }
                    Ok(_) => {}
                }
            }
        }

        let (images, referenced_threads, pasted_texts, quotes, secrets) = if from_composer {
            self.active_skill = None;
            self.show_slash_menu = false;
            self.attach_notice = None;
            self.composer
                .update(cx, |state, cx| state.set_value("", window, cx));
            (
                std::mem::take(&mut self.pending_images),
                std::mem::take(&mut self.pending_referenced_threads),
                std::mem::take(&mut self.pending_pasted_texts),
                std::mem::take(&mut self.pending_quotes),
                std::mem::take(&mut self.pending_secrets),
            )
        } else {
            (
                images,
                referenced_threads,
                pasted_texts,
                quotes,
                self.queued_dispatch_secrets.take().unwrap_or_default(),
            )
        };
        self.active_dispatch_secrets = secrets;
        self.dispatch_send(
            raw_text,
            display_text,
            prompt_text,
            images,
            referenced_threads,
            pasted_texts,
            quotes,
            model_id,
            Vec::new(),
            window,
            cx,
        );
        true
    }

    pub(super) fn restore_pending_send_if_queued(&mut self, pending: PendingSend) {
        if !pending.from_composer {
            self.queued_followups.insert(
                0,
                QueuedFollowup {
                    raw_text: pending.raw_text,
                    display_text: pending.display_text,
                    prompt_text: pending.prompt_text,
                    images: pending.images,
                    referenced_threads: pending.referenced_threads,
                    pasted_texts: pending.pasted_texts,
                    quotes: pending.quotes,
                    secrets: pending.secrets,
                    active_skill: pending.active_skill,
                    model_id: pending.model_id,
                },
            );
            self.queue_paused = true;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_send(
        &mut self,
        raw_text: String,
        display_text: String,
        prompt_text: String,
        images: Vec<AttachedImage>,
        referenced_threads: Vec<ReferencedThread>,
        pasted_texts: Vec<composer_ux::PastedTextAttachment>,
        quotes: Vec<side_chat::AssistantQuote>,
        model_id: String,
        unload_first: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pid) = self.selected_project.clone() else {
            return;
        };
        self.mark_sidebar_user_action();
        if let Some(prev) = self.pending_send.take() {
            self.restore_pending_send_if_queued(prev);
        }
        self.pending_harness_switch = None;
        self.mid_thread_model_warning = None;
        self.loading_chat_gen = None;
        self.loading_chat_events.clear();
        self.send_gen += 1;
        let my_send = self.send_gen;
        self.last_dispatch_gen = my_send;
        let send_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.active_send_cancel = Some(send_cancelled.clone());
        self.active_send_loading_model = (!self.engine.is_subscription()
            && !self.backend.app.loading_or_loaded(&model_id))
        .then(|| model_id.clone());
        let my_chat = self.chat_gen;
        let start_session = self.active_session.clone();
        let start_session_for_cb = start_session.clone();
        let handoff_prefix = self.pending_handoff.take();
        if let Some(ref sid) = start_session {
            // Sending a message to an archived or snoozed thread automatically restores it back to Active.
            let unarchived = self.archived.remove(&(pid.clone(), sid.clone()));
            let unsnoozed = self.snoozed.remove(&(pid.clone(), sid.clone())).is_some();
            if unarchived || unsnoozed {
                let pid_bg = pid.clone();
                let sid_bg = sid.clone();
                self.persist_chat_meta_async(
                    "restored chat state",
                    move |app| {
                        if unarchived {
                            app.set_chat_archived(&pid_bg, &sid_bg, false)?;
                        }
                        if unsnoozed {
                            app.set_chat_snoozed(&pid_bg, &sid_bg, None)?;
                        }
                        Ok(())
                    },
                    cx,
                );
            }
            for r in &referenced_threads {
                self.backend.app.threads.grant_read(
                    &pid,
                    sid,
                    &r.project_id,
                    &r.session_id,
                );
            }
        }
        let prompt_with_refs = format_referenced_threads_prompt(&referenced_threads, &prompt_text);
        let effective_prompt = match &handoff_prefix {
            Some(prefix) => format!("{prefix}{prompt_with_refs}"),
            None => prompt_with_refs,
        };

        // Optimistic user bubble keyed by a unique synthetic id so rollback never relies on a stale Vec index.
        let optimistic_key = format!("__optimistic_send_{my_send}");
        self.blocks.push(ChatBlock::User {
            key: Some(optimistic_key.clone()),
            text: display_text.clone(),
            images: images.clone(),
            msg_index: None,
            steered: false,
        });
        let raw_images: Vec<ImageAttachment> =
            images.iter().map(|i| (*i.attachment).clone()).collect();
        let started_at = Instant::now();
        self.busy = true;
        self.sending_pre_turn = true;
        self.working_since = Some(started_at);
        self.working_phase = WorkingPhase::StartingAgent;
        if let Some(sid) = &start_session {
            self.done_sessions.remove(sid);
            self.clear_session_approvals(sid);
            self.working_since_by_session.insert(sid.clone(), started_at);
            self.working_phase_by_session
                .insert(sid.clone(), WorkingPhase::StartingAgent);
        }
        if start_session.is_none() {
            self.creating_session = true;
        }
        self.focus_composer(window, cx);
        self.jump_to_bottom();
        cx.notify();

        let app = self.backend.app.clone();
        let engine = self.engine;
        let pid_task = pid.clone();
        let mut turn_options = self.current_turn_options();
        turn_options.turn_secrets = std::mem::take(&mut self.active_dispatch_secrets)
            .iter()
            .map(composer_ux::ComposerSecret::to_turn_secret)
            .collect();
        // Capture draft-level overrides before spawning so `⌘↵` background starts (which switch
        // away and clear `self.draft_*_override`) still transfer them to `target_session`.
        let draft_shell_ov = start_session
            .is_none()
            .then(|| self.draft_persistent_shell_override.take())
            .flatten();
        let draft_minimal_ov = start_session
            .is_none()
            .then(|| self.draft_minimal_context_override.take())
            .flatten();
        let draft_toolset_ov = start_session
            .is_none()
            .then(|| self.draft_toolset_override.take())
            .flatten();
        let draft_edit_mode_ov = start_session
            .is_none()
            .then(|| self.draft_edit_mode_override.take())
            .flatten();
        let draft_web_search_ov = start_session
            .is_none()
            .then(|| self.draft_web_search_override.take())
            .flatten();
        let draft_web_search_provider_ov = start_session
            .is_none()
            .then(|| self.draft_web_search_provider_override.take())
            .flatten();
        let acp_reasoning_opt = engine
            .subscription()
            .and_then(|provider| self.resolved_cloud_model(provider))
            .and_then(|r| r.acp_reasoning_option);
        let worktree_mode = self.draft_worktree_mode;
        let draft_auto_wt = start_session.is_none() && self.draft_will_auto_create_worktree(&pid);
        let use_worktree = start_session.is_none()
            && match worktree_mode {
                WorktreeMode::NewWorktree => true,
                WorktreeMode::Main => false,
                WorktreeMode::Auto => draft_auto_wt,
            };
        let auto_wt_eligible = start_session.is_none()
            && worktree_mode == WorktreeMode::Auto
            && !turn_options.plan_mode;
        let wt_prompt_hint = display_text.clone();
        let send_cancelled_task = send_cancelled.clone();
        let referenced_threads_task = referenced_threads.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let is_cancelled = || send_cancelled_task.load(std::sync::atomic::Ordering::Acquire);
            let res: Result<String, String> = async {
                if is_cancelled() {
                    return Err("Stopped.".into());
                }
                let effective_prompt = if superviser_backend::agent::has_special_at_mentions(&effective_prompt) {
                    let app_exp = app.clone();
                    let pid_exp = pid_task.clone();
                    let sid_exp = start_session.clone();
                    let raw_exp = effective_prompt;
                    tokio::task::spawn_blocking(move || {
                        superviser_backend::agent::expand_special_at_mentions(
                            &app_exp,
                            &pid_exp,
                            sid_exp.as_deref(),
                            &raw_exp,
                        )
                    })
                    .await
                    .unwrap_or_default()
                } else {
                    effective_prompt
                };
                // 1. For local engines, wait if already loading or load (unloading LRU models if confirmed).
                if !engine.is_subscription() {
                    let mut waited = false;
                    while app
                        .models()
                        .iter()
                        .any(|m| m.id == model_id && matches!(m.state, LoadState::Loading { .. }))
                    {
                        if is_cancelled() {
                            return Err("Stopped.".into());
                        }
                        waited = true;
                        tokio::time::sleep(Duration::from_millis(300)).await;
                    }
                    if is_cancelled() {
                        return Err("Stopped.".into());
                    }
                    let is_loaded = app.loaded(&model_id).is_some();
                    if waited && !is_loaded {
                        let err = app
                            .models()
                            .into_iter()
                            .find_map(|m| match m.state {
                                LoadState::Failed { error } if m.id == model_id => Some(error),
                                _ => None,
                            })
                            .unwrap_or_else(|| "the model failed to load".into());
                        return Err(format!("Not sent: {err}"));
                    }
                    if !is_loaded {
                        for old in unload_first {
                            if is_cancelled() {
                                return Err("Stopped.".into());
                            }
                            app.unload_model(Some(&old)).await;
                        }
                        if is_cancelled() {
                            return Err("Stopped.".into());
                        }
                        app.load_model(&model_id)
                            .await
                            .map_err(|e| format!("{e:#}"))?;
                    }
                }

                if is_cancelled() {
                    return Err("Stopped.".into());
                }

                // 2. Unarchive & unsnooze if sending to an archived or snoozed chat.
                if let Some(sid) = &start_session {
                    let app_bg = app.clone();
                    let pid_bg = pid_task.clone();
                    let sid_bg = sid.clone();
                    if let Err(e) = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                        app_bg.set_chat_archived(&pid_bg, &sid_bg, false)?;
                        app_bg.set_chat_snoozed(&pid_bg, &sid_bg, None)?;
                        Ok(())
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))
                    .and_then(|r| r)
                    {
                        tracing::warn!("failed to clear archived/snoozed state on send: {e:#}");
                    }
                }

                // 3. Dispatch to OpenCode ACP, Subscription ACP, or Built-in agent.
                let should_use_wt = use_worktree
                    || (auto_wt_eligible && app.is_main_checkout_occupied(&pid_task));
                let target_session = match engine {
                    ChatEngine::Subscription(provider) => {
                        let proj = app
                            .project(&pid_task)
                            .ok_or_else(|| "that project no longer exists".to_string())?;
                        let mut created_wt: Option<ChatWorktree> = None;
                        if should_use_wt {
                            let git_st = git::status(proj.main()).await;
                            if git_st.is_repo {
                                let created = git::create_worktree(
                                    proj.main(),
                                    &app.paths.worktrees_dir(),
                                    &proj.name,
                                    &wt_prompt_hint,
                                    None,
                                )
                                .await
                                .map_err(|e| format!("Could not create Git worktree: {e:#}"))?;
                                created_wt = Some(ChatWorktree {
                                    path: created.path,
                                    branch: created.branch,
                                    base_branch: created.base_branch,
                                });
                            }
                        }
                        let cleanup_wt = |wt: Option<ChatWorktree>,
                                          main_root: PathBuf,
                                          wt_dir: PathBuf| async move {
                            if let Some(wt) = wt {
                                let _ = git::remove_worktree(&main_root, &wt_dir, &wt.path, true).await;
                            }
                        };
                        let eng = match app
                            .engines
                            .get_for(
                                &app,
                                &proj,
                                AcpBackend::from_subscription_provider(provider),
                            )
                            .await
                        {
                            Ok(e) => e,
                            Err(e) => {
                                cleanup_wt(created_wt, proj.main().to_path_buf(), app.paths.worktrees_dir()).await;
                                return Err(format!("{e:#}"));
                            }
                        };
                        if is_cancelled() {
                            cleanup_wt(created_wt, proj.main().to_path_buf(), app.paths.worktrees_dir()).await;
                            return Err("Stopped.".into());
                        }
                        let sid = match start_session {
                            Some(s) => s,
                            None => match eng
                                .new_session_in(created_wt.as_ref().map(|w| w.path.as_path()))
                                .await
                            {
                                Ok(s) => s,
                                Err(e) => {
                                    cleanup_wt(created_wt, proj.main().to_path_buf(), app.paths.worktrees_dir()).await;
                                    return Err(format!("{e:#}"));
                                }
                            },
                        };
                        if let Some(ref wt) = created_wt {
                            let _ = app.set_chat_worktree(&pid_task, &sid, Some(wt.clone()));
                        }
                        if is_cancelled() {
                            let _ = app.set_chat_worktree(&pid_task, &sid, None);
                            cleanup_wt(created_wt, proj.main().to_path_buf(), app.paths.worktrees_dir()).await;
                            return Err("Stopped.".into());
                        }
                        let include_paths = app.settings.lock_or_recover().include_image_paths;
                        let path_note = attachments::format_image_paths_note_with_policy(
                            &raw_images,
                            Some(&proj),
                            include_paths,
                        );
                        if let Err(e) = eng.prompt_with_reasoning(
                            app.bus.clone(),
                            &sid,
                            &effective_prompt,
                            &raw_images,
                            path_note,
                            &model_id,
                            acp_reasoning_opt.clone(),
                        ) {
                            if created_wt.is_some() {
                                let _ = app.set_chat_worktree(&pid_task, &sid, None);
                                cleanup_wt(created_wt, proj.main().to_path_buf(), app.paths.worktrees_dir()).await;
                            }
                            return Err(format!("{e:#}"));
                        }
                        sid
                    }
                    ChatEngine::OpenCode | ChatEngine::EntropySidecar => {
                        let acp_be = engine.acp_backend().unwrap_or(AcpBackend::OpenCode);
                        let (installed_model, _) = app
                            .loaded(&model_id)
                            .ok_or_else(|| "Load the chat's model first.".to_string())?;
                        app.touch(&installed_model.id);
                        app.sync_upstreams().await;
                        if is_cancelled() {
                            return Err("Stopped.".into());
                        }
                        let proj = app
                            .project(&pid_task)
                            .ok_or_else(|| "that project no longer exists".to_string())?;
                        let mut created_wt: Option<ChatWorktree> = None;
                        if should_use_wt && proj.isolation == Isolation::MacosSandbox {
                            let git_st = git::status(proj.main()).await;
                            if git_st.is_repo {
                                let created = git::create_worktree(
                                    proj.main(),
                                    &app.paths.worktrees_dir(),
                                    &proj.name,
                                    &wt_prompt_hint,
                                    None,
                                )
                                .await
                                .map_err(|e| format!("Could not create Git worktree: {e:#}"))?;
                                created_wt = Some(ChatWorktree {
                                    path: created.path,
                                    branch: created.branch,
                                    base_branch: created.base_branch,
                                });
                            }
                        }
                        let wt_root = created_wt
                            .as_ref()
                            .map(|w| w.path.clone())
                            .or_else(|| {
                                start_session
                                    .as_deref()
                                    .and_then(|sid| app.chat_worktree(&pid_task, sid))
                                    .map(|w| w.path)
                            })
                            .filter(|p| p.is_dir());
                        let eng = match app
                            .engines
                            .get_for_root(&app, &proj, acp_be, wt_root.as_deref())
                            .await
                        {
                            Ok(e) => e,
                            Err(e) => {
                                if let Some(wt) = created_wt {
                                    let _ = git::remove_worktree(
                                        proj.main(),
                                        &app.paths.worktrees_dir(),
                                        &wt.path,
                                        true,
                                    )
                                    .await;
                                }
                                return Err(format!("{e:#}"));
                            }
                        };
                        if is_cancelled() {
                            if let Some(wt) = created_wt {
                                let _ = git::remove_worktree(
                                    proj.main(),
                                    &app.paths.worktrees_dir(),
                                    &wt.path,
                                    true,
                                )
                                .await;
                            }
                            return Err("Stopped.".into());
                        }
                        let sid = match start_session {
                            Some(s) => s,
                            None => match eng
                                .new_session_in(created_wt.as_ref().map(|w| w.path.as_path()))
                                .await
                            {
                                Ok(s) => s,
                                Err(e) => {
                                    if let Some(wt) = created_wt {
                                        let _ = git::remove_worktree(
                                            proj.main(),
                                            &app.paths.worktrees_dir(),
                                            &wt.path,
                                            true,
                                        )
                                        .await;
                                    }
                                    return Err(format!("{e:#}"));
                                }
                            },
                        };
                        if let Some(ref wt) = created_wt {
                            let _ = app.set_chat_worktree(&pid_task, &sid, Some(wt.clone()));
                        }
                        if is_cancelled() {
                            if let Some(wt) = created_wt {
                                let _ = app.set_chat_worktree(&pid_task, &sid, None);
                                let _ = git::remove_worktree(
                                    proj.main(),
                                    &app.paths.worktrees_dir(),
                                    &wt.path,
                                    true,
                                )
                                .await;
                            }
                            return Err("Stopped.".into());
                        }
                        let include_paths = app.settings.lock_or_recover().include_image_paths;
                        let path_note = attachments::format_image_paths_note_with_policy(
                            &raw_images,
                            Some(&proj),
                            include_paths,
                        );
                        if let Err(e) = eng.prompt(
                            app.bus.clone(),
                            &sid,
                            &effective_prompt,
                            &raw_images,
                            path_note,
                            &installed_model.alias,
                        ) {
                            if let Some(wt) = created_wt {
                                let _ = app.set_chat_worktree(&pid_task, &sid, None);
                                let _ = git::remove_worktree(
                                    proj.main(),
                                    &app.paths.worktrees_dir(),
                                    &wt.path,
                                    true,
                                )
                                .await;
                            }
                            return Err(format!("{e:#}"));
                        }
                        sid
                    }
                    ChatEngine::Builtin => {
                        if is_cancelled() {
                            return Err("Stopped.".into());
                        }
                        let mut created_wt_cleanup: Option<(PathBuf, PathBuf)> = None;
                        if should_use_wt {
                            let proj = app
                                .project(&pid_task)
                                .ok_or_else(|| "that project no longer exists".to_string())?;
                            if proj.isolation == Isolation::MacosSandbox {
                                let git_st = git::status(proj.main()).await;
                                if git_st.is_repo {
                                    let created = git::create_worktree(
                                        proj.main(),
                                        &app.paths.worktrees_dir(),
                                        &proj.name,
                                        &wt_prompt_hint,
                                        None,
                                    )
                                    .await
                                    .map_err(|e| format!("Could not create Git worktree: {e:#}"))?;
                                    created_wt_cleanup =
                                        Some((proj.main().to_path_buf(), created.path.clone()));
                                    turn_options.worktree = Some(ChatWorktree {
                                        path: created.path,
                                        branch: created.branch,
                                        base_branch: created.base_branch,
                                    });
                                }
                            }
                        }
                        if is_cancelled() {
                            if let Some((main_root, wt_path)) = created_wt_cleanup {
                                let _ = git::remove_worktree(
                                    &main_root,
                                    &app.paths.worktrees_dir(),
                                    &wt_path,
                                    true,
                                )
                                .await;
                            }
                            return Err("Stopped.".into());
                        }
                        match superviser_backend::agent::send_with_options(
                            app.clone(),
                            &pid_task,
                            start_session.as_deref(),
                            &effective_prompt,
                            &raw_images,
                            &model_id,
                            turn_options,
                        ) {
                            Ok(id) => id,
                            Err(e) => {
                                if let Some((main_root, wt_path)) = created_wt_cleanup {
                                    let _ = git::remove_worktree(
                                        &main_root,
                                        &app.paths.worktrees_dir(),
                                        &wt_path,
                                        true,
                                    )
                                    .await;
                                }
                                return Err(format!("{e:#}"));
                            }
                        }
                    }
                };
                if !model_id.is_empty() {
                    let _ = app.set_chat_model(&pid_task, &target_session, Some(model_id));
                }
                for r in &referenced_threads_task {
                    app.threads.grant_read(
                        &pid_task,
                        &target_session,
                        &r.project_id,
                        &r.session_id,
                    );
                }
                Ok(target_session)
            }
            .await;
            let _ = tx.send(res);
        });

        cx.spawn_in(window, async move |this, cx| {
            let result = match rx.await {
                Ok(result) => result,
                Err(_) => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        if this.chat_gen == my_chat && this.last_dispatch_gen == my_send {
                            this.active_send_cancel = None;
                            this.active_send_loading_model = None;
                            this.creating_session = false;
                            this.sending_pre_turn = false;
                            let drained = std::mem::take(&mut this.buffered_events);
                            if let Some(sid) = this
                                .active_session
                                .as_ref()
                                .or(start_session_for_cb.as_ref())
                            {
                                this.working_since_by_session.remove(sid);
                                this.working_phase_by_session.remove(sid);
                            }
                            this.busy = false;
                            this.working_since = None;
                            for ev in drained {
                                this.handle_app_event(ev, window, cx);
                            }
                            cx.notify();
                        } else if let Some(sid) = &start_session_for_cb {
                            this.working_since_by_session.remove(sid);
                            this.working_phase_by_session.remove(sid);
                            cx.notify();
                        }
                    });
                    return;
                }
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let cancelled = send_cancelled.load(std::sync::atomic::Ordering::Acquire);
                if this.chat_gen != my_chat {
                    if this.last_dispatch_gen == my_send {
                        this.creating_session = false;
                        this.sending_pre_turn = false;
                        let drained = std::mem::take(&mut this.buffered_events);
                        for ev in drained {
                            this.handle_app_event(ev, window, cx);
                        }
                    }
                    match result {
                        Ok(target_session) => {
                            if cancelled {
                                this.cancel_remote(engine, &pid, &target_session);
                                this.working_since_by_session.remove(&target_session);
                                this.working_phase_by_session.remove(&target_session);
                            } else {
                                this.archived.remove(&(pid.clone(), target_session.clone()));
                                if let Some(ov) = draft_shell_ov {
                                    this.persistent_shell_overrides
                                        .insert(target_session.clone(), ov);
                                }
                                if let Some(ov) = draft_minimal_ov {
                                    this.minimal_context_overrides
                                        .insert(target_session.clone(), ov);
                                }
                                if let Some(ov) = draft_toolset_ov {
                                    this.toolset_overrides
                                        .insert(target_session.clone(), ov);
                                }
                                if let Some(ov) = draft_edit_mode_ov {
                                    this.edit_mode_overrides
                                        .insert(target_session.clone(), ov);
                                }
                                if let Some(ov) = draft_web_search_ov {
                                    this.web_search_overrides
                                        .insert(target_session.clone(), ov);
                                }
                                if let Some(prov) = draft_web_search_provider_ov {
                                    this.web_search_provider_overrides
                                        .insert(target_session.clone(), prov);
                                }
                                if this.is_backend_session_busy(engine, &target_session) {
                                    this.working_since_by_session
                                        .entry(target_session.clone())
                                        .or_insert(started_at);
                                    this.working_phase_by_session
                                        .entry(target_session)
                                        .or_insert(WorkingPhase::ReadingPrompt);
                                } else {
                                    this.working_since_by_session.remove(&target_session);
                                    this.working_phase_by_session.remove(&target_session);
                                }
                                this.refresh_sessions(cx);
                            }
                            cx.notify();
                        }
                        Err(err) => {
                            if let Some(sid) = &start_session_for_cb {
                                this.working_since_by_session.remove(sid);
                                this.working_phase_by_session.remove(sid);
                            }
                            this.show_toast(
                                format!("Background send failed: {err}"),
                                None,
                                cx,
                            );
                            cx.notify();
                        }
                    }
                    return;
                }
                let superseded = this.last_dispatch_gen != my_send;
                if !superseded {
                    this.active_send_cancel = None;
                    this.active_send_loading_model = None;
                    this.creating_session = false;
                    this.sending_pre_turn = false;
                }
                match result {
                    Ok(target_session) => {
                        if let Some(provider) = this.engine.subscription() {
                            this.provider_auth_needed.insert(provider, false);
                        }
                        if cancelled {
                            if !superseded
                                || this.active_session.as_deref() != Some(target_session.as_str())
                            {
                                this.cancel_remote(engine, &pid, &target_session);
                            }
                            if !superseded {
                                this.working_since_by_session.remove(&target_session);
                                this.working_phase_by_session.remove(&target_session);
                                this.busy = false;
                                this.working_since = None;
                                let drained = std::mem::take(&mut this.buffered_events);
                                for ev in drained {
                                    this.handle_app_event(ev, window, cx);
                                }
                                cx.notify();
                            }
                            return;
                        }
                        if superseded {
                            return;
                        }
                        this.archived.remove(&(pid.clone(), target_session.clone()));
                        let run_worktree_setup =
                            (use_worktree || auto_wt_eligible) && this.active_session.is_none();
                        if let Some(ov) = draft_shell_ov.or_else(|| this.draft_persistent_shell_override.take()) {
                            this.persistent_shell_overrides
                                .insert(target_session.clone(), ov);
                        }
                        if let Some(ov) = draft_minimal_ov.or_else(|| this.draft_minimal_context_override.take()) {
                            this.minimal_context_overrides
                                .insert(target_session.clone(), ov);
                        }
                        if let Some(ov) = draft_toolset_ov.or_else(|| this.draft_toolset_override.take()) {
                            this.toolset_overrides
                                .insert(target_session.clone(), ov);
                        }
                        if let Some(ov) = draft_edit_mode_ov.or_else(|| this.draft_edit_mode_override.take()) {
                            this.edit_mode_overrides
                                .insert(target_session.clone(), ov);
                        }
                        if let Some(ov) = draft_web_search_ov.or_else(|| this.draft_web_search_override.take()) {
                            this.web_search_overrides
                                .insert(target_session.clone(), ov);
                        }
                        if let Some(prov) = draft_web_search_provider_ov.or_else(|| this.draft_web_search_provider_override.take()) {
                            this.web_search_provider_overrides
                                .insert(target_session.clone(), prov);
                        }
                        this.active_session = Some(target_session.clone());
                        if run_worktree_setup {
                            this.maybe_run_worktree_setup_script(cx);
                        }
                        this.draft_open = false;
                        this.draft_worktree_mode = WorktreeMode::Auto;
                        if use_worktree || auto_wt_eligible {
                            this.refresh_git(true, cx);
                            this.image_rel_cache.borrow_mut().clear();
                            this.refresh_workspace_files(cx);
                        }
                        {
                            let app_sa = this.backend.app.clone();
                            let pid_sa = pid.clone();
                            let sid_sa = target_session.clone();
                            let mine_sa = this.chat_gen;
                            let (tx_sa, rx_sa) = tokio::sync::oneshot::channel();
                            this.backend.tokio.spawn_blocking(move || {
                                let _ = tx_sa.send(app_sa.subagents.for_session(&pid_sa, &sid_sa));
                            });
                            cx.spawn(async move |this, cx| {
                                let Ok(subagents) = rx_sa.await else { return };
                                let _ = this.update(cx, |this, cx| {
                                    if this.chat_gen == mine_sa {
                                        this.subagents = subagents;
                                        cx.notify();
                                    }
                                });
                            })
                            .detach();
                        }
                        let still_busy = this.is_backend_session_busy(engine, &target_session);
                        if still_busy {
                            this.working_since_by_session
                                .entry(target_session.clone())
                                .or_insert(started_at);
                            if this.working_phase == WorkingPhase::StartingAgent {
                                this.working_phase = WorkingPhase::ReadingPrompt;
                            }
                            this.working_phase_by_session
                                .insert(target_session.clone(), this.working_phase);
                        } else {
                            this.working_since_by_session.remove(&target_session);
                            this.working_phase_by_session.remove(&target_session);
                            this.busy = false;
                            this.working_since = None;
                        }
                        let buffered = std::mem::take(&mut this.buffered_events);
                        for ev in buffered {
                            this.handle_app_event(ev, window, cx);
                        }
                        this.refresh_sessions(cx);
                        cx.notify();
                    }
                    Err(err) => {
                        // Always drop this send's optimistic user bubble even if a newer send
                        // superseded it, so the ghost bubble cannot steal a later message's `msg_index`.
                        this.blocks.retain(|b| {
                            !matches!(b, ChatBlock::User { key: Some(k), .. } if k == &optimistic_key)
                        });
                        if cancelled {
                            if !superseded {
                                if handoff_prefix.is_some() && this.pending_handoff.is_none() {
                                    this.pending_handoff = handoff_prefix;
                                }
                                if this.active_session.is_none() {
                                    if this.draft_persistent_shell_override.is_none() {
                                        this.draft_persistent_shell_override = draft_shell_ov;
                                    }
                                    if this.draft_minimal_context_override.is_none() {
                                        this.draft_minimal_context_override = draft_minimal_ov;
                                    }
                                    if this.draft_toolset_override.is_none() {
                                        this.draft_toolset_override = draft_toolset_ov;
                                    }
                                    if this.draft_edit_mode_override.is_none() {
                                        this.draft_edit_mode_override = draft_edit_mode_ov;
                                    }
                                    if this.draft_web_search_override.is_none() {
                                        this.draft_web_search_override = draft_web_search_ov;
                                    }
                                    if this.draft_web_search_provider_override.is_none() {
                                        this.draft_web_search_provider_override =
                                            draft_web_search_provider_ov;
                                    }
                                }
                                let restore_text = if pasted_texts.is_empty() && quotes.is_empty() {
                                    if !raw_text.is_empty() {
                                        raw_text
                                    } else {
                                        display_text.clone()
                                    }
                                } else {
                                    raw_text
                                };
                                if this.composer.read(cx).value().trim().is_empty()
                                    && !restore_text.is_empty()
                                {
                                    this.composer.update(cx, |s, cx| {
                                        s.set_value(restore_text, window, cx)
                                    });
                                }
                                if this.pending_images.is_empty() && !images.is_empty() {
                                    this.pending_images = images;
                                }
                                if this.pending_referenced_threads.is_empty()
                                    && !referenced_threads.is_empty()
                                {
                                    this.pending_referenced_threads = referenced_threads;
                                }
                                if this.pending_pasted_texts.is_empty() && !pasted_texts.is_empty()
                                {
                                    this.pending_pasted_texts = pasted_texts;
                                }
                                if this.pending_quotes.is_empty() && !quotes.is_empty() {
                                    this.pending_quotes = quotes;
                                }
                                if let Some(sid) = &this.active_session {
                                    this.working_since_by_session.remove(sid);
                                    this.working_phase_by_session.remove(sid);
                                }
                                this.busy = false;
                                this.working_since = None;
                                let drained = std::mem::take(&mut this.buffered_events);
                                for ev in drained {
                                    this.handle_app_event(ev, window, cx);
                                }
                                cx.notify();
                            } else {
                                cx.notify();
                            }
                            return;
                        }
                        if superseded {
                            cx.notify();
                            return;
                        }
                        if let Some(provider) = this.engine.subscription()
                            && superviser_backend::acp::is_auth_required_error(&err)
                        {
                            this.provider_auth_needed.insert(provider, true);
                        }
                        let drained = std::mem::take(&mut this.buffered_events);
                        for ev in drained {
                            this.handle_app_event(ev, window, cx);
                        }
                        // Remove optimistic user bubble by unique key and restore unsent text & handoff.
                        this.active_send_loading_model = None;
                        if handoff_prefix.is_some() && this.pending_handoff.is_none() {
                            this.pending_handoff = handoff_prefix;
                        }
                        if this.active_session.is_none() {
                            if this.draft_persistent_shell_override.is_none() {
                                this.draft_persistent_shell_override = draft_shell_ov;
                            }
                            if this.draft_minimal_context_override.is_none() {
                                this.draft_minimal_context_override = draft_minimal_ov;
                            }
                            if this.draft_toolset_override.is_none() {
                                this.draft_toolset_override = draft_toolset_ov;
                            }
                            if this.draft_edit_mode_override.is_none() {
                                this.draft_edit_mode_override = draft_edit_mode_ov;
                            }
                            if this.draft_web_search_override.is_none() {
                                this.draft_web_search_override = draft_web_search_ov;
                            }
                            if this.draft_web_search_provider_override.is_none() {
                                this.draft_web_search_provider_override =
                                    draft_web_search_provider_ov;
                            }
                        }
                        this.blocks.retain(|b| {
                            !matches!(b, ChatBlock::User { key: Some(k), .. } if k == &optimistic_key)
                        });
                        let restore_text = if pasted_texts.is_empty() && quotes.is_empty() {
                            if !raw_text.is_empty() {
                                raw_text
                            } else {
                                display_text.clone()
                            }
                        } else {
                            raw_text
                        };
                        if this.composer.read(cx).value().trim().is_empty()
                            && !restore_text.is_empty()
                        {
                            this.composer.update(cx, |s, cx| {
                                s.set_value(restore_text, window, cx)
                            });
                        }
                        if this.pending_images.is_empty() && !images.is_empty() {
                            this.pending_images = images;
                        }
                        if this.pending_referenced_threads.is_empty()
                            && !referenced_threads.is_empty()
                        {
                            this.pending_referenced_threads = referenced_threads;
                        }
                        if this.pending_pasted_texts.is_empty() && !pasted_texts.is_empty() {
                            this.pending_pasted_texts = pasted_texts;
                        }
                        if this.pending_quotes.is_empty() && !quotes.is_empty() {
                            this.pending_quotes = quotes;
                        }
                        if let Some(sid) = &this.active_session {
                            this.working_since_by_session.remove(sid);
                            this.working_phase_by_session.remove(sid);
                        }
                        this.busy = false;
                        this.working_since = None;
                        this.blocks.push(ChatBlock::StatusNote {
                            text: err,
                            is_error: true,
                        });
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_steer(
        &mut self,
        raw_text: String,
        display_text: String,
        prompt_text: String,
        images: Vec<AttachedImage>,
        referenced_threads: Vec<ReferencedThread>,
        pasted_texts: Vec<composer_ux::PastedTextAttachment>,
        quotes: Vec<side_chat::AssistantQuote>,
        model_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(pid), Some(sid)) = (self.selected_project.clone(), self.active_session.clone())
        else {
            return;
        };
        for r in &referenced_threads {
            self.backend.app.threads.grant_read(
                &pid,
                &sid,
                &r.project_id,
                &r.session_id,
            );
        }
        let effective_prompt = format_referenced_threads_prompt(&referenced_threads, &prompt_text);
        let my_chat = self.chat_gen;
        self.send_gen += 1;
        let optimistic_key = format!("__optimistic_steer_{}", self.send_gen);
        self.blocks.push(ChatBlock::User {
            key: Some(optimistic_key.clone()),
            text: display_text.clone(),
            images: images.clone(),
            msg_index: None,
            steered: true,
        });
        let raw_images: Vec<ImageAttachment> =
            images.iter().map(|i| (*i.attachment).clone()).collect();
        self.jump_to_bottom();
        cx.notify();

        let app = self.backend.app.clone();
        let turn_options = self.current_turn_options();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let effective_prompt = if superviser_backend::agent::has_special_at_mentions(&effective_prompt) {
                let app_exp = app.clone();
                let pid_exp = pid.clone();
                let sid_exp = sid.clone();
                let raw_exp = effective_prompt;
                tokio::task::spawn_blocking(move || {
                    superviser_backend::agent::expand_special_at_mentions(
                        &app_exp,
                        &pid_exp,
                        Some(&sid_exp),
                        &raw_exp,
                    )
                })
                .await
                .unwrap_or_default()
            } else {
                effective_prompt
            };
            let res = superviser_backend::agent::send_with_options(
                app,
                &pid,
                Some(&sid),
                &effective_prompt,
                &raw_images,
                &model_id,
                turn_options,
            )
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });

        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.chat_gen != my_chat {
                    return;
                }
                if let Err(err) = result {
                    this.blocks.retain(|b| {
                        !matches!(b, ChatBlock::User { key: Some(k), .. } if k == &optimistic_key)
                    });
                    let restore_text = if pasted_texts.is_empty() && quotes.is_empty() {
                        if !raw_text.is_empty() {
                            raw_text
                        } else {
                            display_text.clone()
                        }
                    } else {
                        raw_text
                    };
                    if this.composer.read(cx).value().trim().is_empty() && !restore_text.is_empty()
                    {
                        this.composer.update(cx, |s, cx| {
                            s.set_value(restore_text, window, cx);
                        });
                    }
                    if this.pending_images.is_empty() && !images.is_empty() {
                        this.pending_images = images;
                    }
                    if this.pending_referenced_threads.is_empty() && !referenced_threads.is_empty() {
                        this.pending_referenced_threads = referenced_threads;
                    }
                    if this.pending_pasted_texts.is_empty() && !pasted_texts.is_empty() {
                        this.pending_pasted_texts = pasted_texts;
                    }
                    if this.pending_quotes.is_empty() && !quotes.is_empty() {
                        this.pending_quotes = quotes;
                    }
                    this.blocks.push(ChatBlock::StatusNote {
                        text: err,
                        is_error: true,
                    });
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn compact_current_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.compact_current_chat_with_focus(None, window, cx);
    }

    pub(super) fn compact_current_chat_with_focus(
        &mut self,
        focus: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Context compaction is available in the built-in Entropy harness.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        }
        let focus = focus
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if self.busy {
            if let Some(sid) = self.active_session.clone() {
                self.pending_compact = Some((sid, focus.clone()));
                let note = match focus {
                    Some(f) => format!(
                        "Queued `/compact {f}` — will compact automatically once this turn finishes (press Stop to cancel)."
                    ),
                    None => "Queued `/compact` — will compact automatically once this turn finishes (press Stop to cancel).".into(),
                };
                self.blocks.push(ChatBlock::StatusNote {
                    text: note,
                    is_error: false,
                });
                self.scroll_if_following();
            } else {
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Wait for the current turn to finish before compacting.".into(),
                    is_error: false,
                });
            }
            cx.notify();
            return;
        }
        if self.compacting {
            return;
        }
        let (Some(pid), Some(sid)) = (self.selected_project.clone(), self.active_session.clone())
        else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Start a chat first before compacting.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        };
        let Some(model_id) = self.selected_model.clone() else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Select and load a model first to compact this chat.".into(),
                is_error: true,
            });
            cx.notify();
            return;
        };
        if self.backend.app.loaded(&model_id).is_none() {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Load the chat's model first to compact this chat.".into(),
                is_error: true,
            });
            cx.notify();
            return;
        }

        self.pending_compact = None;
        self.compacting = true;
        let my_chat = self.chat_gen;
        let app = self.backend.app.clone();
        let pid_task = pid.clone();
        let sid_task = sid.clone();
        let focus_task = focus;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = match superviser_backend::agent::compact_with_focus(
                &app,
                &pid_task,
                &sid_task,
                &model_id,
                focus_task.as_deref(),
            )
            .await
            {
                Ok(Some(_)) => {
                    let data_dir = app.paths.data.clone();
                    tokio::task::spawn_blocking(move || {
                        Chat::load_in(&data_dir, &pid_task, &sid_task)
                            .map(Some)
                            .map_err(|e| format!("{e:#}"))
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("Chat reload task failed: {e}")))
                }
                Ok(None) => Ok(None),
                Err(e) => Err(format!("{e:#}")),
            };
            let _ = tx.send(res);
        });

        cx.notify();
        let sid_done = sid;
        cx.spawn_in(window, async move |this, cx| {
            let result = match rx.await {
                Ok(res) => res,
                Err(_) => Err("Context compaction was interrupted unexpectedly.".into()),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.invalidate_session_snapshot(&sid_done);
                if this.chat_gen != my_chat {
                    return;
                }
                this.compacting = false;
                match result {
                    Ok(Some(chat)) => {
                        this.replay_builtin_chat(&chat);
                        this.blocks.push(ChatBlock::StatusNote {
                            text: "Compacted earlier turns into a summary checkpoint.".into(),
                            is_error: false,
                        });
                        this.jump_to_bottom();
                        this.focus_composer(window, cx);
                    }
                    Ok(None) => {
                        this.blocks.push(ChatBlock::StatusNote {
                            text: "This chat is too short to compact yet.".into(),
                            is_error: false,
                        });
                        this.scroll_if_following();
                    }
                    Err(err) => {
                        this.blocks.push(ChatBlock::StatusNote {
                            text: err,
                            is_error: true,
                        });
                        this.scroll_if_following();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn fork_at(&mut self, keep_messages: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.fork_at_with_draft(keep_messages, None, window, cx);
    }

    pub(super) fn fork_at_with_draft(
        &mut self,
        keep_messages: usize,
        initial_draft: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Chat branching is available in the built-in Entropy harness.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        }
        if self.busy || self.compacting {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Wait for the current turn to finish before branching.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        }
        let (Some(pid), Some(sid)) = (self.selected_project.clone(), self.active_session.clone())
        else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Start a chat first before branching.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        };

        let inherited_model = self
            .backend
            .app
            .chat_model(&pid, &sid)
            .or_else(|| self.selected_model.clone());
        let app = self.backend.app.clone();
        let mine = self.chat_gen;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let forked = superviser_backend::agent::fork(&app, &pid, &sid, keep_messages)
                    .map_err(|e| format!("{e:#}"))?;
                if let Some(mid) = inherited_model {
                    let _ = app.set_chat_model(&pid, &forked.id, Some(mid));
                }
                Ok::<String, String>(forked.id)
            })
            .await
            .unwrap_or_else(|e| Err(format!("Branch task failed: {e}")));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.chat_gen != mine {
                    return;
                }
                match res {
                    Ok(new_id) => {
                        this.refresh_sessions(cx);
                        this.show_chat(Some(new_id), window, cx);
                        if let Some(draft) = initial_draft {
                            this.prompt_history_idx = None;
                            this.prompt_history_draft = None;
                            this.composer.update(cx, |s, cx| {
                                s.set_value(draft, window, cx);
                                s.focus(window, cx);
                            });
                            this.show_toast(
                                "Branched from here & loaded prompt into composer.".into(),
                                None,
                                cx,
                            );
                            cx.notify();
                        }
                    }
                    Err(err) => {
                        this.blocks.push(ChatBlock::StatusNote {
                            text: format!("Couldn't branch chat: {err}"),
                            is_error: true,
                        });
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn is_backend_session_busy(&self, engine: ChatEngine, sid: &str) -> bool {
        match engine {
            ChatEngine::Builtin => self.backend.app.chats.busy(sid),
            ChatEngine::OpenCode | ChatEngine::EntropySidecar | ChatEngine::Subscription(_) => {
                self.backend.app.engines.all_busy().contains_key(sid)
            }
        }
    }

    pub(super) fn stop_current(&mut self, cx: &mut Context<Self>) {
        if let Some(flag) = self.active_send_cancel.take() {
            flag.store(true, std::sync::atomic::Ordering::Release);
        }
        if self.pending_compact.take().is_some() {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Cancelled queued `/compact`.".into(),
                is_error: false,
            });
        }
        let pre_turn_loading = self.active_send_loading_model.take();
        self.buffered_events.clear();
        if !self.queued_followups.is_empty() {
            self.queue_paused = true;
        }
        let was_pre_turn = self.sending_pre_turn;
        let active = self.selected_project.clone().zip(self.active_session.clone());
        if let Some((pid, sid)) = active.as_ref() {
            self.cancel_remote(self.engine, pid, sid);
            // Threads this one started (in any project) stop with it.
            self.stop_child_threads(pid, sid);
        }
        if was_pre_turn
            && let Some(model_id) = pre_turn_loading
            && self
                .backend
                .app
                .models()
                .iter()
                .any(|m| m.id == model_id && matches!(m.state, LoadState::Loading { .. }))
        {
            // Abort the in-flight local model load we initiated for this pre-turn send.
            self.backend.spawn_unload_model(Some(model_id));
        }
        if was_pre_turn || active.is_none() {
            // Cancelled before the backend turn started (e.g. while loading model or creating session).
            self.sending_pre_turn = false;
            self.creating_session = false;
            self.busy = false;
            self.working_since = None;
            if let Some((_, sid)) = active {
                self.working_since_by_session.remove(&sid);
                self.working_phase_by_session.remove(&sid);
            }
            self.blocks.push(ChatBlock::StatusNote {
                text: "Stopped.".into(),
                is_error: false,
            });
            cx.notify();
        }
    }

    /// Requests switching harness from the Chat model picker. Inside an active thread with
    /// conversation history, asks the user to confirm and explains the downsides (fresh backend
    /// session via text handoff, KV-cache reset, and any sandbox/supervision boundary change).
    pub(super) fn request_switch_engine(
        &mut self,
        next: ChatEngine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_switch_engine_with_model(next, None, window, cx);
    }

    pub(super) fn request_switch_engine_with_model(
        &mut self,
        next: ChatEngine,
        target_model_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.engine == next {
            if let Some(mid) = target_model_id {
                self.select_model(mid, cx);
            }
            return;
        }
        let turn_count = self
            .blocks
            .iter()
            .filter(|b| matches!(b, ChatBlock::User { .. } | ChatBlock::Assistant { .. }))
            .count();
        let in_active_thread =
            (self.active_session.is_some() || self.pending_handoff.is_some()) && turn_count > 0;
        if in_active_thread {
            self.pending_harness_switch = Some(PendingHarnessSwitch {
                from: self.engine,
                to: next,
                turn_count,
                target_model_id,
            });
            self.show_model_popover = false;
            cx.notify();
            return;
        }
        if let Some(mid) = target_model_id {
            self.selected_model = Some(mid);
        }
        self.switch_engine(next, window, cx);
    }

    /// Continues the current conversation on a new harness by handing off the visible transcript
    /// as a preamble on the next message (the original thread stays saved in the sidebar).
    pub(super) fn confirm_harness_switch_continue(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_harness_switch.take() else {
            return;
        };
        // Preserve in-flight ACP transcript blocks before detaching so returning to the original
        // thread later still shows its live turn (matching `switch_engine`).
        if self.engine.acp_backend().is_some()
            && self.busy
            && let (Some(pid), Some(sid)) = (self.selected_project.clone(), self.active_session.clone())
        {
            self.acp_live_blocks
                .insert((pid, sid), self.blocks.clone());
        }
        let handoff = build_harness_handoff_context(pending.from.short_label(), &self.blocks);
        self.chat_gen += 1;
        self.active_send_cancel = None;
        self.active_send_loading_model = None;
        self.loading_chat_gen = None;
        self.loading_chat_events.clear();
        self.compacting = false;
        self.pending_compact = None;
        self.builtin_msg_count = 0;
        self.seal_live_blocks();
        for block in &mut self.blocks {
            match block {
                ChatBlock::User { key, msg_index, .. } => {
                    *key = None;
                    *msg_index = None;
                }
                ChatBlock::Assistant { msg_index, .. } => {
                    *msg_index = None;
                }
                ChatBlock::ToolCall(tc) => {
                    tc.approval = None;
                    if matches!(tc.status.as_str(), "waiting for you" | "running…") {
                        tc.status.clear();
                    }
                }
                _ => {}
            }
        }
        self.transcript_find_idx = 0;
        self.pending_handoff = (!handoff.is_empty()).then_some(handoff);
        self.engine = pending.to;
        if let Some(mid) = pending.target_model_id {
            self.selected_model = Some(mid);
        }
        self.active_session = None;
        self.active_parent_id = None;
        self.draft_open = true;
        self.busy = false;
        self.working_since = None;
        self.creating_session = false;
        self.sending_pre_turn = false;
        let drained = std::mem::take(&mut self.buffered_events);
        for ev in drained {
            self.handle_app_event(ev, window, cx);
        }
        self.usage = None;
        self.active_goal = None;
        self.goal_interrupted_recovery = false;
        self.prompt_context_breakdown = None;
        self.tasks.clear();
        self.tasks_expanded = false;
        self.last_turn_metrics = None;
        self.session_metrics = TurnMetrics::default();
        self.turn_stats.clear();
        self.expanded_full_diffs.clear();
        self.clear_file_caches();
        self.sessions_error = None;
        self.pending_send = None;
        self.mid_thread_model_warning = None;
        self.subagents.clear();
        self.inspected_subagent = None;
        self.subagent_full_view = false;
        self.subagent_followup_error = None;
        self.patch_previews.clear();
        self.patch_busy.clear();
        self.patch_three_way_ready.clear();
        self.patch_notice.clear();
        self.expanded_patch_preview.clear();
        self.checkpoints.clear();
        self.can_redo = false;
        self.rewind_menu_msg = None;
        self.citations_by_msg.clear();
        self.expanded_citation = None;
        self.expanded_citation_full = None;
        self.loading_citation_full = None;
        self.expanded_consulted_msgs.clear();
        self.confirm_discard_subagent_patch = None;
        self.enhance_gen = self.enhance_gen.wrapping_add(1);
        self.enhancing_prompt = false;
        self.pre_enhance_draft = None;
        self.prompt_history_idx = None;
        self.prompt_history_draft = None;
        self.clear_voice_drafts_on_send();
        ux_enhancements::stop_child_process(&mut self.tts_child);
        self.queued_followups.clear();
        self.queue_paused = false;
        self.blocks.push(ChatBlock::StatusNote {
            text: format!(
                "Switched harness from {} to {}. Your next message will start a new {} session with a text handoff of this conversation (your original {} thread stays saved in the sidebar).",
                pending.from.short_label(),
                pending.to.short_label(),
                pending.to.short_label(),
                pending.from.short_label(),
            ),
            is_error: false,
        });
        if let Some(provider) = pending.to.subscription() {
            self.provider_auth_needed.insert(provider, false);
            self.probe_provider_auth(provider, cx);
        }
        self.refresh_sessions(cx);
        self.jump_to_bottom();
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Switches to the requested harness in a fresh draft chat while leaving the current thread
    /// untouched in the sidebar.
    pub(super) fn confirm_harness_switch_fresh(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pending) = self.pending_harness_switch.take() else {
            return;
        };
        self.switch_engine(pending.to, window, cx);
        self.draft_open = true;
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub(super) fn switch_engine(
        &mut self,
        next: ChatEngine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.engine == next {
            return;
        }
        self.stash_busy_acp_blocks();
        let was_draft = self.draft_open && self.active_session.is_none();
        self.engine = next;
        self.sessions_error = None;
        self.pending_send = None;
        self.pending_harness_switch = None;
        self.mid_thread_model_warning = None;
        self.pending_handoff = None;
        self.show_chat(None, window, cx);
        if was_draft {
            self.draft_open = true;
        }
        self.refresh_sidebar_search(cx);
        self.refresh_sessions(cx);
        if let Some(provider) = next.subscription() {
            self.provider_auth_needed.insert(provider, false);
            self.probe_provider_auth(provider, cx);
        }
        cx.notify();
    }

    pub(super) fn cancel_remote(&self, engine: ChatEngine, project_id: &str, session_id: &str) {
        let app = self.backend.app.clone();
        let pid = project_id.to_string();
        let sid = session_id.to_string();
        match engine {
            ChatEngine::OpenCode | ChatEngine::EntropySidecar | ChatEngine::Subscription(_) => {
                let backend = engine.acp_backend().unwrap_or(AcpBackend::OpenCode);
                self.backend.tokio.spawn(async move {
                    if let Some(eng) = app.engines.running_for_session(&app, backend, &pid, Some(&sid)).await {
                        let _ = eng.cancel(&sid).await;
                    }
                });
            }
            ChatEngine::Builtin => {
                app.chats.stop(&sid);
            }
        }
    }

    pub(super) fn record_pending_approval(
        &mut self,
        session_id: &str,
        call_id: String,
        approval: PendingApproval,
    ) {
        let list = self
            .pending_approvals_by_session
            .entry(session_id.to_string())
            .or_default();
        if let Some((_, existing)) = list.iter_mut().find(|(cid, _)| cid == &call_id) {
            *existing = approval;
        } else {
            list.push((call_id, approval));
        }
        self.sync_dock_attention_badge();
    }

    pub(super) fn clear_pending_approval(&mut self, session_id: &str, call_id: &str) {
        if let Some(list) = self.pending_approvals_by_session.get_mut(session_id) {
            list.retain(|(cid, _)| cid != call_id);
            if list.is_empty() {
                self.pending_approvals_by_session.remove(session_id);
            }
        }
        self.sync_dock_attention_badge();
    }

    pub(super) fn clear_session_approvals(&mut self, session_id: &str) {
        self.pending_approvals_by_session.remove(session_id);
        self.sync_dock_attention_badge();
    }

    pub(super) fn reapply_pending_approvals(&mut self, session_id: &str) {
        let Some(pending_list) = self.pending_approvals_by_session.get(session_id).cloned() else {
            return;
        };
        for (call_id, pending) in pending_list {
            let mut found = false;
            for block in &mut self.blocks {
                if let ChatBlock::ToolCall(tc) = block
                    && tc.call_id == call_id
                {
                    found = true;
                    if !matches!(tc.status.as_str(), "failed" | "declined") {
                        tc.open = true;
                        tc.status = "waiting for you".into();
                        tc.approval = Some(pending.clone());
                    }
                }
            }
            if !found && let Some(ref tc_val) = pending.tool_call {
                self.upsert_tool_call(tc_val);
                for block in &mut self.blocks {
                    if let ChatBlock::ToolCall(tc) = block
                        && tc.call_id == call_id
                        && !matches!(tc.status.as_str(), "failed" | "declined")
                    {
                        tc.open = true;
                        tc.status = "waiting for you".into();
                        tc.approval = Some(pending.clone());
                    }
                }
            }
        }
    }

    pub(super) fn answer_permission(
        &mut self,
        block_id: usize,
        request_id: String,
        option: PermissionOption,
        cx: &mut Context<Self>,
    ) {
        let allow = option.kind.starts_with("allow");
        let mut answered_call_id: Option<String> = None;
        for block in &mut self.blocks {
            if let ChatBlock::ToolCall(tc) = block
                && tc.id == block_id
            {
                answered_call_id = Some(tc.call_id.clone());
                tc.approval = None;
                tc.status = if allow {
                    "running…".into()
                } else {
                    "declined".into()
                };
            }
        }
        if let Some(sid) = self.active_session.clone() {
            if let Some(cid) = answered_call_id {
                self.clear_pending_approval(&sid, &cid);
            }
            self.clear_pending_approval(&sid, &request_id);
        }
        cx.notify();

        let app = self.backend.app.clone();
        match self.engine {
            ChatEngine::OpenCode | ChatEngine::EntropySidecar | ChatEngine::Subscription(_) => {
                let Some(pid) = self.selected_project.clone() else {
                    return;
                };
                let backend = self.engine.acp_backend().unwrap_or(AcpBackend::OpenCode);
                let opt_id = option.option_id;
                self.backend.tokio.spawn(async move {
                    if let Some(eng) = app.engines.running_for_ask(backend, &pid, &request_id).await {
                        let _ = eng.answer(&request_id, Some(&opt_id)).await;
                    }
                });
            }
            ChatEngine::Builtin => {
                if let Some(sid) = self.active_session.clone() {
                    let scope = if let Some(prefix) = option.option_id.strip_prefix("allow_prefix:")
                    {
                        ApprovalScope::CommandPrefix(prefix.to_string())
                    } else if let Some(tool) = option.option_id.strip_prefix("allow_tool:") {
                        ApprovalScope::Tool(tool.to_string())
                    } else if option.option_id == "allow_session" {
                        ApprovalScope::Session
                    } else {
                        ApprovalScope::Once
                    };
                    app.chats.answer_with_scope(&sid, &request_id, allow, scope);
                }
            }
        }
    }

    /// Offloads project-config filesystem refreshes (workspace trust, skills, post-edit check,
    /// persistent shell, minimal context, edit mode, custom agents, web search) onto a blocking
    /// thread pool, guarded by `project_config_gen` so stale results are dropped on rapid switches.
    pub(super) fn refresh_project_config_async(&mut self, cx: &mut Context<Self>) {
        self.project_config_gen = self.project_config_gen.wrapping_add(1);
        let cfg_gen = self.project_config_gen;
        let root = self
            .selected_project
            .as_deref()
            .and_then(|id| self.backend.app.project(id))
            .map(|p| p.main().to_path_buf());
        let data_dir = self.backend.app.paths.data.clone();
        if root.is_none() {
            self.workspace_trust =
                superviser_backend::agent::ProjectWorkspaceTrustStatus::NoProjectConfig;
            self.cached_post_edit_configured = None;
            self.cached_post_edit_detected = None;
            self.cached_post_edit_is_lsp = false;
            self.cached_persistent_shell_configured = false;
            self.cached_minimal_context_configured = false;
            self.cached_toolset_configured = ToolSet::default();
            self.cached_edit_mode_configured = EditMode::Replace;
            self.custom_agents.clear();
            self.cached_web_search_cfg = WebSearchConfig::default();
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        struct ProjectConfigSnapshot {
            trust: superviser_backend::agent::ProjectWorkspaceTrustStatus,
            skills: Vec<Skill>,
            post_edit_configured: Option<String>,
            post_edit_detected: Option<String>,
            post_edit_is_lsp: bool,
            persistent_shell: bool,
            minimal_context: bool,
            toolset: ToolSet,
            edit_mode: EditMode,
            custom_agents: Vec<CustomAgent>,
            web_search_cfg: WebSearchConfig,
        }
        self.backend.tokio.spawn_blocking(move || {
            let snapshot = if let Some(root) = root {
                let trust = superviser_backend::agent::workspace_trust_status(&root);
                let project_trusted = matches!(
                    trust,
                    superviser_backend::agent::ProjectWorkspaceTrustStatus::Trusted { .. }
                );
                let skills = skills::discover_with_trust(
                    Some(root.as_path()),
                    &data_dir,
                    project_trusted,
                );
                let post_edit_configured =
                    superviser_backend::agent::configured_post_edit_check(&root);
                let post_edit_detected =
                    superviser_backend::agent::detected_post_edit_check(&root);
                let post_edit_is_lsp =
                    superviser_backend::agent::configured_post_edit_check_is_lsp(&root);
                let persistent_shell =
                    superviser_backend::agent::configured_persistent_shell(&root);
                let toolset = superviser_backend::agent::configured_toolset(&root, None);
                let minimal_context = toolset.is_bash_only();
                let edit_mode = superviser_backend::agent::configured_edit_mode(&root);
                let custom_agents = superviser_backend::agent::discover_project_agents(&root);
                let web_search_cfg = superviser_backend::agent::configured_web_search(&root);
                ProjectConfigSnapshot {
                    trust,
                    skills,
                    post_edit_configured,
                    post_edit_detected,
                    post_edit_is_lsp,
                    persistent_shell,
                    minimal_context,
                    toolset,
                    edit_mode,
                    custom_agents,
                    web_search_cfg,
                }
            } else {
                let skills = skills::discover_with_trust(None, &data_dir, false);
                ProjectConfigSnapshot {
                    trust: superviser_backend::agent::ProjectWorkspaceTrustStatus::NoProjectConfig,
                    skills,
                    post_edit_configured: None,
                    post_edit_detected: None,
                    post_edit_is_lsp: false,
                    persistent_shell: false,
                    minimal_context: false,
                    toolset: ToolSet::default(),
                    edit_mode: EditMode::Replace,
                    custom_agents: Vec::new(),
                    web_search_cfg: WebSearchConfig::default(),
                }
            };
            let _ = tx.send(snapshot);
        });
        cx.spawn(async move |this, cx| {
            let Ok(snap) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.project_config_gen != cfg_gen {
                    return;
                }
                this.workspace_trust = snap.trust;
                this.skills = snap.skills;
                if let Some(active) = &this.active_skill
                    && let Some(updated) =
                        this.skills.iter().find(|s| s.name == active.name).cloned()
                {
                    this.active_skill = Some(updated);
                } else if this.active_skill.is_some() {
                    this.active_skill = None;
                }
                this.cached_post_edit_configured = snap.post_edit_configured;
                this.cached_post_edit_detected = snap.post_edit_detected;
                this.cached_post_edit_is_lsp = snap.post_edit_is_lsp;
                this.cached_persistent_shell_configured = snap.persistent_shell;
                this.cached_minimal_context_configured = snap.minimal_context;
                this.cached_toolset_configured = snap.toolset;
                this.cached_edit_mode_configured = snap.edit_mode;
                this.custom_agents = snap.custom_agents;
                this.cached_web_search_cfg = snap.web_search_cfg;
                cx.notify();
            });
        })
        .detach();
    }

    /// Refreshes the cached configured/auto-detected post-edit checker for the active project
    /// (keeps `render()` completely free of filesystem I/O).
    pub(super) fn refresh_post_edit_check(&mut self) {
        self.project_config_gen = self.project_config_gen.wrapping_add(1);
        let Some(proj) = self
            .selected_project
            .as_deref()
            .and_then(|id| self.backend.app.project(id))
        else {
            self.cached_post_edit_configured = None;
            self.cached_post_edit_detected = None;
            self.cached_post_edit_is_lsp = false;
            return;
        };
        let main = proj.main();
        self.cached_post_edit_configured =
            superviser_backend::agent::configured_post_edit_check(main);
        self.cached_post_edit_detected = superviser_backend::agent::detected_post_edit_check(main);
        self.cached_post_edit_is_lsp =
            superviser_backend::agent::configured_post_edit_check_is_lsp(main);
    }

    /// Returns `(is_enabled, mode_or_command_preview)` for batched post-edit verification on the
    /// active project (`"lsp"` for lightweight stdio LSP diagnostics, or a shell command string).
    pub(super) fn post_edit_check_state(&self) -> (bool, Option<String>) {
        let configured = if self.cached_post_edit_is_lsp {
            Some("lsp".to_string())
        } else {
            self.cached_post_edit_configured.clone()
        };
        let detected = self.cached_post_edit_detected.clone();
        match self.post_edit_check_override.as_deref() {
            Some("off") => (false, configured.or(detected).or_else(|| Some("lsp".into()))),
            Some("lsp") => (true, Some("lsp".to_string())),
            Some("auto") => {
                let cmd = configured.or(detected);
                (cmd.is_some(), cmd)
            }
            Some(custom) => (true, Some(custom.to_string())),
            None => (
                configured.is_some(),
                configured.or(detected).or_else(|| Some("lsp".into())),
            ),
        }
    }

    pub(super) fn refresh_persistent_shell(&mut self) {
        self.project_config_gen = self.project_config_gen.wrapping_add(1);
        let Some(proj) = self
            .selected_project
            .as_deref()
            .and_then(|id| self.backend.app.project(id))
        else {
            self.cached_persistent_shell_configured = false;
            return;
        };
        self.cached_persistent_shell_configured =
            superviser_backend::agent::configured_persistent_shell(proj.main());
    }

    pub(super) fn current_persistent_shell_override(&self) -> Option<bool> {
        if let Some(sid) = self.active_session.as_deref() {
            self.persistent_shell_overrides.get(sid).copied()
        } else {
            self.draft_persistent_shell_override
        }
    }

    pub(super) fn set_current_persistent_shell_override(&mut self, value: bool) {
        if let Some(sid) = self.active_session.clone() {
            self.persistent_shell_overrides.insert(sid, value);
        } else {
            self.draft_persistent_shell_override = Some(value);
        }
    }

    pub(super) fn persistent_shell_enabled(&self) -> bool {
        self.current_persistent_shell_override()
            .unwrap_or(self.cached_persistent_shell_configured)
    }

    pub(super) fn refresh_minimal_context(&mut self) {
        self.project_config_gen = self.project_config_gen.wrapping_add(1);
        let Some(pid) = self.selected_project.as_deref() else {
            self.cached_minimal_context_configured = false;
            self.cached_toolset_configured = ToolSet::default();
            return;
        };
        let Some(proj) = self.backend.app.project(pid) else {
            self.cached_minimal_context_configured = false;
            self.cached_toolset_configured = ToolSet::default();
            return;
        };
        let ts = superviser_backend::agent::configured_toolset(proj.main(), None);
        self.cached_toolset_configured = ts;
        self.cached_minimal_context_configured = ts.is_bash_only();
    }

    pub(super) fn current_toolset_override(&self) -> Option<ToolSet> {
        if let Some(sid) = self.active_session.as_deref() {
            self.toolset_overrides.get(sid).copied()
        } else {
            self.draft_toolset_override
        }
    }

    pub(super) fn set_current_toolset_override(&mut self, ts: ToolSet) {
        if let Some(sid) = self.active_session.clone() {
            self.toolset_overrides.insert(sid.clone(), ts);
            self.minimal_context_overrides.remove(&sid);
        } else {
            self.draft_toolset_override = Some(ts);
            self.draft_minimal_context_override = None;
        }
    }

    pub(super) fn clear_current_toolset_override(&mut self) {
        if let Some(sid) = self.active_session.as_deref() {
            self.toolset_overrides.remove(sid);
            self.minimal_context_overrides.remove(sid);
        } else {
            self.draft_toolset_override = None;
            self.draft_minimal_context_override = None;
        }
    }

    pub(super) fn effective_toolset(&self) -> ToolSet {
        if let Some(ts) = self.current_toolset_override() {
            return ts;
        }
        if let Some(min_ov) = self.current_minimal_context_override() {
            return if min_ov {
                ToolSet::from_preset(ToolPreset::Minimal)
            } else if self.cached_toolset_configured.is_bash_only() {
                ToolSet::default()
            } else {
                self.cached_toolset_configured
            };
        }
        self.cached_toolset_configured
    }

    pub(super) fn non_default_active_toolset(&self) -> Option<ToolSet> {
        let ts = self.effective_toolset();
        (ts != ToolSet::default() && !ts.is_bash_only()).then_some(ts)
    }

    pub(super) fn current_minimal_context_override(&self) -> Option<bool> {
        if let Some(sid) = self.active_session.as_deref() {
            self.minimal_context_overrides.get(sid).copied()
        } else {
            self.draft_minimal_context_override
        }
    }

    pub(super) fn set_current_minimal_context_override(&mut self, value: bool) {
        if let Some(sid) = self.active_session.clone() {
            self.toolset_overrides.remove(&sid);
            self.minimal_context_overrides.insert(sid, value);
        } else {
            self.draft_toolset_override = None;
            self.draft_minimal_context_override = Some(value);
        }
    }

    pub(super) fn minimal_context_enabled(&self) -> bool {
        self.effective_toolset().is_bash_only()
    }

    pub(super) fn current_edit_mode_override(&self) -> Option<EditMode> {
        if let Some(sid) = self.active_session.as_deref() {
            self.edit_mode_overrides.get(sid).copied()
        } else {
            self.draft_edit_mode_override
        }
    }

    pub(super) fn set_current_edit_mode_override(&mut self, mode: EditMode) {
        if let Some(sid) = self.active_session.clone() {
            self.edit_mode_overrides.insert(sid, mode);
        } else {
            self.draft_edit_mode_override = Some(mode);
        }
    }

    pub(super) fn effective_edit_mode(&self) -> EditMode {
        self.current_edit_mode_override()
            .unwrap_or(self.cached_edit_mode_configured)
    }

    pub(super) fn toggle_edit_mode(&mut self, cx: &mut Context<Self>) {
        let next = match self.effective_edit_mode() {
            EditMode::Replace => EditMode::Hashline,
            EditMode::Hashline => EditMode::Replace,
        };
        self.set_current_edit_mode_override(next);
        let msg = match next {
            EditMode::Hashline => "Edit mode set to **Hashline** (content-hashed line-anchored editing with relocation guards).",
            EditMode::Replace => "Edit mode set to **Replace** (default multi-strategy search/replace editing).",
        };
        self.blocks.push(ChatBlock::StatusNote {
            text: msg.into(),
            is_error: false,
        });
        if self.show_context_popover {
            self.refresh_prompt_context_breakdown(cx);
        }
        self.scroll_if_following();
        cx.notify();
    }

    pub(super) fn handle_edit_mode_command(&mut self, arg: &str, cx: &mut Context<Self>) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "`/edit-mode` is available in built-in Entropy chats.".into(),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        match arg.trim().to_ascii_lowercase().as_str() {
            "" => self.toggle_edit_mode(cx),
            "hashline" | "hash" => {
                self.set_current_edit_mode_override(EditMode::Hashline);
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Edit mode set to **Hashline** (content-hashed line-anchored editing).".into(),
                    is_error: false,
                });
                if self.show_context_popover {
                    self.refresh_prompt_context_breakdown(cx);
                }
                self.scroll_if_following();
                cx.notify();
            }
            "replace" | "default" => {
                self.set_current_edit_mode_override(EditMode::Replace);
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Edit mode set to **Replace** (default multi-strategy search/replace).".into(),
                    is_error: false,
                });
                if self.show_context_popover {
                    self.refresh_prompt_context_breakdown(cx);
                }
                self.scroll_if_following();
                cx.notify();
            }
            "status" => {
                let cur = match self.effective_edit_mode() {
                    EditMode::Hashline => "hashline",
                    EditMode::Replace => "replace",
                };
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!("Current edit mode: **{cur}**. Use `/edit-mode hashline` or `/edit-mode replace` to switch."),
                    is_error: false,
                });
                self.scroll_if_following();
                cx.notify();
            }
            other => {
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!("Unknown edit mode `{other}`. Use `/edit-mode [replace | hashline | status]`."),
                    is_error: true,
                });
                self.scroll_if_following();
                cx.notify();
            }
        }
    }

    pub(super) fn refresh_custom_agents(&mut self) {
        self.project_config_gen = self.project_config_gen.wrapping_add(1);
        let Some(root) = self.project_root() else {
            self.custom_agents.clear();
            return;
        };
        self.custom_agents = superviser_backend::agent::discover_project_agents(&root);
    }

    pub(super) fn handle_agent_command(
        &mut self,
        arg: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_custom_agents();
        let trimmed = arg.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") {
            if self.custom_agents.is_empty() {
                self.blocks.push(ChatBlock::StatusNote {
                    text: "No custom Markdown agents found. Add `.entropy/agents/<name>.md` (or `~/.config/entropy/agents/<name>.md` / `.claude/agents/<name>.md`) with YAML frontmatter and invoke with `/agent <name> <task>`.".into(),
                    is_error: false,
                });
            } else {
                let mut lines = vec!["**Available custom agents** (`/agent <name> <task>`):".to_string()];
                for a in &self.custom_agents {
                    lines.push(format!(
                        "- `{}` ({}): {}",
                        a.name,
                        a.scope.label(),
                        a.description
                    ));
                }
                self.blocks.push(ChatBlock::StatusNote {
                    text: lines.join("\n"),
                    is_error: false,
                });
            }
            self.scroll_if_following();
            cx.notify();
            return;
        }
        let (name_raw, task) = match trimmed.split_once(char::is_whitespace) {
            Some((n, t)) => (n.trim(), t.trim()),
            None => (trimmed, ""),
        };
        let slug = skills::slugify(name_raw);
        let Some(agent) = self
            .custom_agents
            .iter()
            .find(|a| a.name == slug || a.name.eq_ignore_ascii_case(name_raw))
            .cloned()
        else {
            self.blocks.push(ChatBlock::StatusNote {
                text: format!(
                    "Custom agent `{name_raw}` not found. Run `/agent` to list discovered `.entropy/agents/*.md` roles."
                ),
                is_error: true,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        };
        if task.is_empty() {
            self.composer.update(cx, |s, cx| {
                s.set_value(format!("/agent {} ", agent.name), window, cx);
            });
            self.focus_composer(window, cx);
            cx.notify();
            return;
        }
        let Some(model_id) = (if let Some(provider) = self.engine.subscription() {
            self.resolved_cloud_model(provider)
                .map(|r| r.raw_model_id)
                .or_else(|| self.provider_selected_model.get(&provider).cloned())
        } else {
            self.selected_model.clone()
        }) else {
            self.show_model_popover = true;
            self.show_toast("Select or load a model first.".into(), None, cx);
            cx.notify();
            return;
        };
        let display = format!("/agent {} {task}", agent.name);
        let prompt = superviser_backend::agent::format_custom_agent_prompt(&agent, task);
        let images = self.pending_images.clone();
        let referenced_threads = self.pending_referenced_threads.clone();
        let pasted_texts = self.pending_pasted_texts.clone();
        let quotes = self.pending_quotes.clone();
        self.send_or_prompt_room(
            display.clone(),
            display,
            prompt,
            images,
            referenced_threads,
            pasted_texts,
            quotes,
            None,
            model_id,
            true,
            window,
            cx,
        );
    }

    /// Sends the open thread (recent conversation, commits and uncommitted changes) to a
    /// paired machine to carry on there.
    pub(super) fn continue_on_machine(&mut self, peer_id: String, cx: &mut Context<Self>) {
        let (Some(pid), Some(sid)) = (self.selected_project.clone(), self.active_session.clone()) else {
            return;
        };
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = superviser_backend::peer_tasks::continue_on(&app, &pid, &sid, Some(peer_id)).await;
            let _ = tx.send(res.map(|t| t.peer_name).map_err(|e| format!("{e:#}")));
        });
        self.show_toast("Sending this thread…".into(), None, cx);
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    let msg = match res {
                        Ok(name) => format!("Sent to {name}. You'll be notified here when it's done; its changes can be applied from Settings → Machines."),
                        Err(e) => format!("Couldn't send: {e}"),
                    };
                    this.show_toast(msg, None, cx);
                });
            }
        })
        .detach();
    }

    pub(super) fn handoff_current_chat(
        &mut self,
        next_goal: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "`/handoff` is available in built-in Entropy chats.".into(),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        if self.busy || self.compacting {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Wait for the current turn to finish before handing off.".into(),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        let (Some(pid), Some(sid)) = (self.selected_project.clone(), self.active_session.clone())
        else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Start a conversation first before running `/handoff`.".into(),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        };
        let Some(model_id) = self.selected_model.clone() else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Select and load a model first to hand off this chat.".into(),
                is_error: true,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        };
        if self.backend.app.loaded(&model_id).is_none() {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Load the chat's model first to hand off this chat.".into(),
                is_error: true,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        self.compacting = true;
        let my_chat = self.chat_gen;
        let app = self.backend.app.clone();
        let pid_task = pid.clone();
        let sid_task = sid.clone();
        let goal_owned = next_goal.trim().to_string();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = superviser_backend::agent::handoff(
                &app,
                &pid_task,
                &sid_task,
                &model_id,
                &goal_owned,
            )
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        self.show_toast("Distilling handoff brief into a clean linked thread…".into(), None, cx);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = match rx.await {
                Ok(r) => r,
                Err(_) => Err("Handoff was interrupted unexpectedly.".into()),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.chat_gen != my_chat {
                    return;
                }
                this.compacting = false;
                match result {
                    Ok(handoff) => {
                        let child_id = handoff.chat.id.clone();
                        let prefill_goal = handoff.next_goal.clone();
                        let fallback_note = if handoff.used_fallback {
                            " (extractive fallback)"
                        } else {
                            ""
                        };
                        this.refresh_sessions(cx);
                        this.open_session(pid.clone(), child_id, ChatEngine::Builtin, window, cx);
                        if !prefill_goal.is_empty()
                            && prefill_goal
                                != "Continue the current work cleanly from the verified state below."
                        {
                            this.composer.update(cx, |s, cx| {
                                s.set_value(prefill_goal, window, cx);
                                s.focus(window, cx);
                            });
                        }
                        this.show_toast(
                            format!("Handed off into a clean linked thread{fallback_note}."),
                            None,
                            cx,
                        );
                    }
                    Err(err) => {
                        this.blocks.push(ChatBlock::StatusNote {
                            text: format!("Handoff failed: {err}"),
                            is_error: true,
                        });
                        this.scroll_if_following();
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn refresh_prompt_context_breakdown(&mut self, cx: &mut Context<Self>) {
        if self.engine != ChatEngine::Builtin {
            self.prompt_context_breakdown = None;
            return;
        }
        let Some(pid) = self.selected_project.clone() else {
            self.prompt_context_breakdown = None;
            return;
        };
        self.prompt_breakdown_gen = self.prompt_breakdown_gen.wrapping_add(1);
        let generation = self.prompt_breakdown_gen;
        let app = self.backend.app.clone();
        let chat_id = self.active_session.clone();
        let model_alias = self
            .selected_model
            .as_deref()
            .and_then(|mid| app.find_installed(mid).map(|m| m.alias));
        let options = self.current_turn_options();
        let active_goal = self.active_goal.clone();
        let rx = self.backend.tokio.spawn(async move {
            tokio::task::spawn_blocking(move || {
                superviser_backend::agent::estimate_prompt_context_breakdown(
                    &app,
                    &pid,
                    chat_id.as_deref(),
                    model_alias.as_deref(),
                    &options,
                    active_goal.as_deref(),
                )
            })
            .await
            .ok()
            .flatten()
        });
        cx.spawn(async move |this, cx| {
            let result = rx.await.ok().flatten();
            let _ = this.update(cx, |this, cx| {
                if this.prompt_breakdown_gen == generation {
                    this.prompt_context_breakdown = result;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn refresh_web_search(&mut self) {
        self.project_config_gen = self.project_config_gen.wrapping_add(1);
        let Some(proj) = self
            .selected_project
            .as_deref()
            .and_then(|id| self.backend.app.project(id))
        else {
            self.cached_web_search_cfg = WebSearchConfig::default();
            return;
        };
        self.cached_web_search_cfg = superviser_backend::agent::configured_web_search(proj.main());
    }

    pub(super) fn web_search_available(&self) -> bool {
        self.engine == ChatEngine::Builtin
            && self
                .selected_project
                .as_deref()
                .and_then(|id| self.backend.app.project(id))
                .is_some_and(|p| p.network == Network::Internet && p.allows("web"))
    }

    pub(super) fn current_web_search_override(&self) -> Option<bool> {
        if let Some(sid) = self.active_session.as_deref() {
            self.web_search_overrides.get(sid).copied()
        } else {
            self.draft_web_search_override
        }
    }

    pub(super) fn set_current_web_search_override(&mut self, value: bool) {
        if let Some(sid) = self.active_session.clone() {
            self.web_search_overrides.insert(sid, value);
        } else {
            self.draft_web_search_override = Some(value);
        }
    }

    pub(super) fn current_web_search_provider_override(&self) -> Option<WebSearchProviderKind> {
        if let Some(sid) = self.active_session.as_deref() {
            self.web_search_provider_overrides.get(sid).copied()
        } else {
            self.draft_web_search_provider_override
        }
    }

    pub(super) fn set_current_web_search_provider_override(&mut self, provider: WebSearchProviderKind) {
        if let Some(sid) = self.active_session.clone() {
            self.web_search_provider_overrides.insert(sid, provider);
        } else {
            self.draft_web_search_provider_override = Some(provider);
        }
    }

    pub(super) fn web_search_enabled(&self) -> bool {
        self.current_web_search_override()
            .unwrap_or_else(|| self.cached_web_search_cfg.is_enabled())
    }

    pub(super) fn effective_web_search_provider(&self) -> WebSearchProviderKind {
        self.current_web_search_provider_override()
            .unwrap_or_else(|| self.cached_web_search_cfg.effective_provider())
    }

    pub(super) fn toggle_web_search(&mut self, cx: &mut Context<Self>) {
        if !self.web_search_available() {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Enable **Internet** access and the **Fetch and search web pages** tool group in Project settings to use `web_search`.".into(),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        let next = !self.web_search_enabled();
        self.set_current_web_search_override(next);
        cx.notify();
    }

    pub(super) fn handle_web_search_command(&mut self, arg: &str, cx: &mut Context<Self>) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "`/web-search` is available in built-in Entropy chats.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        }
        let sub = arg.trim().to_ascii_lowercase();
        match sub.as_str() {
            "" => {
                if !self.web_search_available() {
                    self.toggle_web_search(cx);
                    return;
                }
                let next = !self.web_search_enabled();
                self.set_current_web_search_override(next);
                let prov = self.effective_web_search_provider().as_str();
                self.blocks.push(ChatBlock::StatusNote {
                    text: if next {
                        format!("Web search **enabled** for this chat (provider: `{prov}`). Switch with `/web-search <duckduckgo|searxng|firecrawl|kagi|brave|tavily|exa>`.")
                    } else {
                        "Web search **disabled** for this chat (0 schema tokens).".into()
                    },
                    is_error: false,
                });
            }
            "on" | "enable" | "true" => {
                if !self.web_search_available() {
                    self.toggle_web_search(cx);
                    return;
                }
                self.set_current_web_search_override(true);
                let prov = self.effective_web_search_provider().as_str();
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!("Web search **enabled** for this chat (provider: `{prov}`)."),
                    is_error: false,
                });
            }
            "off" | "disable" | "false" => {
                self.set_current_web_search_override(false);
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Web search **disabled** for this chat (0 schema tokens).".into(),
                    is_error: false,
                });
            }
            "status" => {
                let avail = self.web_search_available();
                let enabled = avail && self.web_search_enabled();
                let prov = self.effective_web_search_provider().as_str();
                let note = if !avail {
                    "Web search is **unavailable** because Internet access or the `web` tool group is disabled in Project settings.".to_string()
                } else {
                    format!(
                        "Web search is **{}** (provider: `{prov}`). Usage: `/web-search [on | off | status | duckduckgo | searxng | firecrawl | kagi | brave | tavily | exa]`.",
                        if enabled { "ON" } else { "OFF" }
                    )
                };
                self.blocks.push(ChatBlock::StatusNote {
                    text: note,
                    is_error: false,
                });
            }
            other => {
                if let Some(provider) = WebSearchProviderKind::parse(other) {
                    self.set_current_web_search_provider_override(provider);
                    if self.web_search_available() {
                        self.set_current_web_search_override(true);
                    }
                    let key_hint = provider
                        .default_api_key_env()
                        .map(|env| format!(" (uses `{env}` or `[web_search]` config)"))
                        .unwrap_or_default();
                    self.blocks.push(ChatBlock::StatusNote {
                        text: format!(
                            "Web search provider set to `{}`{key_hint}.",
                            provider.as_str()
                        ),
                        is_error: false,
                    });
                } else {
                    self.blocks.push(ChatBlock::StatusNote {
                        text: format!(
                            "Unknown `/web-search` option `{other}`. Try `on`, `off`, `status`, or a provider (`duckduckgo`, `searxng`, `firecrawl`, `kagi`, `brave`, `tavily`, `exa`)."
                        ),
                        is_error: false,
                    });
                }
            }
        }
        self.scroll_if_following();
        cx.notify();
    }

    pub(super) fn handle_tasks_command(&mut self, cx: &mut Context<Self>) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "The live `/tasks` checklist is only available with the Local harness.".into(),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        if self.tasks.is_empty() {
            self.blocks.push(ChatBlock::StatusNote {
                text: "No tasks recorded in this chat yet. The `tasks` tool automatically populates a live checklist during multi-step work.".into(),
                is_error: false,
            });
            self.scroll_if_following();
        } else {
            self.tasks_expanded = !self.tasks_expanded;
        }
        cx.notify();
    }

    pub(super) fn handle_pr_watch_command(&mut self, arg: &str, cx: &mut Context<Self>) {
        let tokens: Vec<String> = arg
            .split_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .collect();
        if tokens
            .first()
            .is_some_and(|t| matches!(t.as_str(), "unwatch" | "stop" | "off"))
        {
            if let Some(w) = self.active_pr_watch() {
                self.stop_pr_watch(w.id, cx);
            } else {
                self.git_notice = Some(GitNotice::new(
                    "No active PR watch on this branch.",
                    None,
                    false,
                ));
                cx.notify();
            }
            return;
        }
        if tokens.is_empty()
            || tokens
                .first()
                .is_some_and(|t| matches!(t.as_str(), "status" | "panel"))
        {
            self.toggle_pr_watch_panel(cx);
            return;
        }

        let mut policy = self
            .active_pr_watch()
            .map(|w| w.policy)
            .unwrap_or_else(|| {
                let s = self.backend.app.settings.lock_or_recover();
                PrWatchPolicy {
                    fix_target: s.pr_watch_default_fix_target,
                    merge_method: s.pr_watch_default_merge_method,
                    max_fix_attempts: s.pr_watch_default_max_fix_attempts,
                    ..PrWatchPolicy::default()
                }
            });
        for tok in &tokens {
            match tok.as_str() {
                "watch" | "on" | "start" => {}
                "auto-fix" | "autofix" | "fix" => {
                    policy.on_ci_failure = PrFailureAction::AutoFix;
                }
                "notify" | "notify-only" => {
                    policy.on_ci_failure = PrFailureAction::NotifyOnly;
                }
                "new-thread" | "new" => {
                    policy.fix_target = PrFixTarget::NewThread;
                }
                "current-thread" | "current" | "this-thread" => {
                    policy.fix_target = PrFixTarget::CurrentThread;
                }
                "auto-merge" | "automerge" | "merge" => {
                    policy.on_ci_pass = PrSuccessAction::AutoMerge;
                }
                "notify-agent" => {
                    policy.on_ci_pass = PrSuccessAction::NotifyAgent;
                }
                "auto-push" | "autopush" => {
                    policy.auto_push_fixes = true;
                }
                "squash" => policy.merge_method = PrMergeMethod::Squash,
                "rebase" => policy.merge_method = PrMergeMethod::Rebase,
                _ => {}
            }
        }
        if let Some(w) = self.active_pr_watch() {
            self.update_pr_watch_policy(w.id.clone(), policy, cx);
            self.git_panel = Some(GitPanel::PrWatch {
                watch_id: Some(w.id),
            });
            cx.notify();
        } else {
            self.start_pr_watch(Some(policy), true, cx);
        }
    }

    pub(super) fn current_turn_options(&self) -> TurnOptions {
        TurnOptions {
            plan_mode: self.chat_mode.is_plan(),
            desk_mode: self.chat_mode.is_desk(),
            post_edit_check: if self.chat_mode.is_desk() {
                Some("off".into())
            } else {
                self.post_edit_check_override.clone()
            },
            persistent_shell: self.current_persistent_shell_override(),
            web_search: self.current_web_search_override(),
            web_search_provider: self.current_web_search_provider_override(),
            minimal_context: self.current_minimal_context_override(),
            toolset: self.current_toolset_override(),
            edit_mode: self.current_edit_mode_override(),
            goal: self.active_goal.clone(),
            worktree: None,
            turn_secrets: Vec::new(),
        }
    }

    pub(super) fn clear_active_goal(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.creating_session || self.sending_pre_turn {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Stop or wait for the current turn to finish before clearing the active goal."
                    .into(),
                is_error: true,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        if let (Some(pid), Some(sid)) = (self.selected_project.clone(), self.active_session.clone())
        {
            let app = self.backend.app.clone();
            let origin_chat_gen = self.chat_gen;
            let sid_done = sid.clone();
            let rx = self.backend.tokio.spawn(async move {
                tokio::task::spawn_blocking(move || {
                    superviser_backend::agent::set_chat_goal(&app, &pid, &sid, None)
                })
                .await
                .map_err(|e| anyhow::anyhow!("goal clear task failed: {e}"))?
            });
            cx.spawn(async move |this, cx| {
                let res = rx.await;
                let _ = this.update(cx, |this, cx| {
                    this.invalidate_session_snapshot(&sid_done);
                    if this.chat_gen != origin_chat_gen {
                        return;
                    }
                    match res {
                        Ok(Ok(_)) => {
                            this.active_goal = None;
                            this.goal_interrupted_recovery = false;
                            this.blocks.push(ChatBlock::StatusNote {
                                text: "Cleared active goal (returned to normal mode).".into(),
                                is_error: false,
                            });
                        }
                        Ok(Err(e)) => {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: format!("Could not clear goal: {e:#}"),
                                is_error: true,
                            });
                        }
                        Err(e) => {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: format!("Could not clear goal: {e}"),
                                is_error: true,
                            });
                        }
                    }
                    if this.show_context_popover {
                        this.refresh_prompt_context_breakdown(cx);
                    }
                    this.scroll_if_following();
                    cx.notify();
                });
            })
            .detach();
            return;
        }
        if self.active_goal.take().is_some() {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Cleared draft goal.".into(),
                is_error: false,
            });
        } else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "No active goal to clear.".into(),
                is_error: false,
            });
        }
        if self.show_context_popover {
            self.refresh_prompt_context_breakdown(cx);
        }
        self.scroll_if_following();
        cx.notify();
    }

    pub(super) fn handle_goal_command(
        &mut self,
        arg: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "`/goal` is available in built-in Entropy chats.".into(),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        let trimmed = arg.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("status") {
            if let Some(goal) = self.active_goal.as_deref() {
                let done = self
                    .tasks
                    .iter()
                    .filter(|t| t.status == TaskStatus::Done)
                    .count();
                let task_note = if self.tasks.is_empty() {
                    String::new()
                } else {
                    format!(" · tasks {done}/{} done", self.tasks.len())
                };
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!(
                        "Active goal: {goal}{task_note}\nStep budget: up to {GOAL_MAX_STEPS} steps · run `/goal clear` to exit Goal mode."
                    ),
                    is_error: false,
                });
            } else {
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!(
                        "No active goal. Start autonomous Goal mode with `/goal <objective>` (up to {GOAL_MAX_STEPS} steps; keeps working & verifying until complete)."
                    ),
                    is_error: false,
                });
            }
            self.scroll_if_following();
            cx.notify();
            return;
        }
        if matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "clear" | "stop" | "off" | "cancel" | "done"
        ) {
            self.clear_active_goal(cx);
            return;
        }
        if self.busy || self.creating_session || self.sending_pre_turn {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Stop or wait for the current turn to finish before starting a new `/goal`."
                    .into(),
                is_error: true,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        if self.selected_project.is_none() {
            return;
        }
        let Some(model_id) = self.selected_model.clone() else {
            self.show_model_popover = true;
            self.show_toast("Select or load a local model first.".into(), None, cx);
            cx.notify();
            return;
        };
        let objective = trimmed.to_string();
        self.active_goal = Some(objective.clone());
        self.goal_interrupted_recovery = false;
        self.blocks.push(ChatBlock::StatusNote {
            text: format!(
                "Goal mode active (up to {GOAL_MAX_STEPS} steps; verifies completion before stopping): {objective}"
            ),
            is_error: false,
        });
        let images = self.pending_images.clone();
        let referenced_threads = self.pending_referenced_threads.clone();
        let pasted_texts = self.pending_pasted_texts.clone();
        let quotes = self.pending_quotes.clone();
        self.send_or_prompt_room(
            objective.clone(),
            objective.clone(),
            objective,
            images,
            referenced_threads,
            pasted_texts,
            quotes,
            None,
            model_id,
            true,
            window,
            cx,
        );
    }

    pub(super) fn resume_interrupted_goal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || self.creating_session || self.sending_pre_turn {
            return;
        }
        let Some(goal) = self.active_goal.clone() else {
            self.goal_interrupted_recovery = false;
            return;
        };
        let Some(model_id) = self.selected_model.clone() else {
            self.show_model_popover = true;
            self.show_toast("Select or load a local model first.".into(), None, cx);
            cx.notify();
            return;
        };
        self.goal_interrupted_recovery = false;
        let prompt = format!(
            "The previous turn was interrupted before completing the active goal ({goal}). \
             Inspect the current workspace state and resume from where you left off."
        );
        self.send_or_prompt_room(
            prompt.clone(),
            prompt.clone(),
            prompt,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
            model_id,
            true,
            window,
            cx,
        );
    }

    pub(super) fn toggle_minimal_context(&mut self, cx: &mut Context<Self>) {
        let next = !self.minimal_context_enabled();
        self.set_current_minimal_context_override(next);
        self.blocks.push(ChatBlock::StatusNote {
            text: if next {
                "Minimal context (bash-only) mode **enabled** for this chat (exposes only `bash` to minimize Step-0 prompt & tool tokens; Superviser's sandbox, guard, and project approvals stay active).".into()
            } else {
                "Minimal context (bash-only) mode **disabled** (restored full Entropy toolset).".into()
            },
            is_error: false,
        });
        if self.show_context_popover {
            self.refresh_prompt_context_breakdown(cx);
        }
        self.scroll_if_following();
        cx.notify();
    }

    pub(super) fn handle_tools_command(&mut self, arg: &str, cx: &mut Context<Self>) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "`/tools` is available in built-in Entropy chats.".into(),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        let trimmed = arg.trim();
        let lower = trimmed.to_ascii_lowercase();
        if matches!(lower.as_str(), "" | "status" | "list") {
            let ts = self.effective_toolset();
            let edit_mode = self.effective_edit_mode();
            let est_tokens = ts.estimated_schema_tokens(edit_mode, false);
            let enabled: Vec<&str> = ts.enabled_ids().into_iter().map(ToolId::as_str).collect();
            let disabled: Vec<&str> = ToolId::ALL
                .into_iter()
                .filter(|id| !ts.is_enabled(*id))
                .map(ToolId::as_str)
                .collect();
            let source = if self.current_toolset_override().is_some()
                || self.current_minimal_context_override().is_some()
            {
                "chat override"
            } else if self.cached_toolset_configured != ToolSet::default() {
                "Entropy config"
            } else {
                "default"
            };
            let enabled_str = if enabled.is_empty() {
                "(none)".to_string()
            } else {
                enabled.join(", ")
            };
            let disabled_str = if disabled.is_empty() {
                "(none)".to_string()
            } else {
                disabled.join(", ")
            };
            self.blocks.push(ChatBlock::StatusNote {
                text: format!(
                    "Toolset: **{}** ({source}, {} tools, ~{est_tokens} schema tok)\n• Enabled: `{enabled_str}`\n• Disabled: `{disabled_str}`\n• Presets: `/tools default | lean | minimal | read-only | chat-only | all`\n• Toggles: `/tools +apply_patch,+git_read,+memory,+board,+swarm` or `/tools -tasks,-ask_user` or `/tools reset`",
                    ts.preset_label(),
                    ts.enabled_count(),
                ),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        if matches!(lower.as_str(), "reset" | "clear") {
            self.clear_current_toolset_override();
            let ts = self.effective_toolset();
            self.blocks.push(ChatBlock::StatusNote {
                text: format!(
                    "Cleared per-chat toolset override (now **{}**, {} tools).",
                    ts.preset_label(),
                    ts.enabled_count()
                ),
                is_error: false,
            });
            if self.show_context_popover {
                self.refresh_prompt_context_breakdown(cx);
            }
            self.scroll_if_following();
            cx.notify();
            return;
        }
        let base = self.effective_toolset();
        match ToolSet::parse_cli_spec(trimmed, base) {
            Ok(next) => {
                self.set_current_toolset_override(next);
                let est_tokens = next.estimated_schema_tokens(self.effective_edit_mode(), false);
                let enabled: Vec<&str> =
                    next.enabled_ids().into_iter().map(ToolId::as_str).collect();
                let list_str = if enabled.is_empty() {
                    "none (pure chat)".to_string()
                } else {
                    enabled.join(", ")
                };
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!(
                        "Toolset set to **{}** ({} tools, ~{est_tokens} schema tok): `{list_str}`. Project sandbox, guard, and approvals stay active.",
                        next.preset_label(),
                        next.enabled_count(),
                    ),
                    is_error: false,
                });
                if self.show_context_popover {
                    self.refresh_prompt_context_breakdown(cx);
                }
            }
            Err(err) => {
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!(
                        "Invalid `/tools` specification: {err}. Try `/tools default`, `/tools lean`, `/tools read-only`, `/tools chat-only`, `/tools all`, `/tools +apply_patch,+git_read`, or `/tools reset`."
                    ),
                    is_error: true,
                });
            }
        }
        self.scroll_if_following();
        cx.notify();
    }

    pub(super) fn handle_minimal_command(&mut self, arg: &str, cx: &mut Context<Self>) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "`/minimal` is available in built-in Entropy chats.".into(),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        let sub = arg.trim().to_ascii_lowercase();
        match sub.as_str() {
            "" => self.toggle_minimal_context(cx),
            "on" | "enable" | "true" => {
                self.set_current_minimal_context_override(true);
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Minimal context (bash-only) mode **enabled** for this chat (Superviser's sandbox, guard, and project approvals stay active).".into(),
                    is_error: false,
                });
                if self.show_context_popover {
                    self.refresh_prompt_context_breakdown(cx);
                }
                self.scroll_if_following();
                cx.notify();
            }
            "off" | "disable" | "false" => {
                self.set_current_minimal_context_override(false);
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Minimal context (bash-only) mode **disabled** (restored full Entropy toolset).".into(),
                    is_error: false,
                });
                if self.show_context_popover {
                    self.refresh_prompt_context_breakdown(cx);
                }
                self.scroll_if_following();
                cx.notify();
            }
            "status" => {
                let enabled = self.minimal_context_enabled();
                let source_note = match self.current_minimal_context_override() {
                    Some(_) => "chat override",
                    None if self.cached_minimal_context_configured => "Entropy config",
                    None => "default",
                };
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!(
                        "Minimal context (bash-only) mode is **{}** ({source_note}). Usage: `/minimal [on | off | status]`.",
                        if enabled { "ON" } else { "OFF" }
                    ),
                    is_error: false,
                });
                self.scroll_if_following();
                cx.notify();
            }
            other => {
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!(
                        "Unknown `/minimal` option `{other}`. Usage: `/minimal [on | off | status]`."
                    ),
                    is_error: true,
                });
                self.scroll_if_following();
                cx.notify();
            }
        }
    }

    pub(super) fn handle_context_command(&mut self, cx: &mut Context<Self>) {
        self.show_model_popover = false;
        self.show_reasoning_popover = false;
        self.show_context_popover = true;
        self.refresh_prompt_context_breakdown(cx);
        cx.notify();
    }

    pub(super) fn toggle_persistent_shell(&mut self, cx: &mut Context<Self>) {
        let next = !self.persistent_shell_enabled();
        self.set_current_persistent_shell_override(next);
        if !next
            && let Some(sid) = self.active_session.as_deref()
        {
            self.backend.app.chats.drop_persistent_shell(sid);
        }
        self.blocks.push(ChatBlock::StatusNote {
            text: if next {
                "Persistent shell **enabled** for this chat (`cd` and exported env vars persist across `bash` turns on macOS Seatbelt projects). Run `/shell reset` to reset cwd/env.".into()
            } else {
                "Persistent shell **disabled** (each `bash` call starts fresh at the project root).".into()
            },
            is_error: false,
        });
        self.scroll_if_following();
        cx.notify();
    }

    pub(super) fn handle_shell_command(&mut self, arg: &str, cx: &mut Context<Self>) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "`/shell` is available in built-in Entropy chats.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        }
        let sub = arg.trim().to_ascii_lowercase();
        match sub.as_str() {
            "" => self.toggle_persistent_shell(cx),
            "on" | "enable" | "true" | "persistent" => {
                self.set_current_persistent_shell_override(true);
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Persistent shell **enabled** for this chat (`cd` and exported env vars persist across `bash` turns on macOS Seatbelt projects).".into(),
                    is_error: false,
                });
                self.scroll_if_following();
                cx.notify();
            }
            "off" | "disable" | "false" | "stateless" => {
                self.set_current_persistent_shell_override(false);
                if let Some(sid) = self.active_session.as_deref() {
                    self.backend.app.chats.drop_persistent_shell(sid);
                }
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Persistent shell **disabled** (each `bash` call starts fresh at the project root).".into(),
                    is_error: false,
                });
                self.scroll_if_following();
                cx.notify();
            }
            "reset" => {
                let reset = self
                    .active_session
                    .as_deref()
                    .is_some_and(|sid| self.backend.app.chats.reset_persistent_shell(sid));
                self.blocks.push(ChatBlock::StatusNote {
                    text: if reset {
                        "Reset persistent shell working directory and exported environment back to project root.".into()
                    } else {
                        "No active persistent shell state to reset for this chat.".into()
                    },
                    is_error: false,
                });
                self.scroll_if_following();
                cx.notify();
            }
            "status" => {
                let enabled = self.persistent_shell_enabled();
                let cwd_note = self
                    .active_session
                    .as_deref()
                    .and_then(|sid| self.backend.app.chats.persistent_shell_cwd(sid))
                    .map(|p| format!(" (current cwd: `{}`)", p.display()))
                    .unwrap_or_default();
                let source_note = match self.current_persistent_shell_override() {
                    Some(_) => "chat override",
                    None if self.cached_persistent_shell_configured => "Entropy config",
                    None => "default",
                };
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!(
                        "Persistent shell is **{}** ({source_note}){cwd_note}. Usage: `/shell [on | off | reset | status]`.",
                        if enabled { "ON" } else { "OFF" }
                    ),
                    is_error: false,
                });
                self.scroll_if_following();
                cx.notify();
            }
            _ => {
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Usage: `/shell [on | off | reset | status]`".into(),
                    is_error: false,
                });
                self.scroll_if_following();
                cx.notify();
            }
        }
    }

    pub(super) fn set_chat_mode(&mut self, mode: ChatMode, cx: &mut Context<Self>) {
        if self.chat_mode == mode {
            return;
        }
        let was_desk = self.chat_mode.is_desk();
        self.chat_mode = mode;
        if mode.is_desk() {
            self.info_panel_before_desk = Some(self.show_info_panel);
            self.show_info_panel = false;
            self.show_diff_drawer = false;
            self.inspected_subagent = None;
            self.subagent_full_view = false;
            self.show_desk_drawer = true;
            self.refresh_desk_files(cx);
        } else {
            self.show_desk_drawer = false;
            self.pause_desk_audio();
            if was_desk && let Some(prev) = self.info_panel_before_desk.take() {
                self.show_info_panel = prev;
            }
        }
        cx.notify();
    }

    pub(super) fn toggle_plan_mode(&mut self, cx: &mut Context<Self>) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "`/plan` mode is only available with the Local harness.".into(),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        let next = if self.chat_mode.is_plan() {
            ChatMode::Build
        } else {
            ChatMode::Plan
        };
        self.set_chat_mode(next, cx);
    }

    pub(super) fn toggle_desk_mode(&mut self, cx: &mut Context<Self>) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "`/desk` mode is only available with the Local harness.".into(),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        let next = if self.chat_mode.is_desk() {
            ChatMode::Build
        } else {
            ChatMode::Desk
        };
        self.set_chat_mode(next, cx);
    }

    pub(super) fn toggle_post_edit_check(&mut self, cx: &mut Context<Self>) {
        let (currently_on, preview) = self.post_edit_check_state();
        if currently_on {
            self.post_edit_check_override = Some("off".into());
        } else if let Some(cmd) = preview {
            self.post_edit_check_override = Some(cmd);
        } else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "No post-edit checker auto-detected for this project. Use `/check lsp` or configure `post_edit_check` in `.entropy/config.toml`.".into(),
                is_error: false,
            });
            self.scroll_if_following();
        }
        cx.notify();
    }

    pub(super) fn handle_check_command(&mut self, mode: Option<String>, cx: &mut Context<Self>) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Post-edit `/check` is only available with the Local harness.".into(),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        let Some(raw) = mode else {
            self.toggle_post_edit_check(cx);
            return;
        };
        let lower = raw.trim().to_ascii_lowercase();
        match lower.as_str() {
            "off" | "none" | "disable" => {
                self.post_edit_check_override = Some("off".into());
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Post-edit check disabled for this project.".into(),
                    is_error: false,
                });
            }
            "lsp" => {
                self.post_edit_check_override = Some("lsp".into());
                self.blocks.push(ChatBlock::StatusNote {
                    text: "Post-edit check set to LSP diagnostics (lazily starts matching language servers and enables warm outlines & `lsp` navigation).".into(),
                    is_error: false,
                });
            }
            "auto" => {
                if let Some(cmd) = self.cached_post_edit_detected.clone() {
                    self.post_edit_check_override = Some(cmd.clone());
                    self.blocks.push(ChatBlock::StatusNote {
                        text: format!("Post-edit check set to `{cmd}`."),
                        is_error: false,
                    });
                } else {
                    self.blocks.push(ChatBlock::StatusNote {
                        text: "No shell checker auto-detected; try `/check lsp` or set `post_edit_check` in `.entropy/config.toml`.".into(),
                        is_error: false,
                    });
                }
            }
            _ => {
                self.post_edit_check_override = Some(raw.trim().to_string());
                self.blocks.push(ChatBlock::StatusNote {
                    text: format!("Post-edit check set to `{}`.", raw.trim()),
                    is_error: false,
                });
            }
        }
        self.scroll_if_following();
        cx.notify();
    }

    pub(super) fn handle_doctor_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pid) = self.selected_project.clone() else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Select a project first to run `/doctor`.".into(),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        };
        let app = self.backend.app.clone();
        let chat_id = self.active_session.clone();
        let ctx_win = self.selected_model.as_deref().and_then(|mid| {
            app.loaded(mid).map(|(_, ctx)| ctx)
        });
        let my_chat = self.chat_gen;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                superviser_backend::doctor::audit_project(&app, &pid, chat_id.as_deref(), ctx_win)
                    .map(|r| r.to_markdown())
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .unwrap_or_else(|e| Err(format!("Audit task failed: {e}")));
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update_in(cx, |this, _window, cx| {
                    if this.chat_gen != my_chat {
                        return;
                    }
                    match res {
                        Ok(md) => {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: md,
                                is_error: false,
                            });
                        }
                        Err(err) => {
                            this.blocks.push(ChatBlock::StatusNote {
                                text: format!("`/doctor` audit failed: {err}"),
                                is_error: true,
                            });
                        }
                    }
                    this.scroll_if_following();
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn handle_review_command(
        &mut self,
        arg: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Fresh-context `/review` is available in built-in Entropy chats.".into(),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        let Some(pid) = self.selected_project.clone() else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Select a project first to run `/review`.".into(),
                is_error: false,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        };
        let Some(model_id) = self.selected_model.clone() else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Select and load a model first to run `/review`.".into(),
                is_error: true,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        };
        if self.backend.app.loaded(&model_id).is_none() {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Load the selected model first to run `/review`.".into(),
                is_error: true,
            });
            self.scroll_if_following();
            cx.notify();
            return;
        }
        let app = self.backend.app.clone();
        let chat_id = self.active_session.clone();
        let arg_owned = arg.trim().to_string();
        let my_chat = self.chat_gen;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = superviser_backend::agent::run_fresh_review(
                &app,
                &pid,
                chat_id.as_deref(),
                &model_id,
                &arg_owned,
            )
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        self.show_toast(
            "Running independent fresh-context diff review…".into(),
            None,
            cx,
        );
        self.blocks.push(ChatBlock::StatusNote {
            text: "Started fresh-context read-only diff review (author prose stripped). Watch live progress in the Subagents drawer…".into(),
            is_error: false,
        });
        self.scroll_if_following();
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = match rx.await {
                Ok(r) => r,
                Err(_) => Err("Review sub-agent was interrupted unexpectedly.".into()),
            };
            let _ = this.update_in(cx, |this, _window, cx| {
                if this.chat_gen != my_chat {
                    return;
                }
                match result {
                    Ok(review) => {
                        let header = format!(
                            "### Fresh Code Review — {}\n\n{}",
                            review.target_label,
                            review.report.trim()
                        );
                        this.blocks.push(ChatBlock::StatusNote {
                            text: header,
                            is_error: false,
                        });
                        this.show_toast("Fresh diff review complete.".into(), None, cx);
                    }
                    Err(err) => {
                        this.blocks.push(ChatBlock::StatusNote {
                            text: format!("`/review` failed: {err}"),
                            is_error: true,
                        });
                    }
                }
                this.scroll_if_following();
                cx.notify();
            });
        })
        .detach();
    }
    pub(super) fn handle_export_command(&mut self, arg: &str, cx: &mut Context<Self>) {
        let trimmed = arg.trim();
        let (format, path) = if trimmed.is_empty() {
            (superviser_backend::agent::ChatExportFormat::Markdown, None)
        } else {
            let mut parts = trimmed.splitn(2, char::is_whitespace);
            let first = parts.next().unwrap_or("");
            let rest = parts.next().map(str::trim).filter(|s| !s.is_empty());
            if let Some(fmt) = superviser_backend::agent::ChatExportFormat::parse(first) {
                (fmt, rest.map(str::to_string))
            } else if trimmed.ends_with(".json") {
                (
                    superviser_backend::agent::ChatExportFormat::Json,
                    Some(trimmed.to_string()),
                )
            } else {
                (
                    superviser_backend::agent::ChatExportFormat::Markdown,
                    Some(trimmed.to_string()),
                )
            }
        };
        self.export_current_chat(format, path, cx);
    }

    pub(super) fn export_current_chat(
        &mut self,
        format: superviser_backend::agent::ChatExportFormat,
        target_path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.engine != ChatEngine::Builtin {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Session transcript export (`/export`) is available in the built-in Entropy harness.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        }
        let (Some(pid), Some(sid)) = (self.selected_project.clone(), self.active_session.clone())
        else {
            self.blocks.push(ChatBlock::StatusNote {
                text: "Start a chat first before exporting.".into(),
                is_error: false,
            });
            cx.notify();
            return;
        };
        let app = self.backend.app.clone();
        let my_chat = self.chat_gen;
        let project_root = app
            .effective_chat_root(&pid, Some(&sid))
            .or_else(|| app.project(&pid).map(|p| p.main().to_path_buf()));
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = superviser_backend::agent::export_chat(
                &app,
                &pid,
                &sid,
                format,
                target_path.as_deref(),
            )
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.chat_gen != my_chat {
                    return;
                }
                match res {
                    Ok((dest, bytes)) => {
                        let rel = project_root
                            .as_ref()
                            .and_then(|root| std::fs::canonicalize(root).ok())
                            .and_then(|canon| dest.strip_prefix(&canon).ok().map(std::path::Path::to_path_buf))
                            .unwrap_or_else(|| dest.clone());
                        let display = rel.display().to_string();
                        this.blocks.push(ChatBlock::StatusNote {
                            text: format!(
                                "Exported {} transcript to `{display}` ({bytes} bytes, secrets masked).",
                                format.label()
                            ),
                            is_error: false,
                        });
                        this.show_toast(format!("Exported {display}"), None, cx);
                    }
                    Err(err) => {
                        this.blocks.push(ChatBlock::StatusNote {
                            text: format!("`/export` failed: {err}"),
                            is_error: true,
                        });
                    }
                }
                this.scroll_if_following();
                cx.notify();
            });
        })
        .detach();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LocalSlashCommand {
    Plan,
    Desk,
    Voice,
    Goal { arg: String },
    Tools { arg: String },
    Minimal { arg: String },
    Context,
    Check(Option<String>),
    Review { arg: String },
    Doctor,
    Shell { arg: String },
    WebSearch { arg: String },
    Tasks,
    PrWatch { arg: String },
    Memory { arg: String },
    Learn { focus: Option<String> },
    Undo,
    Redo,
    Trust { arg: String },
    Mcp { arg: String },
    Import { arg: String },
    Compact { focus: Option<String> },
    Export { arg: String },
    Handoff { goal: String },
    EditMode { arg: String },
    Agent { arg: String },
    Fork,
    Secret { arg: String },
    SideChat { question: String },
    Clear,
    NewSkill { name_hint: String, goal_hint: String },
    Skills { open_always: bool },
}

pub(super) fn parse_local_slash_command(text: &str) -> Option<LocalSlashCommand> {
    let after_slash = text.trim().strip_prefix('/')?;
    let (cmd_raw, rest) = match after_slash.split_once(char::is_whitespace) {
        Some((c, r)) => (c.trim(), r.trim()),
        None => (after_slash.trim(), ""),
    };
    let cmd = cmd_raw.to_ascii_lowercase();
    match cmd.as_str() {
        "plan" | "readonly" => Some(LocalSlashCommand::Plan),
        "desk" | "office" => Some(LocalSlashCommand::Desk),
        "voice" | "voice-live" | "listen" => Some(LocalSlashCommand::Voice),
        "goal" => Some(LocalSlashCommand::Goal {
            arg: rest.to_string(),
        }),
        "tools" | "toolset" | "tool-preset" => Some(LocalSlashCommand::Tools {
            arg: rest.to_string(),
        }),
        "minimal" | "bash-only" | "bashonly" => Some(LocalSlashCommand::Minimal {
            arg: rest.to_string(),
        }),
        "context" => Some(LocalSlashCommand::Context),
        "check" | "verify" => Some(LocalSlashCommand::Check(
            (!rest.is_empty()).then(|| rest.to_string()),
        )),
        "review" | "diff-review" => Some(LocalSlashCommand::Review {
            arg: rest.to_string(),
        }),
        "doctor" | "audit" | "prompt-audit" => Some(LocalSlashCommand::Doctor),
        "shell" | "pshell" | "persistent-shell" => Some(LocalSlashCommand::Shell {
            arg: rest.to_string(),
        }),
        "web-search" | "websearch" | "search" => Some(LocalSlashCommand::WebSearch {
            arg: rest.to_string(),
        }),
        "tasks" | "todo" => Some(LocalSlashCommand::Tasks),
        "watch-pr" | "pr-watch" | "pr" => Some(LocalSlashCommand::PrWatch {
            arg: rest.to_string(),
        }),
        "unwatch-pr" => Some(LocalSlashCommand::PrWatch {
            arg: "unwatch".into(),
        }),
        "memory" | "remember" => Some(LocalSlashCommand::Memory {
            arg: rest.to_string(),
        }),
        "learn" => Some(LocalSlashCommand::Learn {
            focus: (!rest.is_empty()).then(|| rest.to_string()),
        }),
        "undo" => Some(LocalSlashCommand::Undo),
        "redo" => Some(LocalSlashCommand::Redo),
        "trust" => Some(LocalSlashCommand::Trust {
            arg: rest.to_string(),
        }),
        "mcp" => Some(LocalSlashCommand::Mcp {
            arg: rest.to_string(),
        }),
        "import" => Some(LocalSlashCommand::Import {
            arg: rest.to_string(),
        }),
        "compact" | "summarize" => Some(LocalSlashCommand::Compact {
            focus: (!rest.is_empty()).then(|| rest.to_string()),
        }),
        "export" => Some(LocalSlashCommand::Export {
            arg: rest.to_string(),
        }),
        "handoff" => Some(LocalSlashCommand::Handoff {
            goal: rest.to_string(),
        }),
        "edit-mode" | "editmode" => Some(LocalSlashCommand::EditMode {
            arg: rest.to_string(),
        }),
        "agent" | "agents" => Some(LocalSlashCommand::Agent {
            arg: rest.to_string(),
        }),
        "fork" | "branch" => Some(LocalSlashCommand::Fork),
        "secret" => Some(LocalSlashCommand::Secret {
            arg: rest.to_string(),
        }),
        "btw" | "side" => Some(LocalSlashCommand::SideChat {
            question: rest.to_string(),
        }),
        "clear" => Some(LocalSlashCommand::Clear),
        "new-skill" | "create-skill" | "skill-create" => {
            let (name_hint, goal_hint) = match rest.split_once(char::is_whitespace) {
                Some((n, g)) => (n.trim(), g.trim()),
                None => (rest, ""),
            };
            Some(LocalSlashCommand::NewSkill {
                name_hint: name_hint.to_string(),
                goal_hint: goal_hint.to_string(),
            })
        }
        "skills" => {
            if let Some(rest_after_import) = rest
                .strip_prefix("import")
                .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
            {
                let arg = if rest_after_import.trim().is_empty() {
                    "skills".to_string()
                } else {
                    format!("skills {}", rest_after_import.trim())
                };
                Some(LocalSlashCommand::Import { arg })
            } else {
                Some(LocalSlashCommand::Skills { open_always: true })
            }
        }
        "" => Some(LocalSlashCommand::Skills { open_always: false }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_local_slash_commands_and_ignores_skills_or_plain_text() {
        assert_eq!(parse_local_slash_command("/plan"), Some(LocalSlashCommand::Plan));
        assert_eq!(parse_local_slash_command("/READONLY"), Some(LocalSlashCommand::Plan));
        assert_eq!(
            parse_local_slash_command("/goal ship v0.12.0"),
            Some(LocalSlashCommand::Goal {
                arg: "ship v0.12.0".into(),
            })
        );
        assert_eq!(
            parse_local_slash_command("/goal clear"),
            Some(LocalSlashCommand::Goal {
                arg: "clear".into(),
            })
        );
        assert_eq!(
            parse_local_slash_command("/minimal on"),
            Some(LocalSlashCommand::Minimal { arg: "on".into() })
        );
        assert_eq!(
            parse_local_slash_command("/bash-only"),
            Some(LocalSlashCommand::Minimal { arg: String::new() })
        );
        assert_eq!(parse_local_slash_command("/context"), Some(LocalSlashCommand::Context));
        assert_eq!(parse_local_slash_command("/check"), Some(LocalSlashCommand::Check(None)));
        assert_eq!(
            parse_local_slash_command("/check lsp"),
            Some(LocalSlashCommand::Check(Some("lsp".into())))
        );
        assert_eq!(parse_local_slash_command("/verify"), Some(LocalSlashCommand::Check(None)));
        assert_eq!(
            parse_local_slash_command("/review"),
            Some(LocalSlashCommand::Review { arg: String::new() })
        );
        assert_eq!(
            parse_local_slash_command("/review HEAD~1 check safety"),
            Some(LocalSlashCommand::Review {
                arg: "HEAD~1 check safety".into(),
            })
        );
        assert_eq!(parse_local_slash_command("/doctor"), Some(LocalSlashCommand::Doctor));
        assert_eq!(parse_local_slash_command("/audit"), Some(LocalSlashCommand::Doctor));
        assert_eq!(
            parse_local_slash_command("/memory"),
            Some(LocalSlashCommand::Memory { arg: String::new() })
        );
        assert_eq!(
            parse_local_slash_command("/memory always run cargo fmt"),
            Some(LocalSlashCommand::Memory {
                arg: "always run cargo fmt".into(),
            })
        );
        assert_eq!(
            parse_local_slash_command("/learn"),
            Some(LocalSlashCommand::Learn { focus: None })
        );
        assert_eq!(
            parse_local_slash_command("/learn build quirks"),
            Some(LocalSlashCommand::Learn {
                focus: Some("build quirks".into()),
            })
        );
        assert_eq!(parse_local_slash_command("/undo"), Some(LocalSlashCommand::Undo));
        assert_eq!(parse_local_slash_command("/redo"), Some(LocalSlashCommand::Redo));
        assert_eq!(
            parse_local_slash_command("/trust revoke"),
            Some(LocalSlashCommand::Trust {
                arg: "revoke".into(),
            })
        );
        assert_eq!(
            parse_local_slash_command("/mcp auth github"),
            Some(LocalSlashCommand::Mcp {
                arg: "auth github".into(),
            })
        );
        assert_eq!(
            parse_local_slash_command("/shell"),
            Some(LocalSlashCommand::Shell { arg: String::new() })
        );
        assert_eq!(
            parse_local_slash_command("/shell reset"),
            Some(LocalSlashCommand::Shell {
                arg: "reset".into(),
            })
        );
        assert_eq!(
            parse_local_slash_command("/web-search brave"),
            Some(LocalSlashCommand::WebSearch {
                arg: "brave".into(),
            })
        );
        assert_eq!(parse_local_slash_command("/tasks"), Some(LocalSlashCommand::Tasks));
        assert_eq!(
            parse_local_slash_command("/watch-pr auto-fix new-thread"),
            Some(LocalSlashCommand::PrWatch {
                arg: "auto-fix new-thread".into()
            })
        );
        assert_eq!(
            parse_local_slash_command("/unwatch-pr"),
            Some(LocalSlashCommand::PrWatch {
                arg: "unwatch".into()
            })
        );
        assert_eq!(
            parse_local_slash_command("/import claude --project --apply"),
            Some(LocalSlashCommand::Import {
                arg: "claude --project --apply".into(),
            })
        );
        assert_eq!(
            parse_local_slash_command("/compact"),
            Some(LocalSlashCommand::Compact { focus: None })
        );
        assert_eq!(
            parse_local_slash_command("/compact keep auth details"),
            Some(LocalSlashCommand::Compact {
                focus: Some("keep auth details".into()),
            })
        );
        assert_eq!(
            parse_local_slash_command("/summarize"),
            Some(LocalSlashCommand::Compact { focus: None })
        );
        assert_eq!(
            parse_local_slash_command("/export json notes/out.json"),
            Some(LocalSlashCommand::Export {
                arg: "json notes/out.json".into(),
            })
        );
        assert_eq!(
            parse_local_slash_command("/handoff implement step 2"),
            Some(LocalSlashCommand::Handoff {
                goal: "implement step 2".into(),
            })
        );
        assert_eq!(
            parse_local_slash_command("/edit-mode hashline"),
            Some(LocalSlashCommand::EditMode {
                arg: "hashline".into(),
            })
        );
        assert_eq!(
            parse_local_slash_command("/agent reviewer audit diff"),
            Some(LocalSlashCommand::Agent {
                arg: "reviewer audit diff".into(),
            })
        );
        assert_eq!(parse_local_slash_command("/fork"), Some(LocalSlashCommand::Fork));
        assert_eq!(parse_local_slash_command("/branch"), Some(LocalSlashCommand::Fork));
        assert_eq!(
            parse_local_slash_command("/new-skill lint check rust clippy"),
            Some(LocalSlashCommand::NewSkill {
                name_hint: "lint".into(),
                goal_hint: "check rust clippy".into(),
            })
        );
        assert_eq!(
            parse_local_slash_command("/skills"),
            Some(LocalSlashCommand::Skills { open_always: true })
        );
        assert_eq!(
            parse_local_slash_command("/"),
            Some(LocalSlashCommand::Skills { open_always: false })
        );
        assert_eq!(
            parse_local_slash_command("/tools lean"),
            Some(LocalSlashCommand::Tools { arg: "lean".into() })
        );
        assert_eq!(
            parse_local_slash_command("/toolset +apply_patch,-tasks"),
            Some(LocalSlashCommand::Tools {
                arg: "+apply_patch,-tasks".into(),
            })
        );
        assert_eq!(
            parse_local_slash_command("/tools"),
            Some(LocalSlashCommand::Tools { arg: String::new() })
        );
        assert_eq!(parse_local_slash_command("/my-custom-skill arg"), None);
        assert_eq!(parse_local_slash_command("hello world"), None);
    }
}
