//! Antigravity CLI (`agy`) discovery and interactive Google subscription login helper.
//!
//! Agent Superviser runs `agy acp --sandbox --stdio` on the host (Model 2: harness outside,
//! tools supervised & sandboxed) so the user's Google subscription OAuth & Keychain tokens
//! work natively while Agent Superviser evaluates every ACP tool permission request through
//! `superviser-guard`, `superviser-scan`, project rules, and the optional `d3-mini` judge.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::paths::{Paths, write_private};

/// Detected Google subscription sign-in status for the Antigravity CLI (`agy`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AuthState {
    #[default]
    Unknown,
    NotInstalled,
    SignedOut,
    SignedIn,
}

/// Environment variable prefixes/names that host IDEs or agent runners (such as T3 Code or
/// Antigravity IDE) inject into child shells to isolate their own agent data directory.
/// Inheriting them causes `agy` to look in an empty/isolated directory instead of the user's
/// real `~/.gemini/antigravity-cli` & Keychain session, reporting false "Authentication required".
const ISOLATION_ENV_PREFIXES: &[&str] = &["ANTIGRAVITY_", "AGY_ACP_"];
const ISOLATION_ENV_KEYS: &[&str] = &["GEMINI_HOME", "AGY_APP_DATA_DIR"];

fn is_host_isolation_env(key: &str) -> bool {
    ISOLATION_ENV_KEYS.contains(&key)
        || ISOLATION_ENV_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

/// Strips inherited host-isolation environment variables from `cmd` and ensures the user's
/// login-shell `PATH` is set so `agy` finds the user's real Google OAuth/Keychain session.
pub fn sanitize_command_env(cmd: &mut Command) {
    let to_remove: Vec<String> = std::env::vars_os()
        .filter_map(|(k, _)| {
            let key = k.to_string_lossy();
            is_host_isolation_env(&key).then(|| key.into_owned())
        })
        .collect();
    for key in to_remove {
        cmd.env_remove(key);
    }
    cmd.env("PATH", crate::sandbox::seatbelt::login_path());
}

/// Locates the `agy` CLI binary (`SUPERVISER_AGY_BIN` override, else `PATH`, login shell `PATH`,
/// or `~/.local/bin/agy`).
pub fn binary() -> Option<PathBuf> {
    if let Some(override_path) = std::env::var_os("SUPERVISER_AGY_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(override_path);
        if p.is_file() {
            return Some(p);
        }
    }
    crate::sandbox::seatbelt::find_binary("agy")
}

/// Whether the Antigravity CLI (`agy`) is installed on this machine.
pub fn installed() -> bool {
    binary().is_some()
}

fn classify_probe_output(success: bool, stdout: &str, stderr: &str) -> AuthState {
    if success {
        return AuthState::SignedIn;
    }
    let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    if combined.contains("sign in")
        || combined.contains("authentication required")
        || combined.contains("not authenticated")
        || combined.contains("unauthenticated")
        || combined.contains("login required")
    {
        AuthState::SignedOut
    } else {
        AuthState::Unknown
    }
}

fn run_probe_command(mut cmd: Command, timeout: Duration) -> AuthState {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return AuthState::Unknown,
    };
    let pid = child.id();

    // Drain stdout and stderr concurrently so large `agy models` output cannot fill the OS pipe
    // buffer and deadlock while we poll `try_wait`.
    const MAX_CAPTURE_BYTES: u64 = 2 * 1024 * 1024;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (stdout_tx, stdout_rx) = std::sync::mpsc::channel();
    let (stderr_tx, stderr_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe {
            let _ = pipe.take(MAX_CAPTURE_BYTES).read_to_end(&mut buf);
        }
        let _ = stdout_tx.send(buf);
    });
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe {
            let _ = pipe.take(MAX_CAPTURE_BYTES).read_to_end(&mut buf);
        }
        let _ = stderr_tx.send(buf);
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    crate::runtime::kill_process_group_sync(Some(pid));
                    let _ = child.kill();
                    let _ = child.wait();
                    return AuthState::Unknown;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                crate::runtime::kill_process_group_sync(Some(pid));
                let _ = child.kill();
                let _ = child.wait();
                return AuthState::Unknown;
            }
        }
    };

    let recv_bounded = |rx: std::sync::mpsc::Receiver<Vec<u8>>| -> Vec<u8> {
        let rem = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(rem) {
            Ok(buf) => buf,
            Err(_) => {
                crate::runtime::kill_process_group_sync(Some(pid));
                rx.recv_timeout(Duration::from_millis(250)).unwrap_or_default()
            }
        }
    };
    let stdout_bytes = recv_bounded(stdout_rx);
    let stderr_bytes = recv_bounded(stderr_rx);
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    classify_probe_output(status.success(), &stdout, &stderr)
}

