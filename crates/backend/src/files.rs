//! Safely opening project files (refusing to execute runnable files outside the sandbox)
//! and external HTTPS links.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::state::App;

/// Editors offered as the default code editor / in "Open with", if installed.
pub const EDITORS: &[&str] = &[
    "Cursor",
    "Visual Studio Code",
    "Zed",
    "Windsurf",
    "Sublime Text",
    "BBEdit",
    "Nova",
    "Xcode",
    "CotEditor",
    "TextEdit",
];

/// Compact button label for an editor name (e.g. `"Visual Studio Code"` → `"VS Code"`).
pub fn short_editor_label(editor: &str) -> &str {
    match editor {
        "Visual Studio Code" => "VS Code",
        "Sublime Text" => "Sublime",
        other => other,
    }
}

/// Kinds of file whose default app runs them: opening one would run the agent's code
/// outside the sandbox, so they only open in an editor or Finder.
const RUNS_CODE: &[&str] = &[
    "app", "command", "sh", "bash", "zsh", "fish", "csh", "ksh", "tool", "terminal", "term", "scpt",
    "scptd", "applescript", "osa", "workflow", "action", "shortcut", "pkg", "mpkg", "dmg", "iso",
    "img", "cdr", "sparseimage", "sparsebundle", "jar", "jnlp", "py", "pyw", "rb", "pl", "php",
    "url", "webloc", "inetloc", "fileloc", "ftploc", "mailloc", "afploc", "vncloc", "news", "osax",
    "prefpane", "kext", "plugin", "bundle", "dylib", "so", "mobileconfig", "appex", "xpc", "saver",
    "qlgenerator", "mdimporter", "wdgt", "xcodeproj", "xcworkspace", "html", "htm", "svg",
    "desktop", "exe", "bat", "cmd", "ps1", "vbs", "vbe", "msi", "lnk", "com", "scr", "wsf", "hta",
    #[cfg(target_os = "windows")]
    "js",
    #[cfg(target_os = "windows")]
    "jse",
    #[cfg(target_os = "windows")]
    "mjs",
];

fn installed_app(name: &str) -> bool {
    let home = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Applications"));
    ["/Applications".into(), "/System/Applications".into()]
        .into_iter()
        .chain(home)
        .any(|dir: PathBuf| dir.join(format!("{name}.app")).exists())
}

/// Whether opening `path` in its default app could run it.
pub fn runs_code(path: &Path) -> bool {
    let extension = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        RUNS_CODE.contains(&extension.as_str())
            || (path.is_file()
                && std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0))
    }
    #[cfg(not(unix))]
    {
        RUNS_CODE.contains(&extension.as_str())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FileInfo {
    /// Its full path.
    pub path: String,
    /// Its default app might run it; offer an editor or Finder instead.
    pub runs_code: bool,
    pub is_dir: bool,
}

fn project_with_chat_root(app: &App, project: &str, chat_id: Option<&str>) -> Option<superviser_core::project::Project> {
    let mut proj = app.project(project)?;
    if let Some(root) = app.effective_chat_root(project, chat_id)
        && !proj.folders.is_empty()
    {
        proj.folders[0].path = root;
    }
    Some(proj)
}

/// A project file the chat mentions, if it exists in the project's folders (or the chat's linked worktree).
pub fn project_file(app: &App, project: &str, path: &str) -> Option<FileInfo> {
    project_file_for_chat(app, project, None, path)
}

fn is_hidden_in_project(project: &superviser_core::project::Project, file: &Path) -> bool {
    if project.hidden_paths.is_empty() {
        return false;
    }
    let roots: Vec<PathBuf> = project.folders.iter().map(|f| f.path.clone()).collect();
    superviser_core::project::matching_path_rule_for_roots(file, &roots, &project.hidden_paths)
        .is_some()
}

/// Like [`project_file`], resolving relative paths against `chat_id`'s linked worktree when present.
pub fn project_file_for_chat(
    app: &App,
    project: &str,
    chat_id: Option<&str>,
    path: &str,
) -> Option<FileInfo> {
    let proj = project_with_chat_root(app, project, chat_id)?;
    let found = proj.find(path)?;
    if is_hidden_in_project(&proj, &found) {
        return None;
    }
    Some(FileInfo {
        runs_code: runs_code(&found),
        is_dir: found.is_dir(),
        path: found.display().to_string(),
    })
}

/// The editors installed, cached for 60s so UI `render()` loops never probe `/Applications` per frame.
pub fn editors() -> Vec<&'static str> {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    type EditorsCache = Mutex<Option<(Instant, Vec<&'static str>)>>;
    static CACHE: OnceLock<EditorsCache> = OnceLock::new();
    let cell = CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, list)) = guard.as_ref()
        && at.elapsed() < Duration::from_secs(60)
    {
        return list.clone();
    }
    let found: Vec<&'static str> = EDITORS.iter().copied().filter(|name| installed_app(name)).collect();
    *guard = Some((Instant::now(), found.clone()));
    found
}

