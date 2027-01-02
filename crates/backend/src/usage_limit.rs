//! Subscription usage limits that pause a thread until they reset.
//!
//! When a Claude, Codex, Antigravity or OpenCode Go turn fails because the account's 5-hour or
//! weekly allowance is used up, the thread is paused until that limit resets. Pauses are kept in
//! `limit-pauses.json`, so they survive a restart. With auto-resume on (Settings → General →
//! Subscription limits), a scheduler sends [`RESUME_PROMPT`] to the thread once the limit resets;
//! Chat shows the countdown and offers Snooze until reset, Resume now and Dismiss.
//!
//! The reset time comes from, in order: the harness's structured error (the Claude adapter's
//! `-32003 Quota exceeded` carries `resetsAt`), the error text ("resets 10:20pm", "try again in
//! 2 hours"), and the provider's usage snapshot ([`providers::fetch_usage_limits`]).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Local, NaiveDate, NaiveTime, TimeZone};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use superviser_core::providers::{self, ProviderUsageLimits, UsageWindow};

use crate::acp::{AcpBackend, RpcError};
use crate::events::AppEvent;
use crate::state::App;

/// What a paused thread is sent when it resumes.
pub const RESUME_PROMPT: &str = "Continue where you left off.";
/// Wait this long after the reset before resuming, so a provider clock a little behind ours
/// doesn't refuse the turn again.
const RESUME_GRACE_SECS: i64 = 30;
/// With no known reset time, auto-resume tries again after this long (times the attempt).
const UNKNOWN_RESET_RETRY_SECS: i64 = 30 * 60;
/// A failed automatic resume waits at least this long (doubling per attempt) before the next.
const RETRY_BACKOFF_SECS: i64 = 2 * 60;
/// Auto-resume turns itself off after this many resumes that hit the limit again.
pub const MAX_AUTO_RESUME_ATTEMPTS: u32 = 5;
/// The scheduler wakes at least this often, so a wall-clock jump (sleep, time change) is caught.
const SCHEDULER_MAX_SLEEP_SECS: i64 = 30;
/// Longest provider message kept on a pause.
const MAX_MESSAGE_CHARS: usize = 300;

/// Which allowance ran out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitWindow {
    FiveHour,
    Weekly,
    /// A limit the harness didn't name (a model bucket, a monthly cap, or unknown).
    #[default]
    Usage,
}

impl LimitWindow {
    /// Lower-case noun phrase, e.g. `"5-hour limit"`.
    pub fn label(self) -> &'static str {
        match self {
            Self::FiveHour => "5-hour limit",
            Self::Weekly => "weekly limit",
            Self::Usage => "usage limit",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        let id = id.to_ascii_lowercase();
        if id == "five_hour" || id == "5h" || id.contains("five_hour") || id.contains("5-hour") {
            Some(Self::FiveHour)
        } else if id.starts_with("seven_day") || id.contains("weekly") || id == "7d" {
            Some(Self::Weekly)
        } else {
            None
        }
    }
}

/// What to do when a subscription turn hits a usage limit (Settings → General).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitResetAction {
    /// Keep the thread where it is and resume it when the limit resets.
    #[default]
    AutoResume,
    /// Snooze the thread until the limit resets, then resume it.
    SnoozeAndResume,
    /// Show the countdown; the user resumes by hand.
    Wait,
}

impl LimitResetAction {
    pub const ALL: &'static [Self] = &[Self::AutoResume, Self::SnoozeAndResume, Self::Wait];

    pub fn short_label(self) -> &'static str {
        match self {
            Self::AutoResume => "Resume",
            Self::SnoozeAndResume => "Snooze & resume",
            Self::Wait => "Wait for me",
        }
    }

    pub fn auto_resumes(self) -> bool {
        !matches!(self, Self::Wait)
    }
}

/// A turn refused because a usage limit is used up.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageLimitHit {
    pub window: LimitWindow,
    /// When the limit resets (Unix seconds), if known.
    pub resets_at_unix: Option<i64>,
    /// The harness's own words, first line, trimmed.
    pub message: String,
}

/// A thread paused by a usage limit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LimitPause {
    pub project_id: String,
    pub session_id: String,
    /// [`AcpBackend::key`] of the harness, e.g. `"claude"`.
    pub harness: String,
    pub window: LimitWindow,
    #[serde(default)]
    pub resets_at_unix: Option<i64>,
    pub hit_at_unix: i64,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub auto_resume: bool,
    /// Resumes that hit the limit again (or couldn't be sent) since the first hit.
    #[serde(default)]
    pub attempts: u32,
    /// When a resume last failed, for backoff.
    #[serde(default)]
    pub last_attempt_unix: Option<i64>,
    /// The model the refused turn ran on, so the resume doesn't switch models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// A resume prompt is in flight; its turn's end clears or renews the pause.
    #[serde(skip)]
    pub resuming: bool,
}

impl LimitPause {
    pub fn backend(&self) -> Option<AcpBackend> {
        AcpBackend::ALL.iter().copied().find(|b| b.key() == self.harness)
    }

    /// Harness name for display, e.g. `"Claude"`.
    pub fn harness_label(&self) -> &'static str {
        self.backend().map_or("Subscription", AcpBackend::label)
    }

    /// One-line headline, e.g. `"Claude 5-hour limit reached"`.
    pub fn headline(&self) -> String {
        format!("{} {} reached", self.harness_label(), self.window.label())
    }

    /// When auto-resume will (or would) send [`RESUME_PROMPT`].
    pub fn resume_at_unix(&self) -> i64 {
        let base = match self.resets_at_unix {
            Some(at) => at + RESUME_GRACE_SECS,
            None => self.hit_at_unix + UNKNOWN_RESET_RETRY_SECS * i64::from(self.attempts + 1),
        };
        match self.last_attempt_unix {
            Some(last) if self.attempts > 0 => {
                let backoff = RETRY_BACKOFF_SECS << self.attempts.min(5);
                base.max(last + backoff)
            }
            _ => base,
        }
    }

    /// Share of the wait still to go (`1.0` right after the hit, `0.0` at the reset), for a
    /// draining progress bar. `None` without a reset time.
    pub fn remaining_fraction(&self, now_unix: i64) -> Option<f32> {
        let at = self.resets_at_unix?;
        let total = (at - self.hit_at_unix).max(1);
        Some(((at - now_unix) as f32 / total as f32).clamp(0.0, 1.0))
    }

    fn is_due(&self, now_unix: i64) -> bool {
        self.auto_resume && !self.resuming && now_unix >= self.resume_at_unix()
    }
}