/// Quickly checks whether `agy` is installed and signed in to a Google subscription by running
/// `agy models` with sanitized environment variables (typically completes in ~1–2 seconds).
pub fn probe_auth() -> AuthState {
    let Some(agy) = binary() else {
        return AuthState::NotInstalled;
    };
    let mut cmd = Command::new(agy);
    cmd.arg("models");
    sanitize_command_env(&mut cmd);
    run_probe_command(cmd, Duration::from_secs(10))
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Builds the Terminal `.command` script that triggers interactive Google OAuth login via
/// `agy acp --login`.
pub fn login_script(agy_binary: &Path) -> String {
    format!(
        "#!/bin/zsh -l\n\
         # Generated by Agent Superviser: Antigravity CLI sign-in.\n\
         unset AGY_ACP_FORCE_FILE_STORAGE ANTIGRAVITY_APP_DATA_DIR AGY_APP_DATA_DIR GEMINI_HOME\n\
         printf '\\033]0;Antigravity Login\\007'\n\
         echo 'Signing in to Antigravity (Google account)...'\n\
         echo\n\
         {} acp --login\n\
         rc=$?\n\
         echo\n\
         if [ \"$rc\" -eq 0 ]; then\n\
           echo 'Signed in. You can close this window and return to Agent Superviser.'\n\
         else\n\
           echo \"Sign-in exited with code $rc.\"\n\
         fi\n",
        shell_quote(&agy_binary.display().to_string())
    )
}

/// Opens macOS Terminal running `agy acp --login` so the user can sign in with their Google
/// subscription outside the sandbox.
pub fn launch_login(paths: &Paths) -> anyhow::Result<()> {
    let agy = binary().ok_or_else(|| {
        anyhow::anyhow!("Antigravity CLI (`agy`) was not found on PATH or in ~/.local/bin.")
    })?;
    let script = paths.data.join("sandbox").join("agy-login.command");
    write_private(&script, login_script(&agy).as_bytes())?;
    #[cfg(unix)]
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let status = std::process::Command::new("/usr/bin/open")
        .args(["-a", "Terminal"])
        .arg(&script)
        .status()?;
    anyhow::ensure!(status.success(), "Terminal didn't open");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_script_quotes_binary_path_and_runs_acp_login() {
        let script = login_script(Path::new("/Users/a/my 'bin'/agy"));
        assert!(script.starts_with("#!/bin/zsh -l\n"));
        assert!(script.contains("unset AGY_ACP_FORCE_FILE_STORAGE"));
        assert!(script.contains("'/Users/a/my '\\''bin'\\''/agy' acp --login"));
        assert!(!script.contains("status=$?"), "zsh treats `status` as read-only: {script}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn login_script_runs_cleanly_under_zsh_without_readonly_status_error() {
        let dir = std::env::temp_dir().join(format!("superviser-agy-zsh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("fake-agy");
        std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();

        let script = login_script(&fake);
        let out = Command::new("/bin/zsh")
            .args(["-f", "-c", &script])
            .output()
            .expect("run /bin/zsh");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            out.status.success(),
            "zsh login script failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("Signed in."));
    }

    #[test]
    fn detects_host_isolation_env_keys() {
        assert!(is_host_isolation_env("ANTIGRAVITY_APP_DATA_DIR"));
        assert!(is_host_isolation_env("AGY_ACP_FORCE_FILE_STORAGE"));
        assert!(is_host_isolation_env("GEMINI_HOME"));
        assert!(!is_host_isolation_env("HOME"));
        assert!(!is_host_isolation_env("PATH"));
    }

    #[test]
    fn classifies_agy_models_probe_output() {
        assert_eq!(
            classify_probe_output(true, "gemini-4-neon-high\tGemini 4 Neon (High)\n", ""),
            AuthState::SignedIn
        );
        assert_eq!(
            classify_probe_output(
                false,
                "",
                "Error: Please sign in to view available models. Launch the CLI without arguments to sign in."
            ),
            AuthState::SignedOut
        );
        assert_eq!(
            classify_probe_output(false, "", "network timeout"),
            AuthState::Unknown
        );
    }

    #[cfg(unix)]
    #[test]
    fn probe_command_timeout_kills_process_group_without_hanging() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 30 & wait"]);
        let start = Instant::now();
        assert_eq!(run_probe_command(cmd, Duration::from_millis(150)), AuthState::Unknown);
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "probe_auth hung waiting on grandchild: {:?}",
            start.elapsed()
        );
    }
}