/// Resolves the effective default code editor: the user's configured preference if installed,
/// otherwise the first installed editor from [`EDITORS`].
pub fn resolve_default_editor(configured: Option<&str>) -> Option<&'static str> {
    let installed = editors();
    if let Some(pref) = configured
        && let Some(&matched) = installed.iter().find(|&&e| e == pref)
    {
        return Some(matched);
    }
    installed.into_iter().next()
}

/// Extracts up to `max` unique existing project files referenced in backticks (for example
/// `` `presentation.html` `` or `` `src/main.rs:42` ``) inside an assistant message.
pub fn extract_project_files(
    app: &App,
    project_id: &str,
    text: &str,
    max: usize,
) -> Vec<(String, FileInfo)> {
    extract_project_files_for_chat(app, project_id, None, text, max)
}

/// Like [`extract_project_files`], resolving paths against `chat_id`'s linked worktree when present.
pub fn extract_project_files_for_chat(
    app: &App,
    project_id: &str,
    chat_id: Option<&str>,
    text: &str,
    max: usize,
) -> Vec<(String, FileInfo)> {
    // Resolve project & effective chat root once instead of re-locking App::settings per backtick token.
    let Some(project) = project_with_chat_root(app, project_id, chat_id) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen_paths = std::collections::HashSet::new();
    let mut rest = text;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        // Skip fenced code blocks (```...```).
        if let Some(body) = after.strip_prefix("``") {
            if let Some(end) = body.find("```") {
                rest = &body[end + 3..];
                continue;
            }
            break;
        }
        let Some(end) = after.find('`') else { break };
        let raw = after[..end].trim();
        rest = &after[end + 1..];
        if raw.is_empty()
            || raw.len() > 240
            || raw.contains('\n')
            || raw.contains(char::is_whitespace)
            || raw.starts_with("http://")
            || raw.starts_with("https://")
        {
            continue;
        }
        // Strip optional `:line` or `:line:col` suffix.
        let candidate = strip_line_suffix(raw);
        if candidate.is_empty() {
            continue;
        }
        if let Some(found) = project.find(candidate) {
            if is_hidden_in_project(&project, &found) {
                continue;
            }
            let is_dir = found.is_dir();
            let path_str = found.display().to_string();
            if !is_dir && seen_paths.insert(path_str.clone()) {
                let info = FileInfo {
                    runs_code: runs_code(&found),
                    is_dir,
                    path: path_str,
                };
                out.push((candidate.to_string(), info));
                if out.len() >= max {
                    break;
                }
            }
        }
    }
    out
}

fn strip_line_suffix(raw: &str) -> &str {
    // Handles `foo.rs:42`, `foo.rs:42:10`, or `foo.rs#L42`.
    let base = raw.split('#').next().unwrap_or(raw);
    let mut parts = base.rsplitn(3, ':');
    let last = parts.next().unwrap_or("");
    if !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()) {
        let second = parts.next().unwrap_or("");
        if !second.is_empty() && second.bytes().all(|b| b.is_ascii_digit()) {
            if let Some(prefix) = parts.next() {
                return prefix;
            }
        } else if let Some(prefix) = base.strip_suffix(&format!(":{last}")) {
            return prefix;
        }
    }
    base
}

