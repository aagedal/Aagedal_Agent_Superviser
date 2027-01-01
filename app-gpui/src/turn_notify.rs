//! Desktop notifications for chat turns: a thread needs approval, asked a question, failed,
//! or (if chosen in Settings → General) finished.
//!
//! One app-wide listener handles built-in and ACP harness sessions alike, so several chat
//! windows never send the same notification twice. Nothing is sent for a thread that is on
//! screen in the focused window, and each thread gets at most one notification per kind until
//! the user looks at it.
//!
//! Delivery reuses `superviser_backend::notify` (AppleScript `display notification` on macOS,
//! `notify-send` on Linux), which can't react to clicks, so clicking a notification doesn't
//! open the thread.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{AnyWindowHandle, App, Entity};
use serde_json::Value;
use superviser_backend::notify::{NotifyTarget, TurnAlertKind, send_system_notification_to};
use superviser_backend::{AcpEvent, AppEvent, ChatEvent, EventMask, UserQuestionItem};

use crate::backend::Backend;
use crate::chat::ChatWindow;
use crate::windows::AppGlobals;

/// How often threads on screen are marked as seen (which lets them notify again).
const SEEN_SWEEP_INTERVAL: Duration = Duration::from_secs(2);
/// Longest command or question quoted in a notification body.
const MAX_QUOTE_CHARS: usize = 60;

/// A turn event worth a notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnAlert {
    pub session: String,
    /// Known for ACP sessions; built-in events don't carry it.
    pub project: Option<String>,
    pub kind: TurnAlertKind,
    pub body: String,
}

/// The notification a backend event calls for, if any (before settings and focus).
pub(crate) fn alert_for(event: &AppEvent) -> Option<TurnAlert> {
    let alert = |session: &str, project: Option<&str>, kind, body: String| TurnAlert {
        session: session.to_string(),
        project: project.map(str::to_string),
        kind,
        body,
    };
    match event {
        AppEvent::Chat(ChatEvent::Approval {
            chat,
            name,
            arguments,
            ..
        }) => Some(alert(
            chat,
            None,
            TurnAlertKind::Approval,
            format!("Needs approval: {}", describe_call(name, arguments)),
        )),
        AppEvent::Chat(ChatEvent::UserQuestion {
            chat, questions, ..
        }) => Some(alert(chat, None, TurnAlertKind::Question, question_body(questions))),
        AppEvent::Chat(ChatEvent::State {
            chat,
            busy: false,
            error,
        }) => Some(match error {
            Some(err) => alert(chat, None, TurnAlertKind::Failed, failed_body(err)),
            None => alert(chat, None, TurnAlertKind::Finished, "Finished".into()),
        }),
        AppEvent::Acp(AcpEvent::Permission {
            project,
            session,
            tool_call,
            ..
        }) => Some(alert(
            session,
            Some(project),
            TurnAlertKind::Approval,
            format!("Needs approval: {}", describe_acp_call(tool_call)),
        )),
        AppEvent::Acp(AcpEvent::State {
            project,
            session,
            busy: false,
            stop_reason,
            error,
        }) => match (error, stop_reason.as_deref()) {
            (Some(err), _) => Some(alert(
                session,
                Some(project),
                TurnAlertKind::Failed,
                failed_body(err),
            )),
            // The user pressed Stop: they know.
            (None, Some("cancelled")) => None,
            (None, Some("refusal")) => Some(alert(
                session,
                Some(project),
                TurnAlertKind::Failed,
                "Turn failed: the model refused".into(),
            )),
            (None, _) => Some(alert(
                session,
                Some(project),
                TurnAlertKind::Finished,
                "Finished".into(),
            )),
        },
        _ => None,
    }
}

/// A built-in tool call in a few words: "run `cargo test`", "edit src/main.rs", "web_fetch".
pub(crate) fn describe_call(name: &str, arguments: &str) -> String {
    let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
    if let Some(cmd) = args["command"].as_str().filter(|c| !c.trim().is_empty()) {
        return format!("run `{}`", quote(cmd));
    }
    let path = ["path", "file_path", "filePath", "file"]
        .iter()
        .find_map(|key| args[*key].as_str().filter(|p| !p.trim().is_empty()));
    match path {
        Some(path) => format!("{name} {}", quote(path)),
        None => name.to_string(),
    }
}

/// An ACP permission request's tool call in a few words (its title, else its kind).
fn describe_acp_call(tool_call: &Value) -> String {
    ["title", "kind"]
        .iter()
        .find_map(|key| tool_call[*key].as_str().filter(|t| !t.trim().is_empty()))
        .map(quote)
        .unwrap_or_else(|| "a tool call".into())
}