/// Live change to a pause, for Chat windows.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LimitPauseEvent {
    /// A thread was paused, its pause changed, or it was cleared.
    Changed { project: String, session: String },
    /// [`RESUME_PROMPT`] (or `text`) was sent to the thread.
    Resumed { project: String, session: String, text: String, automatic: bool },
}

/// Paused threads, persisted as `project/session → LimitPause`.
pub struct LimitPauses {
    path: PathBuf,
    pauses: Mutex<BTreeMap<String, LimitPause>>,
    wake: Arc<tokio::sync::Notify>,
}

fn key(project: &str, session: &str) -> String {
    format!("{project}/{session}")
}

impl LimitPauses {
    pub fn load(path: PathBuf) -> Self {
        let pauses: BTreeMap<String, LimitPause> =
            crate::state::load_json_or_backup(&path, "limit-pauses.json");
        Self {
            path,
            pauses: Mutex::new(pauses),
            wake: Arc::new(tokio::sync::Notify::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, LimitPause>> {
        self.pauses.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn persist(&self, pauses: &BTreeMap<String, LimitPause>) {
        let write = serde_json::to_vec(pauses)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| {
                superviser_core::paths::write_private(&self.path, &bytes).map_err(Into::into)
            });
        if let Err(e) = write {
            tracing::warn!("failed persisting limit-pauses.json: {e:#}");
        }
    }

    /// Applies `f` to the pause of `(project, session)` if there is one, persisting when it
    /// returns `true`.
    fn update(&self, project: &str, session: &str, f: impl FnOnce(&mut LimitPause) -> bool) -> bool {
        let mut pauses = self.lock();
        let changed = pauses.get_mut(&key(project, session)).is_some_and(f);
        if changed {
            self.persist(&pauses);
            self.wake.notify_one();
        }
        changed
    }

    pub fn get(&self, project: &str, session: &str) -> Option<LimitPause> {
        self.lock().get(&key(project, session)).cloned()
    }

    pub fn all(&self) -> Vec<LimitPause> {
        self.lock().values().cloned().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Records a hit, renewing an existing pause (a resume that hit the limit again counts as an
    /// attempt). Returns the pause as stored.
    #[allow(clippy::too_many_arguments)]
    fn record_hit(
        &self,
        project: &str,
        session: &str,
        backend: AcpBackend,
        hit: &UsageLimitHit,
        model: Option<String>,
        action: LimitResetAction,
        now_unix: i64,
    ) -> LimitPause {
        let mut pauses = self.lock();
        let k = key(project, session);
        let pause = match pauses.get(&k) {
            Some(prev) if prev.resuming || prev.attempts > 0 => {
                let attempts = prev.attempts + 1;
                LimitPause {
                    window: hit.window,
                    resets_at_unix: hit.resets_at_unix.or(prev.resets_at_unix.filter(|&t| t > now_unix)),
                    message: hit.message.clone(),
                    auto_resume: prev.auto_resume && attempts < MAX_AUTO_RESUME_ATTEMPTS,
                    attempts,
                    last_attempt_unix: Some(now_unix),
                    model: model.or_else(|| prev.model.clone()),
                    resuming: false,
                    ..prev.clone()
                }
            }
            _ => LimitPause {
                project_id: project.to_string(),
                session_id: session.to_string(),
                harness: backend.key().to_string(),
                window: hit.window,
                resets_at_unix: hit.resets_at_unix,
                hit_at_unix: now_unix,
                message: hit.message.clone(),
                auto_resume: action.auto_resumes(),
                attempts: 0,
                last_attempt_unix: None,
                model,
                resuming: false,
            },
        };
        pauses.insert(k, pause.clone());
        self.persist(&pauses);
        self.wake.notify_one();
        pause
    }

    fn remove(&self, project: &str, session: &str) -> Option<LimitPause> {
        let mut pauses = self.lock();
        let removed = pauses.remove(&key(project, session));
        if removed.is_some() {
            self.persist(&pauses);
            self.wake.notify_one();
        }
        removed
    }

    /// Due automatic resumes, marked `resuming` so the next tick doesn't send them again.
    fn claim_due(&self, now_unix: i64) -> Vec<LimitPause> {
        let mut pauses = self.lock();
        let mut due = Vec::new();
        for pause in pauses.values_mut() {
            if pause.is_due(now_unix) {
                pause.resuming = true;
                due.push(pause.clone());
            }
        }
        due
    }

    fn next_sleep(&self, now_unix: i64) -> Duration {
        let secs = self
            .lock()
            .values()
            .filter(|p| p.auto_resume && !p.resuming)
            .map(|p| p.resume_at_unix() - now_unix)
            .min()
            .unwrap_or(SCHEDULER_MAX_SLEEP_SECS)
            .clamp(1, SCHEDULER_MAX_SLEEP_SECS);
        Duration::from_secs(secs as u64)
    }
}

fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

impl App {
    /// What a subscription thread does when a usage limit pauses it.
    pub fn limit_reset_action(&self) -> LimitResetAction {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .limit_reset_action
    }

    pub fn set_limit_reset_action(&self, action: LimitResetAction) -> anyhow::Result<()> {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .limit_reset_action = action;
        self.save_settings()
    }
}

fn emit_changed(app: &App, project: &str, session: &str) {
    app.bus.emit(AppEvent::LimitPause(LimitPauseEvent::Changed {
        project: project.to_string(),
        session: session.to_string(),
    }));
}

// ---------------------------------------------------------------------------------------------
// Hooks from the ACP engine
// ---------------------------------------------------------------------------------------------

/// A prompt started on `session`: a prompt the user sent by hand replaces the pause (if it hits
/// the limit again, the turn's end pauses the thread anew). The resume prompt itself keeps it.
pub(crate) fn on_prompt_started(app: &App, project: &str, session: &str) {
    let manual = app
        .limit_pauses
        .get(project, session)
        .is_some_and(|p| !p.resuming);
    if manual && app.limit_pauses.remove(project, session).is_some() {
        emit_changed(app, project, session);
    }
}

/// A turn on `session` ended. `hit` is the usage limit that failed it, if one did.
pub(crate) fn on_turn_finished(
    app: &Arc<App>,
    project: &str,
    session: &str,
    backend: AcpBackend,
    hit: Option<UsageLimitHit>,
    model: Option<String>,
) {
    let Some(hit) = hit else {
        if app.limit_pauses.remove(project, session).is_some() {
            emit_changed(app, project, session);
        }
        return;
    };
    let action = app.limit_reset_action();
    let now = now_unix();
    let pause = app
        .limit_pauses
        .record_hit(project, session, backend, &hit, model, action, now);
    tracing::info!(
        "{} {} on {project}/{session}; resets at {:?}, auto-resume {}",
        backend.label(),
        hit.window.label(),
        pause.resets_at_unix,
        pause.auto_resume
    );
    if action == LimitResetAction::SnoozeAndResume
        && pause.attempts == 0
        && let Some(at) = pause.resets_at_unix
        && let Err(e) = app.set_chat_snoozed(project, session, Some(at.max(now) as u64))
    {
        tracing::warn!("couldn't snooze {project}/{session} until the limit resets: {e:#}");
    }
    emit_changed(app, project, session);
    if pause.resets_at_unix.is_none()
        && let Some(provider) = backend.subscription_provider()
    {
        let app = app.clone();
        let (project, session) = (project.to_string(), session.to_string());
        let window = hit.window;
        tokio::spawn(async move {
            let Some(limits) = providers::fetch_usage_limits(provider, None).await else {
                return;
            };
            let Some((window, at)) = reset_from_usage(&limits, window, now_unix()) else {
                return;
            };
            if app.limit_pauses.update(&project, &session, |p| {
                if p.resets_at_unix.is_some() {
                    return false;
                }
                p.resets_at_unix = Some(at);
                if p.window == LimitWindow::Usage {
                    p.window = window;
                }
                true
            }) {
                if app.limit_reset_action() == LimitResetAction::SnoozeAndResume
                    && let Err(e) = app.set_chat_snoozed(&project, &session, Some(at as u64))
                {
                    tracing::warn!("couldn't snooze {project}/{session}: {e:#}");
                }
                emit_changed(&app, &project, &session);
            }
        });
    }
}

// ---------------------------------------------------------------------------------------------
// Actions from Chat
// ---------------------------------------------------------------------------------------------

/// Turns auto-resume on or off for a paused thread (on also forgets earlier failed attempts).
pub fn set_auto_resume(app: &App, project: &str, session: &str, on: bool) -> bool {
    let changed = app.limit_pauses.update(project, session, |p| {
        if p.auto_resume == on {
            return false;
        }
        p.auto_resume = on;
        if on {
            p.attempts = 0;
            p.last_attempt_unix = None;
        }
        true
    });
    if changed {
        emit_changed(app, project, session);
    }
    changed
}

/// Forgets a pause without resuming (the countdown and auto-resume go away).
pub fn dismiss(app: &App, project: &str, session: &str) -> bool {
    let removed = app.limit_pauses.remove(project, session).is_some();
    if removed {
        emit_changed(app, project, session);
    }
    removed
}

/// Sends [`RESUME_PROMPT`] to a paused thread now.
pub async fn resume_now(app: &Arc<App>, project: &str, session: &str) -> anyhow::Result<()> {
    resume(app, project, session, false).await
}

async fn resume(app: &Arc<App>, project: &str, session: &str, automatic: bool) -> anyhow::Result<()> {
    let pause = app
        .limit_pauses
        .get(project, session)
        .context("This thread is no longer paused.")?;
    if pause.resuming && !automatic {
        anyhow::bail!("This thread is already resuming.");
    }
    app.limit_pauses.update(project, session, |p| {
        p.resuming = true;
        true
    });
    match send_resume_prompt(app, &pause).await {
        Ok(()) => {
            if let Err(e) = app.set_chat_snoozed(project, session, None) {
                tracing::warn!("couldn't unsnooze {project}/{session} on resume: {e:#}");
            }
            app.bus.emit(AppEvent::LimitPause(LimitPauseEvent::Resumed {
                project: project.to_string(),
                session: session.to_string(),
                text: RESUME_PROMPT.to_string(),
                automatic,
            }));
            emit_changed(app, project, session);
            Ok(())
        }
        Err(ResumeError::Busy) => {
            // Someone already prompted the thread; it's no longer waiting on the limit.
            dismiss(app, project, session);
            Ok(())
        }
        Err(ResumeError::Failed(e)) => {
            let now = now_unix();
            app.limit_pauses.update(project, session, |p| {
                p.resuming = false;
                if automatic {
                    p.attempts += 1;
                    p.last_attempt_unix = Some(now);
                    if p.attempts >= MAX_AUTO_RESUME_ATTEMPTS {
                        p.auto_resume = false;
                    }
                }
                true
            });
            emit_changed(app, project, session);
            Err(e)
        }
    }
}

enum ResumeError {
    Busy,
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for ResumeError {
    fn from(e: anyhow::Error) -> Self {
        Self::Failed(e)
    }
}

async fn send_resume_prompt(app: &Arc<App>, pause: &LimitPause) -> Result<(), ResumeError> {
    let backend = pause
        .backend()
        .with_context(|| format!("Unknown harness `{}`.", pause.harness))?;
    if let Some(provider) = backend.subscription_provider()
        && !app.is_subscription_provider_enabled(provider)
    {
        return Err(anyhow::anyhow!("{} is turned off in Settings.", provider.label()).into());
    }
    let proj = app
        .project(&pause.project_id)
        .context("The thread's project no longer exists.")?;
    let eng = app
        .engines
        .get_for_session(app, &proj, backend, Some(&pause.session_id))
        .await?;
    if eng.is_busy(&pause.session_id) {
        return Err(ResumeError::Busy);
    }
    // An empty model keeps whatever the harness session already runs on.
    let model = pause
        .model
        .clone()
        .or_else(|| app.chat_model(&pause.project_id, &pause.session_id))
        .unwrap_or_default();
    eng.prompt_with_reasoning(
        app.bus.clone(),
        &pause.session_id,
        RESUME_PROMPT,
        &[],
        None,
        &model,
        None,
    )?;
    Ok(())
}

/// Spawns the loop that resumes paused threads once their limit resets (holding `Weak<App>`).
pub fn start_scheduler(app: Arc<App>) -> tokio::task::JoinHandle<()> {
    let wake = app.limit_pauses.wake.clone();
    let weak_app = Arc::downgrade(&app);
    drop(app);
    tokio::spawn(async move {
        loop {
            let Some(app) = weak_app.upgrade() else {
                break;
            };
            for pause in app.limit_pauses.claim_due(now_unix()) {
                let app = app.clone();
                tokio::spawn(async move {
                    if let Err(e) = resume(&app, &pause.project_id, &pause.session_id, true).await {
                        tracing::warn!(
                            "auto-resume of {}/{} after the {} failed: {e:#}",
                            pause.project_id,
                            pause.session_id,
                            pause.window.label()
                        );
                    }
                });
            }
            let sleep_for = app.limit_pauses.next_sleep(now_unix());
            drop(app);
            tokio::select! {
                _ = tokio::time::sleep(sleep_for) => {}
                _ = wake.notified() => {}
            }
        }
    })
}

// ---------------------------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------------------------

/// The usage limit behind a failed ACP turn, if that is why it failed: the JSON-RPC error's code
/// and data when the harness sent them, else its text.
pub fn detect_from_error(err: &anyhow::Error, now: DateTime<Local>) -> Option<UsageLimitHit> {
    if let Some(rpc) = err.chain().find_map(|c| c.downcast_ref::<RpcError>())
        && let Some(hit) = detect_from_rpc(rpc.code, &rpc.message, rpc.data.as_ref(), now)
    {
        return Some(hit);
    }
    detect_from_text(&format!("{err:#}"), now)
}

/// The usage limit named by a JSON-RPC error: ACP's `-32003` (Quota exceeded), the Claude
/// adapter's `errorKind: "rate_limit"` with a rejected `rateLimit`, or Codex's
/// `codexErrorInfo: "usageLimitExceeded"`. Falls back to the text.
pub fn detect_from_rpc(
    code: Option<i64>,
    message: &str,
    data: Option<&Value>,
    now: DateTime<Local>,
) -> Option<UsageLimitHit> {
    let data_text = data.and_then(|d| {
        d.get("message")
            .and_then(Value::as_str)
            .or_else(|| d.get("additionalDetails").and_then(Value::as_str))
            .or_else(|| d.as_str())
    });
    let text = match data_text.map(str::trim).filter(|t| !t.is_empty()) {
        Some(extra) if !message.contains(extra) => format!("{message}\n{extra}"),
        _ => message.to_string(),
    };
    let rate_limit = data.and_then(|d| d.get("rateLimit"));
    let rejected = rate_limit
        .and_then(|r| r.get("status"))
        .and_then(Value::as_str)
        == Some("rejected");
    let error_kind = data.and_then(|d| d.get("errorKind")).and_then(Value::as_str);
    let codex_usage = data
        .and_then(|d| d.get("codexErrorInfo"))
        .and_then(Value::as_str)
        .is_some_and(|k| k.eq_ignore_ascii_case("usageLimitExceeded"));
    let structured = code == Some(-32003) || (error_kind == Some("rate_limit") && rejected) || codex_usage;
    if !structured {
        return detect_from_text(&text, now);
    }
    let from_text = detect_from_text(&text, now);
    let window = data
        .and_then(|d| d.get("meterId"))
        .and_then(Value::as_str)
        .and_then(LimitWindow::from_id)
        .or_else(|| {
            rate_limit
                .and_then(|r| r.get("rateLimitType"))
                .and_then(Value::as_str)
                .and_then(LimitWindow::from_id)
        })
        .or_else(|| from_text.as_ref().map(|h| h.window))
        .unwrap_or_default();
    let resets_at_unix = data
        .and_then(|d| d.get("resetsAt"))
        .and_then(timestamp_value)
        .or_else(|| rate_limit.and_then(|r| r.get("resetsAt")).and_then(timestamp_value))
        .or_else(|| from_text.as_ref().and_then(|h| h.resets_at_unix));
    Some(UsageLimitHit {
        window,
        resets_at_unix,
        message: display_message(&text),
    })
}

/// A Unix-seconds number (or milliseconds), or an RFC-3339 string.
fn timestamp_value(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            let raw = n.as_f64()?;
            let secs = if raw > 1e12 { raw / 1000.0 } else { raw };
            (secs > 0.0).then_some(secs.round() as i64)
        }
        Value::String(s) => providers::parse_rfc3339_unix(s).or_else(|| s.trim().parse::<i64>().ok()),
        _ => None,
    }
}

const LIMIT_PHRASES: &[&str] = &[
    "usage limit",
    "5-hour limit",
    "five-hour limit",
    "5 hour limit",
    "weekly limit",
    "session limit",
    "hit your limit",
    "hit your opus limit",
    "hit your sonnet limit",
    "quota exceeded",
    "quota exhausted",
    "exhausted your quota",
    "usagelimitexceeded",
    "usage_limit_exceeded",
];

static LEGACY_EPOCH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"limit reached\|(\d{10,13})\b").expect("legacy epoch regex"));
static RELATIVE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:try again|resets?|reset|available again|retry)\s+in\s+(?:about\s+|~\s*)?((?:\d+\s*(?:days?|d|hours?|hrs?|h|minutes?|mins?|m|seconds?|secs?|s)\b[\s,]*(?:and\s+)?)+)",
    )
    .expect("relative reset regex")
});
static RELATIVE_PART_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(\d+)\s*(days?|d|hours?|hrs?|h|minutes?|mins?|m|seconds?|secs?|s)\b")
        .expect("relative part regex")
});
static ABSOLUTE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:resets?|reset at|try again at|again at|available at|limit will reset at)\s+(?:at\s+|on\s+)?([^()\n·|]{1,40})")
        .expect("absolute reset regex")
});
static TIME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(\d{1,2})(?::(\d{2}))?\s*(am|pm)\b|\b(\d{1,2}):(\d{2})\b").expect("time regex")
});
static MONTH_DAY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(jan|feb|mar|apr|may|jun|jul|aug|sep|sept|oct|nov|dec)[a-z]*\.?\s+(\d{1,2})(?:st|nd|rd|th)?\b(?:,?\s+(\d{4}))?")
        .expect("month day regex")
});
static WEEKDAY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(mon(?:day)?|tue(?:s(?:day)?)?|wed(?:nesday)?|thu(?:rs?(?:day)?)?|fri(?:day)?|sat(?:urday)?|sun(?:day)?)\b",
    )
    .expect("weekday regex")
});