/// In-app read-only text preview of a workspace file (respecting project roots & `hidden_paths`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FilePreview {
    pub path: String,
    pub content: String,
    pub line_count: usize,
    pub truncated: bool,
    pub is_binary: bool,
    pub byte_len: u64,
}

const MAX_FILE_PREVIEW_BYTES: usize = 512 * 1024;

/// Safely reads a workspace file for the in-app code viewer and diff context expansion,
/// enforcing project folder containment and `hidden_paths` rules.
pub fn read_project_file_for_chat(
    app: &App,
    project_id: &str,
    chat_id: Option<&str>,
    path: &str,
) -> anyhow::Result<FilePreview> {
    let project = project_with_chat_root(app, project_id, chat_id)
        .ok_or_else(|| anyhow::anyhow!("that project no longer exists"))?;
    read_file_in_project(&project, path)
}

/// Pure helper reading `path` inside `project` with containment + `hidden_paths` enforcement.
pub fn read_file_in_project(
    project: &superviser_core::project::Project,
    path: &str,
) -> anyhow::Result<FilePreview> {
    let clean = strip_line_suffix(path.trim());
    let file = project
        .find(clean)
        .ok_or_else(|| anyhow::anyhow!("{clean} isn't in this project's folders"))?;
    if file.is_dir() {
        anyhow::bail!("{clean} is a directory");
    }
    let roots: Vec<PathBuf> = project.folders.iter().map(|f| f.path.clone()).collect();
    if let Some(rule) = superviser_core::project::matching_path_rule_for_roots(
        &file,
        &roots,
        &project.hidden_paths,
    ) {
        anyhow::bail!(
            "Blocked by project {}: `{clean}` matches hidden path rule `{rule}`.",
            project.name
        );
    }
    use std::io::Read as _;
    let mut handle = std::fs::File::open(&file)?;
    let meta = handle.metadata()?;
    if !meta.is_file() {
        anyhow::bail!("{clean} is not a regular file");
    }
    let byte_len = meta.len();
    let mut buf = Vec::with_capacity((byte_len as usize).min(MAX_FILE_PREVIEW_BYTES + 1));
    handle
        .by_ref()
        .take((MAX_FILE_PREVIEW_BYTES + 1) as u64)
        .read_to_end(&mut buf)?;
    let truncated = buf.len() > MAX_FILE_PREVIEW_BYTES;
    if truncated {
        buf.truncate(MAX_FILE_PREVIEW_BYTES);
    }
    let sample_len = buf.len().min(8192);
    if buf[..sample_len].contains(&0) {
        return Ok(FilePreview {
            path: clean.to_string(),
            content: String::new(),
            line_count: 0,
            truncated,
            is_binary: true,
            byte_len,
        });
    }
    let content = String::from_utf8_lossy(&buf).into_owned();
    let line_count = if content.is_empty() {
        0
    } else {
        content.lines().count()
    };
    Ok(FilePreview {
        path: clean.to_string(),
        content,
        line_count,
        truncated,
        is_binary: false,
        byte_len,
    })
}

/// Safely saves inline edits to a workspace file from the in-app File Dialog / Viewer,
/// enforcing project folder containment, writable folder status, `hidden_paths`, and
/// `write_protected_paths`.
pub fn save_project_file_for_chat(
    app: &App,
    project_id: &str,
    chat_id: Option<&str>,
    path: &str,
    content: &str,
) -> anyhow::Result<FilePreview> {
    let project = project_with_chat_root(app, project_id, chat_id)
        .ok_or_else(|| anyhow::anyhow!("that project no longer exists"))?;
    save_file_in_project(&project, path, content)
}

