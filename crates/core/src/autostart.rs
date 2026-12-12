//! Optional macOS launch-at-login via a per-user LaunchAgent plist
//! (`~/Library/LaunchAgents/me.aagedal.AgentSuperviser.plist`).
//!
//! Launches Agent Superviser quietly in the menu bar (`--tray-only`) after a Mac restart or login
//! so Server Mode is immediately ready without popping a window.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

/// Reverse-DNS label matching `CFBundleIdentifier` in `app-gpui/Info.plist`.
pub const LAUNCH_AGENT_LABEL: &str = "me.aagedal.AgentSuperviser";

/// Returns `true` on platforms where launch-at-login management is supported (macOS).
pub const fn is_supported() -> bool {
    cfg!(target_os = "macos")
}

/// Path to the user LaunchAgent plist inside `home`.
pub fn plist_path_for(home: &Path) -> PathBuf {
    home.join("Library")
        .join("LaunchAgents")
        .join(format!("{LAUNCH_AGENT_LABEL}.plist"))
}

/// Path to the current user's LaunchAgent plist on macOS.
pub fn plist_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    Some(plist_path_for(&home))
}

/// Returns whether the macOS LaunchAgent plist is currently installed.
pub fn is_enabled() -> bool {
    if !is_supported() {
        return false;
    }
    plist_path().is_some_and(|p| p.exists())
}

/// Installs or removes the macOS LaunchAgent plist for the current executable.
pub fn set_enabled(enabled: bool) -> anyhow::Result<()> {
    if !is_supported() {
        bail!("Launch at login is currently supported on macOS only.");
    }
    let path = plist_path().context("could not determine HOME directory for LaunchAgents")?;
    if !enabled {
        match std::fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(e).with_context(|| format!("removing LaunchAgent at {}", path.display()));
            }
        }
    }

    let exe = std::env::current_exe().context("resolving Agent Superviser executable path")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let plist = render_plist(&exe, &["--tray-only"]);

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    static PLIST_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = PLIST_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".{LAUNCH_AGENT_LABEL}.{}.{seq}.plist.tmp",
        std::process::id()
    ));
    if let Err(e) = std::fs::write(&tmp, plist.as_bytes()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing temporary LaunchAgent {}", tmp.display()));
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("installing LaunchAgent at {}", path.display()));
    }
    Ok(())
}

/// Renders a standard macOS LaunchAgent XML property list for `executable` and `args`.
pub fn render_plist(executable: &Path, args: &[&str]) -> String {
    let mut program_args = String::new();
    program_args.push_str(&format!(
        "        <string>{}</string>\n",
        xml_escape(&executable.to_string_lossy())
    ));
    for arg in args {
        program_args.push_str(&format!("        <string>{}</string>\n", xml_escape(arg)));
    }
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCH_AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{program_args}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
</dict>
</plist>
"#
    )
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_escaped_launch_agent_plist() {
        let exe = Path::new("/Applications/Agent Superviser & Co.app/Contents/MacOS/agent-superviser-gpui");
        let xml = render_plist(exe, &["--tray-only"]);
        assert!(xml.contains("<string>me.aagedal.AgentSuperviser</string>"));
        assert!(xml.contains("<string>/Applications/Agent Superviser &amp; Co.app/Contents/MacOS/agent-superviser-gpui</string>"));
        assert!(xml.contains("<string>--tray-only</string>"));
        assert!(xml.contains("<key>RunAtLoad</key>\n    <true/>"));
    }

    #[test]
    fn builds_expected_plist_path() {
        let p = plist_path_for(Path::new("/Users/alice"));
        assert_eq!(
            p,
            PathBuf::from("/Users/alice/Library/LaunchAgents/me.aagedal.AgentSuperviser.plist")
        );
    }
}