/// The usage limit an error text describes, e.g. Claude's "You've hit your 5-hour limit ·
/// resets 10:20pm (Europe/Oslo)" or Codex's "You've hit your usage limit. … try again at
/// 3:41 PM." Only call this on the error of a subscription turn: plain text is too loose a
/// signal for assistant replies.
pub fn detect_from_text(text: &str, now: DateTime<Local>) -> Option<UsageLimitHit> {
    let lower = text.to_lowercase();
    if lower.contains("context") && !lower.contains("usage limit") {
        return None;
    }
    let named = LIMIT_PHRASES.iter().any(|p| lower.contains(p));
    let legacy = LEGACY_EPOCH_RE.is_match(&lower);
    if !named && !legacy {
        return None;
    }
    let window = if lower.contains("5-hour") || lower.contains("five-hour") || lower.contains("5 hour") {
        LimitWindow::FiveHour
    } else if lower.contains("weekly") || lower.contains("7-day") || lower.contains("seven-day") {
        LimitWindow::Weekly
    } else {
        LimitWindow::Usage
    };
    Some(UsageLimitHit {
        window,
        resets_at_unix: parse_reset_from_text(text, now),
        message: display_message(text),
    })
}

/// Opening words of a limit notice a harness streamed as its reply instead of failing the turn.
const REPLY_NOTICE_PREFIXES: &[&str] = &[
    "you've hit your",
    "you have hit your",
    "you’ve hit your",
    "you've reached your usage limit",
    "you have reached your usage limit",
    "claude ai usage limit reached",
    "claude usage limit reached",
    "usage limit reached",
    "5-hour limit reached",
    "weekly limit reached",
];