/// Pure helper writing `content` to an existing writable file inside `project`.
pub fn save_file_in_project(
    project: &superviser_core::project::Project,
    path: &str,
    content: &str,
) -> anyhow::Result<FilePreview> {
    if content.len() > MAX_FILE_PREVIEW_BYTES {
        anyhow::bail!(
            "Refusing to save inline edit larger than {} KiB.",
            MAX_FILE_PREVIEW_BYTES / 1024
        );
    }
    let clean = strip_line_suffix(path.trim());
    let file = project
        .find(clean)
        .ok_or_else(|| anyhow::anyhow!("{clean} isn't in this project's folders"))?;
    if file.is_dir() {
        anyhow::bail!("{clean} is a directory");
    }
    let roots: Vec<PathBuf> = project.folders.iter().map(|f| f.path.clone()).collect();
    if let Some(rule) = superviser_core::project::matching_path_rule_for_roots(
        &file,
        &roots,
        &project.hidden_paths,
    ) {
        anyhow::bail!(
            "Blocked by project {}: `{clean}` matches hidden path rule `{rule}`.",
            project.name
        );
    }
    if let Some(rule) = superviser_core::project::matching_path_rule_for_roots(
        &file,
        &roots,
        &project.write_protected_paths,
    ) {
        anyhow::bail!(
            "Read-only in project {}: `{clean}` matches write-protected rule `{rule}`.",
            project.name
        );
    }
    let writable_roots: Vec<PathBuf> = project
        .folders
        .iter()
        .enumerate()
        .filter(|(idx, f)| *idx == 0 || f.writable)
        .filter_map(|(_, f)| std::fs::canonicalize(&f.path).ok())
        .collect();
    let canon_file = std::fs::canonicalize(&file)?;
    if !writable_roots.iter().any(|r| canon_file.starts_with(r)) {
        anyhow::bail!(
            "`{clean}` is in a read-only related folder in project {}.",
            project.name
        );
    }

    let parent = canon_file
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid target path"))?;
    let tmp_name = format!(
        ".as-edit-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    );
    let tmp_path = parent.join(tmp_name);
    let existing_perms = std::fs::metadata(&canon_file).ok().map(|m| m.permissions());
    std::fs::write(&tmp_path, content.as_bytes())?;
    if let Some(perms) = existing_perms {
        let _ = std::fs::set_permissions(&tmp_path, perms);
    }
    if let Err(err) = std::fs::rename(&tmp_path, &canon_file) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    read_file_in_project(project, clean)
}

/// Copies a workspace file reference onto the OS clipboard so the user can paste the actual file
/// directly into Finder, Slack, or Mail (respecting project containment and `hidden_paths`).
pub fn copy_project_file_to_clipboard_for_chat(
    app: &App,
    project_id: &str,
    chat_id: Option<&str>,
    path: &str,
) -> anyhow::Result<PathBuf> {
    let project = project_with_chat_root(app, project_id, chat_id)
        .ok_or_else(|| anyhow::anyhow!("that project no longer exists"))?;
    let clean = strip_line_suffix(path.trim());
    let file = project
        .find(clean)
        .ok_or_else(|| anyhow::anyhow!("{clean} isn't in this project's folders"))?;
    let roots: Vec<PathBuf> = project.folders.iter().map(|f| f.path.clone()).collect();
    if let Some(rule) = superviser_core::project::matching_path_rule_for_roots(
        &file,
        &roots,
        &project.hidden_paths,
    ) {
        anyhow::bail!(
            "Blocked by project {}: `{clean}` matches hidden path rule `{rule}`.",
            project.name
        );
    }
    let canon = std::fs::canonicalize(&file)?;
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/bin/osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "set the clipboard to (POSIX file (item 1 of argv))",
                "-e",
                "end run",
                "--",
            ])
            .arg(&canon)
            .output()?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            anyhow::bail!("Failed to copy file to clipboard: {}", stderr.trim());
        }
        Ok(canon)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = canon;
        anyhow::bail!("Copying file objects to the OS clipboard is currently supported on macOS.")
    }
}

/// Parses an optional `:line` or `#L<line>` suffix from a file reference (e.g. `src/main.rs:42`).
pub fn parse_file_line_ref(raw: &str) -> (String, Option<usize>) {
    let trimmed = raw.trim();
    if let Some((base, frag)) = trimmed.split_once('#') {
        let digits: String = frag
            .trim_start_matches(['L', 'l'])
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(line) = digits.parse::<usize>()
            && line > 0
        {
            return (base.to_string(), Some(line));
        }
    }
    let base = strip_line_suffix(trimmed);
    if base.len() < trimmed.len() {
        let suffix = &trimmed[base.len()..];
        let digits = suffix
            .trim_start_matches(':')
            .split(':')
            .next()
            .unwrap_or("");
        if let Ok(line) = digits.parse::<usize>()
            && line > 0
        {
            return (base.to_string(), Some(line));
        }
    }
    (base.to_string(), None)
}

