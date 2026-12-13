//! Opt-in, zero-permission call-start detector (inspired by `fastrepl/anarlog`'s `crates/detect`).
//!
//! Strictly passive: inspects running process names for active conferencing helpers (never opens
//! the microphone, never requests Accessibility or Screen Recording permissions, and NEVER
//! auto-records). Used only when the user opts into call-start reminder notifications in
//! Settings → Speech.

use std::time::{Duration, Instant};

/// Minimum cooldown between consecutive call-start notifications (15 minutes).
const DEFAULT_COOLDOWN: Duration = Duration::from_secs(15 * 60);

/// Known conferencing / call process names (lowercase substrings matched against process basenames).
///
/// Prefers call-specific helper processes (`CptHost`, `avconferenced`) where available so simply
/// leaving Slack or Discord open in the background does not trigger false positives.
const CALL_PROCESS_PATTERNS: &[(&str, &str)] = &[
    ("cpthost", "Zoom meeting"),
    ("avconferenced", "FaceTime / Apple call"),
    ("facetime", "FaceTime"),
    ("ciscocollabhost", "Webex meeting"),
    ("webexmta", "Webex meeting"),
    ("zoom.us", "Zoom"),
    ("zoom", "Zoom"),
    ("msteams", "Microsoft Teams"),
    ("teams", "Microsoft Teams"),
];

/// Identifies an active conferencing/call app from a list of running process names (pure helper).
pub fn detect_call_app_from_process_names<'a, I, S>(process_names: I) -> Option<&'static str>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str> + 'a,
{
    let names: Vec<String> = process_names
        .into_iter()
        .map(|s| {
            let raw = s.as_ref().trim();
            let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
            base.to_ascii_lowercase()
        })
        .filter(|s| !s.is_empty())
        .collect();

    for &(pattern, label) in CALL_PROCESS_PATTERNS {
        if names.iter().any(|n| {
            let s = n.as_str();
            s == pattern
                || s.strip_suffix(".exe") == Some(pattern)
                || s.starts_with(pattern) && s[pattern.len()..].starts_with(' ')
                || (pattern == "cpthost" && s.contains("cpthost"))
                || (pattern == "avconferenced" && s.contains("avconferenced"))
        }) {
            return Some(label);
        }
    }
    None
}

/// Samples currently running process names without intrusive OS permissions.
pub fn detect_active_call_app() -> Option<&'static str> {
    let names = list_running_process_names();
    detect_call_app_from_process_names(&names)
}

#[cfg(target_os = "linux")]
fn list_running_process_names() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(pid) = fname.to_str() else {
            continue;
        };
        if !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) {
            let trimmed = comm.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn list_running_process_names() -> Vec<String> {
    let Ok(output) = std::process::Command::new("/bin/ps")
        .args(["-axo", "comm="])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn list_running_process_names() -> Vec<String> {
    Vec::new()
}

/// Edge-triggered, cooldown-gated call-start tracker.
///
/// Only emits `Some(app_label)` when transitioning from no-call → active-call AND at least
/// `cooldown` has elapsed since the previous notification.
#[derive(Debug)]
pub struct CallStartDetector {
    in_call: bool,
    last_notified: Option<Instant>,
    cooldown: Duration,
}

impl Default for CallStartDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl CallStartDetector {
    pub fn new() -> Self {
        Self {
            in_call: false,
            last_notified: None,
            cooldown: DEFAULT_COOLDOWN,
        }
    }

    /// Evaluates one poll observation; returns `Some(label)` when a fresh call-start notification
    /// should be shown to the user.
    pub fn observe(
        &mut self,
        detected_app: Option<&'static str>,
        already_recording: bool,
        now: Instant,
    ) -> Option<&'static str> {
        let Some(label) = detected_app else {
            self.in_call = false;
            return None;
        };
        if self.in_call {
            return None;
        }
        self.in_call = true;
        if already_recording {
            return None;
        }
        if let Some(prev) = self.last_notified
            && now.saturating_duration_since(prev) < self.cooldown
        {
            return None;
        }
        self.last_notified = Some(now);
        Some(label)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_conferencing_helpers_without_false_positives() {
        assert_eq!(
            detect_call_app_from_process_names(["Finder", "Safari", "Terminal"]),
            None
        );
        assert_eq!(
            detect_call_app_from_process_names(["/Applications/zoom.us.app/Contents/Frameworks/CptHost.app/Contents/MacOS/CptHost"]),
            Some("Zoom meeting")
        );
        assert_eq!(
            detect_call_app_from_process_names(["/usr/libexec/avconferenced"]),
            Some("FaceTime / Apple call")
        );
        assert_eq!(
            detect_call_app_from_process_names(["MSTeams"]),
            Some("Microsoft Teams")
        );
    }

    #[test]
    fn detector_is_edge_triggered_and_respects_cooldown() {
        let mut det = CallStartDetector::new();
        let t0 = Instant::now();

        // First call start -> fires.
        assert_eq!(det.observe(Some("Zoom meeting"), false, t0), Some("Zoom meeting"));
        // Still in the same call -> does not re-fire.
        assert_eq!(
            det.observe(Some("Zoom meeting"), false, t0 + Duration::from_secs(30)),
            None
        );
        // Call ends, another starts 2 minutes later -> suppressed by 15m cooldown.
        assert_eq!(det.observe(None, false, t0 + Duration::from_secs(60)), None);
        assert_eq!(
            det.observe(Some("Zoom meeting"), false, t0 + Duration::from_secs(120)),
            None
        );
        // Call ends, another starts 16 minutes later -> fires again.
        assert_eq!(det.observe(None, false, t0 + Duration::from_secs(950)), None);
        assert_eq!(
            det.observe(Some("FaceTime"), false, t0 + Duration::from_secs(960)),
            Some("FaceTime")
        );
        // Never fires if user is already recording.
        assert_eq!(det.observe(None, false, t0 + Duration::from_secs(2000)), None);
        assert_eq!(
            det.observe(Some("Zoom meeting"), true, t0 + Duration::from_secs(2100)),
            None
        );
    }
}