/// The usage limit a turn's whole (short) reply announces, e.g. a harness that streams
/// "You've hit your usage limit…" and ends the turn normally. Stricter than
/// [`detect_from_text`]: the reply must open with a known notice, so an answer that merely talks
/// about limits never pauses the thread.
pub fn detect_from_reply(reply: &str, now: DateTime<Local>) -> Option<UsageLimitHit> {
    let trimmed = reply.trim().trim_start_matches(['*', '_', '#', '>', ' ', '⚠', '️']).trim();
    let lower = trimmed.to_lowercase();
    if !REPLY_NOTICE_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return None;
    }
    detect_from_text(trimmed, now)
}

/// A reset time written in a limit message, read in local time (the CLIs print the system's
/// time zone): `|1735689600`, "resets in 2h 15m", "try again in 3 hours 4 minutes",
/// "resets 10:20pm", "resets Jan 5, 10am", "try again at Jan 2nd, 2027 3:41 PM".
pub fn parse_reset_from_text(text: &str, now: DateTime<Local>) -> Option<i64> {
    if let Some(c) = LEGACY_EPOCH_RE.captures(&text.to_lowercase()) {
        let raw: i64 = c[1].parse().ok()?;
        return Some(if raw > 1_000_000_000_000 { raw / 1000 } else { raw });
    }
    if let Some(c) = RELATIVE_RE.captures(text) {
        let mut secs: i64 = 0;
        for part in RELATIVE_PART_RE.captures_iter(&c[1]) {
            let n: i64 = part[1].parse().ok()?;
            let unit = part[2].to_ascii_lowercase();
            secs += n * match unit.chars().next()? {
                'd' => 86_400,
                'h' => 3_600,
                'm' => 60,
                _ => 1,
            };
        }
        if secs > 0 {
            return Some(now.timestamp() + secs);
        }
    }
    for c in ABSOLUTE_RE.captures_iter(text) {
        if let Some(at) = parse_when(&c[1], now) {
            return Some(at);
        }
    }
    None
}