/// Opens a project file in its default system app (`how` = `"default"`, or `"default_force"`
/// after explicit user confirmation for files that may execute code/scripts like `.html`/`.sh`),
/// in a code editor (`"editor"`, using `editor` or the app's configured default editor),
/// or reveals it in Finder (`"finder"`).
pub fn open_file(
    app: &App,
    project_id: &str,
    path: &str,
    how: &str,
    editor: Option<&str>,
) -> anyhow::Result<()> {
    open_file_for_chat(app, project_id, None, path, how, editor)
}

/// Like [`open_file`], resolving relative paths against `chat_id`'s linked worktree when present.
pub fn open_file_for_chat(
    app: &App,
    project_id: &str,
    chat_id: Option<&str>,
    path: &str,
    how: &str,
    editor: Option<&str>,
) -> anyhow::Result<()> {
    let project = project_with_chat_root(app, project_id, chat_id)
        .ok_or_else(|| anyhow::anyhow!("that project no longer exists"))?;
    let file = project
        .find(path)
        .ok_or_else(|| anyhow::anyhow!("{path} isn't in this project's folders"))?;
    let roots: Vec<PathBuf> = project.folders.iter().map(|f| f.path.clone()).collect();
    if let Some(rule) = superviser_core::project::matching_path_rule_for_roots(
        &file,
        &roots,
        &project.hidden_paths,
    ) {
        anyhow::bail!(
            "Blocked by project {}: `{path}` matches hidden path rule `{rule}`.",
            project.name
        );
    }
    let mut command = if cfg!(target_os = "macos") {
        std::process::Command::new("/usr/bin/open")
    } else if cfg!(windows) {
        std::process::Command::new("explorer")
    } else {
        std::process::Command::new("xdg-open")
    };
    let mut append_file_arg = true;
    match how {
        "finder" => {
            if cfg!(target_os = "macos") {
                command.arg("-R");
            } else if cfg!(windows) {
                command.arg(format!("/select,{}", file.display()));
                append_file_arg = false;
            } else {
                command.arg(file.parent().unwrap_or(&file));
                append_file_arg = false;
            }
        }
        "editor" => {
            if cfg!(target_os = "macos") {
                let configured = app.default_editor();
                let chosen = editor
                    .filter(|e| EDITORS.contains(e) && installed_app(e))
                    .or_else(|| resolve_default_editor(configured.as_deref()))
                    .ok_or_else(|| anyhow::anyhow!("no supported code editor is installed"))?;
                command.args(["-a", chosen]);
            } else {
                anyhow::bail!(
                    "Opening a file in a specific editor is currently supported on macOS; use the default app or file manager instead."
                );
            }
        }
        "default_force" => {}
        _ if runs_code(&file) => {
            anyhow::bail!(
                "{} could run as a program, outside the sandbox. Open it in an editor or confirm opening in its default app.",
                file.display()
            );
        }
        _ => {}
    }
    if append_file_arg {
        command.arg(&file);
    }
    let child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| anyhow::anyhow!("couldn't open {}: {e}", file.display()))?;
    reap_child_async(child);
    Ok(())
}

/// Opens a project folder (or worktree folder) in a supported code editor on macOS,
/// falling back to the app's configured default editor when `editor` is `None`.
pub fn open_folder_in_editor(
    app: &App,
    folder: &Path,
    editor: Option<&str>,
) -> anyhow::Result<()> {
    if !folder.exists() {
        anyhow::bail!("folder {} no longer exists", folder.display());
    }
    if cfg!(target_os = "macos") {
        let configured = app.default_editor();
        let chosen = editor
            .filter(|e| EDITORS.contains(e) && installed_app(e))
            .or_else(|| resolve_default_editor(configured.as_deref()))
            .ok_or_else(|| anyhow::anyhow!("no supported code editor is installed"))?;
        let child = std::process::Command::new("/usr/bin/open")
            .args(["-a", chosen])
            .arg(folder)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| anyhow::anyhow!("couldn't open {} in {chosen}: {e}", folder.display()))?;
        reap_child_async(child);
        Ok(())
    } else {
        anyhow::bail!("Opening a folder in a specific code editor is currently supported on macOS.")
    }
}