fn question_body(questions: &[UserQuestionItem]) -> String {
    match questions.first().map(|q| q.question.trim()).filter(|q| !q.is_empty()) {
        Some(q) => format!("Asked a question: {}", quote(q)),
        None => "Asked a question".into(),
    }
}

fn failed_body(error: &str) -> String {
    if superviser_backend::usage_limit::detect_from_text(error, chrono::Local::now()).is_some() {
        return format!("Paused by a usage limit: {}", quote(error));
    }
    let first = error.lines().map(str::trim).find(|l| !l.is_empty());
    match first {
        Some(line) => format!("Turn failed: {}", quote(line)),
        None => "Turn failed".into(),
    }
}

/// First line, at most [`MAX_QUOTE_CHARS`] characters.
fn quote(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let mut out: String = line.chars().take(MAX_QUOTE_CHARS).collect();
    if line.chars().count() > MAX_QUOTE_CHARS {
        out = out.trim_end().to_string();
        out.push('…');
    }
    out
}

/// At most one notification per thread and kind until the user looks at the thread.
#[derive(Debug, Default)]
pub(crate) struct Coalescer {
    sent: HashSet<(String, TurnAlertKind)>,
}

impl Coalescer {
    /// Whether to send this one (and remember that it was).
    pub fn admit(&mut self, session: &str, kind: TurnAlertKind) -> bool {
        self.sent.insert((session.to_string(), kind))
    }

    /// The user looked at the thread: it may notify again.
    pub fn seen(&mut self, session: &str) {
        self.sent.retain(|(s, _)| s != session);
    }
}

/// Starts the app-wide listener.
pub fn start(backend: &Arc<Backend>, cx: &mut App) {
    let coalescer = Rc::new(RefCell::new(Coalescer::default()));
    let app = backend.app.clone();
    let mut rx = app.bus.subscribe_filtered(EventMask::CHAT | EventMask::ACP);

    let events_coalescer = coalescer.clone();
    cx.spawn(async move |cx| {
        while let Some(event) = rx.recv().await {
            let Some(alert) = alert_for(&event) else {
                continue;
            };
            if !app.turn_notifications().allows(alert.kind) {
                continue;
            }
            // A task from another machine: that machine tells its user.
            if app.peer_tasks.is_incoming_session(&alert.session) {
                continue;
            }
            cx.update(|cx| {
                let views = chat_views(cx);
                let on_screen = sessions_on_screen(&views, cx);
                let mut coalescer = events_coalescer.borrow_mut();
                if on_screen.contains(&alert.session) {
                    coalescer.seen(&alert.session);
                    return;
                }
                if !coalescer.admit(&alert.session, alert.kind) {
                    return;
                }
                let (title, project_name) = thread_title(&app, &alert, &views, cx);
                send_system_notification_to(
                    &title,
                    project_name.as_deref(),
                    &alert.body,
                    alert.kind == TurnAlertKind::Failed,
                    Some(NotifyTarget {
                        project_id: alert.project.clone(),
                        session_id: alert.session.clone(),
                    }),
                );
            });
        }
    })
    .detach();

    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(SEEN_SWEEP_INTERVAL).await;
            cx.update(|cx| {
                let views = chat_views(cx);
                let mut coalescer = coalescer.borrow_mut();
                for session in sessions_on_screen(&views, cx) {
                    coalescer.seen(&session);
                }
            });
        }
    })
    .detach();
}

/// Every chat view, with its window and whether that window shows it right now.
fn chat_views(cx: &App) -> Vec<(AnyWindowHandle, Entity<ChatWindow>, bool)> {
    let Some(globals) = cx.try_global::<AppGlobals>() else {
        return Vec::new();
    };
    let mut views = Vec::new();
    if let Some((handle, main)) = &globals.main_window {
        let main = main.read(cx);
        views.push((
            *handle,
            main.chat_view().clone(),
            main.visible_chat_view().is_some(),
        ));
    }
    views.extend(
        globals
            .popout_windows
            .iter()
            .map(|(handle, chat)| (*handle, chat.clone(), true)),
    );
    views
}

/// Threads on screen in the focused window.
fn sessions_on_screen(
    views: &[(AnyWindowHandle, Entity<ChatWindow>, bool)],
    cx: &mut App,
) -> Vec<String> {
    let mut out = Vec::new();
    for (handle, chat, shown) in views {
        if !shown {
            continue;
        }
        let focused = handle
            .update(cx, |_, window, _| window.is_window_active())
            .unwrap_or(false);
        if focused {
            out.extend(chat.read(cx).sessions_on_screen());
        }
    }
    out
}