fn parse_when(when: &str, now: DateTime<Local>) -> Option<i64> {
    let time = TIME_RE.captures(when).and_then(|c| {
        let (hour, minute, meridiem) = if let Some(h) = c.get(1) {
            let m = c.get(2).map_or(Ok(0), |m| m.as_str().parse::<u32>());
            (h.as_str().parse::<u32>().ok()?, m.ok()?, c.get(3).map(|m| m.as_str().to_ascii_lowercase()))
        } else {
            (c.get(4)?.as_str().parse().ok()?, c.get(5)?.as_str().parse().ok()?, None)
        };
        let hour = match meridiem.as_deref() {
            Some("am") if hour == 12 => 0,
            Some("am") => hour,
            Some(_) if hour == 12 => 12,
            Some(_) => hour + 12,
            None => hour,
        };
        NaiveTime::from_hms_opt(hour, minute, 0)
    });
    let date = MONTH_DAY_RE.captures(when).and_then(|c| {
        let month = month_number(&c[1])?;
        let day: u32 = c[2].parse().ok()?;
        let explicit_year = c.get(3).and_then(|y| y.as_str().parse::<i32>().ok());
        let year = explicit_year.unwrap_or(now.year());
        let date = NaiveDate::from_ymd_opt(year, month, day)?;
        // "Jan 5" seen on Dec 30 means next year.
        if explicit_year.is_none() && date < now.date_naive() - ChronoDuration::days(1) {
            NaiveDate::from_ymd_opt(year + 1, month, day)
        } else {
            Some(date)
        }
    });
    let weekday = if date.is_none() {
        WEEKDAY_RE.captures(when).and_then(|c| weekday_number(&c[1]))
    } else {
        None
    };
    if time.is_none() && date.is_none() {
        return None;
    }
    let today = now.date_naive();
    let day = match (date, weekday) {
        (Some(d), _) => d,
        (None, Some(wd)) => {
            let ahead = (i64::from(wd) - i64::from(today.weekday().num_days_from_monday())).rem_euclid(7);
            today + ChronoDuration::days(ahead)
        }
        (None, None) => today,
    };
    let local = Local
        .from_local_datetime(&day.and_time(time.unwrap_or(NaiveTime::MIN)))
        .earliest()?;
    let mut at = local.timestamp();
    // A bare time already past today means the same time tomorrow (a weekday, next week).
    if date.is_none() && at < now.timestamp() - 60 {
        at += if weekday.is_some() { 7 * 86_400 } else { 86_400 };
    }
    Some(at)
}

