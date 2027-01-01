//! Keyboard navigation, focus handling, slash-command routing, and modal/popout state.

use super::*;

impl ChatWindow {
    pub fn focus_composer(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_session.is_some() || self.draft_open || self.selected_project.is_some() {
            self.composer.update(cx, |s, cx| s.focus(window, cx));
        } else {
            self.focus_handle.focus(window, cx);
        }
    }

    pub(super) fn sync_session_focus_handles(&mut self, cx: &mut Context<Self>) {
        let valid: HashSet<(&str, &str)> = self
            .sessions
            .iter()
            .map(|s| (s.project_id.as_str(), s.id.as_str()))
            .collect();
        self.session_focus_handles
            .retain(|(pid, id), _| valid.contains(&(pid.as_str(), id.as_str())));
        for s in &self.sessions {
            self.session_focus_handles
                .entry((s.project_id.clone(), s.id.clone()))
                .or_insert_with(|| cx.focus_handle());
        }
    }

    pub(super) fn is_archived(&self, project_id: &str, session_id: &str) -> bool {
        self.archived
            .contains(&(project_id.to_string(), session_id.to_string()))
    }

    pub(super) fn snooze_wake_at(&self, project_id: &str, session_id: &str) -> Option<u64> {
        let wake = self
            .snoozed
            .get(&(project_id.to_string(), session_id.to_string()))
            .copied()?;
        (wake > now_unix_secs()).then_some(wake)
    }

    pub(super) fn is_snoozed(&self, project_id: &str, session_id: &str) -> bool {
        self.snooze_wake_at(project_id, session_id).is_some()
    }

    pub(super) fn is_pinned(&self, project_id: &str, session_id: &str) -> bool {
        self.pinned
            .contains(&(project_id.to_string(), session_id.to_string()))
    }

    /// Returns `true` when an inactive thread currently has an unsent draft in its composer state.
    pub(super) fn session_has_unsent_draft(&self, project_id: &str, session_id: &str) -> bool {
        if self.active_session.as_deref() == Some(session_id)
            && self.selected_project.as_deref() == Some(project_id)
        {
            return false;
        }
        self.thread_ui_states
            .get(&(Some(project_id.to_string()), Some(session_id.to_string())))
            .is_some_and(|st| {
                !st.draft_text.trim().is_empty()
                    || !st.pending_images.is_empty()
                    || !st.pending_referenced_threads.is_empty()
                    || !st.pending_pasted_texts.is_empty()
                    || !st.pending_quotes.is_empty()
                    || !st.pending_secrets.is_empty()
            })
    }

    /// Records a deliberate user sidebar action so the Sidebar Shift Guard doesn't swallow
    /// subsequent clicks caused by the user's own archive/pin/filter action.
    pub(super) fn mark_sidebar_user_action(&mut self) {
        self.last_sidebar_user_action_at = Some(Instant::now());
        self.last_sidebar_shift_at.set(None);
    }

    /// Returns `true` when a background sidebar reorder happened within the last 500ms without
    /// a deliberate user sidebar action, protecting against accidental clicks on shifted rows.
    pub(super) fn sidebar_click_guarded(&self) -> bool {
        const SHIFT_GUARD_MS: u64 = 500;
        self.last_sidebar_shift_at
            .get()
            .is_some_and(|t| t.elapsed() < Duration::from_millis(SHIFT_GUARD_MS))
    }

    /// Opens the `n`-th visible non-archived, non-snoozed sidebar thread (0-based, for `⌘1`–`⌘9`),
    /// matching the exact top-to-bottom visual row order (Pinned → Active → expanded Working shelf).
    pub(super) fn jump_to_visible_thread_index(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let visible = self.visible_sessions(cx);
        let Some(target) = visible
            .into_iter()
            .filter(|s| {
                !self.is_archived(&s.project_id, &s.id) && !self.is_snoozed(&s.project_id, &s.id)
            })
            .nth(idx)
        else {
            return false;
        };
        self.cmd_held = false;
        self.open_sidebar_menu_session = None;
        self.close_all_header_popovers();
        self.mark_sidebar_user_action();
        self.sidebar_list_view
            .read(cx)
            .scroll_to_session(&target.project_id, &target.id);
        let already_open = self.selected_project.as_deref() == Some(target.project_id.as_str())
            && self.active_session.as_deref() == Some(target.id.as_str())
            && self.engine == target.engine;
        if !already_open {
            self.open_session(target.project_id, target.id, target.engine, window, cx);
        } else {
            cx.notify();
        }
        true
    }

    pub(super) fn handle_jump_to_thread_action(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_blocking_modal()
            || self.git_panel.is_some()
            || self.skill_editor.is_some()
            || self.renaming_session.is_some()
        {
            return;
        }
        self.jump_to_visible_thread_index(idx, window, cx);
    }

    pub(super) fn toggle_pin_chat(
        &mut self,
        project_id: String,
        session_id: String,
        cx: &mut Context<Self>,
    ) {
        self.mark_sidebar_user_action();
        self.bump_sidebar_partition_gen();
        self.open_sidebar_menu_session = None;
        self.hovered_sidebar_session = None;
        self.sidebar_list_view.update(cx, |v, cx| v.clear_hover(cx));
        let key = (project_id.clone(), session_id.clone());
        let next = !self.pinned.contains(&key);
        let mut clear_archived = false;
        let mut clear_snoozed = false;
        if next {
            self.pinned.insert(key.clone());
            // Pinning an archived or snoozed thread restores it automatically.
            clear_archived = self.archived.remove(&key);
            clear_snoozed = self.snoozed.remove(&key).is_some();
        } else {
            self.pinned.remove(&key);
        }
        let pid_bg = project_id;
        let sid_bg = session_id;
        self.persist_chat_meta_async(
            "pinned state",
            move |app| {
                if clear_archived {
                    app.set_chat_archived(&pid_bg, &sid_bg, false)?;
                }
                if clear_snoozed {
                    app.set_chat_snoozed(&pid_bg, &sid_bg, None)?;
                }
                app.set_chat_pinned(&pid_bg, &sid_bg, next)?;
                Ok(())
            },
            cx,
        );
        self.show_toast(
            if next {
                "Pinned thread to top of sidebar.".into()
            } else {
                "Unpinned thread.".into()
            },
            None,
            cx,
        );
        cx.notify();
    }

    pub(super) fn session_needs_attention(&self, s: &SessionMeta) -> bool {
        self.pending_approvals_by_session
            .get(&s.id)
            .is_some_and(|v| !v.is_empty())
            || self.pending_user_questions_by_session.contains_key(&s.id)
            || self.errored_sessions.contains(&s.id)
            || self.done_sessions.contains(&s.id)
    }

    pub(super) fn session_is_active_work(&self, s: &SessionMeta) -> bool {
        self.working_since_by_session.contains_key(&s.id)
            || self
                .pending_approvals_by_session
                .get(&s.id)
                .is_some_and(|v| !v.is_empty())
            || self.pending_user_questions_by_session.contains_key(&s.id)
            || (self.active_session.as_deref() == Some(s.id.as_str())
                && self.selected_project.as_deref() == Some(s.project_id.as_str()))
    }

    pub(super) fn record_mru_session(
        &mut self,
        project_id: &str,
        session_id: &str,
        engine: ChatEngine,
    ) {
        self.mru_sessions
            .retain(|(p, s, _)| !(p == project_id && s == session_id));
        self.mru_sessions
            .insert(0, (project_id.to_string(), session_id.to_string(), engine));
        self.mru_sessions.truncate(24);
    }

    pub(super) fn switch_mru_chat(
        &mut self,
        reverse: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Keep only non-archived sessions that still exist.
        let candidates: Vec<(String, String, ChatEngine)> = self
            .mru_sessions
            .iter()
            .filter(|(p, s, _)| {
                !self.is_archived(p, s)
                    && self.sessions.iter().any(|m| m.project_id == *p && m.id == *s)
            })
            .cloned()
            .collect();
        if candidates.len() < 2 {
            // Fall back to adjacent visible chat when MRU has fewer than 2 entries.
            self.switch_adjacent_chat(if reverse { -1 } else { 1 }, window, cx);
            return;
        }
        let target = if reverse {
            candidates.last().cloned()
        } else {
            candidates
                .iter()
                .find(|(p, s, _)| {
                    !(self.selected_project.as_deref() == Some(p.as_str())
                        && self.active_session.as_deref() == Some(s.as_str()))
                })
                .cloned()
        };
        if let Some((pid, sid, engine)) = target {
            self.open_session(pid, sid, engine, window, cx);
        }
    }