/// The thread's title and project name, from the chat sidebar or a custom title.
fn thread_title(
    app: &superviser_backend::App,
    alert: &TurnAlert,
    views: &[(AnyWindowHandle, Entity<ChatWindow>, bool)],
    cx: &App,
) -> (String, Option<String>) {
    let listed = views
        .iter()
        .find_map(|(_, chat, _)| chat.read(cx).session_label(&alert.session));
    let project_id = alert
        .project
        .clone()
        .or_else(|| listed.as_ref().map(|(p, _)| p.clone()));
    let custom = project_id
        .as_deref()
        .and_then(|p| app.chat_title(p, &alert.session));
    let project_name = project_id
        .as_deref()
        .and_then(|p| app.project(p))
        .map(|p| p.name);
    let title = custom
        .or_else(|| listed.map(|(_, t)| t))
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| "Agent Superviser".into());
    (title, project_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn describes_calls_in_a_few_words() {
        assert_eq!(
            describe_call("bash", r#"{"command":"cargo test --workspace"}"#),
            "run `cargo test --workspace`"
        );
        assert_eq!(
            describe_call("edit", r#"{"path":"src/main.rs","old":"a"}"#),
            "edit src/main.rs"
        );
        assert_eq!(describe_call("web_fetch", "not json"), "web_fetch");
        let long = format!(r#"{{"command":"echo {}\nsecond line"}}"#, "x".repeat(100));
        let described = describe_call("bash", &long);
        assert!(described.ends_with("…`"), "{described}");
        assert!(!described.contains("second line"));
        assert_eq!(describe_acp_call(&json!({"title": "Run ls -la"})), "Run ls -la");
        assert_eq!(describe_acp_call(&json!({})), "a tool call");
    }

    #[test]
    fn maps_events_to_alerts() {
        let approval = AppEvent::Chat(ChatEvent::Approval {
            chat: "c1".into(),
            call: "call".into(),
            name: "bash".into(),
            arguments: r#"{"command":"cargo test"}"#.into(),
        });
        let a = alert_for(&approval).unwrap();
        assert_eq!(a.kind, TurnAlertKind::Approval);
        assert_eq!(a.body, "Needs approval: run `cargo test`");

        let failed = AppEvent::Chat(ChatEvent::State {
            chat: "c1".into(),
            busy: false,
            error: Some("model not loaded\nmore".into()),
        });
        assert_eq!(alert_for(&failed).unwrap().body, "Turn failed: model not loaded");

        let started = AppEvent::Chat(ChatEvent::State {
            chat: "c1".into(),
            busy: true,
            error: None,
        });
        assert!(alert_for(&started).is_none());

        let acp_state = |stop: Option<&str>| {
            AppEvent::Acp(AcpEvent::State {
                project: "p".into(),
                session: "s".into(),
                busy: false,
                stop_reason: stop.map(str::to_string),
                error: None,
            })
        };
        let limited = AppEvent::Acp(AcpEvent::State {
            project: "p".into(),
            session: "s".into(),
            busy: false,
            stop_reason: None,
            error: Some("You've hit your 5-hour limit · resets 10:20pm (Europe/Oslo)".into()),
        });
        assert_eq!(
            alert_for(&limited).unwrap().body,
            "Paused by a usage limit: You've hit your 5-hour limit · resets 10:20pm (Europe/Oslo)"
        );
        assert!(alert_for(&acp_state(Some("cancelled"))).is_none(), "Stop stays quiet");
        let done = alert_for(&acp_state(Some("end_turn"))).unwrap();
        assert_eq!(done.kind, TurnAlertKind::Finished);
        assert_eq!(done.project.as_deref(), Some("p"));

        let question = AppEvent::Chat(ChatEvent::UserQuestion {
            chat: "c2".into(),
            request_id: "r".into(),
            questions: vec![UserQuestionItem {
                question: "Which database?".into(),
                options: vec![],
                multi_select: false,
            }],
        });
        assert_eq!(
            alert_for(&question).unwrap().body,
            "Asked a question: Which database?"
        );
    }

    #[test]
    fn coalesces_per_thread_and_kind_until_seen() {
        let mut c = Coalescer::default();
        assert!(c.admit("a", TurnAlertKind::Approval));
        assert!(!c.admit("a", TurnAlertKind::Approval));
        assert!(c.admit("a", TurnAlertKind::Failed), "another kind still notifies");
        assert!(c.admit("b", TurnAlertKind::Approval), "another thread still notifies");
        c.seen("a");
        assert!(c.admit("a", TurnAlertKind::Approval));
        assert!(!c.admit("b", TurnAlertKind::Approval));
    }
}
