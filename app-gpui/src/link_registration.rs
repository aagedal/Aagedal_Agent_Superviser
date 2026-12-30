//! Registers this app as the handler for `superviser://` prompt links on Linux and Windows,
//! only when asked from Settings (the macOS bundle declares the scheme in `Info.plist`).
//!
//! - Linux: a hidden `agent-superviser-links.desktop` entry in the user's applications folder,
//!   made the default for `x-scheme-handler/superviser` with `xdg-mime`.
//! - Windows: `HKEY_CURRENT_USER\Software\Classes\superviser`.

// The desktop-entry helpers are Linux-only (and unit-tested everywhere).
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

/// Where the link handler currently points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// This copy of the app opens the links.
    Registered,
    /// Another program, or another copy of the app (described), opens them.
    Elsewhere(String),
    NotRegistered,
}

/// Whether this platform registers links from Settings.
pub fn supported() -> bool {
    cfg!(any(target_os = "linux", target_os = "windows"))
}

#[cfg(target_os = "linux")]
pub use linux::{register, status, unregister};
#[cfg(target_os = "windows")]
pub use windows::{register, status, unregister};

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn status() -> Status {
    Status::NotRegistered
}
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn register() -> anyhow::Result<()> {
    anyhow::bail!("the app bundle registers links on this platform")
}
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn unregister() -> anyhow::Result<()> {
    anyhow::bail!("the app bundle registers links on this platform")
}

fn cache() -> &'static std::sync::Mutex<Option<Status>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<Status>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// [`status`], looked up once (it may run `xdg-mime`) and refreshed by [`set_registered`].
pub fn cached_status() -> Status {
    let mut cached = cache().lock().unwrap_or_else(|e| e.into_inner());
    cached.get_or_insert_with(status).clone()
}

/// Registers or unregisters, then refreshes [`cached_status`].
pub fn set_registered(on: bool) -> anyhow::Result<()> {
    let result = if on { register() } else { unregister() };
    *cache().lock().unwrap_or_else(|e| e.into_inner()) = Some(status());
    result
}

/// `exe` as one argument of a desktop entry's `Exec` key: quoted with `"`, `` ` ``, `$` and `\`
/// escaped, then `\` escaped again for the string value, and `%` doubled.
fn desktop_exec_arg(exe: &str) -> String {
    let mut quoted = String::from("\"");
    for c in exe.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted.replace('\\', "\\\\").replace('%', "%%")
}

const DESKTOP_ID: &str = "agent-superviser-links.desktop";
const MIME: &str = "x-scheme-handler/superviser";

fn desktop_entry(exe: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Agent Superviser\nComment=Opens superviser:// prompt links\nExec={} %u\nTerminal=false\nNoDisplay=true\nMimeType={MIME};\n",
        desktop_exec_arg(exe)
    )
}

/// `mimeapps.list` without our default for the scheme (other entries untouched).
fn without_our_default(list: &str) -> String {
    let mut out = String::with_capacity(list.len());
    for line in list.split_inclusive('\n') {
        let ours = line
            .trim_end()
            .strip_prefix(MIME)
            .and_then(|rest| rest.strip_prefix('='))
            .is_some_and(|values| values.split(';').filter(|v| !v.is_empty()).all(|v| v == DESKTOP_ID));
        if !ours {
            out.push_str(line);
        }
    }
    out
}

#[cfg(target_os = "linux")]
mod linux {
    use std::path::PathBuf;
    use std::process::Command;

    use anyhow::{Context, bail};

    use super::{DESKTOP_ID, MIME, Status, desktop_entry};

