//! Subscription usage-limit pauses in Chat: the countdown banner above the composer, the
//! sidebar badge, and the Resume now / Snooze until reset / auto-resume actions.
//!
//! The backend (`superviser_backend::usage_limit`) owns the pauses and resumes threads on its
//! own; this view mirrors them from `App::limit_pauses` on each `AppEvent::LimitPause`.

use super::*;
use crate::theme::Palette;
use gpui_kit::AnyElement;
use gpui_kit::component::switch::Switch;
use superviser_backend::usage_limit::{self, LimitPause, LimitPauseEvent};

/// Seconds between sidebar countdown repaints when the paused thread isn't on screen.
const SIDEBAR_TICK_SECS: i64 = 20;

impl ChatWindow {
    /// Re-reads the backend's pauses.
    pub(super) fn refresh_limit_pauses(&mut self) {
        self.limit_pauses = self
            .backend
            .app
            .limit_pauses
            .all()
            .into_iter()
            .map(|p| ((p.project_id.clone(), p.session_id.clone()), p))
            .collect();
    }

    pub(super) fn limit_pause(&self, project_id: &str, session_id: &str) -> Option<&LimitPause> {
        self.limit_pauses
            .get(&(project_id.to_string(), session_id.to_string()))
    }

    fn active_limit_pause(&self) -> Option<&LimitPause> {
        let pid = self.selected_project.as_deref()?;
        let sid = self.active_session.as_deref()?;
        self.limit_pause(pid, sid)
    }

    pub(super) fn handle_limit_pause_event(&mut self, event: LimitPauseEvent, cx: &mut Context<Self>) {
        self.refresh_limit_pauses();
        let (LimitPauseEvent::Changed { project, session }
        | LimitPauseEvent::Resumed { project, session, .. }) = &event;
        self.sync_snooze_from_backend(project, session);
        if let LimitPauseEvent::Resumed {
            project,
            session,
            text,
            automatic,
        } = event
        {
            let is_active = self.selected_project.as_deref() == Some(project.as_str())
                && self.active_session.as_deref() == Some(session.as_str());
            if is_active {
                self.seal_live_blocks();
                self.blocks.push(ChatBlock::User {
                    key: None,
                    text,
                    images: Vec::new(),
                    msg_index: None,
                    steered: false,
                });
                self.scroll_if_following();
            } else if automatic {
                let title = self
                    .sessions
                    .iter()
                    .find(|s| s.project_id == project && s.id == session)
                    .map(|s| self.display_session_title(s))
                    .unwrap_or_else(|| "thread".into());
                self.show_toast(
                    format!("Usage limit reset: resumed “{}”", thought_preview(&title)),
                    None,
                    cx,
                );
            }
            self.errored_sessions.remove(&session);
        }
        cx.notify();
    }

    /// The backend snoozes ("Snooze & resume") and unsnoozes (on resume) threads itself; mirror
    /// that into the sidebar's snooze state.
    fn sync_snooze_from_backend(&mut self, project: &str, session: &str) {
        let key = (project.to_string(), session.to_string());
        let wake_at = self
            .backend
            .app
            .snoozed_chats(project)
            .into_iter()
            .find_map(|(cid, at)| (cid == session).then_some(at));
        let changed = match wake_at {
            Some(at) => self.snoozed.insert(key, at) != Some(at),
            None => self.snoozed.remove(&key).is_some(),
        };
        if changed {
            self.bump_sidebar_partition_gen();
        }
    }

    /// Whether the 1-second tick should repaint for a countdown: every second while the paused
    /// thread is on screen (its bar drains), else now and then for sidebar badges.
    pub(super) fn limit_pause_tick_due(&mut self) -> bool {
        if self.limit_pauses.is_empty() {
            return false;
        }
        if self.active_limit_pause().is_some() {
            return true;
        }
        let bucket = now_unix_secs() as i64 / SIDEBAR_TICK_SECS;
        if self.sidebar_collapsed || bucket == self.limit_pause_tick_bucket {
            return false;
        }
        self.limit_pause_tick_bucket = bucket;
        true
    }

    /// Short sidebar badge for a paused thread, e.g. `"⏸ 1h 23m"`, `"⏸ Resuming"`, `"⏸ Paused"`.
    pub(super) fn limit_pause_badge(&self, project_id: &str, session_id: &str) -> Option<String> {
        let pause = self.limit_pause(project_id, session_id)?;
        let now = now_unix_secs() as i64;
        Some(if pause.resuming {
            "⏸ Resuming".into()
        } else if let Some(at) = pause.resets_at_unix.filter(|&at| at > now) {
            format!("⏸ {}", usage_limit::format_countdown(at, now))
        } else if pause.auto_resume {
            "⏸ Retrying".into()
        } else {
            "⏸ Paused".into()
        })
    }

    /// One-line status for tooltips and the banner, e.g. "Resumes automatically in 1h 23m (22:20)".
    pub(super) fn limit_pause_status(pause: &LimitPause, now: i64) -> String {
        if pause.resuming {
            return "Resuming now…".into();
        }
        match pause.resets_at_unix {
            Some(at) if at > now => {
                let clock = usage_limit::format_reset_clock(at, now);
                let left = usage_limit::format_countdown(at, now);
                if pause.auto_resume {
                    format!("Resets in {left} ({clock}). Resumes automatically then.")
                } else {
                    format!("Resets in {left} ({clock}).")
                }
            }
            Some(_) if pause.auto_resume => {
                let left = usage_limit::format_countdown(pause.resume_at_unix(), now);
                format!("The limit has reset. Resuming in {left}.")
            }
            Some(_) => "The limit has reset. Resume when you're ready.".into(),
            None if pause.auto_resume => {
                let left = usage_limit::format_countdown(pause.resume_at_unix(), now);
                format!("Reset time unknown. Trying again in {left}.")
            }
            None => "Reset time unknown.".into(),
        }
    }