fn month_number(name: &str) -> Option<u32> {
    let n = match &name.to_ascii_lowercase()[..3] {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    Some(n)
}

fn weekday_number(name: &str) -> Option<u32> {
    let n = match &name.to_ascii_lowercase()[..3] {
        "mon" => 0,
        "tue" => 1,
        "wed" => 2,
        "thu" => 3,
        "fri" => 4,
        "sat" => 5,
        "sun" => 6,
        _ => return None,
    };
    Some(n)
}

/// First non-empty line without the legacy `|epoch` suffix, capped at [`MAX_MESSAGE_CHARS`].
fn display_message(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.eq_ignore_ascii_case("internal error") && !l.eq_ignore_ascii_case("quota exceeded"))
        .or_else(|| text.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or("");
    let line = match line.rfind('|') {
        Some(i) if line[i + 1..].chars().all(|c| c.is_ascii_digit()) && i + 1 < line.len() => &line[..i],
        _ => line,
    };
    let mut out: String = line.chars().take(MAX_MESSAGE_CHARS).collect();
    if line.chars().count() > MAX_MESSAGE_CHARS {
        out.push('…');
    }
    out
}

/// The reset of the window that blocks a retry, from the provider's usage snapshot: the named
/// window and every used-up window (all must reset before a retry passes), latest first.
pub fn reset_from_usage(
    limits: &ProviderUsageLimits,
    window: LimitWindow,
    now_unix: i64,
) -> Option<(LimitWindow, i64)> {
    let reset = |w: &UsageWindow| {
        w.resets_at_unix
            .or_else(|| w.resets_in_secs.map(|s| limits.fetched_at_unix + s as i64))
            .filter(|&t| t > now_unix)
    };
    let used_up = |w: &UsageWindow| w.remaining_pct <= 1.0;
    let mut candidates: Vec<(LimitWindow, i64)> = Vec::new();
    for (kind, w) in [
        (LimitWindow::FiveHour, limits.five_hour.as_ref()),
        (LimitWindow::Weekly, limits.weekly.as_ref()),
    ] {
        if let Some(w) = w
            && (kind == window || used_up(w))
            && let Some(at) = reset(w)
        {
            candidates.push((kind, at));
        }
    }
    for w in &limits.extra_windows {
        if used_up(w)
            && let Some(at) = reset(w)
        {
            candidates.push((LimitWindow::Usage, at));
        }
    }
    candidates.into_iter().max_by_key(|&(_, at)| at)
}

/// Compact countdown to `at_unix`, e.g. `"1h 23m"`, `"42m"`, `"2d 4h"`, `"<1m"`.
pub fn format_countdown(at_unix: i64, now_unix: i64) -> String {
    let secs = (at_unix - now_unix).max(0);
    if secs < 60 {
        return "<1m".into();
    }
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = ((secs % 3_600 + 59) / 60).min(59);
    if days > 0 {
        if hours > 0 { format!("{days}d {hours}h") } else { format!("{days}d") }
    } else if hours > 0 {
        if mins > 0 { format!("{hours}h {mins}m") } else { format!("{hours}h") }
    } else {
        let mins = (secs + 59) / 60;
        if mins >= 60 { "1h".into() } else { format!("{mins}m") }
    }
}

/// Local clock time of `at_unix`, with the weekday when it isn't today (e.g. `"22:20"`,
/// `"Mon 10:00"`).
pub fn format_reset_clock(at_unix: i64, now_unix: i64) -> String {
    let (Some(at), Some(now)) = (
        Local.timestamp_opt(at_unix, 0).single(),
        Local.timestamp_opt(now_unix, 0).single(),
    ) else {
        return String::new();
    };
    if at.date_naive() == now.date_naive() {
        at.format("%H:%M").to_string()
    } else if at.date_naive() == now.date_naive() + ChronoDuration::days(1) {
        format!("tomorrow {}", at.format("%H:%M"))
    } else if at_unix - now_unix < 6 * 86_400 {
        at.format("%a %H:%M").to_string()
    } else {
        at.format("%b %-d %H:%M").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, mo, d, h, mi, 0).earliest().unwrap()
    }

    #[test]
    fn claude_quota_error_uses_structured_reset_and_window() {
        let now = at(2026, 12, 30, 21, 19);
        let data = json!({
            "poolId": "plan",
            "meterId": "five_hour",
            "resetsAt": "2026-12-30T21:20:00Z",
            "errorKind": "rate_limit",
            "rateLimit": { "status": "rejected", "rateLimitType": "five_hour", "resetsAt": 1798665600 }
        });
        let hit = detect_from_rpc(
            Some(-32003),
            "You've hit your 5-hour limit · resets 10:20pm (Europe/Oslo)",
            Some(&data),
            now,
        )
        .unwrap();
        assert_eq!(hit.window, LimitWindow::FiveHour);
        assert_eq!(hit.resets_at_unix, Some(1_798_665_600));
        assert_eq!(hit.message, "You've hit your 5-hour limit · resets 10:20pm (Europe/Oslo)");
    }

    #[test]
    fn claude_weekly_window_from_rate_limit_type() {
        let now = at(2026, 12, 30, 12, 0);
        let data = json!({
            "errorKind": "rate_limit",
            "rateLimit": { "status": "rejected", "rateLimitType": "seven_day", "resetsAt": 1799000000 }
        });
        let hit = detect_from_rpc(None, "You've hit your weekly limit", Some(&data), now).unwrap();
        assert_eq!(hit.window, LimitWindow::Weekly);
        assert_eq!(hit.resets_at_unix, Some(1_799_000_000));
    }

    #[test]
    fn a_burst_429_without_rejected_window_is_not_a_quota() {
        let now = at(2026, 12, 30, 12, 0);
        let data = json!({ "errorKind": "rate_limit" });
        assert!(detect_from_rpc(Some(-32603), "Internal error: API Error: 429 Too Many Requests", Some(&data), now).is_none());
    }

    #[test]
    fn codex_usage_limit_reads_reset_from_data_message() {
        let now = at(2026, 12, 30, 12, 0);
        let data = json!({
            "message": "You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro) or try again at 3:41 PM.",
            "codexErrorInfo": "usageLimitExceeded"
        });
        let hit = detect_from_rpc(Some(-32603), "Internal error", Some(&data), now).unwrap();
        assert_eq!(hit.window, LimitWindow::Usage);
        assert_eq!(hit.resets_at_unix, Some(at(2026, 12, 30, 15, 41).timestamp()));
        assert!(hit.message.starts_with("You've hit your usage limit."), "{}", hit.message);
    }

    #[test]
    fn text_reset_times_parse_in_local_time() {
        let now = at(2026, 12, 30, 21, 19);
        let p = |t: &str| parse_reset_from_text(t, now);
        assert_eq!(p("You've hit your 5-hour limit · resets 10:20pm (Europe/Oslo)"), Some(at(2026, 12, 30, 22, 20).timestamp()));
        // A time already past today is tomorrow.
        assert_eq!(p("5-hour limit reached ∙ resets 3am"), Some(at(2026, 12, 31, 3, 0).timestamp()));
        // A date in early January seen in late December is next year.
        assert_eq!(p("You've hit your weekly limit · resets Jan 5, 10am (Europe/Oslo)"), Some(at(2027, 1, 5, 10, 0).timestamp()));
        assert_eq!(p("try again at Jan 2nd, 2027 3:41 PM."), Some(at(2027, 1, 2, 15, 41).timestamp()));
        assert_eq!(p("Your limit will reset at 23:05."), Some(at(2026, 12, 30, 23, 5).timestamp()));
        // Words that merely start like a weekday don't move the day.
        assert_eq!(p("Your limit resets at 11pm, thus please wait"), Some(at(2026, 12, 30, 23, 0).timestamp()));
        assert_eq!(p("resets at 9am. Monthly plans available"), Some(at(2026, 12, 31, 9, 0).timestamp()));
        assert_eq!(p("Try again in 2 days 3 hours 4 minutes."), Some(now.timestamp() + 2 * 86_400 + 3 * 3_600 + 4 * 60));
        assert_eq!(p("Usage limit reached, resets in 1h 30m"), Some(now.timestamp() + 5_400));
        assert_eq!(p("Claude AI usage limit reached|1798665600"), Some(1_798_665_600));
        assert_eq!(p("You've hit your usage limit."), None);
    }

    #[test]
    fn text_detection_needs_a_limit_phrase() {
        let now = at(2026, 12, 30, 12, 0);
        assert!(detect_from_text("Prompt is too long: context limit reached, try again", now).is_none());
        assert!(detect_from_text("Claude stopped; see claude-acp.log", now).is_none());
        let hit = detect_from_text("Claude AI usage limit reached|1798665600", now).unwrap();
        assert_eq!(hit.message, "Claude AI usage limit reached");
        assert_eq!(hit.window, LimitWindow::Usage);
        let weekly = detect_from_text("You've hit your weekly limit · resets Mon 9am", now).unwrap();
        assert_eq!(weekly.window, LimitWindow::Weekly);
        assert!(weekly.resets_at_unix.is_some());
    }

    #[test]
    fn replies_pause_only_when_they_open_with_a_limit_notice() {
        let now = at(2026, 12, 30, 12, 0);
        let hit = detect_from_reply(
            "You've hit your usage limit. Upgrade to Plus to continue using Codex, or try again in 3 hours 2 minutes.\n\n",
            now,
        )
        .unwrap();
        assert_eq!(hit.resets_at_unix, Some(now.timestamp() + 3 * 3_600 + 2 * 60));
        assert!(detect_from_reply("**5-hour limit reached** · resets 3pm", now).is_some());
        assert!(detect_from_reply("Your weekly limit resets on Monday, so you have plenty left.", now).is_none());
        assert!(detect_from_reply("Done. I also documented the usage limit handling.", now).is_none());
    }

    #[test]
    fn detect_from_error_finds_rpc_data_through_context() {
        let now = at(2026, 12, 30, 12, 0);
        let rpc = RpcError {
            message: "Quota exceeded".into(),
            code: Some(-32003),
            data: Some(json!({ "meterId": "seven_day", "resetsAt": "2027-01-04T09:00:00Z" })),
        };
        let err = anyhow::Error::new(rpc).context("Claude prompt failed");
        let hit = detect_from_error(&err, now).unwrap();
        assert_eq!(hit.window, LimitWindow::Weekly);
        assert_eq!(hit.resets_at_unix, providers::parse_rfc3339_unix("2027-01-04T09:00:00Z"));
        assert_eq!(hit.message, "Quota exceeded");
    }

    fn pause(resets: Option<i64>) -> LimitPause {
        LimitPause {
            project_id: "p".into(),
            session_id: "s".into(),
            harness: "claude".into(),
            window: LimitWindow::FiveHour,
            resets_at_unix: resets,
            hit_at_unix: 1_000,
            message: String::new(),
            auto_resume: true,
            attempts: 0,
            last_attempt_unix: None,
            model: None,
            resuming: false,
        }
    }

    #[test]
    fn resume_time_waits_past_reset_and_backs_off() {
        let p = pause(Some(2_000));
        assert_eq!(p.resume_at_unix(), 2_000 + RESUME_GRACE_SECS);
        assert!(!p.is_due(2_000));
        assert!(p.is_due(2_000 + RESUME_GRACE_SECS));
        assert_eq!(p.remaining_fraction(1_500), Some(0.5));
        assert_eq!(p.headline(), "Claude 5-hour limit reached");

        let unknown = pause(None);
        assert_eq!(unknown.resume_at_unix(), 1_000 + UNKNOWN_RESET_RETRY_SECS);

        let retried = LimitPause { attempts: 2, last_attempt_unix: Some(2_100), ..pause(Some(2_000)) };
        assert_eq!(retried.resume_at_unix(), 2_100 + (RETRY_BACKOFF_SECS << 2));

        let off = LimitPause { auto_resume: false, ..pause(Some(0)) };
        assert!(!off.is_due(10_000));
    }

    #[test]
    fn store_renews_resumed_pause_and_stops_after_max_attempts() {
        let dir = std::env::temp_dir().join(format!("limit-pauses-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("limit-pauses.json");
        let _ = std::fs::remove_file(&path);
        let store = LimitPauses::load(path.clone());
        let hit = UsageLimitHit { window: LimitWindow::FiveHour, resets_at_unix: Some(5_000), message: "m".into() };
        let first = store.record_hit("p", "s", AcpBackend::Claude, &hit, None, LimitResetAction::AutoResume, 1_000);
        assert!(first.auto_resume);
        assert_eq!(first.attempts, 0);
        assert!(store.claim_due(4_000).is_empty());
        let due = store.claim_due(5_000 + RESUME_GRACE_SECS);
        assert_eq!(due.len(), 1);
        assert!(store.claim_due(9_000).is_empty(), "claimed pauses aren't claimed twice");

        // The resumed turn hit the limit again: an attempt, same hit time.
        let again = store.record_hit("p", "s", AcpBackend::Claude, &hit, None, LimitResetAction::AutoResume, 5_100);
        assert_eq!(again.attempts, 1);
        assert_eq!(again.hit_at_unix, 1_000);
        assert!(!again.resuming);

        let mut last = again;
        for n in 2..=MAX_AUTO_RESUME_ATTEMPTS {
            store.update("p", "s", |p| {
                p.resuming = true;
                true
            });
            last = store.record_hit("p", "s", AcpBackend::Claude, &hit, None, LimitResetAction::AutoResume, 6_000);
            assert_eq!(last.attempts, n);
        }
        assert!(!last.auto_resume, "auto-resume stops after {MAX_AUTO_RESUME_ATTEMPTS} attempts");

        // Persisted, and `resuming` is never written.
        let reloaded = LimitPauses::load(path.clone());
        let stored = reloaded.get("p", "s").unwrap();
        assert_eq!(stored.attempts, MAX_AUTO_RESUME_ATTEMPTS);
        assert!(!stored.resuming);
        assert!(reloaded.remove("p", "s").is_some());
        assert!(LimitPauses::load(path).is_empty());

        let waiting = store.record_hit("p", "w", AcpBackend::Codex, &hit, None, LimitResetAction::Wait, 1_000);
        assert!(!waiting.auto_resume);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_snapshot_picks_latest_blocking_reset() {
        let w = |pct: f32, at: i64| UsageWindow {
            label: String::new(),
            remaining_pct: pct,
            resets_at_unix: Some(at),
            resets_in_secs: None,
        };
        let limits = ProviderUsageLimits {
            provider: superviser_core::providers::SubscriptionProvider::Codex,
            plan_label: None,
            no_five_hour_limit: false,
            five_hour: Some(w(0.0, 2_000)),
            weekly: Some(w(40.0, 9_000)),
            extra_windows: Vec::new(),
            note: None,
            fetched_at_unix: 1_000,
        };
        assert_eq!(reset_from_usage(&limits, LimitWindow::Usage, 1_000), Some((LimitWindow::FiveHour, 2_000)));
        assert_eq!(reset_from_usage(&limits, LimitWindow::Weekly, 1_000), Some((LimitWindow::Weekly, 9_000)));
        let both = ProviderUsageLimits { weekly: Some(w(0.0, 9_000)), ..limits.clone() };
        assert_eq!(reset_from_usage(&both, LimitWindow::FiveHour, 1_000), Some((LimitWindow::Weekly, 9_000)));
        assert_eq!(reset_from_usage(&limits, LimitWindow::Usage, 3_000), None);
    }

    #[test]
    fn countdown_formats() {
        assert_eq!(format_countdown(1_030, 1_000), "<1m");
        assert_eq!(format_countdown(1_000 + 42 * 60, 1_000), "42m");
        assert_eq!(format_countdown(1_000 + 3_600 + 23 * 60, 1_000), "1h 23m");
        assert_eq!(format_countdown(1_000 + 2 * 86_400 + 4 * 3_600, 1_000), "2d 4h");
        assert_eq!(format_countdown(1_000 + 5 * 3_600, 1_000), "5h");
        assert_eq!(format_countdown(1_000 + 3_541, 1_000), "1h");
    }
}
