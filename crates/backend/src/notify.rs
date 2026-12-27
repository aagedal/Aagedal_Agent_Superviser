//! Safe cross-platform OS desktop notifications (macOS Notification Center / Linux `notify-send`).
//!
//! All text arguments are sanitized and passed strictly as process `argv` parameters (never
//! interpolated into AppleScript or shell commands) and dispatched on a detached background
//! thread so UI and Tokio executors never block.

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::{Command, Stdio};

const MAX_TITLE_CHARS: usize = 120;
const MAX_SUBTITLE_CHARS: usize = 120;
const MAX_BODY_CHARS: usize = 300;

/// Normalizes a notification text field by collapsing newlines/control chars into spaces
/// and capping character length cleanly at UTF-8 boundaries.
pub fn sanitize_notification_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut last_was_space = true;
    let mut count = 0usize;
    for ch in raw.chars() {
        let mapped = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if mapped == ' ' {
            if last_was_space {
                continue;
            }
            last_was_space = true;
        } else {
            last_was_space = false;
        }
        if count >= max_chars {
            if out.ends_with(' ') {
                out.pop();
            }
            out.push('…');
            break;
        }
        out.push(mapped);
        count += 1;
    }
    out.trim().to_string()
}

/// Pure decision helper determining whether an OS desktop notification should be dispatched.
///
/// - Never fires when `enabled` is `false` (off by default).
/// - Fires when the app window is not focused and `when_unfocused` is `true`.
/// - Fires when the app window IS focused on a different thread/project and `in_other_thread` is `true`.
/// - Suppresses duplicate OS alerts when the user is actively looking at the exact same thread.
pub fn should_send_system_notification(
    enabled: bool,
    when_unfocused: bool,
    in_other_thread: bool,
    window_active: bool,
    viewing_same_thread: bool,
) -> bool {
    if !enabled {
        return false;
    }
    if !window_active {
        return when_unfocused;
    }
    !viewing_same_thread && in_other_thread
}

/// Dispatches an OS desktop notification asynchronously on a detached thread.
pub fn send_system_notification(title: &str, subtitle: Option<&str>, body: &str, critical: bool) {
    let title = sanitize_notification_text(title, MAX_TITLE_CHARS);
    let subtitle = subtitle
        .map(|s| sanitize_notification_text(s, MAX_SUBTITLE_CHARS))
        .filter(|s| !s.is_empty());
    let body = sanitize_notification_text(body, MAX_BODY_CHARS);
    if title.is_empty() && body.is_empty() {
        return;
    }

    std::thread::spawn(move || {
        send_blocking(&title, subtitle.as_deref(), &body, critical);
    });
}

#[cfg(target_os = "macos")]
fn send_blocking(title: &str, subtitle: Option<&str>, body: &str, _critical: bool) {
    // Pass notification strings strictly via `argv` so quotes, backslashes, or PR titles can
    // never alter the AppleScript AST.
    let mut cmd = Command::new("/usr/bin/osascript");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(sub) = subtitle {
        cmd.args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 1 of argv) with title (item 2 of argv) subtitle (item 3 of argv)",
            "-e",
            "end run",
            "--",
            body,
            title,
            sub,
        ]);
    } else {
        cmd.args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 1 of argv) with title (item 2 of argv)",
            "-e",
            "end run",
            "--",
            body,
            title,
        ]);
    }
    if let Err(e) = cmd.status() {
        tracing::debug!("macOS notification failed: {e}");
    }
}

#[cfg(target_os = "linux")]
fn send_blocking(title: &str, subtitle: Option<&str>, body: &str, critical: bool) {
    let summary = match subtitle {
        Some(sub) => format!("{title} ({sub})"),
        None => title.to_string(),
    };
    let urgency = if critical { "critical" } else { "normal" };
    let res = Command::new("notify-send")
        .args([
            "--app-name=Agent Superviser",
            &format!("--urgency={urgency}"),
            "--",
            &summary,
            body,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if let Err(e) = res {
        tracing::debug!("Linux notify-send failed (is libnotify installed?): {e}");
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn send_blocking(_title: &str, _subtitle: Option<&str>, _body: &str, _critical: bool) {
    tracing::debug!("system notifications are not implemented on this platform");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_collapses_control_chars_and_truncates_utf8() {
        assert_eq!(
            sanitize_notification_text("  CI failed\n\ton `cargo test`  ", 100),
            "CI failed on `cargo test`"
        );
        assert_eq!(
            sanitize_notification_text("日本語テスト文字列", 4),
            "日本語テ…"
        );
    }

    #[test]
    fn decision_logic_respects_opt_in_focus_and_thread_state() {
        // Off by default: never notifies regardless of focus/thread.
        assert!(!should_send_system_notification(false, true, true, false, false));
        assert!(!should_send_system_notification(false, true, true, true, false));

        // Enabled + unfocused -> notifies when when_unfocused=true.
        assert!(should_send_system_notification(true, true, false, false, true));
        assert!(!should_send_system_notification(true, false, true, false, false));

        // Enabled + focused on same thread -> suppressed (user sees inline banner).
        assert!(!should_send_system_notification(true, true, true, true, true));

        // Enabled + focused on different thread -> notifies when in_other_thread=true.
        assert!(should_send_system_notification(true, false, true, true, false));
        assert!(!should_send_system_notification(true, true, false, true, false));
    }
}