/// Reaps a detached helper process (`open`/`xdg-open`/`explorer`) so it never lingers as a zombie.
fn reap_child_async(mut child: std::process::Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

/// Opens an https link in the default browser.
pub fn open_url(url: &str) -> std::io::Result<()> {
    if !url.starts_with("https://") {
        return Err(std::io::Error::other("only https links"));
    }
    spawn_system_open(url)
}

/// Validates a strictly loopback `http(s)://(127.0.0.1|localhost|[::1]):<port>/...` URL.
pub fn validate_local_url(url: &str) -> std::io::Result<()> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(std::io::Error::other("invalid localhost URL"));
    }
    let Some(after_scheme) = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    else {
        return Err(std::io::Error::other(
            "only http(s)://localhost:<port>, 127.0.0.1:<port>, or [::1]:<port> links",
        ));
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('\\')
        || authority.chars().any(char::is_whitespace)
    {
        return Err(std::io::Error::other("invalid localhost authority"));
    }
    let port_str = if let Some(rest) = authority.strip_prefix("[::1]:") {
        rest
    } else if let Some((host, port)) = authority.split_once(':') {
        if !host.eq_ignore_ascii_case("localhost") && host != "127.0.0.1" {
            return Err(std::io::Error::other(
                "only localhost, 127.0.0.1, or [::1] links",
            ));
        }
        port
    } else {
        return Err(std::io::Error::other("localhost URL must include a port"));
    };
    let port: u16 = port_str
        .parse()
        .map_err(|_| std::io::Error::other("invalid localhost port"))?;
    if port == 0 {
        return Err(std::io::Error::other("invalid localhost port"));
    }
    Ok(())
}

/// Opens a strictly loopback `http(s)://(127.0.0.1|localhost|[::1]):<port>/...` URL (such as a
/// local dev server or `kiwix-serve` offline article) in the user's default web browser.
pub fn open_local_url(url: &str) -> std::io::Result<()> {
    validate_local_url(url)?;
    spawn_system_open(url.trim())
}

/// Opens a verified local Markdown guide file (`.md`/`.markdown`, never symlinked or executable)
/// in the user's default viewer or editor.
pub fn open_local_markdown_file(path: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::other("refusing to open symlinked guide file"));
    }
    let canon = std::fs::canonicalize(path)?;
    if !canon.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "markdown guide file does not exist",
        ));
    }
    let ext = canon
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    if !ext.eq_ignore_ascii_case("md") && !ext.eq_ignore_ascii_case("markdown") {
        return Err(std::io::Error::other("only .md/.markdown guide files"));
    }
    if runs_code(&canon) {
        return Err(std::io::Error::other("refusing to open executable file"));
    }
    spawn_system_open_os(canon.as_os_str())
}

fn spawn_system_open(url: &str) -> std::io::Result<()> {
    spawn_system_open_os(std::ffi::OsStr::new(url))
}

