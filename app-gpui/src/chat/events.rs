//! Backend event routing (AppEvent, AcpEvent, ChatEvent) and live block updates.

use super::*;

impl ChatWindow {
    pub(super) fn handle_app_event(
        &mut self,
        event: AppEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.creating_session
            && matches!(event, AppEvent::Acp(_) | AppEvent::Chat(_) | AppEvent::Subagent(_))
        {
            // Only buffer events that could belong to the brand-new session being created
            // (whose session ID isn't assigned yet). Non-session ACP events and events for
            // already-known background sessions must route immediately so Stop/switch/errors
            // can never drop their permissions, approvals, subagent updates, or completions.
            let is_known_session = |sid: &str| {
                self.working_since_by_session.contains_key(sid)
                    || self.sessions.iter().any(|s| s.id == sid)
                    || self.acp_live_blocks.keys().any(|(_, s)| s == sid)
                    || self.acp_bg_updates.keys().any(|(_, s)| s == sid)
            };
            let route_now = match &event {
                AppEvent::Acp(AcpEvent::ModelsUpdated { .. } | AcpEvent::Starting { .. }) => true,
                AppEvent::Acp(
                    AcpEvent::Update { session, .. }
                    | AcpEvent::Permission { session, .. }
                    | AcpEvent::GuardBlocked { session, .. }
                    | AcpEvent::Usage { session, .. }
                    | AcpEvent::State { session, .. },
                ) => is_known_session(session),
                AppEvent::Chat(
                    ChatEvent::Message { chat, .. }
                    | ChatEvent::Delta { chat, .. }
                    | ChatEvent::ToolOutput { chat, .. }
                    | ChatEvent::Approval { chat, .. }
                    | ChatEvent::UserQuestion { chat, .. }
                    | ChatEvent::UserQuestionResolved { chat, .. }
                    | ChatEvent::Usage { chat, .. }
                    | ChatEvent::Metrics { chat, .. }
                    | ChatEvent::Notice { chat, .. }
                    | ChatEvent::Tasks { chat, .. }
                    | ChatEvent::Goal { chat, .. }
                    | ChatEvent::Sources { chat, .. }
                    | ChatEvent::State { chat, .. },
                ) => is_known_session(chat),
                AppEvent::Subagent(ev) => is_known_session(&ev.parent_session),
                _ => false,
            };
            if !route_now {
                self.buffered_events.push(event);
                return;
            }
        }

        // While `show_chat` is asynchronously reading the selected session, buffer live events
        // for that session so they replay in order after the snapshot loads instead of being wiped
        // by `replay_builtin_chat` or clobbered by stale busy-state restoration.
        if self.loading_chat_gen.is_some()
            && let Some(active_sid) = self.active_session.as_deref()
        {
            let for_loading_session = match &event {
                AppEvent::Chat(
                    ChatEvent::Message { chat, .. }
                    | ChatEvent::Delta { chat, .. }
                    | ChatEvent::ToolOutput { chat, .. }
                    | ChatEvent::Usage { chat, .. }
                    | ChatEvent::Metrics { chat, .. }
                    | ChatEvent::Approval { chat, .. }
                    | ChatEvent::UserQuestion { chat, .. }
                    | ChatEvent::UserQuestionResolved { chat, .. }
                    | ChatEvent::Notice { chat, .. }
                    | ChatEvent::Tasks { chat, .. }
                    | ChatEvent::Goal { chat, .. }
                    | ChatEvent::Sources { chat, .. }
                    | ChatEvent::State { chat, .. },
                ) => self.engine == ChatEngine::Builtin && chat == active_sid,
                AppEvent::Acp(
                    AcpEvent::Update { project, session, .. }
                    | AcpEvent::Permission { project, session, .. }
                    | AcpEvent::GuardBlocked { project, session, .. }
                    | AcpEvent::Usage { project, session, .. }
                    | AcpEvent::State { project, session, .. },
                ) => {
                    self.engine.acp_backend().is_some()
                        && self.selected_project.as_deref() == Some(project.as_str())
                        && session == active_sid
                }
                _ => false,
            };
            if for_loading_session {
                self.loading_chat_events.push(event);
                return;
            }
        }

        match event {
            AppEvent::Status(_) | AppEvent::Judge => {
                self.sync_selected_model();
                cx.notify();
            }
            AppEvent::Discovery => {
                if self.engine == ChatEngine::EntropySidecar
                    && superviser_core::entropy_runtime::resolve_entropy_sidecar(Some(
                        &self.backend.app.paths,
                    ))
                    .is_none()
                {
                    self.switch_engine(ChatEngine::Builtin, window, cx);
                } else {
                    self.sync_selected_model();
                    cx.notify();
                }
            }
            AppEvent::LoadProgress { .. } => {
                self.schedule_stream_notify(cx);
            }
            AppEvent::Reasoning | AppEvent::Knowledge => {
                cx.notify();
            }
            AppEvent::Speech => {
                if self.backend.app.speech.is_recording() {
                    self.start_recording_ticker(cx);
                }
                if self.chat_mode.is_desk() && self.backend.app.speech.transcribing_progress().is_none() {
                    self.refresh_desk_files(cx);
                }
                cx.notify();
            }
            AppEvent::VoiceAssistant(ev) => {
                self.handle_voice_assistant_event(ev, window, cx);
            }
            AppEvent::Docs => {
                if self.chat_mode.is_desk() {
                    self.refresh_desk_files(cx);
                }
                self.reload_active_presentation_from_disk_if_changed(window, cx);
                cx.notify();
            }
            AppEvent::ProjectApp(ev) => {
                let matches_project = self.selected_project.as_deref()
                    == Some(match &ev {
                        superviser_backend::ProjectAppEvent::Created { project_id, .. }
                        | superviser_backend::ProjectAppEvent::Changed { project_id }
                        | superviser_backend::ProjectAppEvent::StateUpdated { project_id, .. } => {
                            project_id.as_str()
                        }
                    });
                if matches_project {
                    self.refresh_project_apps(cx);
                    match ev {
                        superviser_backend::ProjectAppEvent::Created { slug, open, .. } => {
                            if open {
                                self.open_project_app(slug, cx);
                            }
                        }
                        superviser_backend::ProjectAppEvent::StateUpdated {
                            slug,
                            source: superviser_backend::ProjectAppStateSource::Agent,
                            ..
                        } => {
                            if let Ok(host) = self.html_preview_host.try_borrow() {
                                host.notify_app_state_changed(&slug);
                            }
                        }
                        superviser_backend::ProjectAppEvent::Changed { .. }
                        | superviser_backend::ProjectAppEvent::StateUpdated { .. } => {}
                    }
                    cx.notify();
                }
            }
            AppEvent::Projects => {
                self.cached_discovered_scripts.clear();
                self.cached_global_mcp_servers = superviser_backend::list_global_mcp_servers();
                self.rebuild_project_select(window, cx);
                self.refresh_project_config_async(cx);
                self.refresh_project_scripts(cx);
                self.refresh_isolation_choices(cx);
                self.refresh_sessions(cx);
                if matches!(self.active_modal, Some(ActiveModal::NewProject { .. }))
                    && self.backend.app.container_install_status()
                        == superviser_backend::ContainerInstallStatus::Ready
                    && superviser_core::sandbox::backend(Isolation::LinuxVm)
                        .available()
                        .is_ok()
                {
                    self.new_project_isolation = Isolation::LinuxVm;
                }
                cx.notify();
            }
            AppEvent::Providers => {
                if let Some(active_sub) = self.engine.subscription()
                    && !self.backend.app.is_subscription_provider_enabled(active_sub)
                {
                    self.switch_engine(ChatEngine::Builtin, window, cx);
                } else {
                    if let Some(active_sub) = self.engine.subscription()
                        && let Some(selected) = self.provider_selected_model.get(&active_sub)
                        && self
                            .backend
                            .app
                            .is_subscription_model_hidden(active_sub, selected)
                        && let Some(first_visible) = self
                            .provider_models
                            .get(&active_sub)
                            .and_then(|list| {
                                list.iter().find(|m| {
                                    !self
                                        .backend
                                        .app
                                        .is_subscription_model_hidden(active_sub, &m.id)
                                })
                            })
                            .map(|m| m.id.clone())
                    {
                        self.provider_selected_model
                            .insert(active_sub, first_visible.clone());
                        let _ = self
                            .backend
                            .app
                            .set_subscription_model(active_sub, Some(first_visible));
                    }
                    self.refresh_sessions(cx);
                    cx.notify();
                }
            }
            AppEvent::Acp(ev) => {
                let (split_stream_hit, split_state_hit) = match &ev {
                    AcpEvent::Update { session, .. }
                    | AcpEvent::State { session, .. }
                    | AcpEvent::GuardBlocked { session, .. }
                    | AcpEvent::Usage { session, .. }
                    | AcpEvent::Permission { session, .. } => {
                        self.invalidate_session_snapshot(session);
                        let matches_split = self
                            .split_thread_pane
                            .as_ref()
                            .is_some_and(|p| p.session_id == *session);
                        (
                            matches_split && matches!(&ev, AcpEvent::Update { .. }),
                            matches_split && matches!(&ev, AcpEvent::State { .. }),
                        )
                    }
                    _ => (false, false),
                };
                self.handle_acp_event(ev, window, cx);
                if split_state_hit {
                    self.refresh_split_thread_pane(cx);
                } else if split_stream_hit {
                    self.schedule_split_pane_refresh(cx);
                }
            }
            AppEvent::Chat(ev) => {
                let split_hit = match &ev {
                    ChatEvent::Message { chat, .. }
                    | ChatEvent::Delta { chat, .. }
                    | ChatEvent::ToolOutput { chat, .. }
                    | ChatEvent::Approval { chat, .. }
                    | ChatEvent::Usage { chat, .. }
                    | ChatEvent::Notice { chat, .. }
                    | ChatEvent::Tasks { chat, .. }
                    | ChatEvent::Goal { chat, .. }
                    | ChatEvent::Sources { chat, .. }
                    | ChatEvent::State { chat, .. } => {
                        self.invalidate_session_snapshot(chat);
                        matches!(&ev, ChatEvent::Message { .. } | ChatEvent::State { .. })
                            && self.split_thread_pane.as_ref().is_some_and(|p| {
                                p.engine == ChatEngine::Builtin && p.session_id == *chat
                            })
                    }
                    _ => false,
                };
                self.handle_chat_event(ev, window, cx);
                if split_hit {
                    self.refresh_split_thread_pane(cx);
                }
            }
            AppEvent::Subagent(rec) => {
                self.invalidate_session_snapshot(&rec.parent_session);
                self.handle_subagent_event(*rec, cx);
            }
            AppEvent::PrWatch(ev) => self.handle_pr_watch_event(ev, window, cx),
            AppEvent::Thread(ev) => {
                if let ThreadEvent::MessageDelivered {
                    target_session_id, ..
                } = &ev
                {
                    self.invalidate_session_snapshot(target_session_id);
                }
                self.handle_thread_event(ev, cx);
            }
            AppEvent::Download(dl) if dl.finished => {
                self.sync_selected_model();
                cx.notify();
            }
            AppEvent::LimitPause(ev) => self.handle_limit_pause_event(ev, cx),
            AppEvent::GuardCall(_)
            | AppEvent::ProxyStats
            | AppEvent::Download(_)
            | AppEvent::Mode(_)
            | AppEvent::Automations
            | AppEvent::AppUpdate => {}
        }
    }