    pub(super) fn refresh_sidebar_search(&mut self, cx: &mut Context<Self>) {
        self.mark_sidebar_user_action();
        self.sidebar_search_gen += 1;
        let mine = self.sidebar_search_gen;
        let query = self.sidebar_search.read(cx).value().trim().to_string();
        if query.chars().count() < 2 {
            self.sidebar_search_hits.clear();
            return;
        }
        let app = self.backend.app.clone();
        let tokio_rt = self.backend.tokio.handle().clone();
        let filter_pid = self.filter_project.clone();
        cx.spawn(async move |this, cx| {
            // Debounce full-text disk scans while typing; title/project filtering stays instant.
            cx.background_executor()
                .timer(Duration::from_millis(160))
                .await;
            let still_current = this
                .update(cx, |this, _| this.sidebar_search_gen == mine)
                .unwrap_or(false);
            if !still_current {
                return;
            }
            let (tx, rx) = tokio::sync::oneshot::channel();
            tokio_rt.spawn(async move {
                let hits = tokio::task::spawn_blocking(move || {
                    superviser_backend::agent::search_chats(&app, filter_pid.as_deref(), &query, 40)
                })
                .await
                .unwrap_or_default();
                let _ = tx.send(hits);
            });
            let Ok(hits) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.sidebar_search_gen != mine {
                    return;
                }
                this.mark_sidebar_user_action();
                this.bump_sidebar_partition_gen();
                this.sidebar_search_hits = hits
                    .into_iter()
                    .map(|(pid, hit)| ((pid, hit.chat_id.clone()), hit))
                    .collect();
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn filtered_sessions(&self, cx: &App) -> (SessionTree, SessionTree) {
        let query = self
            .sidebar_search
            .read(cx)
            .value()
            .trim()
            .to_ascii_lowercase();
        let chat_titles = (!query.is_empty()).then(|| self.backend.app.chat_titles_snapshot());
        let mut active = Vec::new();
        let mut archived = Vec::new();
        for s in &self.sessions {
            if let Some(filter_pid) = self.filter_project.as_deref()
                && s.project_id != filter_pid
            {
                continue;
            }
            if !query.is_empty() {
                let custom_title_matches = chat_titles.as_ref().is_some_and(|titles| {
                    !titles.is_empty()
                        && titles
                            .get(&format!("{}/{}", s.project_id, s.id))
                            .is_some_and(|t| t.to_ascii_lowercase().contains(&query))
                });
                let meta_matches = custom_title_matches
                    || s.title.to_ascii_lowercase().contains(&query)
                    || s.project_name.to_ascii_lowercase().contains(&query)
                    || s.engine.short_label().to_ascii_lowercase().contains(&query)
                    || s.model_name
                        .as_deref()
                        .is_some_and(|m| m.to_ascii_lowercase().contains(&query));
                let body_matches = self
                    .sidebar_search_hits
                    .contains_key(&(s.project_id.clone(), s.id.clone()));
                if !meta_matches && !body_matches {
                    continue;
                }
            }
            if self.is_archived(&s.project_id, &s.id) {
                archived.push(s.clone());
            } else {
                let passes_filter = match self.sidebar_filter {
                    SidebarFilter::All => true,
                    SidebarFilter::Active => self.session_is_active_work(s),
                    SidebarFilter::Attention => self.session_needs_attention(s),
                };
                if passes_filter {
                    active.push(s.clone());
                }
            }
        }
        if query.is_empty() {
            let spawned_by = self.backend.app.chat_parents_snapshot();
            // Grouped by project, a thread started from another project sits in its own group.
            let same_project_only = self.sidebar_group_by_project
                && self.filter_project.is_none()
                && self.sidebar_filter == SidebarFilter::All;
            (
                order_sessions_tree(active, &spawned_by, same_project_only),
                order_sessions_tree(archived, &spawned_by, same_project_only),
            )
        } else {
            (
                active.into_iter().map(|s| (s, 0)).collect(),
                archived.into_iter().map(|s| (s, 0)).collect(),
            )
        }
    }

    pub(super) fn display_session_title(&self, s: &SessionMeta) -> String {
        if let Some((_, opt)) = self
            .optimistic_chat_titles
            .get(&(s.project_id.clone(), s.id.clone()))
        {
            return opt.clone().unwrap_or_else(|| s.title.clone());
        }
        self.backend
            .app
            .chat_title(&s.project_id, &s.id)
            .unwrap_or_else(|| s.title.clone())
    }

    pub(super) fn chat_titles_snapshot_with_optimistic(
        &self,
    ) -> Arc<HashMap<String, String>> {
        let base = self.backend.app.chat_titles_snapshot();
        if self.optimistic_chat_titles.is_empty() {
            return base;
        }
        let mut merged = (*base).clone();
        for ((pid, sid), (_, opt)) in &self.optimistic_chat_titles {
            let k = format!("{pid}/{sid}");
            match opt {
                Some(t) => {
                    merged.insert(k, t.clone());
                }
                None => {
                    merged.remove(&k);
                }
            }
        }
        Arc::new(merged)
    }

    /// Bumps the sidebar partition mutation counter so the memoized partition recomputes on next read.
    pub(super) fn bump_sidebar_partition_gen(&mut self) {
        self.sidebar_partition_gen = self.sidebar_partition_gen.wrapping_add(1);
    }

    fn sidebar_partition_fingerprint(&self, query: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.sidebar_partition_gen.hash(&mut h);
        self.list_gen.hash(&mut h);
        self.sidebar_search_gen.hash(&mut h);
        self.optimistic_title_seq.hash(&mut h);
        query.hash(&mut h);
        self.filter_project.hash(&mut h);
        self.sidebar_filter.hash(&mut h);
        self.sidebar_group_by_project.hash(&mut h);
        self.active_session.hash(&mut h);
        self.selected_project.hash(&mut h);
        self.sessions.len().hash(&mut h);
        self.archived.len().hash(&mut h);
        self.snoozed.len().hash(&mut h);
        self.pinned.len().hash(&mut h);
        self.sidebar_search_hits.len().hash(&mut h);
        self.working_since_by_session.len().hash(&mut h);
        self.errored_sessions.len().hash(&mut h);
        self.done_sessions.len().hash(&mut h);
        self.pending_user_questions_by_session.len().hash(&mut h);

        // Include order-independent XOR hashes for small dynamic state sets so even same-count
        // swaps (e.g. session A finishes while session B starts) invalidate the cache immediately.
        let xor_set = |iter: &mut dyn Iterator<Item = &String>| -> u64 {
            let mut acc = 0u64;
            for item in iter {
                let mut ih = std::collections::hash_map::DefaultHasher::new();
                item.hash(&mut ih);
                acc ^= ih.finish();
            }
            acc
        };
        let mut w_it = self.working_since_by_session.keys();
        xor_set(&mut w_it).hash(&mut h);
        let mut e_it = self.errored_sessions.iter();
        xor_set(&mut e_it).hash(&mut h);
        let mut d_it = self.done_sessions.iter();
        xor_set(&mut d_it).hash(&mut h);
        let mut q_it = self.pending_user_questions_by_session.keys();
        xor_set(&mut q_it).hash(&mut h);
        let mut appr_xor = 0u64;
        let mut appr_count = 0usize;
        for (sid, list) in &self.pending_approvals_by_session {
            if !list.is_empty() {
                appr_count += 1;
                let mut ih = std::collections::hash_map::DefaultHasher::new();
                sid.hash(&mut ih);
                appr_xor ^= ih.finish();
            }
        }
        appr_count.hash(&mut h);
        appr_xor.hash(&mut h);

        let mut pair_xor = 0u64;
        for (p, s) in &self.archived {
            let mut ih = std::collections::hash_map::DefaultHasher::new();
            (0u8, p, s).hash(&mut ih);
            pair_xor ^= ih.finish();
        }
        for (p, s) in &self.pinned {
            let mut ih = std::collections::hash_map::DefaultHasher::new();
            (1u8, p, s).hash(&mut ih);
            pair_xor ^= ih.finish();
        }
        for ((p, s), ts) in &self.snoozed {
            let mut ih = std::collections::hash_map::DefaultHasher::new();
            (2u8, p, s, ts).hash(&mut ih);
            pair_xor ^= ih.finish();
        }
        pair_xor.hash(&mut h);

        h.finish()
    }

    /// Memoized partition of filtered sessions into `(pinned, active, working, snoozed, archived,
    /// group_by_project, search_empty)` behind a mutation generation counter + state fingerprint,
    /// using the exact same rules for both sidebar rendering and keyboard navigation (`⌘1`–`⌘9`).
    pub(super) fn partition_sidebar_sessions(
        &self,
        cx: &App,
    ) -> Arc<PartitionedSidebarSessions> {
        let query = self.sidebar_search.read(cx).value().trim().to_string();
        let fp = self.sidebar_partition_fingerprint(&query);
        if let Some((cached_fp, hit)) = self.sidebar_partition_cache.borrow().as_ref()
            && *cached_fp == fp
        {
            return Arc::clone(hit);
        }

        let (all_active_sessions, archived_sessions) = self.filtered_sessions(cx);
        let search_empty = query.is_empty();
        let group_by_project = self.sidebar_group_by_project
            && search_empty
            && self.filter_project.is_none()
            && self.sidebar_filter == SidebarFilter::All;
        let use_working_shelf = !group_by_project
            && search_empty
            && self.sidebar_filter == SidebarFilter::All;
        let mut pinned_sessions: SessionTree = Vec::new();
        let mut active_sessions: SessionTree = Vec::new();
        let mut working_sessions: SessionTree = Vec::new();
        let mut snoozed_sessions: SessionTree = Vec::new();
        for (s, depth) in all_active_sessions {
            if self.is_snoozed(&s.project_id, &s.id) {
                snoozed_sessions.push((s, 0));
                continue;
            }
            let needs_attention_now = self
                .pending_approvals_by_session
                .get(&s.id)
                .is_some_and(|l| !l.is_empty())
                || self.errored_sessions.contains(&s.id);
            let is_running_now = self.working_since_by_session.contains_key(&s.id);
            if self.is_pinned(&s.project_id, &s.id) {
                pinned_sessions.push((s, 0));
            } else {
                let is_bg_working =
                    use_working_shelf && is_running_now && !needs_attention_now;
                if is_bg_working {
                    working_sessions.push((s, 0));
                } else {
                    active_sessions.push((s, depth));
                }
            }
        }
        // Order snoozed threads soonest-wake-first so upcoming items sit at the top of the shelf.
        snoozed_sessions.sort_by_key(|(s, _)| {
            self.snooze_wake_at(&s.project_id, &s.id)
                .unwrap_or(u64::MAX)
        });
        let built = Arc::new(PartitionedSidebarSessions {
            pinned: pinned_sessions,
            active: active_sessions,
            working: working_sessions,
            snoozed: snoozed_sessions,
            archived: archived_sessions,
            group_by_project,
            search_empty,
        });
        *self.sidebar_partition_cache.borrow_mut() = Some((fp, Arc::clone(&built)));
        built
    }

    pub(super) fn visible_sessions(&self, cx: &App) -> Vec<SessionMeta> {
        let part = self.partition_sidebar_sessions(cx);
        let pinned = &part.pinned;
        let active = &part.active;
        let working = &part.working;
        let snoozed = &part.snoozed;
        let archived = &part.archived;
        let group_by_project = part.group_by_project;
        let search_empty = part.search_empty;
        let mut out: Vec<SessionMeta> = Vec::with_capacity(
            pinned.len() + active.len() + working.len() + snoozed.len() + archived.len(),
        );
        // 1. Pinned threads always appear at the top.
        out.extend(pinned.iter().map(|(s, _)| s.clone()));

        // 2. Active threads in exact rendered order (grouped by project or flat).
        if group_by_project {
            let mut project_order: Vec<String> = Vec::new();
            for (s, _) in active {
                if !project_order.iter().any(|pid| pid == &s.project_id) {
                    project_order.push(s.project_id.clone());
                }
            }
            for pid in project_order {
                let has_draft_here = self.active_session.is_none()
                    && self.draft_open
                    && self.selected_project.as_deref() == Some(pid.as_str());
                if self.collapsed_projects.contains(&pid) && !has_draft_here {
                    continue;
                }
                for (s, _) in active {
                    if s.project_id == pid {
                        out.push(s.clone());
                    }
                }
            }
        } else {
            out.extend(active.iter().map(|(s, _)| s.clone()));
        }

        // 3. Working shelf (when expanded).
        let working_expanded = self.show_working_shelf
            || working
                .iter()
                .any(|(s, _)| self.active_session.as_deref() == Some(s.id.as_str()));
        if working_expanded {
            out.extend(working.iter().map(|(s, _)| s.clone()));
        }

        // 4. Snoozed shelf (when expanded or searching).
        let snoozed_expanded = self.show_snoozed
            || !search_empty
            || snoozed
                .iter()
                .any(|(s, _)| self.active_session.as_deref() == Some(s.id.as_str()));
        if snoozed_expanded {
            out.extend(snoozed.iter().map(|(s, _)| s.clone()));
        }

        // 5. Archived shelf (when expanded or searching).
        let archived_expanded = self.show_archived
            || !search_empty
            || archived
                .iter()
                .any(|(s, _)| self.active_session.as_deref() == Some(s.id.as_str()));
        if archived_expanded {
            out.extend(archived.iter().map(|(s, _)| s.clone()));
        }
        out
    }

    pub(super) fn switch_adjacent_chat(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let visible = self.visible_sessions(cx);
        if visible.len() <= 1 {
            return;
        }
        let next_idx = match (
            self.selected_project.as_deref(),
            self.active_session.as_deref(),
        ) {
            (Some(pid), Some(id)) => visible
                .iter()
                .position(|x| x.project_id == pid && x.id == id)
                .or_else(|| visible.iter().position(|x| x.id == id)),
            (None, Some(id)) => visible.iter().position(|x| x.id == id),
            _ => None,
        };
        let next_idx = match next_idx {
            Some(cur) => {
                let len = visible.len() as isize;
                ((cur as isize + delta).rem_euclid(len)) as usize
            }
            None => {
                if delta >= 0 {
                    0
                } else {
                    visible.len() - 1
                }
            }
        };
        if let Some(target) = visible.get(next_idx).cloned() {
            if self.selected_project.as_deref() == Some(target.project_id.as_str())
                && self.active_session.as_deref() == Some(target.id.as_str())
            {
                return;
            }
            self.open_session(target.project_id, target.id, target.engine, window, cx);
        }
    }

    pub(super) fn focus_adjacent_session_row(
        &self,
        current_pid: &str,
        current_id: &str,
        delta: isize,
        window: &mut Window,
        cx: &mut App,
    ) {
        let visible = self.visible_sessions(cx);
        if visible.is_empty() {
            return;
        }
        let Some(cur) = visible
            .iter()
            .position(|s| s.project_id == current_pid && s.id == current_id)
        else {
            return;
        };
        let len = visible.len() as isize;
        let next = ((cur as isize + delta).rem_euclid(len)) as usize;
        let target = &visible[next];
        self.sidebar_list_view
            .read(cx)
            .scroll_to_session(&target.project_id, &target.id);
        if let Some(fh) = self
            .session_focus_handles
            .get(&(target.project_id.clone(), target.id.clone()))
        {
            fh.focus(window, cx);
        }
    }

    pub(super) fn focus_edge_session_row(&self, first: bool, window: &mut Window, cx: &mut App) {
        let visible = self.visible_sessions(cx);
        let target = if first { visible.first() } else { visible.last() };
        if let Some(s) = target {
            self.sidebar_list_view
                .read(cx)
                .scroll_to_session(&s.project_id, &s.id);
            if let Some(fh) = self
                .session_focus_handles
                .get(&(s.project_id.clone(), s.id.clone()))
            {
                fh.focus(window, cx);
            }
        }
    }

    pub(super) fn active_slash_query(&self, cx: &App) -> Option<String> {
        if self.skill_editor.is_some() || self.show_skills_panel {
            return None;
        }
        let composer_text = self.composer.read(cx).value().to_string();
        let trimmed = composer_text.trim_start();
        if trimmed.starts_with('/') && !trimmed.contains(char::is_whitespace) {
            if self.slash_dismissed_query.as_deref() == Some(trimmed) {
                None
            } else {
                Some(trimmed.to_string())
            }
        } else if self.show_slash_menu {
            Some("/".to_string())
        } else {
            None
        }
    }

    pub(super) fn slash_menu_items(&self, query: &str) -> Vec<SlashMenuItem> {
        let q = query.trim_start_matches('/').to_ascii_lowercase();
        let mut items: Vec<SlashMenuItem> = self
            .skills
            .iter()
            .filter(|s| {
                q.is_empty()
                    || s.name.to_ascii_lowercase().contains(&q)
                    || s.description.to_ascii_lowercase().contains(&q)
            })
            .cloned()
            .map(SlashMenuItem::Skill)
            .collect();
        if q.is_empty()
            || "voice".contains(&q)
            || "voice-live".contains(&q)
            || "listen".contains(&q)
            || "hands-free".contains(&q)
        {
            items.push(SlashMenuItem::Voice);
        }
        if self.engine == ChatEngine::Builtin {
            if q.is_empty() || "plan".contains(&q) || "readonly".contains(&q) {
                items.push(SlashMenuItem::Plan);
            }
            if q.is_empty()
                || "desk".contains(&q)
                || "office".contains(&q)
                || "meeting".contains(&q)
                || "audio".contains(&q)
            {
                items.push(SlashMenuItem::Desk);
            }
            if self.selected_project.is_some()
                && (q.is_empty()
                    || "goal".contains(&q)
                    || "autonomous".contains(&q)
                    || "objective".contains(&q))
            {
                items.push(SlashMenuItem::Goal);
            }
            if self.selected_project.is_some()
                && (q.is_empty()
                    || "tools".contains(&q)
                    || "toolset".contains(&q)
                    || "preset".contains(&q)
                    || "lean".contains(&q)
                    || "apply_patch".contains(&q)
                    || "git_read".contains(&q)
                    || "swarm".contains(&q)
                    || "board".contains(&q)
                    || "chat-only".contains(&q))
            {
                items.push(SlashMenuItem::Tools);
            }
            if self.selected_project.is_some()
                && (q.is_empty()
                    || "minimal".contains(&q)
                    || "bash-only".contains(&q)
                    || "lean".contains(&q))
            {
                items.push(SlashMenuItem::Minimal);
            }
            if q.is_empty() || "context".contains(&q) || "tokens".contains(&q) {
                items.push(SlashMenuItem::Context);
            }
            if q.is_empty() || "check".contains(&q) || "verify".contains(&q) || "lsp".contains(&q) {
                items.push(SlashMenuItem::Check);
            }
            if self.selected_project.is_some()
                && (q.is_empty() || "review".contains(&q) || "diff".contains(&q))
            {
                items.push(SlashMenuItem::Review);
            }
            if self.selected_project.is_some()
                && (q.is_empty()
                    || "doctor".contains(&q)
                    || "audit".contains(&q)
                    || "prompts".contains(&q))
            {
                items.push(SlashMenuItem::Doctor);
            }
            if self.selected_project.is_some()
                && (q.is_empty()
                    || "shell".contains(&q)
                    || "persistent".contains(&q)
                    || "cwd".contains(&q))
            {
                items.push(SlashMenuItem::Shell);
            }
            if self.selected_project.is_some()
                && (q.is_empty()
                    || "web-search".contains(&q)
                    || "websearch".contains(&q)
                    || "search".contains(&q)
                    || "web".contains(&q))
            {
                items.push(SlashMenuItem::WebSearch);
            }
            if (!self.tasks.is_empty() || !q.is_empty())
                && (q.is_empty()
                    || "tasks".contains(&q)
                    || "todo".contains(&q)
                    || "checklist".contains(&q))
            {
                items.push(SlashMenuItem::Tasks);
            }
            if self.selected_project.is_some()
                && (q.is_empty() || "memory".contains(&q) || "remember".contains(&q))
            {
                items.push(SlashMenuItem::Memory);
            }
            if self.selected_project.is_some()
                && self.active_session.is_some()
                && (q.is_empty() || "learn".contains(&q) || "distill".contains(&q))
            {
                items.push(SlashMenuItem::Learn);
            }
            if self.active_session.is_some() {
                if q.is_empty() || "undo".contains(&q) {
                    items.push(SlashMenuItem::Undo);
                }
                if (self.can_redo || !q.is_empty()) && (q.is_empty() || "redo".contains(&q)) {
                    items.push(SlashMenuItem::Redo);
                }
                if q.is_empty() || "compact".contains(&q) || "summarize".contains(&q) {
                    items.push(SlashMenuItem::Compact);
                }
                if q.is_empty()
                    || "export".contains(&q)
                    || "markdown".contains(&q)
                    || "json".contains(&q)
                    || "transcript".contains(&q)
                {
                    items.push(SlashMenuItem::Export);
                }
                if q.is_empty()
                    || "handoff".contains(&q)
                    || "clean".contains(&q)
                    || "continue".contains(&q)
                {
                    items.push(SlashMenuItem::Handoff);
                }
                if q.is_empty() || "fork".contains(&q) || "branch".contains(&q) {
                    items.push(SlashMenuItem::Fork);
                }
                if q.is_empty()
                    || "secret".contains(&q)
                    || "1password".contains(&q)
                    || "token".contains(&q)
                {
                    items.push(SlashMenuItem::Secret);
                }
            }
            if q.is_empty() || "btw".contains(&q) || "side".contains(&q) {
                items.push(SlashMenuItem::SideChat);
            }
            if q.is_empty() || "clear".contains(&q) || "reset".contains(&q) {
                items.push(SlashMenuItem::Clear);
            }
            if self.selected_project.is_some() {
                if q.is_empty()
                    || "edit-mode".contains(&q)
                    || "hashline".contains(&q)
                    || "replace".contains(&q)
                {
                    items.push(SlashMenuItem::EditMode);
                }
                if q.is_empty() || "agent".contains(&q) || "specialist".contains(&q) {
                    items.push(SlashMenuItem::Agent);
                }
                if q.is_empty() || "trust".contains(&q) {
                    items.push(SlashMenuItem::Trust);
                }
                if q.is_empty() || "mcp".contains(&q) || "oauth".contains(&q) {
                    items.push(SlashMenuItem::Mcp);
                }
                if q.is_empty()
                    || "import".contains(&q)
                    || "claude".contains(&q)
                    || "codex".contains(&q)
                    || "opencode".contains(&q)
                {
                    items.push(SlashMenuItem::Import);
                }
            }
        }
        if self.selected_project.is_some()
            && (q.is_empty()
                || "watch-pr".contains(&q)
                || "pr".contains(&q)
                || "ci".contains(&q))
        {
            items.push(SlashMenuItem::PrWatch);
        }
        if q.is_empty() || "new-skill".contains(&q) || "create-skill".contains(&q) {
            items.push(SlashMenuItem::NewSkill);
        }
        if q.is_empty() || "skills".contains(&q) {
            items.push(SlashMenuItem::ListSkills);
        }
        items
    }

    pub(super) fn activate_slash_item(
        &mut self,
        item: SlashMenuItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.composer.read(cx).value().trim_start().starts_with('/') {
            self.composer
                .update(cx, |s, cx| s.set_value("", window, cx));
        }
        self.show_slash_menu = false;
        self.slash_selected = 0;
        self.slash_dismissed_query = None;
        match item {
            SlashMenuItem::Skill(skill) => {
                self.active_skill = Some(skill);
                self.focus_composer(window, cx);
                cx.notify();
            }
            SlashMenuItem::Plan => {
                self.toggle_plan_mode(cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Desk => {
                self.toggle_desk_mode(cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Voice => {
                self.toggle_voice_live(window, cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Goal => {
                if self.active_goal.is_some() {
                    self.handle_goal_command("status", window, cx);
                } else {
                    self.composer
                        .update(cx, |state, cx| state.set_value("/goal ", window, cx));
                }
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Tools => {
                self.handle_tools_command("status", cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Minimal => {
                self.toggle_minimal_context(cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Context => {
                self.handle_context_command(cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Check => {
                self.toggle_post_edit_check(cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Review => {
                self.handle_review_command("", window, cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Doctor => {
                self.handle_doctor_command(window, cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Shell => {
                self.toggle_persistent_shell(cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::WebSearch => {
                self.toggle_web_search(cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Tasks => {
                self.handle_tasks_command(cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::PrWatch => {
                self.toggle_pr_watch_panel(cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Memory => {
                self.toggle_memory_panel(window, cx);
            }
            SlashMenuItem::Learn => {
                self.learn_memory_from_chat(None, false, cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Undo => {
                self.undo_latest_checkpoint(cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Redo => {
                self.redo_checkpoint(cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Trust => {
                self.handle_trust_command("status", cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Mcp => {
                self.handle_mcp_command("status", cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Import => {
                self.handle_import_command("", cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Compact => {
                self.compact_current_chat(window, cx);
            }
            SlashMenuItem::Export => {
                self.handle_export_command("", cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Handoff => {
                self.composer
                    .update(cx, |state, cx| state.set_value("/handoff ", window, cx));
                self.focus_composer(window, cx);
            }
            SlashMenuItem::EditMode => {
                self.toggle_edit_mode(cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Agent => {
                self.refresh_custom_agents();
                if self.custom_agents.is_empty() {
                    self.handle_agent_command("", window, cx);
                } else {
                    self.composer
                        .update(cx, |state, cx| state.set_value("/agent ", window, cx));
                }
                self.focus_composer(window, cx);
            }
            SlashMenuItem::Fork => {
                self.fork_at(usize::MAX, window, cx);
            }
            SlashMenuItem::Secret => {
                self.composer
                    .update(cx, |state, cx| state.set_value("/secret ", window, cx));
                self.focus_composer(window, cx);
            }
            SlashMenuItem::SideChat => {
                self.open_side_chat(None, None, window, cx);
            }
            SlashMenuItem::Clear => {
                self.handle_clear_session_divider(cx);
                self.focus_composer(window, cx);
            }
            SlashMenuItem::NewSkill => {
                self.open_skill_editor(None, "", "", window, cx);
            }
            SlashMenuItem::ListSkills => {
                self.refresh_skills();
                self.show_skills_panel = true;
                self.skill_editor = None;
                cx.notify();
            }
        }
    }

    pub(super) fn is_any_text_input_focused(&self, window: &Window, cx: &App) -> bool {
        if self.composer.read(cx).focus_handle(cx).is_focused(window)
            || (self.show_side_chat
                && self
                    .side_chat_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window))
            || self
                .subagent_followup_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .transcript_find_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .sidebar_search
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .command_palette_search
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .rename_session_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .projects_popout_search
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .new_chat_search
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .memory_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .new_project_name_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .diff_filter_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .desk_meeting_title_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .desk_meeting_notes_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .desk_detail_title_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .desk_detail_notes_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .desk_filter_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .desk_transcript_search_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .desk_speaker_rename_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .desk_segment_edit_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .desk_doc_search_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .pres_edit_title_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .pres_edit_bullets_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .pres_edit_notes_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .pres_edit_element_text_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .pres_edit_image_caption_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        {
            return true;
        }
        if let Some(ed) = &self.skill_editor
            && (ed.name_input.read(cx).focus_handle(cx).is_focused(window)
                || ed.desc_input.read(cx).focus_handle(cx).is_focused(window)
                || ed.body_input.read(cx).focus_handle(cx).is_focused(window))
        {
            return true;
        }
        if self
            .new_branch_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
            || self
                .new_group_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            || self
                .custom_enhance_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        {
            return true;
        }
        match &self.git_panel {
            Some(GitPanel::Commit { message_input, .. }) => {
                message_input.read(cx).focus_handle(cx).is_focused(window)
            }
            Some(GitPanel::Pr {
                title_input,
                body_input,
                ..
            }) => {
                title_input.read(cx).focus_handle(cx).is_focused(window)
                    || body_input.read(cx).focus_handle(cx).is_focused(window)
            }
            Some(GitPanel::Publish {
                repo_name_input, ..
            }) => repo_name_input.read(cx).focus_handle(cx).is_focused(window),
            Some(GitPanel::Setup {
                name_input,
                email_input,
                ..
            }) => {
                name_input.read(cx).focus_handle(cx).is_focused(window)
                    || email_input.read(cx).focus_handle(cx).is_focused(window)
            }
            Some(GitPanel::PrWatch { .. }) | None => false,
        }
    }

    pub(super) fn scroll_messages_by_pages(&mut self, delta_pages: f32) {
        let bounds = self.scroll_handle.bounds();
        let step = (bounds.size.height * 0.8).max(px(160.0)) * delta_pages;
        let cur = self.scroll_handle.offset();
        let max = self.scroll_handle.max_offset();
        let next_y = (cur.y - step).clamp(-max.y, px(0.0));
        self.scroll_handle.set_offset(point(cur.x, next_y));
        self.auto_scroll = (max.y + next_y) <= px(16.0);
        self.last_offset_y = next_y;
    }

    pub(super) fn scroll_messages_to_top(&mut self) {
        let cur = self.scroll_handle.offset();
        self.scroll_handle.set_offset(point(cur.x, px(0.0)));
        self.auto_scroll = self.scroll_handle.max_offset().y <= px(0.0);
        self.last_offset_y = px(0.0);
    }

    pub(super) fn respond_pending_permission(&mut self, allow: bool, cx: &mut Context<Self>) -> bool {
        self.respond_pending_permission_mode(allow, false, cx)
    }

    pub(super) fn respond_pending_permission_mode(
        &mut self,
        allow: bool,
        always: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let found = self.blocks.iter().find_map(|b| match b {
            ChatBlock::ToolCall(tc) => {
                let pending = tc.approval.as_ref()?;
                let opt = if allow && always {
                    pending
                        .options
                        .iter()
                        .find(|o| o.kind == "allow_always" || o.kind.starts_with("allow_session"))
                        .or_else(|| pending.options.iter().find(|o| o.kind == "allow_once"))
                        .or_else(|| pending.options.first())
                } else if allow {
                    pending
                        .options
                        .iter()
                        .find(|o| o.kind == "allow_once")
                        .or_else(|| pending.options.first())
                } else {
                    pending
                        .options
                        .iter()
                        .find(|o| o.kind == "reject_once" || o.kind == "reject_always")
                        .or_else(|| pending.options.last())
                }?;
                Some((tc.id, pending.request_id.clone(), opt.clone()))
            }
            _ => None,
        });
        if let Some((block_id, req_id, opt)) = found {
            self.answer_permission(block_id, req_id, opt, cx);
            true
        } else {
            false
        }
    }

    /// Starts a new draft immediately in the active (or sole) project; falls back to the project
    /// picker modal only when multiple projects exist and none is currently active.
    pub(super) fn start_quick_new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pid) = self.selected_project.clone() {
            self.start_new_chat_in_project(pid, window, cx);
            return;
        }
        let projects = self.backend.app.settings.lock_or_recover().projects.clone();
        if projects.len() == 1 {
            self.start_new_chat_in_project(projects[0].id.clone(), window, cx);
        } else {
            self.open_new_chat_modal(window, cx);
        }
    }

    pub(super) fn cycle_chat_mode(&mut self, cx: &mut Context<Self>) {
        if self.engine != ChatEngine::Builtin {
            return;
        }
        let next = match self.chat_mode {
            ChatMode::Build => ChatMode::Plan,
            ChatMode::Plan => ChatMode::Desk,
            ChatMode::Desk => ChatMode::Build,
        };
        self.set_chat_mode(next, cx);
    }

    pub(super) fn toggle_info_panel_drawer(&mut self, cx: &mut Context<Self>) {
        self.info_panel_before_desk = None;
        if self.is_right_dock_visible()
            && self.active_right_dock_tab() == file_viewer::RightDockTab::Workspace
        {
            self.show_info_panel = false;
            self.show_diff_drawer = false;
            self.show_files_viewer = false;
            self.show_preview_panel = false;
            self.show_side_chat = false;
            self.inspected_subagent = None;
            self.subagent_full_view = false;
            cx.notify();
            return;
        }
        self.show_info_panel = true;
        self.right_dock_tab = file_viewer::RightDockTab::Workspace;
        self.show_desk_drawer = false;
        self.subagent_full_view = false;
        cx.notify();
    }

    pub(super) fn mark_block_copied(&mut self, block_id: usize, cx: &mut Context<Self>) {
        self.copied_block = Some(block_id);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(2))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.copied_block == Some(block_id) {
                    this.copied_block = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn copy_last_assistant_reply(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let last = self.blocks.iter().rev().find_map(|b| match b {
            ChatBlock::Assistant { id, text, .. } if !text.trim().is_empty() => {
                Some((*id, text.clone()))
            }
            _ => None,
        });
        if let Some((block_id, text)) = last {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.mark_block_copied(block_id, cx);
            self.show_toast("Copied last assistant reply".into(), None, cx);
        }
    }

    pub(super) fn begin_rename_session(
        &mut self,
        project_id: String,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Ensure the sidebar, project filter, archive section, and project group containing the row
        // are visible so `rename_session_input` is mounted when focused (e.g. via ⌘⇧U).
        self.sidebar_collapsed = false;
        self.collapsed_projects.remove(&project_id);
        if self
            .filter_project
            .as_deref()
            .is_some_and(|f| f != project_id.as_str())
        {
            self.filter_project = None;
            self.refresh_sidebar_search(cx);
        }
        if self.is_archived(&project_id, &session_id) {
            self.show_archived = true;
        }
        if self.sidebar_filter != SidebarFilter::All {
            self.sidebar_filter = SidebarFilter::All;
        }
        if self.sessions.iter().any(|s| {
            s.project_id == project_id && s.id == session_id && self.session_is_active_work(s)
        }) {
            self.show_working_shelf = true;
        }
        let current = self
            .sessions
            .iter()
            .find(|s| s.project_id == project_id && s.id == session_id)
            .map(|s| self.display_session_title(s))
            .unwrap_or_default();
        self.open_sidebar_menu_session = None;
        self.hovered_sidebar_session = None;
        self.sidebar_list_view.update(cx, |v, cx| v.clear_hover(cx));
        self.renaming_session = Some((project_id, session_id));
        self.rename_session_input.update(cx, |s, cx| {
            s.set_value(current, window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    pub(super) fn commit_rename_session(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((pid, sid)) = self.renaming_session.take() else {
            return;
        };
        let next = self.rename_session_input.read(cx).value().trim().to_string();
        let title_opt = (!next.is_empty()).then_some(next);
        self.optimistic_title_seq = self.optimistic_title_seq.wrapping_add(1);
        self.bump_sidebar_partition_gen();
        let seq = self.optimistic_title_seq;
        let key = (pid.clone(), sid.clone());
        self.optimistic_chat_titles
            .insert(key.clone(), (seq, title_opt.clone()));
        let app = self.backend.app.clone();
        let pid_bg = pid;
        let sid_bg = sid;
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.set_chat_title(&pid_bg, &sid_bg, title_opt)
            })
            .await
            .map_err(|e| format!("{e}"))
            .and_then(|r| r.map_err(|e| format!("{e:#}")));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this
                    .optimistic_chat_titles
                    .get(&key)
                    .is_some_and(|(s, _)| *s == seq)
                {
                    this.optimistic_chat_titles.remove(&key);
                }
                if let Err(err) = res {
                    tracing::warn!("failed to save custom chat title: {err}");
                    this.show_toast(format!("Failed to save chat title: {err}"), None, cx);
                }
                cx.notify();
            });
        })
        .detach();
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub(super) fn cancel_rename_session(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.renaming_session.take().is_some() {
            self.focus_composer(window, cx);
            cx.notify();
        }
    }

    fn cycle_reasoning_level(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        if let Some(provider) = self.engine.subscription() {
            let Some(res) = self.resolved_cloud_model(provider) else {
                return false;
            };
            if res.supported_reasoning.is_empty() {
                return false;
            }
            let mut options = Vec::with_capacity(res.supported_reasoning.len() + 1);
            options.push(ReasoningLevel::Default);
            options.extend(res.supported_reasoning);
            let cur = self.backend.app.subscription_reasoning(provider, &res.family_id);
            let idx = options.iter().position(|&l| l == cur).unwrap_or(0);
            let next = ((idx as isize + delta).rem_euclid(options.len() as isize)) as usize;
            let _ = self
                .backend
                .app
                .set_subscription_reasoning(provider, &res.family_id, options[next]);
            cx.notify();
            true
        } else if let Some(mid) = self.selected_model.clone() {
            let options = [
                ReasoningLevel::Default,
                ReasoningLevel::Off,
                ReasoningLevel::Low,
                ReasoningLevel::Medium,
                ReasoningLevel::High,
                ReasoningLevel::Max,
            ];
            let cur = self.backend.app.model_reasoning(&mid);
            let idx = options.iter().position(|&l| l == cur).unwrap_or(0);
            let next = ((idx as isize + delta).rem_euclid(options.len() as isize)) as usize;
            let _ = self.backend.app.set_model_reasoning(&mid, options[next]);
            cx.notify();
            true
        } else {
            false
        }
    }

    fn cycle_local_model_selection(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        if self.engine.is_subscription() {
            return false;
        }
        let ids: Vec<String> = self
            .backend
            .app
            .installed()
            .into_iter()
            .filter(|m| self.backend.app.fit(&m.model).is_some())
            .map(|m| m.id)
            .collect();
        if ids.is_empty() {
            return false;
        }
        let idx = self
            .selected_model
            .as_deref()
            .and_then(|cur| ids.iter().position(|id| id == cur))
            .unwrap_or(0);
        let next = ((idx as isize + delta).rem_euclid(ids.len() as isize)) as usize;
        self.select_model(ids[next].clone(), cx);
        true
    }

    /// Runs inside `App::intercept_keystrokes` (before GPUI action dispatch and `Input`/`Textarea`
    /// bindings) so modal/popout navigation, `/slash` & `@file` autocomplete, sidebar search `↓`,
    /// follow-up queueing, panel/approval `⌘↵`, and `⌘⌫` permission deny work even when an input
    /// has focus. Returns `true` when the keystroke was handled and propagation should stop.
    pub(super) fn handle_intercept_keystroke(
        &mut self,
        keystroke: &gpui_kit::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = keystroke.key.as_str();
        let mods = &keystroke.modifiers;

        // Snooze preset picker modal (`Esc` closes, `1`–`5` picks a preset immediately; trap all
        // other keystrokes so shortcuts/composer behind the backdrop cannot fire).
        if let Some(ActiveModal::SnoozePicker {
            project_id: pid,
            session_id: sid,
            ..
        }) = self.active_modal.clone()
        {
            if !mods.platform && !mods.control && !mods.alt {
                if key == "escape" {
                    self.active_modal = None;
                    cx.notify();
                    return true;
                }
                if let Some(preset) = SnoozePreset::ALL.iter().copied().find(|p| p.shortcut() == key) {
                    let wake_at = preset.wake_at_from(now_unix_secs());
                    self.active_modal = None;
                    self.snooze_chat(pid, sid, Some(wake_at), window, cx);
                    return true;
                }
            }
            return !mods.platform && !mods.control;
        }

        // -3.5. Integrated GPUI Presentation Mode handles slide navigation and traps typing
        // (except while Quick Edit inputs or the inline Speaker Notes box are focused).
        if let Some(pres) = self.active_presentation.as_ref() {
            let is_editing = pres.editing;
            let is_grid = pres.show_grid;
            let has_selected = pres.selected.is_some();
            let notes_focused = self
                .pres_edit_notes_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window);
            let input_focused = notes_focused
                || self.pres_edit_title_input.read(cx).focus_handle(cx).is_focused(window)
                || self.pres_edit_bullets_input.read(cx).focus_handle(cx).is_focused(window)
                || self.pres_edit_element_text_input.read(cx).focus_handle(cx).is_focused(window)
                || self.pres_edit_image_caption_input.read(cx).focus_handle(cx).is_focused(window);

            if is_editing {
                if key == "escape" && !mods.platform && !mods.control && !mods.alt {
                    if self.commit_inline_canvas_edit(window, cx) {
                        return true;
                    }
                    if notes_focused {
                        self.flush_presentation_notes_save(cx);
                        self.focus_handle.focus(window, cx);
                        return true;
                    }
                    if has_selected && !input_focused {
                        self.clear_presentation_selection(window, cx);
                    } else {
                        self.toggle_presentation_edit(window, cx);
                    }
                    return true;
                }
                if (mods.platform || mods.control) && !mods.alt && (key == "enter" || key == "s") {
                    self.save_presentation_slide_edit(window, cx);
                    return true;
                }
                if !input_focused {
                    if (mods.platform || mods.control) && !mods.alt && key == "z" {
                        if mods.shift {
                            self.redo_presentation_edit(window, cx);
                        } else {
                            self.undo_presentation_edit(window, cx);
                        }
                        return true;
                    }
                    if !mods.platform && !mods.control && !mods.alt {
                        let step = if mods.shift { 0.0025 } else { 0.01 };
                        match key {
                            "left" if has_selected => {
                                self.nudge_selected_canvas_item(-step, 0.0, cx);
                                return true;
                            }
                            "right" if has_selected => {
                                self.nudge_selected_canvas_item(step, 0.0, cx);
                                return true;
                            }
                            "up" if has_selected => {
                                self.nudge_selected_canvas_item(0.0, -step, cx);
                                return true;
                            }
                            "down" if has_selected => {
                                self.nudge_selected_canvas_item(0.0, step, cx);
                                return true;
                            }
                            "pagedown" => {
                                self.presentation_step_in(1, window, cx);
                                return true;
                            }
                            "pageup" => {
                                self.presentation_step_in(-1, window, cx);
                                return true;
                            }
                            "right" if !has_selected => {
                                self.presentation_step_in(1, window, cx);
                                return true;
                            }
                            "left" if !has_selected => {
                                self.presentation_step_in(-1, window, cx);
                                return true;
                            }
                            "backspace" | "delete" if has_selected => {
                                self.delete_selected_canvas_item(window, cx);
                                return true;
                            }
                            _ => {}
                        }
                    }
                }
                return false;
            }
            if notes_focused {
                if key == "escape" && !mods.platform && !mods.control && !mods.alt {
                    self.flush_presentation_notes_save(cx);
                    self.focus_handle.focus(window, cx);
                    return true;
                }
                if (mods.platform || mods.control) && !mods.alt && (key == "enter" || key == "s") {
                    self.flush_presentation_notes_save(cx);
                    self.focus_handle.focus(window, cx);
                    return true;
                }
                return false;
            }
            if (mods.platform || mods.control) && !mods.alt && key == "z" {
                if mods.shift {
                    self.redo_presentation_edit(window, cx);
                } else {
                    self.undo_presentation_edit(window, cx);
                }
                return true;
            }
            if !mods.platform && !mods.control && !mods.alt {
                match key {
                    "escape" => {
                        if is_grid {
                            self.toggle_presentation_grid(cx);
                        } else {
                            self.close_presentation(window, cx);
                        }
                        return true;
                    }
                    "right" | "down" | "space" | "pagedown" if !is_grid => {
                        self.presentation_step_in(1, window, cx);
                        return true;
                    }
                    "left" | "up" | "pageup" if !is_grid => {
                        self.presentation_step_in(-1, window, cx);
                        return true;
                    }
                    "home" if !is_grid => {
                        self.presentation_jump_in(0, window, cx);
                        return true;
                    }
                    "end" if !is_grid => {
                        if let Some(last) = self
                            .active_presentation
                            .as_ref()
                            .and_then(|p| p.deck.slides.len().checked_sub(1))
                        {
                            self.presentation_jump_in(last, window, cx);
                        }
                        return true;
                    }
                    "g" => {
                        self.toggle_presentation_grid(cx);
                        return true;
                    }
                    "e" => {
                        self.toggle_presentation_edit(window, cx);
                        return true;
                    }
                    "n" => {
                        self.toggle_presentation_notes(window, cx);
                        return true;
                    }
                    "f" => {
                        if mods.shift {
                            self.toggle_local_presentation_fullscreen(window, cx);
                        } else {
                            self.toggle_presentation_fullscreen(window, cx);
                        }
                        return true;
                    }
                    _ => {}
                }
            }
            return !mods.platform && !mods.control;
        }

        // -3. Fullscreen image lightbox traps all keystrokes while open.
        if matches!(self.active_modal, Some(ActiveModal::ImageInspector(_))) {
            if key == "escape" && !mods.platform && !mods.control && !mods.alt {
                self.active_modal = None;
                self.focus_composer(window, cx);
                cx.notify();
                return true;
            }
            // Swallow non-command keys so typing / Enter doesn't leak into the hidden composer.
            return !mods.platform && !mods.control;
        }

        // -2.85. Visual Recent Thread Switcher (`Ctrl+Tab`) keyboard navigation.
        if matches!(self.active_modal, Some(ActiveModal::RecentSwitcher)) {
            let candidates = self.recent_switcher_candidates(cx);
            let total = candidates.len();
            if mods.control && !mods.platform && !mods.alt && key == "tab" {
                self.open_or_step_recent_switcher(mods.shift, window, cx);
                return true;
            }
            if !mods.platform && !mods.control && !mods.alt {
                match key {
                    "down" | "tab" if total > 0 => {
                        self.recent_switcher_selected =
                            if mods.shift {
                                (self.recent_switcher_selected + total - 1) % total
                            } else {
                                (self.recent_switcher_selected + 1) % total
                            };
                        cx.notify();
                        return true;
                    }
                    "up" if total > 0 => {
                        self.recent_switcher_selected =
                            (self.recent_switcher_selected + total - 1) % total;
                        cx.notify();
                        return true;
                    }
                    "enter" => {
                        self.commit_recent_switcher(window, cx);
                        return true;
                    }
                    "escape" => {
                        self.active_modal = None;
                        self.focus_composer(window, cx);
                        cx.notify();
                        return true;
                    }
                    _ => {}
                }
            }
            return !mods.platform && !mods.control;
        }

        // -2.8. Command Palette (`⌘K`) navigation and key trapping.
        if matches!(self.active_modal, Some(ActiveModal::CommandPalette)) {
            let entries = self.command_palette_entries(cx);
            let total = entries.len();
            if (mods.platform || mods.control) && !mods.shift && !mods.alt && key == "k" {
                self.close_command_palette(window, cx);
                return true;
            }
            // ⌘C / Ctrl+C copies the highlighted thread, unless search text is selected (then the
            // field copies it as usual).
            if (mods.platform || mods.control)
                && !mods.shift
                && !mods.alt
                && key == "c"
                && !self.command_palette_search_has_selection(cx)
                && let Some(session_id) = command_palette::highlighted_thread(
                    &entries,
                    self.command_palette_selected,
                )
            {
                self.close_command_palette(window, cx);
                self.copy_thread_link(&session_id, cx);
                return true;
            }
            if !mods.platform && !mods.control && !mods.alt {
                match key {
                    "down" if total > 0 => {
                        self.command_palette_selected = (self.command_palette_selected + 1) % total;
                        let visual_idx = command_palette::command_palette_visual_row_index(
                            &entries,
                            self.command_palette_selected,
                        );
                        self.command_palette_scroll.scroll_to_item(visual_idx);
                        cx.notify();
                        return true;
                    }
                    "up" if total > 0 => {
                        self.command_palette_selected = if self.command_palette_selected == 0 {
                            total - 1
                        } else {
                            self.command_palette_selected - 1
                        };
                        let visual_idx = command_palette::command_palette_visual_row_index(
                            &entries,
                            self.command_palette_selected,
                        );
                        self.command_palette_scroll.scroll_to_item(visual_idx);
                        cx.notify();
                        return true;
                    }
                    "pagedown" if total > 0 => {
                        self.command_palette_selected =
                            (self.command_palette_selected + 6).min(total - 1);
                        let visual_idx = command_palette::command_palette_visual_row_index(
                            &entries,
                            self.command_palette_selected,
                        );
                        self.command_palette_scroll.scroll_to_item(visual_idx);
                        cx.notify();
                        return true;
                    }
                    "pageup" if total > 0 => {
                        self.command_palette_selected =
                            self.command_palette_selected.saturating_sub(6);
                        let visual_idx = command_palette::command_palette_visual_row_index(
                            &entries,
                            self.command_palette_selected,
                        );
                        self.command_palette_scroll.scroll_to_item(visual_idx);
                        cx.notify();
                        return true;
                    }
                    "enter" => {
                        if !entries.is_empty() {
                            let idx = self.command_palette_selected.min(entries.len() - 1);
                            if let Some(entry) = entries.get(idx) {
                                self.execute_command_palette_action(entry.action.clone(), window, cx);
                            }
                        }
                        return true;
                    }
                    "escape" => {
                        self.close_command_palette(window, cx);
                        return true;
                    }
                    _ => {}
                }
            }
            return false;
        }

        // -2.75. File link quick-view / inline-edit modal handles Esc and ⌘S cleanly.
        if matches!(self.active_modal, Some(ActiveModal::FileViewer(_))) {
            let is_editing = self.file_modal_state().is_some_and(|m| m.editing);
            if key == "escape" && !mods.platform && !mods.control && !mods.alt {
                if let Some(modal) = self.file_modal_state_mut()
                    && modal.editing
                {
                    modal.editing = false;
                    modal.error = None;
                    cx.notify();
                    return true;
                }
                self.active_modal = None;
                self.focus_composer(window, cx);
                cx.notify();
                return true;
            }
            if is_editing
                && (mods.platform || mods.control)
                && !mods.alt
                && !mods.shift
                && key == "s"
            {
                self.save_file_modal(window, cx);
                return true;
            }
            return !is_editing && !mods.platform && !mods.control;
        }

        // -2.7. Shortcuts help modal traps non-dismiss keys.
        if matches!(self.active_modal, Some(ActiveModal::ShortcutsHelp)) {
            if key == "escape" && !mods.platform && !mods.control && !mods.alt {
                self.active_modal = None;
                self.focus_composer(window, cx);
                cx.notify();
                return true;
            }
            if (mods.platform || mods.control) && key == "/" {
                self.active_modal = None;
                self.focus_composer(window, cx);
                cx.notify();
                return true;
            }
            return !mods.platform && !mods.control;
        }

        // -2.6. Inline thread rename input: Escape cancels cleanly.
        if self.renaming_session.is_some()
            && key == "escape"
            && !mods.platform
            && !mods.control
            && !mods.alt
        {
            self.cancel_rename_session(window, cx);
            return true;
        }

        // -2.5. New Project modal keyboard-only controls & global shortcut trapping.
        if matches!(self.active_modal, Some(ActiveModal::NewProject { .. })) {
            let pending_warning_folder = match self.active_modal.as_ref() {
                Some(ActiveModal::NewProject {
                    pending_core_folder_warning: Some((folder, _)),
                    ..
                }) => Some(folder.clone()),
                _ => None,
            };
            if let Some(folder) = pending_warning_folder {
                if !mods.platform && !mods.control && !mods.alt {
                    match key {
                        "escape" => {
                            if let Some(ActiveModal::NewProject {
                                pending_core_folder_warning,
                                ..
                            }) = self.active_modal.as_mut()
                            {
                                *pending_core_folder_warning = None;
                            }
                            cx.notify();
                            return true;
                        }
                        "enter" => {
                            self.confirm_add_project_folder(folder, window, cx);
                            return true;
                        }
                        _ => {}
                    }
                }
                if (mods.platform || mods.control) && !mods.alt && key == "o" {
                    self.choose_existing_project_folder_in_modal(window, cx);
                    return true;
                }
                return false;
            }
            if !mods.platform && !mods.control && !mods.alt {
                match key {
                    "escape" => {
                        self.close_new_project_modal(window, cx);
                        return true;
                    }
                    "tab" => {
                        self.new_project_kind = match self.new_project_kind {
                            superviser_core::project::ProjectKind::Develop => {
                                superviser_core::project::ProjectKind::Office
                            }
                            superviser_core::project::ProjectKind::Office => {
                                superviser_core::project::ProjectKind::Develop
                            }
                        };
                        self.new_project_name_input
                            .update(cx, |s, cx| s.focus(window, cx));
                        cx.notify();
                        return true;
                    }
                    "enter" => {
                        self.submit_new_project_in_developer(window, cx);
                        return true;
                    }
                    _ => {
                        if !self
                            .new_project_name_input
                            .read(cx)
                            .focus_handle(cx)
                            .is_focused(window)
                        {
                            self.new_project_name_input
                                .update(cx, |s, cx| s.focus(window, cx));
                        }
                    }
                }
            }
            if (mods.platform || mods.control) && !mods.alt {
                match key {
                    "1" if !mods.shift => {
                        self.new_project_kind = superviser_core::project::ProjectKind::Develop;
                        self.new_project_name_input
                            .update(cx, |s, cx| s.focus(window, cx));
                        cx.notify();
                        return true;
                    }
                    "2" if !mods.shift => {
                        self.new_project_kind = superviser_core::project::ProjectKind::Office;
                        self.new_project_name_input
                            .update(cx, |s, cx| s.focus(window, cx));
                        cx.notify();
                        return true;
                    }
                    "3" if !mods.shift => {
                        if superviser_core::sandbox::backend(
                            superviser_core::sandbox::Isolation::LinuxVm,
                        )
                        .available()
                        .is_ok()
                        {
                            self.new_project_isolation =
                                superviser_core::sandbox::Isolation::LinuxVm;
                            self.new_project_name_input
                                .update(cx, |s, cx| s.focus(window, cx));
                            cx.notify();
                        }
                        return true;
                    }
                    "4" if !mods.shift => {
                        self.new_project_isolation =
                            superviser_core::sandbox::Isolation::MacosSandbox;
                        self.new_project_name_input
                            .update(cx, |s, cx| s.focus(window, cx));
                        cx.notify();
                        return true;
                    }
                    "o" => {
                        self.choose_existing_project_folder_in_modal(window, cx);
                        return true;
                    }
                    "n" if !mods.shift => {
                        let has_projects =
                            !self.backend.app.settings.lock_or_recover().projects.is_empty();
                        if has_projects {
                            self.open_new_chat_modal(window, cx);
                        } else {
                            self.close_new_project_modal(window, cx);
                        }
                        return true;
                    }
                    _ => {}
                }
            }
            return false;
        }

        // -2. New Chat project-picker modal navigation.
        if matches!(self.active_modal, Some(ActiveModal::NewChat)) {
            let query = self.new_chat_search.read(cx).value().to_string();
            let projects = self.ordered_projects(&query);
            let total = projects.len() + 1; // +1 for "+ Add new project…"
            if (mods.platform || mods.control) && !mods.alt {
                if !mods.shift
                    && let Some(digit) = key
                        .chars()
                        .next()
                        .filter(|c| key.len() == 1 && ('1'..='9').contains(c))
                {
                    let idx = (digit as usize) - ('1' as usize);
                    if let Some(proj) = projects.get(idx) {
                        self.start_new_chat_in_project(proj.id.clone(), window, cx);
                        return true;
                    }
                }
                match key {
                    "n" if !mods.shift && mods.platform => {
                        self.close_new_chat_modal(window, cx);
                        return true;
                    }
                    "o" => {
                        let trimmed = query.trim().to_string();
                        self.open_new_project_modal_with_initial_name(&trimmed, window, cx);
                        return true;
                    }
                    _ => {}
                }
            }
            if mods.control && !mods.platform && !mods.alt && !mods.shift {
                match key {
                    "n" if total > 0 => {
                        self.new_chat_selected = (self.new_chat_selected + 1) % total;
                        self.new_chat_modal_scroll
                            .scroll_to_item(self.new_chat_selected);
                        cx.notify();
                        return true;
                    }
                    "p" if total > 0 => {
                        self.new_chat_selected = if self.new_chat_selected == 0 {
                            total - 1
                        } else {
                            self.new_chat_selected - 1
                        };
                        self.new_chat_modal_scroll
                            .scroll_to_item(self.new_chat_selected);
                        cx.notify();
                        return true;
                    }
                    _ => {}
                }
            }
            if !mods.platform && !mods.control && !mods.alt {
                match key {
                    "down" if total > 0 => {
                        self.new_chat_selected = (self.new_chat_selected + 1) % total;
                        self.new_chat_modal_scroll.scroll_to_item(self.new_chat_selected);
                        cx.notify();
                        return true;
                    }
                    "up" if total > 0 => {
                        self.new_chat_selected = if self.new_chat_selected == 0 {
                            total - 1
                        } else {
                            self.new_chat_selected - 1
                        };
                        self.new_chat_modal_scroll.scroll_to_item(self.new_chat_selected);
                        cx.notify();
                        return true;
                    }
                    "tab" if total > 0 => {
                        self.new_chat_selected = if mods.shift {
                            if self.new_chat_selected == 0 {
                                total - 1
                            } else {
                                self.new_chat_selected - 1
                            }
                        } else {
                            (self.new_chat_selected + 1) % total
                        };
                        self.new_chat_modal_scroll.scroll_to_item(self.new_chat_selected);
                        cx.notify();
                        return true;
                    }
                    "enter" => {
                        self.confirm_new_chat_selection(window, cx);
                        return true;
                    }
                    "escape" => {
                        self.close_new_chat_modal(window, cx);
                        return true;
                    }
                    _ => {}
                }
            }
            // Prevent modal-unhandled shortcuts (e.g. Cmd+Enter / Cmd+Backspace) from firing on
            // underlying Git panels or pending tool permissions behind the modal.
            return false;
        }

        // -1. Projects filter popout navigation.
        if matches!(self.active_modal, Some(ActiveModal::ProjectsPopout)) {
            let query = self.projects_popout_search.read(cx).value().to_string();
            let projects = self.ordered_projects(&query);
            let total = projects.len() + 2; // 0: + Add project, 1: All projects, 2..: projects
            if !mods.platform && !mods.control && !mods.alt {
                match key {
                    "down" if total > 0 => {
                        self.projects_popout_selected =
                            (self.projects_popout_selected + 1) % total;
                        self.projects_popout_scroll.scroll_to_item(self.projects_popout_selected);
                        cx.notify();
                        return true;
                    }
                    "up" if total > 0 => {
                        self.projects_popout_selected = if self.projects_popout_selected == 0 {
                            total - 1
                        } else {
                            self.projects_popout_selected - 1
                        };
                        self.projects_popout_scroll.scroll_to_item(self.projects_popout_selected);
                        cx.notify();
                        return true;
                    }
                    "enter" => {
                        self.confirm_projects_popout_selection(window, cx);
                        return true;
                    }
                    "escape" => {
                        self.close_projects_popout(window, cx);
                        return true;
                    }
                    _ => {}
                }
            }
            return false;
        }

        // -0.5. Keyboard navigation inside open Model & Reasoning pickers.
        if self.show_reasoning_popover && !mods.platform && !mods.control && !mods.alt {
            match key {
                "down" | "right" => {
                    return self.cycle_reasoning_level(1, cx);
                }
                "up" | "left" => {
                    return self.cycle_reasoning_level(-1, cx);
                }
                "enter" | "escape" => {
                    self.close_all_header_popovers();
                    self.focus_composer(window, cx);
                    cx.notify();
                    return true;
                }
                _ => {}
            }
        }
        if self.show_model_popover && !mods.platform && !mods.control && !mods.alt {
            match key {
                "down" => {
                    return self.cycle_local_model_selection(1, cx);
                }
                "up" => {
                    return self.cycle_local_model_selection(-1, cx);
                }
                "enter" | "escape" => {
                    self.close_all_header_popovers();
                    self.focus_composer(window, cx);
                    cx.notify();
                    return true;
                }
                _ => {}
            }
        }

        // -0.25. Shift+Tab cycles Build / Plan / Desk mode (built-in harness) from composer
        // or when no other text input is focused (preserving reverse-Tab in sidebar/find/drawer inputs).
        if key == "tab"
            && mods.shift
            && !mods.platform
            && !mods.control
            && !mods.alt
            && self.engine == ChatEngine::Builtin
            && self.skill_editor.is_none()
            && self.git_panel.is_none()
            && self.renaming_session.is_none()
            && (self.composer.read(cx).focus_handle(cx).is_focused(window)
                || !self.is_any_text_input_focused(window, cx))
        {
            self.cycle_chat_mode(cx);
            return true;
        }

        // 0. Arrow-down from sidebar search moves focus directly to the first matching chat card.
        if key == "down"
            && !mods.platform
            && !mods.control
            && !mods.alt
            && self
                .sidebar_search
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        {
            self.focus_edge_session_row(true, window, cx);
            return true;
        }

        let composer_focused = self.composer.read(cx).focus_handle(cx).is_focused(window);

        // 1. Slash command autocomplete navigation while composer is focused and menu is open.
        if composer_focused && let Some(query) = self.active_slash_query(cx) {
            let items = self.slash_menu_items(&query);
            if !mods.platform && !mods.control && !mods.alt {
                match key {
                    "down" if !items.is_empty() => {
                        self.slash_selected = (self.slash_selected + 1) % items.len();
                        self.slash_menu_scroll.scroll_to_item(self.slash_selected + 1);
                        cx.notify();
                        return true;
                    }
                    "up" if !items.is_empty() => {
                        self.slash_selected = if self.slash_selected == 0 {
                            items.len() - 1
                        } else {
                            self.slash_selected - 1
                        };
                        self.slash_menu_scroll.scroll_to_item(self.slash_selected + 1);
                        cx.notify();
                        return true;
                    }
                    "tab" | "enter" if !mods.shift && !items.is_empty() => {
                        let idx = self.slash_selected.min(items.len() - 1);
                        if let Some(chosen) = items.into_iter().nth(idx) {
                            self.activate_slash_item(chosen, window, cx);
                        }
                        return true;
                    }
                    "escape" => {
                        self.show_slash_menu = false;
                        self.slash_dismissed_query = Some(query);
                        cx.notify();
                        return true;
                    }
                    _ => {}
                }
            }
        }

        // 1b. @context / @file / @thread fuzzy autocomplete while composer is focused.
        if composer_focused && let Some((start_byte, token)) = self.active_at_query(cx) {
            let matches = self.at_mention_matches(&token);
            if !mods.platform && !mods.control && !mods.alt {
                match key {
                    "down" if !matches.is_empty() => {
                        self.at_file_selected = (self.at_file_selected + 1) % matches.len();
                        cx.notify();
                        return true;
                    }
                    "up" if !matches.is_empty() => {
                        self.at_file_selected = if self.at_file_selected == 0 {
                            matches.len() - 1
                        } else {
                            self.at_file_selected - 1
                        };
                        cx.notify();
                        return true;
                    }
                    "tab" | "enter" if !mods.shift && !matches.is_empty() => {
                        let idx = self.at_file_selected.min(matches.len() - 1);
                        let chosen = matches[idx].clone();
                        self.apply_at_mention(start_byte, chosen, window, cx);
                        return true;
                    }
                    "escape" => {
                        self.at_file_dismissed_token = Some(token);
                        cx.notify();
                        return true;
                    }
                    _ => {}
                }
            }
        }

        // 1b-bis. #PR contextual autocomplete while composer is focused.
        if composer_focused && let Some((start_byte, token)) = self.active_hash_query(cx) {
            let matches = self.hash_pr_matches(&token);
            if !mods.platform && !mods.control && !mods.alt {
                match key {
                    "down" if !matches.is_empty() => {
                        self.hash_pr_selected = (self.hash_pr_selected + 1) % matches.len();
                        self.hash_pr_scroll.scroll_to_item(self.hash_pr_selected);
                        cx.notify();
                        return true;
                    }
                    "up" if !matches.is_empty() => {
                        self.hash_pr_selected = if self.hash_pr_selected == 0 {
                            matches.len() - 1
                        } else {
                            self.hash_pr_selected - 1
                        };
                        self.hash_pr_scroll.scroll_to_item(self.hash_pr_selected);
                        cx.notify();
                        return true;
                    }
                    "tab" | "enter" if !mods.shift && !matches.is_empty() => {
                        let idx = self.hash_pr_selected.min(matches.len() - 1);
                        let chosen = matches[idx].clone();
                        self.apply_hash_pr(start_byte, chosen, window, cx);
                        return true;
                    }
                    "escape" => {
                        self.hash_pr_dismissed_token = Some(token);
                        cx.notify();
                        return true;
                    }
                    _ => {}
                }
            }
        }

        // 1b-quater. `:skill` text-expander picker while composer is focused.
        if composer_focused && self.handle_colon_skill_key(key, mods, window, cx) {
            return true;
        }

        // 1b-ter. Prompt Stash drawer navigation (runs before prompt history cycling so ↑/↓/Enter
        // navigate and restore stashed prompts even on non-empty threads).
        let allow_stash_nav =
            composer_focused || !self.is_any_text_input_focused(window, cx);
        let stash_open = matches!(self.active_modal, Some(ActiveModal::StashDrawer));
        if stash_open
            && allow_stash_nav
            && !self.prompt_stash.is_empty()
            && !mods.platform
            && !mods.control
            && !mods.alt
        {
            let len = self.prompt_stash.len();
            let composer_empty = self.composer.read(cx).value().is_empty();
            match key {
                "down" => {
                    self.stash_selected = (self.stash_selected + 1) % len;
                    cx.notify();
                    return true;
                }
                "up" => {
                    self.stash_selected = (self.stash_selected + len - 1) % len;
                    cx.notify();
                    return true;
                }
                "enter" if !mods.shift && (!composer_focused || composer_empty) => {
                    let sel = self.stash_selected;
                    self.restore_stashed_prompt(sel, window, cx);
                    return true;
                }
                "backspace" | "delete" if composer_focused && composer_empty => {
                    let sel = self.stash_selected;
                    self.delete_stashed_prompt(sel, cx);
                    return true;
                }
                "escape" => {
                    self.active_modal = None;
                    cx.notify();
                    return true;
                }
                _ => {}
            }
        }

        // 1b-bis. Prompt history cycling (↑ / ↓) in an empty composer (or while already browsing history).
        if composer_focused
            && !stash_open
            && !mods.platform
            && !mods.control
            && !mods.alt
            && !mods.shift
        {
            let cur_val = self.composer.read(cx).value().to_string();
            if key == "up" && (cur_val.is_empty() || self.prompt_history_idx.is_some()) {
                let history: Vec<String> = self
                    .blocks
                    .iter()
                    .rev()
                    .filter_map(|b| match b {
                        ChatBlock::User { text, .. } if !text.trim().is_empty() => {
                            Some(text.clone())
                        }
                        _ => None,
                    })
                    .collect();
                if !history.is_empty() {
                    let next_idx = match self.prompt_history_idx {
                        None => {
                            self.prompt_history_draft = Some(cur_val);
                            0
                        }
                        Some(i) => (i + 1).min(history.len() - 1),
                    };
                    self.prompt_history_idx = Some(next_idx);
                    self.prompt_history_applying = true;
                    let text = history[next_idx].clone();
                    self.composer
                        .update(cx, |s, cx| s.set_value(text, window, cx));
                    self.prompt_history_applying = false;
                    cx.notify();
                    return true;
                }
            } else if key == "down"
                && let Some(cur_idx) = self.prompt_history_idx
            {
                let history: Vec<String> = self
                    .blocks
                    .iter()
                    .rev()
                    .filter_map(|b| match b {
                        ChatBlock::User { text, .. } if !text.trim().is_empty() => {
                            Some(text.clone())
                        }
                        _ => None,
                    })
                    .collect();
                self.prompt_history_applying = true;
                if cur_idx == 0 {
                    self.prompt_history_idx = None;
                    let restore = self.prompt_history_draft.take().unwrap_or_default();
                    self.composer
                        .update(cx, |s, cx| s.set_value(restore, window, cx));
                } else {
                    let next_idx = (cur_idx - 1).min(history.len().saturating_sub(1));
                    self.prompt_history_idx = Some(next_idx);
                    let text = history.get(next_idx).cloned().unwrap_or_default();
                    self.composer
                        .update(cx, |s, cx| s.set_value(text, window, cx));
                }
                self.prompt_history_applying = false;
                cx.notify();
                return true;
            }
        }

        // 1c. Follow-up queue while busy: Alt+Enter (with text, images, or active skill) queues
        // for after this turn finishes, keeping Enter as immediate Pi-style mid-turn steer and
        // leaving bare Tab free for standard focus traversal.
        let has_draft = !self.composer.read(cx).value().trim().is_empty()
            || !self.pending_images.is_empty()
            || !self.pending_pasted_texts.is_empty()
            || !self.pending_quotes.is_empty()
            || !self.pending_secrets.is_empty()
            || self.active_skill.is_some();
        if composer_focused
            && self.busy
            && has_draft
            && mods.alt
            && !mods.platform
            && !mods.control
            && key == "enter"
        {
            self.queue_followup_current(window, cx);
            return true;
        }

        let primary_mod = mods.platform || mods.control;
        // Terminal search (`⌘F` / `Ctrl+F` when terminal drawer is open and focused).
        if primary_mod
            && !mods.alt
            && !mods.shift
            && key == "f"
            && self.show_terminal_drawer
            && (self.terminal_cmd_input.read(cx).focus_handle(cx).is_focused(window)
                || self.terminal_search_input.read(cx).focus_handle(cx).is_focused(window))
        {
            self.open_terminal_search(window, cx);
            return true;
        }

        // Prompt Stash (`⌘S` / `Ctrl+S` in composer), inline file modal save (`⌘S` while editing),
        // `⌥↑` pop queued follow-up, and `⌘↵` / `Ctrl+↵` Background Start / Send & Next.
        if primary_mod
            && !mods.alt
            && !mods.shift
            && key == "s"
            && self.file_modal_state().is_some_and(|m| m.editing)
        {
            self.save_file_modal(window, cx);
            return true;
        }
        if composer_focused && primary_mod && !mods.alt && !mods.shift && key == "s" {
            self.handle_prompt_stash_shortcut(window, cx);
            return true;
        }
        if composer_focused
            && mods.alt
            && !mods.platform
            && !mods.control
            && !mods.shift
            && key == "up"
            && !self.queued_followups.is_empty()
            && self.pop_last_queued_to_composer(window, cx)
        {
            return true;
        }
        if composer_focused
            && primary_mod
            && !mods.alt
            && !mods.shift
            && key == "enter"
            && !self.busy
            && !self.compacting
            && self.pending_send.is_none()
            && self.skill_editor.is_none()
            && self.git_panel.is_none()
            && !self
                .blocks
                .iter()
                .any(|b| matches!(b, ChatBlock::ToolCall(tc) if tc.approval.is_some()))
        {
            let has_draft = !self.composer.read(cx).value().trim().is_empty()
                || !self.pending_images.is_empty()
                || !self.pending_pasted_texts.is_empty()
                || !self.pending_quotes.is_empty()
                || self.active_skill.is_some();
            if has_draft {
                self.send_background_or_next(window, cx);
                return true;
            }
        }

        // 1c-bis. Ctrl+Tab / Ctrl+Shift+Tab visual MRU thread quick-switcher.
        if mods.control
            && !mods.platform
            && !mods.alt
            && key == "tab"
            && !self.has_blocking_modal()
            && self.git_panel.is_none()
            && self.skill_editor.is_none()
            && self.renaming_session.is_none()
        {
            self.open_or_step_recent_switcher(mods.shift, window, cx);
            return true;
        }

        // 1c-ter. ⌘1–⌘9 / Ctrl+1–9 direct sidebar thread jump shortcuts (T3 Code style).
        if primary_mod
            && !mods.alt
            && !mods.shift
            && !self.has_blocking_modal()
            && self.git_panel.is_none()
            && self.skill_editor.is_none()
            && self.renaming_session.is_none()
            && let Some(digit) = key
                .chars()
                .next()
                .filter(|_| key.len() == 1)
                .and_then(|c| c.to_digit(10))
            && (1..=9).contains(&digit)
            && self.jump_to_visible_thread_index((digit - 1) as usize, window, cx)
        {
            return true;
        }

        // 1d. Sub-agent sibling cycling & transcript find (keep ⌘⌥↑ / ⌘⌥↓ dedicated to PrevChat / NextChat):
        // ⌘⌥[/] cycle siblings, ⌘⌥F transcript find; ⌘⇧↓ / ⌘⇧↑ open/step-back sub-agent inspector.
        if (mods.platform || mods.control) && mods.alt && !mods.shift {
            match key {
                "[" if !self.subagents.is_empty() => {
                    self.cycle_subagent(-1, cx);
                    return true;
                }
                "]" if !self.subagents.is_empty() => {
                    self.cycle_subagent(1, cx);
                    return true;
                }
                "f" => {
                    self.toggle_transcript_find(window, cx);
                    return true;
                }
                "t" => {
                    self.toggle_all_thinking(cx);
                    return true;
                }
                _ => {}
            }
        }

        // 1d-bis. ⌃⇧, / ⌃⇧. step reasoning effort down / up without opening the popover. Shifted
        // punctuation may arrive as either the base key or its shifted glyph, so accept both.
        if mods.control && mods.shift && !mods.platform && !mods.alt && !self.has_blocking_modal() {
            match key {
                "," | "<" => {
                    self.step_reasoning_effort(-1, cx);
                    return true;
                }
                "." | ">" => {
                    self.step_reasoning_effort(1, cx);
                    return true;
                }
                _ => {}
            }
        }

        // 1e. Power-user chat shortcuts: ⌘⇧D diff drawer, ⌘⇧E toggle all tools (⌘⌥T toggles thinking
        // so global ⌘⇧T stays dedicated to opening Automations), ⌘⇧↓ inspect sub-agent,
        // ⌘⇧↑ step back to parent, ⌘⇧K stop sub-agent.
        if (mods.platform || mods.control) && mods.shift && !mods.alt {
            match key {
                "down" if !self.subagents.is_empty() => {
                    self.open_or_focus_subagent(cx);
                    return true;
                }
                "up" if self.inspected_subagent.is_some() => {
                    self.step_back_subagent(window, cx);
                    return true;
                }
                "d" => {
                    self.toggle_diff_drawer(None, cx);
                    return true;
                }
                "e" => {
                    self.toggle_all_tools(cx);
                    return true;
                }
                "[" => {
                    if self.step_chapter(-1, cx) {
                        return true;
                    }
                }
                "]" => {
                    if self.step_chapter(1, cx) {
                        return true;
                    }
                }
                "k" => {
                    if let Some(id) = self
                        .inspected_subagent
                        .clone()
                        .filter(|id| self.subagents.iter().any(|s| &s.id == id && s.state.is_active() && s.cancellable))
                    {
                        self.cancel_subagent(id, cx);
                        return true;
                    }
                }
                _ => {}
            }
        }

        // 2. Cmd+Enter / Ctrl+Enter panel & confirmation submission shortcuts.
        //    In Git Commit: `⌘↵` commits & pushes (when remote exists); `⌘⇧↵` commits locally only.
        //    On pending tool approvals: `⌘↵` allows once, `⌘⇧↵` allows always (even with composer draft).
        if (mods.platform || mods.control) && !mods.alt && key == "enter" {
            if self.skill_editor.is_some() {
                self.save_skill_editor(window, cx);
                return true;
            }
            if matches!(self.git_panel, Some(GitPanel::Commit { .. })) {
                let push = !mods.shift
                    && self
                        .git_status
                        .as_ref()
                        .is_some_and(|s| s.has_remote && !s.detached);
                self.submit_commit(push, window, cx);
                return true;
            }
            if matches!(self.git_panel, Some(GitPanel::Pr { .. })) {
                self.submit_pr(window, cx);
                return true;
            }
            if matches!(self.git_panel, Some(GitPanel::Publish { .. })) {
                self.submit_publish_github(window, cx);
                return true;
            }
            if let Some(pending) = self.pending_send.take() {
                if pending.from_composer {
                    self.composer.update(cx, |s, cx| s.set_value("", window, cx));
                    self.pending_images.clear();
                    self.pending_referenced_threads.clear();
                    self.pending_pasted_texts.clear();
                    self.pending_quotes.clear();
                    self.pending_secrets.clear();
                    self.clear_voice_drafts_on_send();
                    self.pre_enhance_draft = None;
                    self.active_skill = None;
                    self.attach_notice = None;
                }
                self.active_dispatch_secrets = pending.secrets;
                self.dispatch_send(
                    pending.raw_text,
                    pending.display_text,
                    pending.prompt_text,
                    pending.images,
                    pending.referenced_threads,
                    pending.pasted_texts,
                    pending.quotes,
                    pending.model_id,
                    pending.unload_ids,
                    window,
                    cx,
                );
                return true;
            }
            // Only trigger global permission approval shortcuts when not typing in an auxiliary
            // text input (sidebar search, diff filter, transcript find, notes, subagent follow-up).
            let allow_perm_shortcut = composer_focused || !self.is_any_text_input_focused(window, cx);
            if allow_perm_shortcut
                && self.skill_editor.is_none()
                && self.git_panel.is_none()
                && self.respond_pending_permission_mode(true, mods.shift, cx)
            {
                return true;
            }
        }

        // 3. Cmd+Shift+Backspace denies a pending permission prompt (bare Cmd+Backspace
        // stays reserved for macOS delete-to-start-of-line so clearing the composer never
        // accidentally rejects an agent action).
        let allow_deny_shortcut = composer_focused || !self.is_any_text_input_focused(window, cx);
        allow_deny_shortcut
            && (mods.platform || mods.control)
            && mods.shift
            && !mods.alt
            && key == "backspace"
            && self.skill_editor.is_none()
            && self.git_panel.is_none()
            && self.respond_pending_permission_mode(false, false, cx)
    }

    pub(super) fn handle_dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 1. Top-level modals (unified `active_modal` single source of truth).
        if self.active_presentation.is_some() {
            self.close_presentation(window, cx);
            return;
        }
        if let Some(modal) = self.active_modal.as_mut() {
            match modal {
                ActiveModal::FileViewer(FileModalTarget::Loaded(fm)) if fm.editing => {
                    fm.editing = false;
                    fm.error = None;
                    cx.notify();
                    return;
                }
                ActiveModal::NewProject {
                    pending_core_folder_warning,
                    ..
                } if pending_core_folder_warning.is_some() => {
                    *pending_core_folder_warning = None;
                    cx.notify();
                    return;
                }
                ActiveModal::StashDrawer => {
                    // Handled after composer autocomplete menus so Esc closes slash/@-file first.
                }
                _ => {
                    self.active_modal = None;
                    self.focus_composer(window, cx);
                    cx.notify();
                    return;
                }
            }
        }
        if self.renaming_session.is_some() {
            self.cancel_rename_session(window, cx);
            return;
        }
        if self.show_new_group_input {
            self.show_new_group_input = false;
            self.focus_composer(window, cx);
            cx.notify();
            return;
        }
        if self.show_custom_enhance_editor {
            self.show_custom_enhance_editor = false;
            self.focus_composer(window, cx);
            cx.notify();
            return;
        }
        if self.backend.app.speech.is_dictating() {
            self.cancel_composer_dictation(window, cx);
            return;
        }
        // 2. Composer autocomplete menus.
        if self.composer.read(cx).focus_handle(cx).is_focused(window) {
            if let Some(query) = self.active_slash_query(cx) {
                self.show_slash_menu = false;
                self.slash_dismissed_query = Some(query);
                cx.notify();
                return;
            }
            if let Some((_, token)) = self.active_at_query(cx) {
                self.at_file_dismissed_token = Some(token);
                cx.notify();
                return;
            }
            if let Some((_, token)) = self.active_hash_query(cx) {
                self.hash_pr_dismissed_token = Some(token);
                cx.notify();
                return;
            }
            if self.dismiss_colon_skill(cx) {
                return;
            }
        }
        // 2b. Prompt Stash drawer.
        if matches!(self.active_modal, Some(ActiveModal::StashDrawer)) {
            self.active_modal = None;
            self.focus_composer(window, cx);
            cx.notify();
            return;
        }
        // 3. Header popovers, inline panels, and nested confirmations before drawers.
        if self.show_model_popover || self.show_reasoning_popover || self.show_context_popover {
            self.close_all_header_popovers();
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.skill_editor.is_some() {
            self.skill_editor = None;
            self.skill_notice = None;
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.confirm_delete_skill.take().is_some() {
            cx.notify();
        } else if self.show_skills_panel {
            self.show_skills_panel = false;
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.confirm_clear_memory {
            self.confirm_clear_memory = false;
            cx.notify();
        } else if self.show_memory_panel {
            self.show_memory_panel = false;
            self.memory_notice = None;
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.show_transcript_find {
            self.show_transcript_find = false;
            self.transcript_find_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.sidebar_search_open && self.sidebar_search.read(cx).value().trim().is_empty() {
            self.sidebar_search_open = false;
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.file_open_error.take().is_some()
            || self.rewind_menu_msg.take().is_some()
        {
            cx.notify();
        } else if self.expanded_citation.is_some() || self.expanded_citation_full.is_some() {
            self.expanded_citation = None;
            self.expanded_citation_full = None;
            self.loading_citation_full = None;
            cx.notify();
        } else if let Some(pending) = self.pending_send.take() {
            self.restore_pending_send_if_queued(pending);
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.confirm_delete_chat.take().is_some()
            || self.pending_harness_switch.take().is_some()
            || self.mid_thread_model_warning.take().is_some()
            || self.pending_handoff.take().is_some()
            || self.confirm_discard_subagent_patch.take().is_some()
            || self.confirm_git_merge.take().is_some()
            || self.desk_confirm_delete_meeting.take().is_some()
            || self.desk_confirm_delete_deck.take().is_some()
            || self.confirm_delete_project_app.take().is_some()
            || self.diff_confirm_discard.take().is_some()
        {
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.confirm_git_ship {
            self.confirm_git_ship = false;
            cx.notify();
        } else if self.desk_confirm_clear_summary {
            self.desk_confirm_clear_summary = false;
            cx.notify();
        } else if let Some(GitPanel::Commit { confirm_discard, .. }) = self.git_panel.as_mut()
            && confirm_discard.take().is_some()
        {
            cx.notify();
        } else if self.git_panel.is_some() {
            self.git_panel = None;
            self.confirm_git_merge = None;
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.show_diff_drawer && self.diff_show_filter {
            self.diff_show_filter = false;
            self.diff_filter_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.is_right_dock_visible()
            && self.active_right_dock_tab() == file_viewer::RightDockTab::Files
            && self.viewed_file.is_some()
        {
            self.viewed_file = None;
            self.file_viewer_error = None;
            self.file_viewer_untruncated = false;
            cx.notify();
        } else if self.is_right_dock_visible() {
            self.close_right_dock(window, cx);
        } else if self.show_terminal_search {
            self.close_terminal_search(window, cx);
        } else if self.show_terminal_drawer {
            self.show_terminal_drawer = false;
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.split_thread_pane.is_some() {
            self.split_thread_pane = None;
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.show_side_chat {
            self.close_side_chat(window, cx);
        } else if self.desk_renaming_speaker.take().is_some()
            || self.desk_editing_segment.take().is_some()
        {
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.desk_editing_title {
            self.desk_editing_title = false;
            if let Some(title) = self.desk_selected_meeting.as_ref().map(|m| m.title.clone()) {
                self.desk_detail_title_input
                    .update(cx, |s, cx| s.set_value(title, window, cx));
            }
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.desk_inspected_doc.take().is_some() || self.desk_inspecting_doc.take().is_some() {
            self.desk_doc_inspect_gen += 1;
            self.desk_doc_search_gen += 1;
            cx.notify();
        } else if self.desk_selected_meeting.is_some() {
            self.close_desk_meeting(cx);
        } else if self.show_desk_drawer {
            self.show_desk_drawer = false;
            self.pause_desk_audio();
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.subagent_full_view {
            self.subagent_full_view = false;
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.inspected_subagent.is_some() {
            self.inspected_subagent = None;
            self.subagent_full_view = false;
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.attach_notice.take().is_some()
            || self.toast.take().is_some()
            || self.git_notice.take().is_some()
            || self.desk_notice.take().is_some()
            || self.desk_error.take().is_some()
            || self.stale_pin_warning.take().is_some()
        {
            cx.notify();
        } else if self
            .sidebar_search
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
            || !self.sidebar_search.read(cx).value().trim().is_empty()
        {
            self.sidebar_search
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.focus_composer(window, cx);
            cx.notify();
        } else if self.active_skill.is_some() && self.composer.read(cx).value().trim().is_empty() {
            self.active_skill = None;
            cx.notify();
        } else if self.busy {
            // Require double-Esc within 1.5s to abort active generation (⌘. still stops immediately).
            let armed = self
                .last_esc_stop_prompt
                .is_some_and(|t| t.elapsed() < Duration::from_millis(1500));
            if armed {
                self.last_esc_stop_prompt = None;
                self.stop_current(cx);
            } else {
                let armed_at = Instant::now();
                self.last_esc_stop_prompt = Some(armed_at);
                cx.notify();
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(1550))
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        if this.last_esc_stop_prompt == Some(armed_at) {
                            this.last_esc_stop_prompt = None;
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
        }
    }

    pub(super) fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_blocking_modal() {
            return;
        }
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;

        // Scroll message stream via PageUp/PageDown (and Home/End when not editing text).
        let text_focused = self.is_any_text_input_focused(window, cx);
        if !text_focused
            && (mods.platform || mods.control)
            && !mods.alt
            && key == "v"
            && let Some(item) = cx.read_from_clipboard()
            && self.attach_clipboard_item(&item, window, cx)
        {
            cx.stop_propagation();
            return;
        }
        if !mods.platform && !mods.control {
            match key {
                "pageup" if !text_focused || mods.alt => {
                    self.scroll_messages_by_pages(-1.0);
                    cx.stop_propagation();
                    cx.notify();
                }
                "pagedown" if !text_focused || mods.alt => {
                    self.scroll_messages_by_pages(1.0);
                    cx.stop_propagation();
                    cx.notify();
                }
                "home" if !text_focused && !mods.alt => {
                    self.scroll_messages_to_top();
                    cx.stop_propagation();
                    cx.notify();
                }
                "end" if !text_focused && !mods.alt => {
                    self.jump_to_bottom();
                    cx.stop_propagation();
                    cx.notify();
                }
                _ => {}
            }
        }
    }

    pub(super) fn ordered_projects(&self, query: &str) -> Vec<superviser_core::project::Project> {
        let mut projects = self.backend.app.settings.lock_or_recover().projects.clone();
        if let Some(cur) = self.selected_project.as_deref()
            && let Some(pos) = projects.iter().position(|p| p.id == cur)
        {
            let current = projects.remove(pos);
            projects.insert(0, current);
        }
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return projects;
        }
        projects
            .into_iter()
            .filter(|p| {
                p.name.to_ascii_lowercase().contains(&q)
                    || p.main().display().to_string().to_ascii_lowercase().contains(&q)
            })
            .collect()
    }

    /// Closes the active top-level modal overlay so mutually exclusive modals can never stack.
    pub(super) fn close_all_modals(&mut self) {
        self.active_modal = None;
    }

    pub(super) fn file_modal_state(&self) -> Option<&file_viewer::FileModalState> {
        match self.active_modal.as_ref() {
            Some(ActiveModal::FileViewer(FileModalTarget::Loaded(m))) => Some(m),
            _ => None,
        }
    }

    pub(super) fn file_modal_state_mut(&mut self) -> Option<&mut file_viewer::FileModalState> {
        match self.active_modal.as_mut() {
            Some(ActiveModal::FileViewer(FileModalTarget::Loaded(m))) => Some(m),
            _ => None,
        }
    }

    pub(super) fn file_modal_loading_path(&self) -> Option<&str> {
        match self.active_modal.as_ref() {
            Some(ActiveModal::FileViewer(FileModalTarget::Loading(p))) => Some(p.as_str()),
            _ => None,
        }
    }

    /// Resets every inline popover explainer flag so dismissing a popover never leaves stale state.
    pub(super) fn clear_all_explainers(&mut self) {
        self.show_spec_how_explainer = false;
        self.show_kv_cache_explainer = false;
        self.show_tokens_explainer = false;
        self.show_worktree_explainer = false;
        self.show_judge_explainer = false;
        self.show_isolation_explainer = false;
    }

    /// Closes all header/composer popovers and their explainers in one atomic step.
    pub(super) fn close_all_header_popovers(&mut self) {
        self.show_model_popover = false;
        self.show_reasoning_popover = false;
        self.show_context_popover = false;
        self.expanded_family_versions = None;
        self.clear_all_explainers();
    }

    /// Returns `true` when any full-window modal overlay is open and should trap `ChatWindow` actions.
    pub(super) fn has_blocking_modal(&self) -> bool {
        self.active_presentation.is_some()
            || self
                .active_modal
                .as_ref()
                .is_some_and(ActiveModal::is_blocking)
    }

    pub(super) fn open_projects_popout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_all_header_popovers();
        self.sidebar_collapsed = false;
        self.active_modal = Some(ActiveModal::ProjectsPopout);
        self.projects_popout_selected = 1; // highlight "All projects" by default
        self.projects_popout_scroll.scroll_to_item(0);
        self.projects_popout_search.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    pub(super) fn close_projects_popout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.active_modal, Some(ActiveModal::ProjectsPopout)) {
            self.active_modal = None;
        }
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub(super) fn confirm_projects_popout_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.projects_popout_search.read(cx).value().to_string();
        let projects = self.ordered_projects(&query);
        let max_idx = projects.len() + 1;
        let idx = self.projects_popout_selected.min(max_idx);
        if idx == 0 {
            self.open_new_project_modal(window, cx);
        } else if idx == 1 {
            self.filter_project = None;
            self.refresh_sidebar_search(cx);
            self.close_projects_popout(window, cx);
        } else if let Some(proj) = projects.get(idx - 2) {
            self.filter_project = Some(proj.id.clone());
            self.refresh_sidebar_search(cx);
            self.close_projects_popout(window, cx);
        }
    }

    pub(super) fn open_new_chat_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let has_projects = !self.backend.app.settings.lock_or_recover().projects.is_empty();
        if !has_projects {
            self.open_new_project_modal(window, cx);
            return;
        }
        self.close_all_header_popovers();
        self.active_modal = Some(ActiveModal::NewChat);
        self.new_chat_selected = 0;
        self.new_chat_modal_scroll.scroll_to_item(0);
        self.new_chat_search.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    pub(super) fn close_new_chat_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.active_modal, Some(ActiveModal::NewChat)) {
            self.active_modal = None;
        }
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub(super) fn confirm_new_chat_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.new_chat_search.read(cx).value().to_string();
        let projects = self.ordered_projects(&query);
        if let Some(proj) = projects.get(self.new_chat_selected) {
            self.start_new_chat_in_project(proj.id.clone(), window, cx);
        } else {
            let initial_name = query.trim().to_string();
            self.open_new_project_modal_with_initial_name(&initial_name, window, cx);
        }
    }

    pub(super) fn open_new_project_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_new_project_modal_with_initial_name("", window, cx);
    }

    pub(super) fn open_new_project_modal_with_initial_name(
        &mut self,
        initial_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let default_kind = if self.chat_mode.is_desk() {
            superviser_core::project::ProjectKind::Office
        } else {
            superviser_core::project::ProjectKind::Develop
        };
        self.open_new_project_modal_with_kind_and_name(default_kind, initial_name, window, cx);
    }

    pub(super) fn open_new_project_modal_with_kind(
        &mut self,
        kind: superviser_core::project::ProjectKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_new_project_modal_with_kind_and_name(kind, "", window, cx);
    }

    pub(super) fn open_new_project_modal_with_kind_and_name(
        &mut self,
        kind: superviser_core::project::ProjectKind,
        initial_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.new_project_kind = kind;
        self.new_project_isolation = self.backend.app.project_defaults().isolation;
        self.close_all_header_popovers();
        self.active_modal = Some(ActiveModal::NewProject {
            error: None,
            pending_core_folder_warning: None,
        });
        let prefill = initial_name.to_string();
        self.new_project_name_input.update(cx, |s, cx| {
            s.set_value(prefill, window, cx);
            s.focus(window, cx);
        });
        // Re-focus after the modal mounts its `Input` element and any triggering popover/button
        // finishes its click lifecycle so typing always lands inside `InputState` (not the outer
        // input frame).
        let ent = cx.entity().downgrade();
        window.defer(cx, move |window, cx| {
            if let Some(view) = ent.upgrade() {
                view.update(cx, |this, cx| {
                    if matches!(
                        this.active_modal,
                        Some(ActiveModal::NewProject {
                            pending_core_folder_warning: None,
                            ..
                        })
                    ) {
                        this.new_project_name_input
                            .update(cx, |s, cx| s.focus(window, cx));
                    }
                });
            }
        });
        cx.notify();
    }

    pub(super) fn close_new_project_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.active_modal, Some(ActiveModal::NewProject { .. })) {
            self.active_modal = None;
        }
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub(super) fn submit_new_project_in_developer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = self.new_project_name_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            if let Some(ActiveModal::NewProject { error, .. }) = self.active_modal.as_mut() {
                *error = Some("Enter a project name first.".to_string());
            }
            cx.notify();
            return;
        }
        let app = self.backend.app.clone();
        match app.create_project_for_kind_with_isolation(
            self.new_project_kind,
            &name,
            Some(self.new_project_isolation),
        ) {
            Ok(project) => {
                cx.global::<crate::windows::AppGlobals>().refresh_tray();
                self.active_modal = None;
                self.start_new_chat_in_project(project.id, window, cx);
            }
            Err(e) => {
                if let Some(ActiveModal::NewProject { error, .. }) = self.active_modal.as_mut() {
                    *error = Some(format!("{e:#}"));
                }
                cx.notify();
            }
        }
    }

    pub(super) fn choose_existing_project_folder_in_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entity = cx.entity().downgrade();
        let win_handle = window.window_handle();
        choose_folder(
            "Choose an existing project folder",
            move |folder, cx| {
                if let Some(warning) = superviser_core::project::core_folder_warning(&folder) {
                    let _ = entity.update(cx, |this, cx| {
                        this.active_modal = Some(ActiveModal::NewProject {
                            error: None,
                            pending_core_folder_warning: Some((folder, warning)),
                        });
                        cx.notify();
                    });
                    return;
                }
                let _ = win_handle.update(cx, |_, window, cx| {
                    let _ = entity.update(cx, |this, cx| {
                        this.confirm_add_project_folder(folder, window, cx);
                    });
                });
            },
            cx,
        );
    }

    pub(super) fn confirm_add_project_folder(
        &mut self,
        folder: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = self.backend.app.clone();
        // The kind toggle picks where a *new* folder goes; an existing folder's own location and
        // contents say more about it (a `~/Documents` folder wants Desk, a repository wants Build).
        let kind = superviser_core::project::suggested_kind_for_folder(&folder)
            .unwrap_or(self.new_project_kind);
        match app.project_for_folder_with_kind_and_isolation(
            &folder,
            kind,
            Some(self.new_project_isolation),
        ) {
            Ok(project) => {
                cx.global::<crate::windows::AppGlobals>().refresh_tray();
                self.active_modal = None;
                self.start_new_chat_in_project(project.id, window, cx);
            }
            Err(e) => {
                if let Some(ActiveModal::NewProject { error, .. }) = self.active_modal.as_mut() {
                    *error = Some(format!("Couldn't add folder: {e:#}"));
                }
                cx.notify();
            }
        }
    }

    pub(super) fn start_new_chat_in_project(
        &mut self,
        project_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.active_modal, Some(ActiveModal::NewChat)) {
            self.active_modal = None;
        }
        if self.selected_project.as_deref() != Some(project_id.as_str()) {
            self.select_project(project_id, window, cx);
        } else {
            self.show_chat(None, window, cx);
        }
        self.draft_open = true;
        self.focus_composer(window, cx);
        cx.notify();
    }

}