    fn resume_limit_paused_thread(&mut self, cx: &mut Context<Self>) {
        let (Some(pid), Some(sid)) = (self.selected_project.clone(), self.active_session.clone())
        else {
            return;
        };
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let _ = tx.send(usage_limit::resume_now(&app, &pid, &sid).await);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Err(e)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.show_toast(format!("Couldn't resume: {e:#}"), None, cx);
                });
            }
        })
        .detach();
    }

    /// The countdown banner for the thread on screen, when a usage limit paused it.
    pub(super) fn render_limit_pause_banner(
        &self,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.busy {
            return None;
        }
        let pause = self.active_limit_pause()?.clone();
        let now = now_unix_secs() as i64;
        let tone = if pause.window == usage_limit::LimitWindow::Weekly {
            p.warn
        } else {
            p.accent
        };
        let status = Self::limit_pause_status(&pause, now);
        let fraction = pause.remaining_fraction(now);
        let detail = (!pause.message.is_empty()
            && !pause.message.eq_ignore_ascii_case(&pause.headline()))
        .then(|| pause.message.clone());
        let attempts_note = (pause.attempts > 0).then(|| {
            if pause.auto_resume {
                format!(
                    "{} resume{} hit the limit again.",
                    pause.attempts,
                    if pause.attempts == 1 { "" } else { "s" }
                )
            } else if pause.attempts >= usage_limit::MAX_AUTO_RESUME_ATTEMPTS {
                format!("Auto-resume stopped after {} tries.", pause.attempts)
            } else {
                String::new()
            }
        });
        let snooze_at = pause.resets_at_unix.filter(|&at| at > now);
        let auto_resume = pause.auto_resume;
        let resuming = pause.resuming;

        let bar = fraction.map(|f| {
            div()
                .w_full()
                .h(px(3.0))
                .rounded_full()
                .bg(tone.opacity(0.18))
                .child(
                    div()
                        .h_full()
                        .rounded_full()
                        .bg(tone)
                        .w(gpui_kit::relative(f.max(0.01))),
                )
        });

        let actions = h_flex()
            .flex_shrink_0()
            .gap_1()
            .items_center()
            .flex_wrap()
            .child(
                Switch::new("limit-pause-auto-resume")
                    .small()
                    .checked(auto_resume)
                    .disabled(resuming)
                    .label("Auto-resume")
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        if let (Some(pid), Some(sid)) =
                            (this.selected_project.clone(), this.active_session.clone())
                        {
                            usage_limit::set_auto_resume(&this.backend.app, &pid, &sid, *checked);
                            this.refresh_limit_pauses();
                            cx.notify();
                        }
                    })),
            )
            .when_some(snooze_at, |row, at| {
                row.child(
                    Button::new("limit-pause-snooze")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Moon)
                        .label("Snooze until reset")
                        .tooltip("Hide this thread until the limit resets")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let (Some(pid), Some(sid)) =
                                (this.selected_project.clone(), this.active_session.clone())
                            {
                                this.snooze_chat(pid, sid, Some(at as u64), window, cx);
                            }
                        })),
                )
            })
            .child(
                Button::new("limit-pause-resume-now")
                    .xsmall()
                    .icon(IconName::Play)
                    .label("Resume now")
                    .disabled(resuming)
                    .tooltip(format!("Send “{}” now", usage_limit::RESUME_PROMPT))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.resume_limit_paused_thread(cx);
                    })),
            )
            .child(
                Button::new("limit-pause-dismiss")
                    .ghost()
                    .xsmall()
                    .label("×")
                    .tooltip("Dismiss (don't resume)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let (Some(pid), Some(sid)) =
                            (this.selected_project.clone(), this.active_session.clone())
                        {
                            usage_limit::dismiss(&this.backend.app, &pid, &sid);
                            this.refresh_limit_pauses();
                            cx.notify();
                        }
                    })),
            );

        Some(
            v_flex()
                .id("limit-pause-banner")
                .flex_shrink_0()
                .px_4()
                .py_2()
                .gap_1p5()
                .bg(tone.opacity(0.10))
                .border_t_1()
                .border_b_1()
                .border_color(tone.opacity(0.6))
                .child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .items_start()
                        .justify_between()
                        .flex_wrap()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w(px(220.0))
                                .gap_1p5()
                                .items_start()
                                .child(
                                    Icon::new(IconName::Pause)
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
                                        .child(
                                            div()
                                                .text_color(p.text)
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .child(pause.headline()),
                                        )
                                        .child(div().text_color(p.text).child(status))
                                        .when_some(detail, |col, d| {
                                            col.child(div().text_color(p.muted).child(d))
                                        })
                                        .when_some(attempts_note.filter(|n| !n.is_empty()), |col, n| {
                                            col.child(div().text_color(p.muted).child(n))
                                        }),
                                ),
                        )
                        .child(actions),
                )
                .children(bar)
                .into_any_element(),
        )
    }
}