    pub(super) fn handle_thread_event(&mut self, event: ThreadEvent, cx: &mut Context<Self>) {
        let harness_to_engine = |key: &str| -> ChatEngine {
            match key {
                "antigravity" => ChatEngine::Subscription(SubscriptionProvider::Antigravity),
                "claude" => ChatEngine::Subscription(SubscriptionProvider::Claude),
                "codex" => ChatEngine::Subscription(SubscriptionProvider::Codex),
                "opencode-go" => ChatEngine::Subscription(SubscriptionProvider::OpenCodeGo),
                "opencode" => ChatEngine::OpenCode,
                "entropy" => ChatEngine::EntropySidecar,
                _ => ChatEngine::Builtin,
            }
        };
        match event {
            ThreadEvent::Created {
                project_id,
                session_id,
                parent_project_id,
                title,
                harness,
                role,
                worktree_branch,
                ..
            } => {
                self.refresh_sessions(cx);
                let role_lbl = role
                    .map(|r| format!(" ({})", r.label()))
                    .unwrap_or_default();
                let wt_lbl = worktree_branch
                    .as_deref()
                    .map(|b| format!(" on {b}"))
                    .unwrap_or_default();
                let project_lbl = parent_project_id
                    .filter(|parent_pid| parent_pid != &project_id)
                    .and_then(|_| self.backend.app.project(&project_id))
                    .map(|proj| format!(" in {}", proj.name))
                    .unwrap_or_default();
                self.git_notice = Some(GitNotice {
                    text: format!(
                        "Started new thread{role_lbl}{project_lbl}: \"{title}\"{wt_lbl}"
                    ),
                    url: None,
                    is_error: false,
                    thread_link: Some((project_id, session_id, harness_to_engine(&harness))),
                    thread_link_label: Some("Open Thread →".into()),
                });
                cx.notify();
            }
            ThreadEvent::MessageDelivered {
                target_project_id,
                target_session_id,
                target_harness,
                preview,
                woke_agent,
                ..
            } => {
                self.refresh_sessions(cx);
                let action = if woke_agent {
                    "Messaged & woke thread"
                } else {
                    "Posted handoff to thread"
                };
                self.git_notice = Some(GitNotice {
                    text: format!("{action}: {preview}"),
                    url: None,
                    is_error: false,
                    thread_link: Some((
                        target_project_id,
                        target_session_id,
                        harness_to_engine(&target_harness),
                    )),
                    thread_link_label: Some("Open Thread →".into()),
                });
                cx.notify();
            }
            ThreadEvent::ChildSettled {
                parent_project_id,
                parent_session_id,
                child_project_id,
                child_session_id,
                title,
                outcome,
                detail,
                ..
            } => {
                self.invalidate_session_snapshot(&parent_session_id);
                self.handle_child_settled(
                    parent_project_id,
                    parent_session_id,
                    child_project_id,
                    child_session_id,
                    title,
                    outcome,
                    detail,
                    cx,
                );
            }
        }
    }