    fn xdg_dir(var: &str, fallback: &str) -> Option<PathBuf> {
        std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(fallback)))
    }

    fn applications_dir() -> Option<PathBuf> {
        xdg_dir("XDG_DATA_HOME", ".local/share").map(|d| d.join("applications"))
    }

    fn current_exe() -> anyhow::Result<String> {
        let exe = std::env::current_exe().context("finding the app's path")?;
        exe.to_str().map(str::to_string).context("the app's path isn't valid UTF-8")
    }

    fn default_handler() -> Option<String> {
        let out = Command::new("xdg-mime").args(["query", "default", MIME]).output().ok()?;
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && !id.is_empty()).then_some(id)
    }

    pub fn status() -> Status {
        let Some(file) = applications_dir().map(|d| d.join(DESKTOP_ID)) else {
            return Status::NotRegistered;
        };
        let ours = std::fs::read_to_string(&file).ok();
        match default_handler() {
            Some(id) if id == DESKTOP_ID => match (ours, current_exe()) {
                (Some(entry), Ok(exe)) if entry == desktop_entry(&exe) => Status::Registered,
                (Some(_), _) => Status::Elsewhere("another copy of Agent Superviser".into()),
                (None, _) => Status::NotRegistered,
            },
            Some(other) => Status::Elsewhere(other.trim_end_matches(".desktop").to_string()),
            None => Status::NotRegistered,
        }
    }

    pub fn register() -> anyhow::Result<()> {
        let dir = applications_dir().context("no home directory")?;
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let file = dir.join(DESKTOP_ID);
        std::fs::write(&file, desktop_entry(&current_exe()?)).with_context(|| format!("writing {}", file.display()))?;
        let set = Command::new("xdg-mime")
            .args(["default", DESKTOP_ID, MIME])
            .status()
            .context("running xdg-mime (install xdg-utils)")?;
        if !set.success() {
            bail!("xdg-mime couldn't set the default handler");
        }
        let _ = Command::new("update-desktop-database").arg(&dir).status();
        Ok(())
    }

    pub fn unregister() -> anyhow::Result<()> {
        if let Some(dir) = applications_dir() {
            let file = dir.join(DESKTOP_ID);
            match std::fs::remove_file(&file) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("removing {}", file.display())),
            }
            let _ = Command::new("update-desktop-database").arg(&dir).status();
        }
        if let Some(list) = xdg_dir("XDG_CONFIG_HOME", ".config").map(|d| d.join("mimeapps.list"))
            && let Ok(text) = std::fs::read_to_string(&list)
        {
            let cleaned = super::without_our_default(&text);
            if cleaned != text {
                std::fs::write(&list, cleaned).with_context(|| format!("updating {}", list.display()))?;
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use anyhow::Context;
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    use super::Status;

    const KEY: &str = r"Software\Classes\superviser";
    const COMMAND: &str = r"Software\Classes\superviser\shell\open\command";

    fn command_line() -> anyhow::Result<String> {
        let exe = std::env::current_exe().context("finding the app's path")?;
        Ok(format!("\"{}\" \"%1\"", exe.display()))
    }

    pub fn status() -> Status {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let Ok(current) = hkcu.open_subkey(COMMAND).and_then(|k| k.get_value::<String, _>("")) else {
            return Status::NotRegistered;
        };
        match command_line() {
            Ok(ours) if current.eq_ignore_ascii_case(&ours) => Status::Registered,
            _ => Status::Elsewhere(current),
        }
    }

    pub fn register() -> anyhow::Result<()> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (key, _) = hkcu.create_subkey(KEY).context("creating the link registry key")?;
        key.set_value("", &String::from("URL:Agent Superviser prompt link"))?;
        key.set_value("URL Protocol", &String::new())?;
        let (command, _) = hkcu.create_subkey(COMMAND).context("creating the link command key")?;
        command.set_value("", &command_line()?)?;
        Ok(())
    }

    pub fn unregister() -> anyhow::Result<()> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        match hkcu.delete_subkey_all(KEY) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).context("removing the link registry key"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_exec_quotes_and_escapes_the_path() {
        assert_eq!(desktop_exec_arg("/opt/Agent Superviser/app"), "\"/opt/Agent Superviser/app\"");
        // `$` gets a quoting backslash, which the string escape doubles; `%` is doubled.
        assert_eq!(desktop_exec_arg("/a$b/100%"), "\"/a\\\\$b/100%%\"");
        // A literal backslash takes four.
        assert_eq!(desktop_exec_arg("/a\\b"), "\"/a\\\\\\\\b\"");
        assert!(desktop_entry("/x").contains("Exec=\"/x\" %u\n"));
    }

    #[test]
    fn unregistering_removes_only_our_default() {
        let list = "[Default Applications]\nx-scheme-handler/superviser=agent-superviser-links.desktop\ntext/plain=gedit.desktop\nx-scheme-handler/superviser=other.desktop;\n";
        assert_eq!(
            without_our_default(list),
            "[Default Applications]\ntext/plain=gedit.desktop\nx-scheme-handler/superviser=other.desktop;\n"
        );
    }
}