fn spawn_system_open_os(target: &std::ffi::OsStr) -> std::io::Result<()> {
    let opener = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    let child = std::process::Command::new(opener)
        .arg(target)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    reap_child_async(child);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_line_and_column_suffixes_and_shortens_editor_labels() {
        assert_eq!(strip_line_suffix("presentation.html"), "presentation.html");
        assert_eq!(strip_line_suffix("src/main.rs:42"), "src/main.rs");
        assert_eq!(strip_line_suffix("src/main.rs:42:10"), "src/main.rs");
        assert_eq!(strip_line_suffix("src/main.rs#L10-L20"), "src/main.rs");
        assert_eq!(short_editor_label("Visual Studio Code"), "VS Code");
        assert_eq!(short_editor_label("Sublime Text"), "Sublime");
        assert_eq!(short_editor_label("Zed"), "Zed");
    }

    #[test]
    fn parse_file_line_ref_handles_colon_and_hash_suffixes() {
        assert_eq!(parse_file_line_ref("src/main.rs"), ("src/main.rs".into(), None));
        assert_eq!(parse_file_line_ref("src/main.rs:42"), ("src/main.rs".into(), Some(42)));
        assert_eq!(parse_file_line_ref("src/main.rs:42:10"), ("src/main.rs".into(), Some(42)));
        assert_eq!(parse_file_line_ref("src/main.rs#L17-L25"), ("src/main.rs".into(), Some(17)));
    }

    #[test]
    fn read_file_in_project_reads_text_detects_binary_and_blocks_hidden() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-files-preview-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn hi() {}\n// second\n").unwrap();
        std::fs::write(dir.join("blob.bin"), [0u8, 1, 2, 3, 0]).unwrap();
        std::fs::write(dir.join(".env"), "SECRET=123\n").unwrap();

        let mut proj = superviser_core::project::Project::new(dir.clone());
        proj.hidden_paths = vec![".env".into()];

        let ok = read_file_in_project(&proj, "src/lib.rs:2").unwrap();
        assert_eq!(ok.path, "src/lib.rs");
        assert_eq!(ok.line_count, 2);
        assert!(!ok.is_binary);
        assert!(!ok.truncated);

        let bin = read_file_in_project(&proj, "blob.bin").unwrap();
        assert!(bin.is_binary);

        let hidden_err = read_file_in_project(&proj, ".env").unwrap_err();
        assert!(hidden_err.to_string().contains("hidden path"));

        assert!(read_file_in_project(&proj, "../outside.txt").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_file_in_project_saves_writable_and_blocks_protected_or_hidden() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-files-save-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ro_dir = dir.join("readonly_ref");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("locked")).unwrap();
        std::fs::create_dir_all(&ro_dir).unwrap();
        std::fs::write(dir.join("src/app.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.join("locked/policy.toml"), "strict = true\n").unwrap();
        std::fs::write(dir.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(ro_dir.join("doc.md"), "ref\n").unwrap();

        let mut proj = superviser_core::project::Project::new(dir.clone());
        proj.hidden_paths = vec![".env".into()];
        proj.write_protected_paths = vec!["locked/".into()];
        proj.folders.push(superviser_core::project::Folder {
            path: ro_dir.clone(),
            writable: false,
        });

        let saved = save_file_in_project(&proj, "src/app.rs", "fn main() { println!(\"ok\"); }\n")
            .unwrap();
        assert_eq!(saved.line_count, 1);
        assert!(saved.content.contains("println!"));
        assert_eq!(
            std::fs::read_to_string(dir.join("src/app.rs")).unwrap(),
            "fn main() { println!(\"ok\"); }\n"
        );

        assert!(save_file_in_project(&proj, ".env", "SECRET=2").is_err());
        assert!(save_file_in_project(&proj, "locked/policy.toml", "strict = false").is_err());
        assert!(save_file_in_project(&proj, "../outside.rs", "bad").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_local_url_rejects_non_loopback_urls() {
        assert!(validate_local_url("http://localhost:3000").is_ok());
        assert!(validate_local_url("https://localhost:8443/app").is_ok());
        assert!(validate_local_url("http://127.0.0.1:5173/index.html").is_ok());
        assert!(validate_local_url("http://[::1]:4000/").is_ok());
        assert!(open_local_url("https://example.com").is_err());
        assert!(open_local_url("http://example.com:8080/a").is_err());
        assert!(open_local_url("http://127.0.0.1/no-port").is_err());
        assert!(open_local_url("http://127.0.0.1:abc/content").is_err());
        assert!(open_local_url("http://127.0.0.1:0/content").is_err());
        assert!(open_local_url("http://127.0.0.1:99999/content").is_err());
        assert!(open_local_url("http://localhost@evil.com:3000").is_err());
        assert!(open_local_url("http://[::1]evil.com:3000").is_err());
        assert!(open_local_url("file:///etc/passwd").is_err());
    }
}