    pub(super) fn handle_pr_watch_event(
        &mut self,
        event: PrWatchEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            PrWatchEvent::Updated(rec) => {
                if self.selected_project.as_deref() == Some(rec.project_id.as_str())
                    && let Some(gs) = &mut self.git_status
                    && gs.branch.as_deref() == Some(rec.head_ref.as_str())
                    && let Some(snap) = &rec.last_snapshot
                {
                    gs.open_pr = Some(snap.to_info());
                }
                cx.notify();
            }
            PrWatchEvent::Removed { .. } => {
                cx.notify();
            }
            PrWatchEvent::Notification {
                watch_id,
                project_id,
                session_id,
                target_session_id,
                pr_number,
                pr_url,
                title,
                body,
                is_error,
            } => {
                let spawned_new = target_session_id
                    .as_deref()
                    .is_some_and(|tid| !tid.is_empty() && tid != session_id);
                if spawned_new {
                    self.refresh_sessions(cx);
                }

                // Opt-in OS desktop notification when app is unfocused or user is in a different thread/project.
                let (sys_enabled, when_unfocused, in_other_thread) = {
                    let s = self.backend.app.settings.lock_or_recover();
                    (
                        s.pr_system_notifications,
                        s.pr_notify_when_unfocused,
                        s.pr_notify_in_other_thread,
                    )
                };
                let same_project = self.selected_project.as_deref() == Some(project_id.as_str());
                let viewing_same_thread = same_project
                    && (self.active_session.as_deref() == Some(session_id.as_str())
                        || target_session_id
                            .as_deref()
                            .is_some_and(|tid| self.active_session.as_deref() == Some(tid)));
                if superviser_backend::notify::should_send_system_notification(
                    sys_enabled,
                    when_unfocused,
                    in_other_thread,
                    window.is_window_active(),
                    viewing_same_thread,
                ) {
                    superviser_backend::notify::send_system_notification_to(
                        &title,
                        Some(&format!("PR #{pr_number}")),
                        &body,
                        is_error,
                        Some(superviser_backend::notify::NotifyTarget {
                            project_id: Some(project_id.clone()),
                            session_id: target_session_id
                                .clone()
                                .filter(|t| !t.is_empty())
                                .unwrap_or_else(|| session_id.clone()),
                        }),
                    );
                }

                let watch_engine = self
                    .backend
                    .app
                    .pr_watcher
                    .get(&watch_id)
                    .map(|w| super::git_modals::pr_watch_harness_to_engine(w.harness))
                    .unwrap_or(ChatEngine::Builtin);

                if same_project {
                    self.git_notice = Some(GitNotice {
                        text: format!("{title}: {body}"),
                        url: (!pr_url.is_empty()).then_some(pr_url),
                        is_error,
                        thread_link: if spawned_new {
                            target_session_id.map(|tid| (project_id.clone(), tid, watch_engine))
                        } else {
                            None
                        },
                        thread_link_label: Some("Open fix thread →".into()),
                    });
                    let active_matches = self.active_session.as_deref() == Some(session_id.as_str());
                    if active_matches {
                        self.blocks.push(ChatBlock::StatusNote {
                            text: format!("{title} — {body}"),
                            is_error,
                        });
                    }
                }
                cx.notify();
            }
        }
    }

    pub(super) fn handle_acp_event(
        &mut self,
        event: AcpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            AcpEvent::Starting { project, text } => {
                if self.selected_project.as_deref() == Some(project.as_str()) {
                    self.starting_note = Some(text);
                    // A new start attempt supersedes the previous attempt's error.
                    self.sessions_error = None;
                    cx.notify();
                }
            }
            AcpEvent::Update {
                project,
                session,
                update,
            } => {
                if let Some(phase) = acp_update_phase(&update) {
                    if self.working_phase_by_session.get(&session).copied() != Some(phase) {
                        self.working_phase_by_session.insert(session.clone(), phase);
                    }
                    if self.active_session.as_deref() == Some(session.as_str()) {
                        self.working_phase = phase;
                    }
                }
                if self.engine.acp_backend().is_none()
                    || self.selected_project.as_deref() != Some(project.as_str())
                    || self.active_session.as_deref() != Some(session.as_str())
                {
                    let key = (project, session.clone());
                    if self.working_since_by_session.contains_key(&session)
                        || self.acp_live_blocks.contains_key(&key)
                    {
                        let queue = self.acp_bg_updates.entry(key).or_default();
                        if queue.len() < 2000 {
                            queue.push(update);
                        }
                    }
                    return;
                }
                if matches!(
                    update["sessionUpdate"].as_str(),
                    Some("tool_call" | "tool_call_update")
                ) {
                    self.upsert_tool_call_live(&update, cx);
                } else {
                    self.apply_acp_update(&update);
                }
                self.scroll_if_following();
                self.schedule_stream_notify(cx);
            }
            AcpEvent::Permission {
                project,
                session,
                request,
                tool_call,
                options,
            } => {
                let call_id = tool_call["toolCallId"].as_str().unwrap_or("").to_string();
                let parsed_opts = parse_permission_options(&options);
                let pending = PendingApproval {
                    request_id: request.clone(),
                    options: parsed_opts,
                    tool_call: Some(tool_call.clone()),
                };
                self.record_pending_approval(&session, call_id.clone(), pending);
                if self.selected_project.as_deref() != Some(project.as_str())
                    || self.active_session.as_deref() != Some(session.as_str())
                {
                    cx.notify();
                    return;
                }
                self.upsert_tool_call_live(&tool_call, cx);
                self.reapply_pending_approvals(&session);
                self.scroll_if_following();
                cx.notify();
            }
            AcpEvent::GuardBlocked {
                project,
                session,
                tool_call_id,
                notice,
            } => {
                self.clear_pending_approval(&session, &tool_call_id);
                if self.selected_project.as_deref() != Some(project.as_str())
                    || self.active_session.as_deref() != Some(session.as_str())
                {
                    cx.notify();
                    return;
                }
                for block in &mut self.blocks {
                    if let ChatBlock::ToolCall(tc) = block
                        && tc.call_id == tool_call_id
                    {
                        tc.approval = None;
                        tc.status = "blocked by guard".into();
                    }
                }
                self.blocks.push(ChatBlock::StatusNote {
                    text: notice,
                    is_error: true,
                });
                self.scroll_if_following();
                cx.notify();
            }
            AcpEvent::ModelsUpdated {
                backend,
                models,
                current,
                reasoning_config,
                ..
            } => {
                if let Some(provider) = backend.subscription_provider() {
                    self.provider_auth_needed.insert(provider, false);
                    if !models.is_empty() {
                        self.provider_models.insert(provider, models);
                    }
                    if let Some(rcfg) = reasoning_config {
                        self.provider_reasoning_config.insert(provider, rcfg);
                    }
                    if !self.provider_selected_model.contains_key(&provider)
                        && let Some(cur) = current
                    {
                        self.provider_selected_model.insert(provider, cur);
                    }
                    if self.engine == ChatEngine::Subscription(provider) {
                        self.check_stale_pin_for_provider(provider);
                    }
                }
                cx.notify();
            }
            AcpEvent::Usage {
                project,
                session,
                used,
                size,
                prompt,
                cached,
                cache_write,
            } => {
                if self.selected_project.as_deref() == Some(project.as_str())
                    && self.active_session.as_deref() == Some(session.as_str())
                {
                    self.apply_acp_usage(used, size, prompt, cached, cache_write);
                    cx.notify();
                }
            }
            AcpEvent::State {
                project,
                session,
                busy,
                stop_reason,
                error,
            } => {
                if let Some(provider) = self.engine.subscription()
                    && self.selected_project.as_deref() == Some(project.as_str())
                    && self.active_session.as_deref() == Some(session.as_str())
                {
                    if let Some(ref err) = error {
                        if superviser_backend::acp::is_auth_required_error(err) {
                            self.provider_auth_needed.insert(provider, true);
                            self.provider_usage.remove(&provider);
                            self.provider_usage_last_failed.remove(&provider);
                        } else if is_model_unavailable_error(err) {
                            let families = self.cloud_model_families(provider);
                            let sel = self.backend.app.subscription_model_selection(provider);
                            if let Some(res) = self.resolved_cloud_model(provider) {
                                let suggested = families
                                    .iter()
                                    .find(|f| f.family_id == res.family_id)
                                    .or_else(|| families.first());
                                let (sug_fid, sug_lbl, sug_ver) = match suggested {
                                    Some(f) => (
                                        f.family_id.clone(),
                                        f.label.clone(),
                                        f.latest_version().map(|v| v.version_label.clone()),
                                    ),
                                    None => (res.family_id.clone(), res.family_label.clone(), None),
                                };
                                let pinned_lbl = sel
                                    .as_ref()
                                    .and_then(|s| s.pinned_version.as_ref())
                                    .map(|v| format!("{} {v}", res.family_label))
                                    .unwrap_or_else(|| res.raw_model_id.clone());
                                self.stale_pin_warning = Some(StalePinWarning {
                                    provider,
                                    family_id: res.family_id,
                                    family_label: res.family_label,
                                    pinned_label: pinned_lbl.clone(),
                                    suggested_family_id: sug_fid,
                                    suggested_label: sug_lbl,
                                    suggested_version_label: sug_ver,
                                    reason: format!(
                                        "Model `{pinned_lbl}` didn't respond or is no longer available on {}.",
                                        provider.label()
                                    ),
                                });
                            }
                        }
                    } else if !busy {
                        self.provider_auth_needed.insert(provider, false);
                        // Force-refresh immediately after a turn only if usage fetching is known to
                        // work for this provider; otherwise respect failure backoff so denied
                        // Keychain prompts or offline endpoints aren't hammered on every turn.
                        let force = !self.provider_usage_last_failed.contains_key(&provider);
                        self.refresh_provider_usage(provider, force, cx);
                        if stop_reason.as_deref() != Some("cancelled")
                            && self.acp_usage_updated_this_turn
                            && let Some(usage) = self.usage
                            && usage.last_real_prompt > 0
                            && let Some(res) = self.resolved_cloud_model(provider)
                        {
                            self.acp_usage_updated_this_turn = false;
                            let key = format!("sub:{}:{}", provider.id(), res.family_id);
                            self.backend
                                .app
                                .record_model_task_perf(&key, None, usage.last_real_prompt, 0);
                        }
                    }
                }
                if busy {
                    if self.selected_project.as_deref() == Some(project.as_str())
                        && self.active_session.as_deref() == Some(session.as_str())
                    {
                        self.acp_usage_updated_this_turn = false;
                    }
                    self.done_sessions.remove(&session);
                    let since = *self
                        .working_since_by_session
                        .entry(session.clone())
                        .or_insert_with(Instant::now);
                    let phase = *self
                        .working_phase_by_session
                        .entry(session.clone())
                        .or_insert(WorkingPhase::ReadingPrompt);
                    if self.selected_project.as_deref() == Some(project.as_str())
                        && self.active_session.as_deref() == Some(session.as_str())
                    {
                        self.busy = true;
                        if self.working_since.is_none() {
                            self.working_since = Some(since);
                        }
                        self.working_phase = phase;
                    }
                    cx.notify();
                } else {
                    self.working_since_by_session.remove(&session);
                    self.working_phase_by_session.remove(&session);
                    self.clear_session_approvals(&session);
                    let acp_key = (project.clone(), session.clone());
                    self.acp_live_blocks.remove(&acp_key);
                    self.acp_bg_updates.remove(&acp_key);
                    if error.is_none() && stop_reason.as_deref() != Some("cancelled") {
                        let is_active = self.selected_project.as_deref() == Some(project.as_str())
                            && self.active_session.as_deref() == Some(session.as_str());
                        if !is_active {
                            self.done_sessions.insert(session.clone());
                        }
                        self.errored_sessions.remove(&session);
                    } else if error.is_some() {
                        let is_active = self.selected_project.as_deref() == Some(project.as_str())
                            && self.active_session.as_deref() == Some(session.as_str());
                        if !is_active {
                            self.errored_sessions.insert(session.clone());
                        }
                    }
                    if self.selected_project.as_deref() == Some(project.as_str())
                        && self.active_session.as_deref() == Some(session.as_str())
                    {
                        self.finish_turn(error, stop_reason, window, cx);
                        cx.notify();
                    } else {
                        self.refresh_sessions(cx);
                        cx.notify();
                    }
                }
            }
        }
    }

    pub(super) fn handle_chat_event(
        &mut self,
        event: ChatEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ChatEvent::Message { chat, message } => {
                let mut bg_visible_change = false;
                if message["role"].as_str() == Some("assistant")
                    && message["tool_calls"].as_array().is_some_and(|a| !a.is_empty())
                {
                    if self.working_phase_by_session.get(&chat).copied()
                        != Some(WorkingPhase::RunningTool)
                    {
                        self.working_phase_by_session
                            .insert(chat.clone(), WorkingPhase::RunningTool);
                        bg_visible_change = true;
                    }
                    if self.active_session.as_deref() == Some(chat.as_str()) {
                        self.working_phase = WorkingPhase::RunningTool;
                    }
                } else if message["role"].as_str() == Some("tool") {
                    if let Some(cid) = message["tool_call_id"].as_str() {
                        let had_approval = self
                            .pending_approvals_by_session
                            .get(&chat)
                            .is_some_and(|list| list.iter().any(|(id, _)| id == cid));
                        if had_approval {
                            bg_visible_change = true;
                        }
                        self.clear_pending_approval(&chat, cid);
                    }
                    if self.working_phase_by_session.get(&chat).copied()
                        != Some(WorkingPhase::ReadingPrompt)
                    {
                        self.working_phase_by_session
                            .insert(chat.clone(), WorkingPhase::ReadingPrompt);
                        bg_visible_change = true;
                    }
                    if self.active_session.as_deref() == Some(chat.as_str()) {
                        self.working_phase = WorkingPhase::ReadingPrompt;
                    }
                }
                if self.engine != ChatEngine::Builtin
                    || self.active_session.as_deref() != Some(chat.as_str())
                {
                    if bg_visible_change && !self.sidebar_collapsed {
                        cx.notify();
                    }
                    return;
                }
                let msg_idx = self.builtin_msg_count;
                self.builtin_msg_count += 1;
                if message["role"].as_str() == Some("user")
                    && let (Some(pid), Some(sid)) =
                        (self.selected_project.clone(), self.active_session.clone())
                {
                    let app_cp = self.backend.app.clone();
                    let mine_cp = self.chat_gen;
                    let (tx_cp, rx_cp) = tokio::sync::oneshot::channel();
                    self.backend.tokio.spawn_blocking(move || {
                        let cps: HashSet<usize> = app_cp
                            .checkpoints
                            .list(&pid, &sid)
                            .into_iter()
                            .map(|c| c.msg_index)
                            .collect();
                        let can_redo = app_cp.checkpoints.can_redo(&pid, &sid);
                        let _ = tx_cp.send((cps, can_redo));
                    });
                    cx.spawn(async move |this, cx| {
                        let Ok((cps, can_redo)) = rx_cp.await else {
                            return;
                        };
                        let _ = this.update(cx, |this, cx| {
                            if this.chat_gen == mine_cp {
                                this.checkpoints = cps;
                                this.can_redo = can_redo;
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
                self.apply_builtin_message(&message, None, false, Some(msg_idx));
                if message["role"].as_str() == Some("assistant")
                    && let Some(tcs) = message["tool_calls"].as_array()
                {
                    for tc in tcs {
                        let name = tc["function"]["name"].as_str().unwrap_or("");
                        if matches!(name, "write" | "edit" | "apply_patch")
                            && let Some(cid) = tc["id"].as_str()
                        {
                            let raw_args = tc["function"]["arguments"].as_str().unwrap_or("{}");
                            let raw_input = serde_json::from_str::<Value>(raw_args)
                                .unwrap_or_else(|_| serde_json::json!({ "raw": raw_args }));
                            let synth = serde_json::json!({
                                "toolCallId": cid,
                                "name": name,
                                "title": name,
                                "kind": "edit",
                                "status": "in_progress",
                                "rawInput": raw_input,
                            });
                            self.upsert_tool_call_live(&synth, cx);
                        }
                    }
                }
                self.scroll_if_following();
                cx.notify();
            }
            ChatEvent::Delta {
                chat,
                content,
                reasoning,
            } => {
                let next_phase = if !content.is_empty() {
                    Some(WorkingPhase::Writing)
                } else if !reasoning.is_empty() {
                    Some(WorkingPhase::Thinking)
                } else {
                    None
                };
                if let Some(phase) = next_phase {
                    if self.working_phase_by_session.get(&chat).copied() != Some(phase) {
                        self.working_phase_by_session.insert(chat.clone(), phase);
                    }
                    if self.active_session.as_deref() == Some(chat.as_str()) {
                        self.working_phase = phase;
                    }
                }
                if self.engine != ChatEngine::Builtin
                    || self.active_session.as_deref() != Some(chat.as_str())
                {
                    return;
                }
                if content.is_empty() && reasoning.is_empty() {
                    // Entropy v0.8.1 emits an empty delta before re-streaming after a mid-stream
                    // disconnect or transient HTTP 200 error so partial text is cleanly cleared.
                    self.blocks.retain(|b| {
                        !matches!(
                            b,
                            ChatBlock::Thinking { key, .. } if key == "live-thought"
                        ) && !matches!(
                            b,
                            ChatBlock::Assistant { key, .. } if key == "live-text"
                        )
                    });
                    self.working_phase = WorkingPhase::ReadingPrompt;
                    self.schedule_stream_notify(cx);
                    return;
                }
                if !reasoning.is_empty() {
                    self.upsert_thought("live-thought", &reasoning, true);
                }
                if !content.is_empty() {
                    self.upsert_assistant("live-text", &content, true);
                }
                self.scroll_if_following();
                self.schedule_stream_notify(cx);
            }
            ChatEvent::ToolOutput { chat, call, chunk } => {
                if self.engine != ChatEngine::Builtin
                    || self.active_session.as_deref() != Some(chat.as_str())
                    || chunk.is_empty()
                {
                    return;
                }
                self.append_tool_output(&call, &chunk);
                self.scroll_if_following();
                self.schedule_stream_notify(cx);
            }
            ChatEvent::Approval {
                chat,
                call,
                name,
                arguments,
            } => {
                self.record_pending_approval(
                    &chat,
                    call.clone(),
                    builtin_pending_approval(call.clone(), &name, &arguments),
                );
                if self.engine != ChatEngine::Builtin
                    || self.active_session.as_deref() != Some(chat.as_str())
                {
                    cx.notify();
                    return;
                }
                self.reapply_pending_approvals(&chat);
                if matches!(name.as_str(), "write" | "edit" | "apply_patch") {
                    let raw_input = serde_json::from_str::<Value>(&arguments)
                        .unwrap_or_else(|_| serde_json::json!({ "raw": arguments }));
                    let synth = serde_json::json!({
                        "toolCallId": call,
                        "name": name,
                        "title": name,
                        "kind": "edit",
                        "status": "in_progress",
                        "rawInput": raw_input,
                    });
                    self.upsert_tool_call_live(&synth, cx);
                }
                self.scroll_if_following();
                cx.notify();
            }
            ChatEvent::Usage {
                chat,
                used,
                size,
                prompt,
                cached,
                cache_write,
                estimated,
                ..
            } => {
                if self.engine == ChatEngine::Builtin
                    && self.active_session.as_deref() == Some(chat.as_str())
                    && size > 0
                {
                    let prev = self.usage.unwrap_or_default();
                    // Preserve last real KV-cache telemetry if an intermediate pre-flight estimate arrives.
                    let (last_real_prompt, next_cached, next_cache_write, session_prompt, session_cached, session_turns) =
                        if estimated {
                            (
                                prev.last_real_prompt,
                                if cached == 0 { prev.cached } else { cached },
                                if cache_write == 0 { prev.cache_write } else { cache_write },
                                prev.session_prompt,
                                prev.session_cached,
                                prev.session_turns,
                            )
                        } else if prompt > 0 {
                            (
                                prompt,
                                cached,
                                cache_write,
                                prev.session_prompt.saturating_add(prompt),
                                prev.session_cached.saturating_add(cached),
                                prev.session_turns.saturating_add(1),
                            )
                        } else {
                            (
                                prev.last_real_prompt,
                                cached,
                                cache_write,
                                prev.session_prompt,
                                prev.session_cached,
                                prev.session_turns,
                            )
                        };
                    self.usage = Some(UsageTelemetry {
                        used,
                        size,
                        prompt,
                        cached: next_cached,
                        cache_write: next_cache_write,
                        estimated,
                        last_real_prompt,
                        session_prompt,
                        session_cached,
                        session_turns,
                    });
                    cx.notify();
                }
            }
            ChatEvent::Metrics { chat, metrics } => {
                let is_active_chat = self.active_session.as_deref() == Some(chat.as_str());
                let model_id = self
                    .selected_project
                    .as_deref()
                    .and_then(|proj| self.backend.app.chat_model(proj, &chat))
                    .or_else(|| is_active_chat.then(|| self.selected_model.clone()).flatten());
                if let Some(model_id) = model_id {
                    let proxy_tps = self
                        .backend
                        .app
                        .find_installed(&model_id)
                        .and_then(|inst| {
                            self.backend.app.proxy_stats().and_then(|snap| {
                                snap.models
                                    .iter()
                                    .find(|m| m.model.eq_ignore_ascii_case(&inst.alias))
                                    .and_then(|m| m.last_tok_per_sec.or(m.avg_tok_per_sec))
                            })
                        });
                    let decode_tps = proxy_tps.or_else(|| metrics.tokens_per_sec());
                    let total_tokens = metrics
                        .prompt_tokens
                        .saturating_add(metrics.completion_tokens);
                    self.backend.app.record_model_task_perf(
                        &model_id,
                        decode_tps,
                        total_tokens,
                        metrics.completion_tokens,
                    );
                }
                if self.engine == ChatEngine::Builtin
                    && self.active_session.as_deref() == Some(chat.as_str())
                {
                    self.session_metrics.accumulate(&metrics);
                    self.record_turn_stats(&metrics);
                    self.last_turn_metrics = Some(metrics);
                    cx.notify();
                }
            }
            ChatEvent::TurnStats {
                chat,
                msg_index,
                metrics,
            } => {
                if self.engine == ChatEngine::Builtin
                    && self.active_session.as_deref() == Some(chat.as_str())
                {
                    self.turn_stats.insert_saved(msg_index, metrics);
                    cx.notify();
                }
            }
            ChatEvent::Notice { chat, text } => {
                if self.engine == ChatEngine::Builtin
                    && self.active_session.as_deref() == Some(chat.as_str())
                {
                    self.blocks.push(ChatBlock::StatusNote {
                        text,
                        is_error: false,
                    });
                    self.scroll_if_following();
                    cx.notify();
                }
            }
            ChatEvent::UserQuestion {
                chat,
                request_id,
                questions,
            } => {
                let is_active = self.engine == ChatEngine::Builtin
                    && self.active_session.as_deref() == Some(chat.as_str());
                let queue = self
                    .pending_user_questions_by_session
                    .entry(chat.clone())
                    .or_default();
                let was_empty = queue.is_empty();
                if !queue.iter().any(|q| q.request_id == request_id) {
                    queue.push_back(ask_user_card::PendingUserQuestion::new(
                        chat, request_id, questions,
                    ));
                }
                if is_active && was_empty {
                    self.ask_user_other_input
                        .update(cx, |s, cx| s.set_value("", window, cx));
                }
                cx.notify();
            }
            ChatEvent::UserQuestionResolved { chat, request_id } => {
                let is_active = self.engine == ChatEngine::Builtin
                    && self.active_session.as_deref() == Some(chat.as_str());
                let mut front_changed = false;
                if let Some(queue) = self.pending_user_questions_by_session.get_mut(&chat) {
                    let was_front = queue.front().is_some_and(|q| q.request_id == request_id);
                    let before_len = queue.len();
                    queue.retain(|q| q.request_id != request_id);
                    front_changed = was_front && queue.len() != before_len;
                    if queue.is_empty() {
                        self.pending_user_questions_by_session.remove(&chat);
                    }
                }
                if is_active && front_changed {
                    self.sync_ask_user_input_for_active(window, cx);
                }
                cx.notify();
            }
            ChatEvent::Tasks { chat, tasks } => {
                if self.engine == ChatEngine::Builtin
                    && self.active_session.as_deref() == Some(chat.as_str())
                {
                    let was_empty = self.tasks.is_empty();
                    self.tasks = tasks;
                    if self.tasks.is_empty() {
                        self.tasks_expanded = false;
                    } else if was_empty {
                        self.tasks_expanded = true;
                    }
                    cx.notify();
                }
            }
            ChatEvent::Goal { chat, goal } => {
                if self.engine == ChatEngine::Builtin
                    && self.active_session.as_deref() == Some(chat.as_str())
                {
                    self.active_goal = goal;
                    if self.active_goal.is_none() {
                        self.goal_interrupted_recovery = false;
                    }
                    if self.show_context_popover {
                        self.refresh_prompt_context_breakdown(cx);
                    }
                    cx.notify();
                }
            }
            ChatEvent::Sources { chat, citations } => {
                if self.engine == ChatEngine::Builtin
                    && self.active_session.as_deref() == Some(chat.as_str())
                {
                    self.citations_by_msg.insert(citations.msg_index, citations);
                    self.scroll_if_following();
                    cx.notify();
                }
            }
            ChatEvent::State { chat, busy, error } => {
                if !busy {
                    let removed = self.pending_user_questions_by_session.remove(&chat);
                    if removed.is_some()
                        && self.engine == ChatEngine::Builtin
                        && self.active_session.as_deref() == Some(chat.as_str())
                    {
                        self.ask_user_other_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                    }
                }
                if busy {
                    self.done_sessions.remove(&chat);
                    let since = *self
                        .working_since_by_session
                        .entry(chat.clone())
                        .or_insert_with(Instant::now);
                    let phase = *self
                        .working_phase_by_session
                        .entry(chat.clone())
                        .or_insert(WorkingPhase::ReadingPrompt);
                    if self.engine == ChatEngine::Builtin
                        && self.active_session.as_deref() == Some(chat.as_str())
                    {
                        self.busy = true;
                        if self.working_since.is_none() {
                            self.working_since = Some(since);
                        }
                        self.working_phase = phase;
                    }
                    cx.notify();
                } else {
                    self.working_since_by_session.remove(&chat);
                    self.working_phase_by_session.remove(&chat);
                    self.clear_session_approvals(&chat);
                    let is_active = self.engine == ChatEngine::Builtin
                        && self.active_session.as_deref() == Some(chat.as_str());
                    if error.is_none() {
                        if !is_active {
                            self.done_sessions.insert(chat.clone());
                        }
                        self.errored_sessions.remove(&chat);
                    } else if !is_active {
                        self.errored_sessions.insert(chat.clone());
                    }
                    if !is_active {
                        if self
                            .pending_compact
                            .as_ref()
                            .is_some_and(|(sid, _)| sid == &chat)
                        {
                            self.pending_compact = None;
                        }
                        if let Some(proj_id) = self
                            .sessions
                            .iter()
                            .find(|s| s.engine == ChatEngine::Builtin && s.id == chat)
                            .map(|s| s.project_id.clone())
                        {
                            self.refresh_builtin_project_sessions(proj_id, cx);
                        } else {
                            self.refresh_sessions(cx);
                        }
                        cx.notify();
                        return;
                    }
                    let queued_compact = if self
                        .pending_compact
                        .as_ref()
                        .is_some_and(|(sid, _)| sid == &chat)
                    {
                        self.pending_compact.take().map(|(_, focus)| focus)
                    } else {
                        None
                    };
                    let had_error = error.is_some();
                    self.finish_turn(error, None, window, cx);
                    if !had_error
                        && let Some(focus) = queued_compact
                    {
                        self.compact_current_chat_with_focus(focus, window, cx);
                    }
                    cx.notify();
                }
            }
        }
    }

    /// Coalesces high-frequency streaming delta / tool-output / split-pane repaints to ~30fps so
    /// token streams don't re-render the entire window on every chunk.
    pub(super) fn schedule_stream_notify(&mut self, cx: &mut Context<Self>) {
        if self.stream_notify_pending {
            return;
        }
        self.stream_notify_pending = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(33))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.stream_notify_pending = false;
                if this.split_pane_refresh_pending {
                    this.split_pane_refresh_pending = false;
                    this.sync_split_pane_from_live_blocks();
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn clear_file_caches(&self) {
        self.fs_probe_gen.set(self.fs_probe_gen.get().wrapping_add(1));
        self.mentioned_files_cache.borrow_mut().clear();
        self.project_file_cache.borrow_mut().clear();
        self.image_rel_cache.borrow_mut().clear();
        {
            let mut pending = self.pending_fs_probes.borrow_mut();
            pending.project_files.clear();
            pending.in_flight_project_files.clear();
            pending.mentioned_files.clear();
            pending.in_flight_mentioned_files.clear();
            pending.image_rels.clear();
            pending.in_flight_image_rels.clear();
        }
        self.visual_parts_cache.borrow_mut().clear();
        *self.turn_folds_cache.borrow_mut() = None;
        *self.turn_edit_summaries_cache.borrow_mut() = None;
        *self.context_breakdown_cache.borrow_mut() = None;
    }

    /// Returns cached whole-turn fold spans keyed by structural block topology (ignoring
    /// streaming token length so 30fps stream frames don't re-derive folds across the transcript).
    pub(super) fn turn_folds_cached(&self) -> std::sync::Arc<Vec<turn_folding::TurnFoldSpan>> {
        let key = (
            self.chat_gen,
            turn_folding::blocks_structure_fingerprint(&self.blocks),
            self.busy,
            self.tool_visibility,
        );
        if let Some((cached_key, hit)) = self.turn_folds_cache.borrow().as_ref()
            && *cached_key == key
        {
            return hit.clone();
        }
        let built = std::sync::Arc::new(turn_folding::derive_turn_folds(
            &self.blocks,
            self.busy,
            self.tool_visibility,
        ));
        *self.turn_folds_cache.borrow_mut() = Some((key, built.clone()));
        built
    }

    /// Returns cached per-turn edit summaries keyed by structural block topology so streaming
    /// text deltas don't re-scan every block on every frame.
    pub(super) fn turn_edit_summaries_cached(
        &self,
    ) -> std::sync::Arc<HashMap<usize, (usize, usize, usize, bool)>> {
        let key = (
            self.chat_gen,
            turn_folding::blocks_structure_fingerprint(&self.blocks),
        );
        if let Some((cached_key, hit)) = self.turn_edit_summaries_cache.borrow().as_ref()
            && *cached_key == key
        {
            return hit.clone();
        }
        let built = std::sync::Arc::new(Self::compute_turn_edit_summaries(&self.blocks));
        *self.turn_edit_summaries_cache.borrow_mut() = Some((key, built.clone()));
        built
    }

    pub(super) fn cached_explained_command(
        &self,
        command: &str,
    ) -> std::sync::Arc<Vec<explain::ExplainedToken>> {
        if let Some(hit) = self.explained_cmd_cache.borrow().get(command) {
            return hit.clone();
        }
        let parsed = std::sync::Arc::new(explain::parse_command(command));
        let mut cache = self.explained_cmd_cache.borrow_mut();
        if cache.len() >= 256 {
            cache.clear();
        }
        cache.insert(command.to_string(), parsed.clone());
        parsed
    }

    /// Pure read-only lookup for project-relative image path during `render()`.
    /// Cache misses are queued and resolved asynchronously in `flush_pending_fs_probes`.
    pub(super) fn cached_project_relative_image_path(
        &self,
        raw: &str,
        project_root: &std::path::Path,
    ) -> Option<String> {
        let key = (raw.to_string(), project_root.to_path_buf());
        if let Some(hit) = self.image_rel_cache.borrow().get(&key) {
            return hit.clone();
        }
        let mut pending = self.pending_fs_probes.borrow_mut();
        if !pending.in_flight_image_rels.contains(&key) {
            pending.image_rels.insert(key);
        }
        None
    }

    pub(super) fn cached_visual_parts(
        &self,
        block_id: usize,
        text: &str,
    ) -> std::sync::Arc<Vec<visuals::MarkdownPart>> {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        let hash = hasher.finish();
        if let Some((cached_len, cached_hash, hit)) = self.visual_parts_cache.borrow().get(&block_id)
            && *cached_len == text.len()
            && *cached_hash == hash
        {
            return hit.clone();
        }
        let parsed = std::sync::Arc::new(visuals::split_markdown_visuals(text));
        let mut cache = self.visual_parts_cache.borrow_mut();
        if cache.len() >= 256 && !cache.contains_key(&block_id) {
            cache.clear();
        }
        // Key by `block_id` so a live streaming block updates its own slot instead of evicting
        // all historical blocks' parsed visuals every ~4 seconds.
        cache.insert(block_id, (text.len(), hash, parsed.clone()));
        parsed
    }

    /// Pure read-only lookup for a project file during `render()`.
    /// Cache misses are queued and resolved asynchronously in `flush_pending_fs_probes`.
    pub(super) fn cached_project_file(&self, pid: &str, path: &str) -> Option<files::FileInfo> {
        let key = (pid.to_string(), path.to_string());
        if let Some(hit) = self.project_file_cache.borrow().get(&key) {
            return hit.clone();
        }
        let probe_key = (pid.to_string(), self.active_session.clone(), path.to_string());
        let mut pending = self.pending_fs_probes.borrow_mut();
        if !pending.in_flight_project_files.contains(&probe_key) {
            pending.project_files.insert(probe_key);
        }
        None
    }

    /// Pure read-only lookup for backtick-mentioned project files during `render()`.
    /// Cache misses (or stale streaming revisions) are queued and resolved asynchronously in
    /// `flush_pending_fs_probes`, returning any previous cached hit immediately to avoid flicker.
    pub(super) fn cached_mentioned_files(
        &self,
        pid: &str,
        block_id: usize,
        text: &str,
    ) -> Vec<(String, files::FileInfo)> {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        let hash = hasher.finish();
        let key = (pid.to_string(), block_id);
        let prev_hit = if let Some((cached_len, cached_hash, hit)) =
            self.mentioned_files_cache.borrow().get(&key)
        {
            if *cached_len == text.len() && *cached_hash == hash {
                return hit.clone();
            }
            Some(hit.clone())
        } else {
            None
        };
        let probe_key = (pid.to_string(), self.active_session.clone(), block_id);
        let mut pending = self.pending_fs_probes.borrow_mut();
        if pending.in_flight_mentioned_files.get(&probe_key) != Some(&(text.len(), hash)) {
            pending
                .mentioned_files
                .insert(probe_key, (text.len(), hash, text.to_string()));
        }
        prev_hit.unwrap_or_default()
    }

    /// Pure read-only lookup for installed external editors during `render()`.
    /// Populates or refreshes the 60s cache off-thread via `flush_pending_fs_probes`.
    pub(super) fn cached_installed_editors(&self) -> Vec<&'static str> {
        let fresh = self
            .editors_probe_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(60));
        if !fresh {
            let mut pending = self.pending_fs_probes.borrow_mut();
            if !pending.in_flight_editors {
                pending.editors = true;
            }
        }
        self.cached_installed_editors.clone().unwrap_or_default()
    }

    /// Pure read-only resolution of the effective default code editor using the async editors cache.
    pub(super) fn cached_resolved_default_editor(&self) -> Option<&'static str> {
        let installed = self.cached_installed_editors();
        if let Some(pref) = self.backend.app.default_editor()
            && let Some(&matched) = installed.iter().find(|&&e| e == pref)
        {
            return Some(matched);
        }
        installed.into_iter().next()
    }

    /// Flushes all FS cache misses collected during `render()` in a single batched
    /// `backend.tokio.spawn_blocking` task, then notifies GPUI once when results arrive.
    pub(super) fn flush_pending_fs_probes(&self, cx: &mut Context<Self>) {
        let (project_files, mentioned_files, image_rels, probe_editors) = {
            let mut pending = self.pending_fs_probes.borrow_mut();
            if pending.project_files.is_empty()
                && pending.mentioned_files.is_empty()
                && pending.image_rels.is_empty()
                && !pending.editors
            {
                return;
            }
            let pf: Vec<ProjectFileProbeKey> = pending.project_files.drain().collect();
            for k in &pf {
                pending.in_flight_project_files.insert(k.clone());
            }
            let mf: Vec<(MentionedFilesProbeKey, MentionedFilesProbeReq)> =
                pending.mentioned_files.drain().collect();
            for (k, (len, hash, _)) in &mf {
                pending
                    .in_flight_mentioned_files
                    .insert(k.clone(), (*len, *hash));
            }
            let ir: Vec<(String, std::path::PathBuf)> = pending.image_rels.drain().collect();
            for k in &ir {
                pending.in_flight_image_rels.insert(k.clone());
            }
            let ed = pending.editors;
            if ed {
                pending.editors = false;
                pending.in_flight_editors = true;
            }
            (pf, mf, ir, ed)
        };

        let probe_gen = self.fs_probe_gen.get();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let pf_out: Vec<(ProjectFileProbeKey, Option<files::FileInfo>)> = project_files
                    .into_iter()
                    .map(|(pid, sid, path)| {
                        let found =
                            files::project_file_for_chat(&app, &pid, sid.as_deref(), &path);
                        ((pid, sid, path), found)
                    })
                    .collect();
                type MentionedFilesProbeOut = (
                    MentionedFilesProbeKey,
                    usize,
                    u64,
                    Vec<(String, files::FileInfo)>,
                );
                let mf_out: Vec<MentionedFilesProbeOut> = mentioned_files
                    .into_iter()
                    .map(|((pid, sid, block_id), (len, hash, text))| {
                        let found = files::extract_project_files_for_chat(
                            &app,
                            &pid,
                            sid.as_deref(),
                            &text,
                            6,
                        );
                        ((pid, sid, block_id), len, hash, found)
                    })
                    .collect();
                let ir_out: Vec<((String, std::path::PathBuf), Option<String>)> = image_rels
                    .into_iter()
                    .map(|(raw, root)| {
                        let resolved = attachments::project_relative_image_path(&raw, &root);
                        ((raw, root), resolved)
                    })
                    .collect();
                let editors_out = probe_editors.then(files::editors);
                (pf_out, mf_out, ir_out, editors_out)
            })
            .await;
            if let Ok(batch) = res {
                let _ = tx.send(batch);
            }
        });

        cx.spawn(async move |this, cx| {
            let Ok((pf_out, mf_out, ir_out, editors_out)) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let mut changed = false;
                if let Some(editors) = editors_out {
                    this.pending_fs_probes.borrow_mut().in_flight_editors = false;
                    this.cached_installed_editors = Some(editors);
                    this.editors_probe_at = Some(Instant::now());
                    changed = true;
                }
                if this.fs_probe_gen.get() == probe_gen {
                    {
                        let mut pending = this.pending_fs_probes.borrow_mut();
                        for (k, _) in &pf_out {
                            pending.in_flight_project_files.remove(k);
                        }
                        for (k, len, hash, _) in &mf_out {
                            if pending.in_flight_mentioned_files.get(k) == Some(&(*len, *hash)) {
                                pending.in_flight_mentioned_files.remove(k);
                            }
                        }
                        for (k, _) in &ir_out {
                            pending.in_flight_image_rels.remove(k);
                        }
                    }
                    if !pf_out.is_empty() {
                        let mut cache = this.project_file_cache.borrow_mut();
                        if cache.len() + pf_out.len() >= 512 {
                            cache.clear();
                        }
                        for ((pid, _, path), found) in pf_out {
                            cache.insert((pid, path), found);
                        }
                        changed = true;
                    }
                    if !mf_out.is_empty() {
                        let mut cache = this.mentioned_files_cache.borrow_mut();
                        if cache.len() + mf_out.len() >= 256 {
                            cache.clear();
                        }
                        for ((pid, _, block_id), len, hash, found) in mf_out {
                            cache.insert((pid, block_id), (len, hash, found));
                        }
                        changed = true;
                    }
                    if !ir_out.is_empty() {
                        let mut cache = this.image_rel_cache.borrow_mut();
                        if cache.len() + ir_out.len() >= 128 {
                            cache.clear();
                        }
                        for (k, resolved) in ir_out {
                            cache.insert(k, resolved);
                        }
                        changed = true;
                    }
                }
                if changed {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn finish_turn(
        &mut self,
        error: Option<String>,
        stop_reason: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.stream_notify_pending = false;
        // Refresh path existence & context breakdown without wiping parsed visual/mention caches
        // for unchanged historical blocks (which are content-addressed by `(block_id, len, hash)`).
        self.project_file_cache.borrow_mut().clear();
        *self.context_breakdown_cache.borrow_mut() = None;
        if let Some(sid) = &self.active_session {
            self.working_since_by_session.remove(sid);
            self.working_phase_by_session.remove(sid);
        }
        self.busy = false;
        self.working_since = None;
        self.working_phase = WorkingPhase::ReadingPrompt;
        self.seal_live_blocks();
        let cancelled = stop_reason.as_deref() == Some("cancelled");
        if cancelled {
            if !self.queued_followups.is_empty() {
                self.queue_paused = true;
            }
            self.blocks.push(ChatBlock::StatusNote {
                text: "Stopped.".into(),
                is_error: false,
            });
        }
        let had_error = error.is_some();
        if self.voice_live_turn_pending_chime {
            self.voice_live_turn_pending_chime = false;
            if !cancelled && !had_error {
                self.maybe_play_voice_chime(superviser_speech::ChimeKind::Done);
            }
        }
        if let Some(err) = error {
            if !self.queued_followups.is_empty() {
                self.queue_paused = true;
            }
            self.blocks.push(ChatBlock::StatusNote {
                text: err,
                is_error: true,
            });
        }
        if self.engine == ChatEngine::Builtin
            && let Some(pid) = self.selected_project.clone()
        {
            self.refresh_builtin_project_sessions(pid, cx);
        } else {
            self.refresh_sessions(cx);
        }
        self.refresh_git(false, cx);
        if self.show_diff_drawer {
            self.refresh_diff_drawer(cx);
        }
        if self.show_desk_drawer || self.chat_mode.is_desk() {
            self.refresh_desk_files(cx);
        }
        self.maybe_auto_refresh_preview_after_agent_pause(cx);
        self.scroll_if_following();
        if self.auto_scroll {
            let ent = cx.entity().downgrade();
            window.defer(cx, move |_, cx| {
                if let Some(v) = ent.upgrade() {
                    v.update(cx, |this, _| {
                        if this.auto_scroll {
                            this.scroll_handle.scroll_to_bottom();
                            this.last_offset_y = this.scroll_handle.offset().y;
                        }
                    });
                }
            });
        }

        // Auto-dispatch the next queued follow-up when the turn finished cleanly and queue isn't paused.
        if !cancelled && !had_error && !self.queue_paused && !self.queued_followups.is_empty() {
            let next = self.queued_followups.remove(0);
            let backup = next.clone();
            self.queued_dispatch_secrets = Some(next.secrets);
            if !self.send_or_prompt_room(
                next.raw_text,
                next.display_text,
                next.prompt_text,
                next.images,
                next.referenced_threads,
                next.pasted_texts,
                next.quotes,
                next.active_skill,
                next.model_id,
                false,
                window,
                cx,
            ) {
                if self.pending_send.is_none() {
                    self.queued_followups.insert(0, backup);
                }
                self.queue_paused = true;
            }
        }
    }

    pub(super) fn seal_live_blocks(&mut self) {
        for block in &mut self.blocks {
            match block {
                ChatBlock::Assistant { key, .. } if key == "current" || key == "live-text" => {
                    *key = format!("sealed-{}", self.next_block_id);
                    self.next_block_id += 1;
                }
                ChatBlock::Thinking { key, .. } if key == "current" || key == "live-thought" => {
                    *key = format!("sealed-{}", self.next_block_id);
                    self.next_block_id += 1;
                }
                _ => {}
            }
        }
    }

    pub(super) fn apply_acp_update(&mut self, update: &Value) {
        let kind = update["sessionUpdate"].as_str().unwrap_or("");
        match kind {
            "user_message_chunk" => {
                let raw_text = content_text(&update["content"]);
                let text = if raw_text.trim_start().starts_with(attachments::IMAGE_PATHS_HEADER) {
                    String::new()
                } else {
                    raw_text
                };
                let image = if update["content"]["type"].as_str() == Some("image") {
                    let mime = update["content"]["mimeType"]
                        .as_str()
                        .unwrap_or("image/png");
                    let data = update["content"]["data"].as_str().unwrap_or("");
                    if !data.is_empty() {
                        let id = self.alloc_image_id();
                        let att = ImageAttachment {
                            name: format!("Image {id}"),
                            mime_type: attachments::normalize_mime(mime)
                                .unwrap_or("image/png")
                                .to_string(),
                            data_base64: data.to_string(),
                            size_bytes: (data.len() * 3) / 4,
                            source_path: None,
                        };
                        Some(AttachedImage::from_attachment(id, att))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if text.is_empty() && image.is_none() {
                    return;
                }
                self.seal_live_blocks();
                let msg_id = update["messageId"].as_str().map(str::to_string);
                if let Some(ref mid) = msg_id
                    && let Some(ChatBlock::User {
                        text: existing,
                        images: existing_images,
                        ..
                    }) = self.blocks.iter_mut().find(
                        |b| matches!(b, ChatBlock::User { key: Some(k), .. } if k == mid),
                    )
                {
                    existing.push_str(&text);
                    if let Some(img_att) = image {
                        existing_images.push(img_att);
                    }
                    return;
                }
                let mut images = Vec::new();
                if let Some(img_att) = image {
                    images.push(img_att);
                }
                self.blocks.push(ChatBlock::User {
                    key: msg_id,
                    text,
                    images,
                    msg_index: None,
                    steered: false,
                });
            }
            "agent_message_chunk" => {
                let text = content_text(&update["content"]);
                let key = update["messageId"].as_str().unwrap_or("current");
                self.upsert_assistant(key, &text, false);
            }
            "agent_thought_chunk" => {
                let text = content_text(&update["content"]);
                let key = update["messageId"].as_str().unwrap_or("current");
                self.upsert_thought(key, &text, false);
            }
            "tool_call" | "tool_call_update" => {
                self.upsert_tool_call(update);
            }
            "usage_update" => {
                if let Some(u) = superviser_backend::acp::extract_acp_usage(update) {
                    self.apply_acp_usage(u.used, u.size, u.prompt, u.cached, u.cache_write);
                }
            }
            _ => {}
        }
    }

    fn apply_acp_usage(
        &mut self,
        used: Option<u64>,
        size: Option<u64>,
        prompt: Option<u64>,
        cached: Option<u64>,
        cache_write: Option<u64>,
    ) {
        let prev = self.usage.unwrap_or_default();
        let next_size = size.filter(|&s| s > 0).unwrap_or(prev.size);
        let next_used = used.unwrap_or(prev.used);
        let has_prompt_stats =
            prompt.is_some_and(|p| p > 0) || cached.is_some_and(|c| c > 0) || cache_write.is_some_and(|w| w > 0);
        if next_size == 0 && !has_prompt_stats {
            return;
        }
        let (next_prompt, last_real_prompt, next_cached, next_cache_write, session_prompt, session_cached, session_turns) =
            if let Some(p) = prompt.filter(|&p| p > 0) {
                let c = cached.unwrap_or(0);
                let w = cache_write.unwrap_or(0);
                (
                    p,
                    p,
                    c,
                    w,
                    prev.session_prompt.saturating_add(p),
                    prev.session_cached.saturating_add(c),
                    prev.session_turns.saturating_add(1),
                )
            } else if has_prompt_stats {
                (
                    prev.prompt,
                    prev.last_real_prompt,
                    cached.unwrap_or(prev.cached),
                    cache_write.unwrap_or(prev.cache_write),
                    prev.session_prompt,
                    prev.session_cached,
                    prev.session_turns,
                )
            } else {
                // Context-window-only `usage_update` ({ used, size }): keep prior KV-cache stats intact.
                (
                    prev.prompt,
                    prev.last_real_prompt,
                    prev.cached,
                    prev.cache_write,
                    prev.session_prompt,
                    prev.session_cached,
                    prev.session_turns,
                )
            };
        if has_prompt_stats {
            self.acp_usage_updated_this_turn = true;
        }
        self.usage = Some(UsageTelemetry {
            used: next_used,
            size: next_size,
            prompt: next_prompt,
            cached: next_cached,
            cache_write: next_cache_write,
            estimated: false,
            last_real_prompt,
            session_prompt,
            session_cached,
            session_turns,
        });
    }

    pub(super) fn apply_builtin_message(
        &mut self,
        message: &Value,
        replay_id: Option<String>,
        replay: bool,
        msg_index: Option<usize>,
    ) {
        let role = message["role"].as_str().unwrap_or("");
        match role {
            "user" => {
                if !replay
                    && let Some(idx) = msg_index
                    && let Some(ChatBlock::User { msg_index: slot, .. }) = self
                        .blocks
                        .iter_mut()
                        .find(|b| {
                            matches!(
                                b,
                                ChatBlock::User {
                                    key: Some(k),
                                    msg_index: None,
                                    ..
                                } if k.starts_with("__optimistic_send_")
                                    || k.starts_with("__optimistic_steer_")
                            )
                        })
                {
                    *slot = Some(idx);
                } else {
                    let (text, images) = match &message["content"] {
                        Value::String(s) => (s.clone(), Vec::new()),
                        Value::Array(parts) => {
                            let mut text_parts = Vec::new();
                            let mut images = Vec::new();
                            for part in parts {
                                match part["type"].as_str() {
                                    Some("text" | "input_text") => {
                                        let is_meta = part
                                            .get("superviser_meta")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false);
                                        if !is_meta
                                            && let Some(t) = part["text"].as_str()
                                        {
                                            text_parts.push(t);
                                        }
                                    }
                                    Some("image_url") => {
                                        let url = part["image_url"]["url"]
                                            .as_str()
                                            .or_else(|| part["image_url"].as_str());
                                        if let Some(url) = url {
                                            let id = self.alloc_image_id();
                                            if let Some(att) = ImageAttachment::from_data_url(
                                                format!("Image {id}"),
                                                url,
                                            ) {
                                                images.push(AttachedImage::from_attachment(
                                                    id, att,
                                                ));
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            (text_parts.join("\n"), images)
                        }
                        _ => (String::new(), Vec::new()),
                    };
                    self.blocks.push(ChatBlock::User {
                        key: replay_id,
                        text,
                        images,
                        msg_index,
                        steered: false,
                    });
                }
            }
            "assistant" => {
                if let Some(reasoning) = message["reasoning"].as_str()
                    && !reasoning.is_empty()
                {
                    let key = replay_id
                        .as_deref()
                        .unwrap_or("live-thought");
                    self.upsert_thought(key, reasoning, true);
                }
                let content = message["content"].as_str().unwrap_or("");
                if !content.is_empty() {
                    let key = replay_id.as_deref().unwrap_or("live-text");
                    self.upsert_assistant(key, content, true);
                    if let Some(idx) = msg_index
                        && let Some(ChatBlock::Assistant { msg_index: slot, .. }) = self
                            .blocks
                            .iter_mut()
                            .rev()
                            .find(|b| matches!(b, ChatBlock::Assistant { key: k, .. } if k == key))
                    {
                        *slot = Some(idx);
                    }
                }
                if !replay {
                    self.seal_live_blocks();
                }
                for call in message["tool_calls"].as_array().into_iter().flatten() {
                    let cid = call["id"].as_str().unwrap_or("").to_string();
                    let name = call["function"]["name"].as_str().unwrap_or("tool");
                    let args_str = call["function"]["arguments"].as_str().unwrap_or("{}");
                    let raw_input: Value =
                        serde_json::from_str(args_str).unwrap_or_else(|_| Value::Object(Default::default()));
                    let kind = match name {
                        "read" | "knowledge_read" | "git_read" => "read",
                        "memory" => {
                            let op = raw_input["action"]
                                .as_str()
                                .or_else(|| raw_input["op"].as_str())
                                .unwrap_or("read");
                            if op.eq_ignore_ascii_case("read") || op.eq_ignore_ascii_case("list") {
                                "read"
                            } else {
                                "edit"
                            }
                        }
                        "lsp" => {
                            if entropy::is_lsp_mutating_args(args_str) {
                                "edit"
                            } else {
                                "search"
                            }
                        }
                        "glob" | "grep" | "knowledge_search" | "web_search"
                        | "news_headlines" | "mcp_discover" | "mcp_resource" | "mcp_prompt" => "search",
                        "web_fetch" | "get_weather" => "fetch",
                        "write" | "edit" | "apply_patch" => "edit",
                        "bash" => "execute",
                        _ => "other",
                    };
                    let synth = serde_json::json!({
                        "toolCallId": cid,
                        "name": name,
                        "title": name,
                        "kind": kind,
                        "status": "in_progress",
                        "rawInput": raw_input,
                    });
                    self.upsert_tool_call(&synth);
                }
            }
            "tool" => {
                let cid = message["tool_call_id"].as_str().unwrap_or("");
                let display_text = tool_message_display_text(message);
                let check_text = message["content"]
                    .as_str()
                    .unwrap_or(display_text.as_str());
                let failed = check_text.starts_with("Error:")
                    || check_text.starts_with("The user declined")
                    || check_text.starts_with("Not run:");
                let synth = serde_json::json!({
                    "toolCallId": cid,
                    "status": if failed { "failed" } else { "completed" },
                    "content": [{ "type": "content", "content": { "type": "text", "text": display_text } }],
                });
                self.upsert_tool_call(&synth);
            }
            _ => {}
        }
    }

    pub(super) fn upsert_assistant(&mut self, key: &str, chunk: &str, replace: bool) {
        if let Some(ChatBlock::Assistant {
            raw_text,
            text,
            guard_notes,
            ..
        }) = self
            .blocks
            .iter_mut()
            .rev()
            .find(|b| matches!(b, ChatBlock::Assistant { key: k, .. } if k == key))
        {
            if replace {
                *raw_text = chunk.to_string();
                let (clean, notes) = split_guard_notes(raw_text);
                *text = clean;
                *guard_notes = notes;
            } else {
                // Fast path: avoid O(N^2) full-string rescanning & cloning during streaming when
                // neither the incoming chunk nor the boundary tail of `raw_text` can form `[guard]`.
                let prev_len = raw_text.len();
                raw_text.push_str(chunk);
                let boundary_start = prev_len.saturating_sub(6);
                let may_contain_guard = !guard_notes.is_empty()
                    || raw_text.as_bytes()[boundary_start..].contains(&b'[');
                if may_contain_guard {
                    let (clean, notes) = split_guard_notes(raw_text);
                    *text = clean;
                    *guard_notes = notes;
                } else {
                    text.push_str(chunk);
                }
            }
            return;
        }
        let (clean, notes) = split_guard_notes(chunk);
        if clean.trim().is_empty() && notes.is_empty() {
            return;
        }
        let id = self.next_id();
        self.blocks.push(ChatBlock::Assistant {
            id,
            key: key.to_string(),
            raw_text: chunk.to_string(),
            text: clean,
            guard_notes: notes,
            msg_index: None,
        });
    }

    pub(super) fn upsert_thought(&mut self, key: &str, chunk: &str, replace: bool) {
        if let Some(ChatBlock::Thinking { text, .. }) = self
            .blocks
            .iter_mut()
            .rev()
            .find(|b| matches!(b, ChatBlock::Thinking { key: k, .. } if k == key))
        {
            if replace {
                *text = chunk.to_string();
            } else {
                text.push_str(chunk);
            }
            return;
        }
        if chunk.is_empty() {
            return;
        }
        let id = self.next_id();
        self.blocks.push(ChatBlock::Thinking {
            id,
            key: key.to_string(),
            text: chunk.to_string(),
            open: false,
        });
    }

    pub(super) fn upsert_tool_call_live(&mut self, update: &Value, cx: &mut Context<Self>) {
        self.upsert_tool_call(update);
        let Some(call_id) = update["toolCallId"].as_str() else {
            return;
        };
        let Some(host_root) = self.project_root() else {
            return;
        };
        let preview_req = self.blocks.iter().rev().find_map(|b| {
            let ChatBlock::ToolCall(tc) = b else { return None };
            if tc.call_id != call_id || tc.kind != "edit" {
                return None;
            }
            let raw_status = tc.raw["status"].as_str().unwrap_or("");
            if matches!(raw_status, "completed" | "failed") {
                return None;
            }
            let has_embedded_diff = tc.raw["content"]
                .as_array()
                .is_some_and(|items| items.iter().any(|it| it["type"].as_str() == Some("diff")));
            if has_embedded_diff {
                return None;
            }
            let tool_name = tc.raw["name"]
                .as_str()
                .or_else(|| tc.raw["title"].as_str())
                .unwrap_or("edit")
                .to_string();
            Some((call_id.to_string(), tool_name, tc.raw["rawInput"].clone()))
        });
        let Some((call_id, tool_name, raw_input)) = preview_req else {
            return;
        };
        let (proj_hidden, proj_protected) = self
            .selected_project
            .as_deref()
            .and_then(|pid| self.backend.app.project(pid))
            .map(|proj| (proj.hidden_paths, proj.write_protected_paths))
            .unwrap_or_default();
        let mine = self.chat_gen;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let lines = tokio::task::spawn_blocking(move || {
                let loaded_cfg =
                    superviser_backend::agent::load_project_entropy_config(&host_root);
                let mut hidden = loaded_cfg.config.permissions.hidden_paths;
                for r in proj_hidden {
                    if !hidden.contains(&r) {
                        hidden.push(r);
                    }
                }
                let mut protected = loaded_cfg.config.permissions.write_protected_paths;
                for r in proj_protected {
                    if !protected.contains(&r) {
                        protected.push(r);
                    }
                }
                let path_rules = entropy::PathBoundaryRules::new(hidden, protected);
                let rules_opt = (!path_rules.is_empty()).then_some(&path_rules);
                compute_tool_diff_preview_with_rules(
                    Some(&host_root),
                    &tool_name,
                    &raw_input,
                    true,
                    rules_opt,
                )
            })
            .await
            .unwrap_or_default();
            let _ = tx.send(lines);
        });
        cx.spawn(async move |this, cx| {
            let Ok(lines) = rx.await else { return };
            if lines.is_empty() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if this.chat_gen != mine {
                    return;
                }
                if let Some(ChatBlock::ToolCall(tc)) = this
                    .blocks
                    .iter_mut()
                    .rev()
                    .find(|b| matches!(b, ChatBlock::ToolCall(tc) if tc.call_id == call_id))
                {
                    let has_embedded_diff = tc.raw["content"]
                        .as_array()
                        .is_some_and(|items| items.iter().any(|it| it["type"].as_str() == Some("diff")));
                    let raw_status = tc.raw["status"].as_str().unwrap_or("");
                    if !has_embedded_diff && !matches!(raw_status, "completed" | "failed") {
                        tc.diff = lines;
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn upsert_tool_call(&mut self, update: &Value) {
        let Some(call_id) = update["toolCallId"].as_str() else {
            return;
        };
        let proj = self
            .selected_project
            .as_deref()
            .and_then(|id| self.backend.app.project(id));
        let main_path = proj.as_ref().map(|p| match p.isolation {
            Isolation::LinuxVm => "/workspace".to_string(),
            Isolation::MacosSandbox => p.main().display().to_string(),
        });

        let existing_idx = self.blocks.iter().position(
            |b| matches!(b, ChatBlock::ToolCall(tc) if tc.call_id == call_id),
        );

        let block_idx = if let Some(idx) = existing_idx {
            idx
        } else {
            let id = self.next_id();
            self.blocks.push(ChatBlock::ToolCall(Box::new(ToolCallBlock {
                id,
                call_id: call_id.to_string(),
                kind: String::new(),
                verb: "Tool".into(),
                subject: String::new(),
                status: String::new(),
                open: false,
                diff: Vec::new(),
                output: None,
                approval: None,
                raw: Value::Object(Default::default()),
            })));
            self.blocks.len() - 1
        };

        if let ChatBlock::ToolCall(tc) = &mut self.blocks[block_idx] {
            let ToolCallBlock {
                kind,
                verb,
                subject,
                status,
                open,
                diff,
                output,
                approval,
                raw,
                ..
            } = tc.as_mut();
            // Merge non-null, non-empty fields from partial ACP updates.
            if let (Some(dst), Some(src)) = (raw.as_object_mut(), update.as_object()) {
                for (k, v) in src {
                    if v.is_null() {
                        continue;
                    }
                    if let Some(arr) = v.as_array()
                        && arr.is_empty()
                        && dst.get(k).and_then(Value::as_array).is_some_and(|a| !a.is_empty())
                    {
                        continue;
                    }
                    dst.insert(k.clone(), v.clone());
                }
            }

            let call_kind = raw["kind"].as_str().unwrap_or("");
            *kind = call_kind.to_string();
            *verb = tool_verb(call_kind, raw);
            *subject = tool_subject(call_kind, raw, main_path.as_deref());

            let raw_status = raw["status"].as_str().unwrap_or("");
            if raw_status == "completed" || raw_status == "failed" {
                *approval = None;
            } else if approval.is_none()
                && let Some(sid) = self.active_session.as_deref()
                && let Some(pending) = self
                    .pending_approvals_by_session
                    .get(sid)
                    .and_then(|list| list.iter().find(|(cid, _)| cid == call_id))
                    .map(|(_, p)| p.clone())
            {
                *open = true;
                *status = "waiting for you".into();
                *approval = Some(pending);
            }
            if approval.is_none() {
                *status = match raw_status {
                    "in_progress" => "running…".into(),
                    "failed" => "failed".into(),
                    _ => String::new(),
                };
            }

            let mut new_diff = Vec::new();
            let mut texts = Vec::new();
            for item in raw["content"].as_array().into_iter().flatten() {
                match item["type"].as_str().unwrap_or("") {
                    "diff" => {
                        let old_t = item["oldText"].as_str().unwrap_or("");
                        let new_t = item["newText"].as_str().unwrap_or("");
                        new_diff.extend(compute_diff(old_t, new_t));
                    }
                    "content" => {
                        let t = content_text(&item["content"]);
                        if !t.is_empty() {
                            texts.push(t);
                        }
                    }
                    _ => {}
                }
            }
            let joined_output = (!texts.is_empty()).then(|| texts.join("\n"));
            if !new_diff.is_empty() {
                *diff = new_diff;
            } else if diff.is_empty() && call_kind == "edit" {
                let raw_in = &raw["rawInput"];
                let tool_name = raw["name"]
                    .as_str()
                    .or_else(|| raw["title"].as_str())
                    .unwrap_or("edit");
                // Fast in-memory diff preview (never blocks the UI thread with disk I/O);
                // live pre-approval calls enrich this asynchronously via `upsert_tool_call_live`.
                let preview = compute_tool_diff_preview(None, tool_name, raw_in, false);
                if !preview.is_empty() {
                    *diff = preview;
                } else if tool_name == "lsp"
                    && let Some(out) = joined_output.as_deref()
                {
                    *diff = parse_tool_output_unified_diff(out);
                }
            }
            *output = joined_output;
        }
    }

    pub(super) fn append_tool_output(&mut self, call_id: &str, chunk: &str) {
        const MAX_LIVE_BYTES: usize = 24 * 1024;
        const TRUNC_BANNER: &str = "… (earlier output truncated while running) …\n";
        const TAIL_BUDGET: usize = MAX_LIVE_BYTES - TRUNC_BANNER.len();
        for block in self.blocks.iter_mut().rev() {
            if let ChatBlock::ToolCall(tc) = block
                && tc.call_id == call_id
            {
                let buf = tc.output.get_or_insert_with(String::new);
                buf.push_str(chunk);
                if buf.len() > MAX_LIVE_BYTES {
                    let mut cut = buf.len() - TAIL_BUDGET;
                    while cut < buf.len() && !buf.is_char_boundary(cut) {
                        cut += 1;
                    }
                    let tail = buf[cut..].to_string();
                    *buf = format!("{TRUNC_BANNER}{tail}");
                }
                break;
            }
        }
    }

    pub(super) fn toggle_block_open(&mut self, block_id: usize, cx: &mut Context<Self>) {
        for block in &mut self.blocks {
            match block {
                ChatBlock::Thinking { id, open, .. } if *id == block_id => *open = !*open,
                ChatBlock::ToolCall(tc) if tc.id == block_id => tc.open = !tc.open,
                ChatBlock::Compaction { id, open, .. } if *id == block_id => *open = !*open,
                _ => {}
            }
        }
        cx.notify();
    }

    pub(super) fn toggle_work_group(&mut self, group_id: usize, cx: &mut Context<Self>) {
        if !self.expanded_work_groups.remove(&group_id) {
            self.expanded_work_groups.insert(group_id);
            // If this group consists of a single Thinking block, open it immediately so
            // clicking the hammer header reveals the thought in 1 click instead of 2.
            if let Some(start) = self
                .blocks
                .iter()
                .position(|b| work_group_id(b) == Some(group_id))
            {
                let next_is_work = self.blocks.get(start + 1).is_some_and(is_work_block);
                if !next_is_work
                    && let ChatBlock::Thinking { open, .. } = &mut self.blocks[start]
                {
                    *open = true;
                }
            }
        }
        cx.notify();
    }

    pub(super) fn toggle_cli_group(&mut self, cli_group_id: usize, cx: &mut Context<Self>) {
        if !self.expanded_cli_groups.remove(&cli_group_id) {
            self.expanded_cli_groups.insert(cli_group_id);
        }
        cx.notify();
    }

    pub(super) fn model_name(&self, id: &str) -> String {
        self.backend
            .app
            .find_installed(id)
            .map(|m| m.model.name)
            .unwrap_or_else(|| id.to_string())
    }

}
