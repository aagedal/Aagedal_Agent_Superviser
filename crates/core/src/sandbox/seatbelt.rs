//! The macOS sandbox backend (Seatbelt), enforced by the kernel and inherited by every
//! process the agent starts. Where the guard reads what the agent *tries* to do, this
//! limits what it *can* do, however the attempt is phrased:
//!
//! - writes only in the project's writable folders, temporary folders and tool caches;
//! - `$HOME` reads are default-denied and allowlisted only to the project, attached folders,
//!   toolchain binaries/caches, and the harness's isolated state dir — so unrelated `~/Documents`,
//!   `~/Desktop`, `~/Downloads`, sibling repos, credentials (SSH, cloud, registry and git tokens,
//!   keychains, browser profiles, shell history), other agents' histories, and this app's state
//!   are completely unreadable;
//! - no inspecting other host processes (`process-info* (target others)`);
//! - no escaping through processes the sandbox doesn't cover: apps opened through
//!   LaunchServices (`open`), AppleScript, `launchctl` jobs, the keychain CLI, Docker's
//!   socket, and the programs a project blocks;
//! - optionally, no network beyond this machine.
//!
//! Profiles use `sandbox-exec`, which Apple marks deprecated but which macOS still ships and
//! enforces; the last matching rule wins.

use std::path::{Path, PathBuf};

use crate::opencode::PROVIDER_ID;
use crate::paths::{Paths, private_dir, write_private};
use crate::project::Folder;
use crate::secrets;

use super::{Backend, ExternalHarness, Isolation, Network, Prepared, Request, shell_quote};

#[derive(Debug, Clone)]
pub struct Policy {
    pub project: PathBuf,
    pub home: PathBuf,
    /// The per-user temporary root (`$TMPDIR/..`, under `/private/var/folders`).
    pub temp_root: PathBuf,
    /// Writable besides the project and temporary folders.
    pub writable: Vec<PathBuf>,
    /// Subpaths under `$HOME` explicitly readable (read-only related folders, developer
    /// toolchains) once `$HOME` reads are default-denied.
    pub readable_subpaths: Vec<PathBuf>,
    /// Explicitly non-writable subpaths (still readable), applied after `writable` so harness
    /// configs under `~/.config` and `.git/{config,hooks,modules,info/attributes}` cannot be modified.
    pub write_denied: Vec<PathBuf>,
    /// Explicitly non-writable literal paths (e.g. `<project>/.git`), preventing renaming or
    /// replacing `.git` with a `gitdir:` file while still allowing normal index/ref writes inside `.git/`.
    pub write_denied_literals: Vec<PathBuf>,
    /// Case-insensitive POSIX ERE path regexes denying writes to sensitive `.git` paths on
    /// case-insensitive filesystems (default macOS APFS), where `(subpath ...)` / `(literal ...)`
    /// can be bypassed by creating alternate-case names like `.git/COMMONDIR` or `.GIT/config`.
    pub write_denied_regexes: Vec<String>,
    /// Neither readable nor writable.
    pub hidden: Vec<PathBuf>,
    /// Case-insensitive POSIX ERE path regexes denying both reads and writes (e.g. for fallback
    /// `guard.sock` paths inside writable `/private/tmp` or `$TMPDIR` on case-insensitive APFS).
    pub hidden_regexes: Vec<String>,
    /// Readable even inside a hidden folder (the key OpenCode sends the guard).
    pub readable: Vec<PathBuf>,
    /// Isolated per-project harness config/state dirs carved out after `hidden` (so a harness
    /// gets its own config without ever seeing the user's real `~/.claude`, `~/.codex`, etc.).
    pub writable_after_hidden: Vec<PathBuf>,
    /// Sensitive config files/dirs inside `writable_after_hidden` that must remain read-only so a
    /// sandboxed harness cannot persist malicious hooks/settings or redirect API URLs mid-session.
    pub write_denied_after_hidden: Vec<PathBuf>,
    /// Case-insensitive POSIX ERE path regexes matching `write_denied_after_hidden` on APFS.
    pub write_denied_after_hidden_regexes: Vec<String>,
    /// Programs that may not run, besides the ones every project blocks.
    pub blocked: Vec<PathBuf>,
    /// Unix domain sockets that may not be connected to (Docker sockets, guard.sock).
    pub blocked_sockets: Vec<PathBuf>,
    /// Whether macOS Keychain Mach services (`SecurityServer`, `securityd`, `secd`) are allowed.
    /// Always `false` for built-in/local harnesses; set to `true` only for macOS subscription
    /// harnesses (Claude/Antigravity) that store their OAuth token in Keychain.
    pub allow_keychain_mach: bool,
    /// Whether inspecting other host processes (`process-info* (target others)`) is allowed.
    /// Always `false` by default to prevent host process-table fingerprinting.
    pub allow_process_info_others: bool,
    pub network: Network,
}

/// Credentials and private data under the home folder.
const HIDDEN_IN_HOME: &[&str] = &[
    ".ssh", ".gnupg", ".aws", ".azure", ".kube", ".docker/config.json", ".netrc", ".npmrc", ".pypirc", ".git-credentials",
    ".config/git", ".config/gh", ".config/gcloud", ".config/hub", ".config/op", ".config/opencode",
    ".terraform.d/credentials.tfrc.json", ".cargo/credentials", ".cargo/credentials.toml",
    ".m2/settings.xml", ".gradle/gradle.properties", ".pgpass", ".my.cnf", ".gem/credentials", ".vault-token",
    ".cache/huggingface", ".huggingface/token",
    ".zsh_history", ".zsh_sessions", ".bash_history", ".python_history", ".node_repl_history",
    // Shell startup files often export API keys and cloud credentials.
    ".zshrc", ".zshenv", ".zprofile", ".zlogin", ".bashrc", ".bash_profile", ".bash_login", ".profile", ".config/fish",
    // Other agents' sessions and settings (including OpenCode's auth.json and session DB).
    ".claude", ".claude.json", ".codex", ".cursor", ".gemini", ".openhands", ".pi",
    ".local/share/opencode", ".local/state/opencode",
    // Rex terminal multiplexer Lua config & server state (could spawn/read unsandboxed panes/hosts).
    ".config/rex", ".local/state/rex", ".local/share/rex",
    "Library/Application Support/Rex", "Library/Application Support/com.superlogical.rex",
    // Keychains, cookies, mail and messages, browser profiles, app containers.
    "Library/Keychains", "Library/Cookies", "Library/Mail", "Library/Messages", "Library/Safari",
    "Library/Group Containers", "Library/Application Support/Code",
    "Library/Application Support/Google/Chrome", "Library/Application Support/Firefox", "Library/Application Support/BraveSoftware",
    "Library/Application Support/Arc", "Library/Application Support/Microsoft Edge", "Library/Application Support/com.apple.TCC",
];

/// Common package-manager caches and build stores under `$HOME`.
/// Controlled by `Project::allow_common_dirs`. Blanket directories (`~/.config`, `~/.cache`,
/// `~/Library/Caches`) are intentionally excluded so sandboxed agents cannot plant host
/// persistence (`~/.config/git/config`, `~/.config/fish/conf.d`) or rename hidden subdirs out
/// from under Seatbelt deny rules.
pub const COMMON_CONFIG_DIRS_IN_HOME: &[&str] = &[
    ".npm/_cacache",
    ".bun/install/cache",
    ".pnpm-store",
    "Library/pnpm/store",
    ".yarn/berry/cache",
    "Library/Caches/Yarn",
    ".cargo/registry",
    ".cargo/git",
    "go/pkg/mod",
    ".gradle/caches",
    ".m2/repository",
    "Library/Caches/uv",
    ".cache/uv",
];

/// Developer toolchain and runtime directories under `$HOME` that remain read-only/readable
/// under `$HOME` read-allowlisting so compilers, interpreters, and user-installed CLIs work
/// without exposing `~/Documents`, `~/Desktop`, `~/Downloads`, other repos, or dotfiles.
/// Scoped to specific bin/cache/toolchain subdirectories (never blanket `~/.cargo`, `~/.npm`,
/// `~/.gradle`, `~/.m2`, etc.) so credential files like `~/.cargo/credentials.toml` or
/// `~/.gradle/gradle.properties` are never even inside a readable parent.
pub const TOOLCHAIN_READ_DIRS_IN_HOME: &[&str] = &[
    ".cargo/bin",
    ".rustup",
    ".nvm",
    ".fnm",
    ".volta",
    ".asdf",
    ".mise",
    ".pyenv",
    ".rbenv",
    ".sdkman",
    ".jenv",
    ".bun/bin",
    ".deno/bin",
    ".local/bin",
    ".local/share/uv/python",
    ".local/share/uv/tools",
    ".local/share/mise",
    ".npm/_npx",
    ".npm-global",
    ".yarn/bin",
    ".yarn/releases",
    ".opencode/bin",
    "go/bin",
    ".gradle/wrapper",
    "Library/Developer/CoreSimulator",
    "Library/Developer/Xcode/DerivedData",
    "Library/Developer/CommandLineTools",
    ".config/entropy",
];

/// Harness config and executable directories under `$HOME` that must remain read-only.
const WRITE_DENIED_IN_HOME: &[&str] = &[
    ".config/entropy",
    ".bun/bin",
    ".deno/bin",
    ".npm/_npx",
    ".yarn/bin",
    ".yarn/releases",
    ".local/share/uv/python",
    ".local/share/uv/tools",
];

/// Programs that start processes outside the sandbox, or read the keychain.
pub const BLOCKED_PROGRAMS: &[&str] = &["/usr/bin/open", "/usr/bin/osascript", "/bin/launchctl", "/usr/bin/security"];

/// Docker's sockets: talking to the daemon can start a container that mounts anything.
const DOCKER_SOCKETS_IN_HOME: &[&str] = &[".docker/run/docker.sock", ".colima/default/docker.sock", ".orbstack/run/docker.sock", ".rd/docker.sock"];

/// `path` with symlinks resolved when it exists (Seatbelt matches real paths): `/tmp` is
/// `/private/tmp`, `/var` is `/private/var`.
fn real(path: &Path) -> PathBuf {
    if let Ok(resolved) = std::fs::canonicalize(path) {
        return resolved;
    }
    // Resolve the nearest existing ancestor and keep the rest.
    let mut rest = Vec::new();
    let mut current = path.to_path_buf();
    while let Some(parent) = current.parent().map(Path::to_path_buf) {
        rest.push(current.file_name().map(|n| n.to_owned()).unwrap_or_default());
        if let Ok(resolved) = std::fs::canonicalize(&parent) {
            return rest.into_iter().rev().fold(resolved, |p, n| p.join(n));
        }
        current = parent;
    }
    path.to_path_buf()
}

fn escape_posix_ere(literal: &str) -> String {
    let mut out = String::with_capacity(literal.len());
    for ch in literal.chars() {
        if matches!(ch, '\\' | '.' | '^' | '$' | '|' | '(' | ')' | '[' | ']' | '{' | '}' | '*' | '+' | '?') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn ascii_case_insensitive_ere(rel: &str) -> String {
    let mut out = String::with_capacity(rel.len() * 4);
    for ch in rel.chars() {
        if ch.is_ascii_alphabetic() {
            out.push('[');
            out.push(ch.to_ascii_uppercase());
            out.push(ch.to_ascii_lowercase());
            out.push(']');
        } else if matches!(ch, '\\' | '.' | '^' | '$' | '|' | '(' | ')' | '[' | ']' | '{' | '}' | '*' | '+' | '?') {
            out.push('\\');
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    out
}

fn case_insensitive_subpath_regex(root: &Path, rel: &str) -> String {
    let base = root.display().to_string();
    let base = base.trim_end_matches('/');
    format!("^{}/{}(/.*)?$", escape_posix_ere(base), ascii_case_insensitive_ere(rel))
}

fn case_insensitive_literal_regex(root: &Path, rel: &str) -> String {
    let base = root.display().to_string();
    let base = base.trim_end_matches('/');
    format!("^{}/{}$", escape_posix_ere(base), ascii_case_insensitive_ere(rel))
}

fn push_git_write_denies(
    write_denied: &mut Vec<PathBuf>,
    write_denied_literals: &mut Vec<PathBuf>,
    write_denied_regexes: &mut Vec<String>,
    root: &Path,
) {
    for rel in [
        ".git/config",
        ".git/config.worktree",
        ".git/commondir",
        ".git/hooks",
        ".git/modules",
        ".git/worktrees",
        ".git/info/attributes",
        ".gitmodules",
        ".gitattributes",
        ".claude/settings.json",
        ".claude/settings.local.json",
        ".mcp.json",
        "opencode.json",
        "opencode.jsonc",
        ".codex/config.toml",
        ".entropy/config.toml",
    ] {
        write_denied.push(root.join(rel));
        write_denied_regexes.push(case_insensitive_subpath_regex(root, rel));
    }
    for rel in [".git", ".git/info", ".claude", ".codex", ".entropy"] {
        write_denied_literals.push(root.join(rel));
        write_denied_regexes.push(case_insensitive_literal_regex(root, rel));
    }
    // Also protect top-level `.git/config.*` variants and nested git repositories / submodules
    // anywhere beneath this writable root, including nested `.git` files/directories and `.git/info`.
    let base = root.display().to_string();
    let base = base.trim_end_matches('/');
    let escaped_base = escape_posix_ere(base);
    write_denied_regexes.push(format!(
        "^{escaped_base}/\\.[Gg][Ii][Tt]/[Cc][Oo][Nn][Ff][Ii][Gg](\\.[^/]*)?(/.*)?$",
    ));
    write_denied_regexes.push(format!("^{escaped_base}/.*/\\.[Gg][Ii][Tt]$"));
    write_denied_regexes.push(format!("^{escaped_base}/.*/\\.[Gg][Ii][Tt]/[Ii][Nn][Ff][Oo]$"));
    write_denied_regexes.push(format!(
        "^{escaped_base}/.*/\\.[Gg][Ii][Tt]/([Cc][Oo][Nn][Ff][Ii][Gg](\\.[^/]*)?|[Cc][Oo][Mm][Mm][Oo][Nn][Dd][Ii][Rr]|[Hh][Oo][Oo][Kk][Ss]|[Mm][Oo][Dd][Uu][Ll][Ee][Ss]|[Ww][Oo][Rr][Kk][Tt][Rr][Ee][Ee][Ss]|[Ii][Nn][Ff][Oo]/[Aa][Tt][Tt][Rr][Ii][Bb][Uu][Tt][Ee][Ss])(/.*)?$",
    ));
}

impl Policy {
    /// The default policy for `project`: the app's state hidden except the guard key.
    pub fn new(project: &Path, paths: &Paths, network: Network) -> anyhow::Result<Self> {
        Self::new_with_options(project, paths, network, true)
    }

    /// Like [`Policy::new`], letting the caller control whether common developer caches & config
    /// directories (`~/.npm`, `~/.cargo`, `~/.cache`, `~/.config`, etc.) are writable.
    pub fn new_with_options(
        project: &Path,
        paths: &Paths,
        network: Network,
        allow_common_dirs: bool,
    ) -> anyhow::Result<Self> {
        let home = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf()).ok_or_else(|| anyhow::anyhow!("no home folder"))?;
        let temp = real(&std::env::temp_dir());
        let temp_root = temp;
        let mut policy = Self::for_home_with_options(project, &home, &temp_root, network, allow_common_dirs);
        policy.hidden.push(real(&paths.data));
        // Under Library/Caches, which tools may write: saved conversations hold other
        // projects' chats, and one planted there would be read as a model's context.
        policy.hidden.push(real(&paths.cache));
        // Protect the VM Unix socket even if it fell back into `$TMPDIR` or `/tmp/as-<uid>/`:
        // both file access (including parent fallback dir and case-insensitive APFS variants) and
        // `connect(2)` (which Seatbelt governs via `network-outbound (remote unix-socket ...)`).
        policy.protect_guard_socket(&paths.guard_socket(), &paths.data);
        // If Agent Superviser itself was launched from inside a Rex terminal session, also block
        // any local Unix socket named by `$REX_SERVER` so sandboxed children cannot drive sibling
        // panes or escape onto the host/remote Rex servers.
        if let Ok(raw_rex) = std::env::var("REX_SERVER") {
            policy.protect_rex_server_env(&raw_rex);
        }
        policy.readable.push(real(&paths.local_api_key()));
        Ok(policy)
    }

    /// The default rules for a given home and temporary root.
    pub fn for_home(project: &Path, home: &Path, temp_root: &Path, network: Network) -> Self {
        Self::for_home_with_options(project, home, temp_root, network, true)
    }

    /// Like [`Policy::for_home`], optionally omitting `COMMON_CONFIG_DIRS_IN_HOME` from writable dirs.
    pub fn for_home_with_options(
        project: &Path,
        home: &Path,
        temp_root: &Path,
        network: Network,
        allow_common_dirs: bool,
    ) -> Self {
        let writable: Vec<PathBuf> = if allow_common_dirs {
            COMMON_CONFIG_DIRS_IN_HOME.iter().map(|p| real(&home.join(p))).collect()
        } else {
            Vec::new()
        };
        let real_home = real(home);
        let readable_subpaths: Vec<PathBuf> = TOOLCHAIN_READ_DIRS_IN_HOME
            .iter()
            .map(|p| real(&real_home.join(p)))
            .collect();
        let real_project = real(project);
        let mut write_denied: Vec<PathBuf> = WRITE_DENIED_IN_HOME.iter().map(|p| real(&home.join(p))).collect();
        let mut write_denied_literals = Vec::new();
        let mut write_denied_regexes = Vec::new();
        // Protect repo-local `.git/config`, `.git/config.worktree`, `.git/commondir`,
        // `.git/hooks`, `.git/modules`, `.git/worktrees`, and `.git/info/attributes` from
        // writes, and deny literal writes/renames on `.git` and `.git/info` (including
        // case-insensitive regexes for APFS) so sandboxed agents cannot rename `.git` or
        // `.git/info` or plant alternate-case entries like `.git/COMMONDIR`.
        push_git_write_denies(
            &mut write_denied,
            &mut write_denied_literals,
            &mut write_denied_regexes,
            &real_project,
        );
        Self {
            project: real_project,
            home: real_home,
            temp_root: real(temp_root),
            writable,
            readable_subpaths,
            write_denied,
            write_denied_literals,
            write_denied_regexes,
            hidden: HIDDEN_IN_HOME.iter().map(|p| real(&home.join(p))).collect(),
            hidden_regexes: Vec::new(),
            readable: Vec::new(),
            writable_after_hidden: Vec::new(),
            write_denied_after_hidden: Vec::new(),
            write_denied_after_hidden_regexes: Vec::new(),
            blocked: Vec::new(),
            blocked_sockets: Vec::new(),
            allow_keychain_mach: false,
            allow_process_info_others: false,
            network,
        }
    }

    /// Hides and blocks `raw_socket` (plus its dedicated `/private/tmp/as-<uid>` fallback parent
    /// directory and case-insensitive APFS variants) so sandboxed processes cannot rename the
    /// directory or spoof/connect to the guard's VM Unix socket.
    fn protect_guard_socket(&mut self, raw_socket: &Path, data_dir: &Path) {
        let mut socket = real(raw_socket);
        // On macOS `/tmp` resolves to `/private/tmp`; normalize unconditionally so Seatbelt
        // profiles match `/private/tmp/...` even if the path doesn't exist yet or on non-macOS hosts.
        if let Ok(rest) = socket.strip_prefix("/tmp") {
            socket = Path::new("/private/tmp").join(rest);
        }
        let real_data = real(data_dir);
        if !self.hidden.contains(&socket) {
            self.hidden.push(socket.clone());
        }
        for s in [raw_socket.to_path_buf(), socket.clone()] {
            if !self.blocked_sockets.contains(&s) {
                self.blocked_sockets.push(s);
            }
        }
        if socket.starts_with(&real_data) {
            return;
        }
        if let Some(parent) = socket.parent() {
            // Dedicated `/private/tmp/as-<uid>` fallback directory: hide the directory itself so
            // `mv /private/tmp/as-<uid> ...` cannot move the socket out of the deny rule, and
            // block case-variant names on APFS.
            if parent != Path::new("/private/tmp")
                && parent != self.temp_root
                && parent.parent() == Some(Path::new("/private/tmp"))
            {
                let parent_buf = parent.to_path_buf();
                if !self.hidden.contains(&parent_buf) {
                    self.hidden.push(parent_buf);
                }
                if let Some(dir_name) = parent.file_name().and_then(|n| n.to_str()) {
                    let re = case_insensitive_subpath_regex(Path::new("/private/tmp"), dir_name);
                    if !self.hidden_regexes.contains(&re) {
                        self.hidden_regexes.push(re);
                    }
                }
            } else if let Some(sock_name) = socket.file_name().and_then(|n| n.to_str()) {
                let re = case_insensitive_subpath_regex(parent, sock_name);
                if !self.hidden_regexes.contains(&re) {
                    self.hidden_regexes.push(re);
                }
            }
        }
    }

    /// Blocks connecting to or reading a local Unix socket specified via `$REX_SERVER`
    /// (e.g. `unix:///tmp/rex.sock`, `unix:/tmp/rex.sock`, or `/tmp/rex.sock`).
    pub fn protect_rex_server_env(&mut self, raw: &str) {
        let trimmed = raw.trim();
        let path_str = trimmed
            .strip_prefix("unix://")
            .or_else(|| trimmed.strip_prefix("unix:"))
            .unwrap_or(trimmed);
        if !path_str.starts_with('/') {
            return;
        }
        let raw_path = PathBuf::from(path_str);
        let mut resolved = real(&raw_path);
        if let Ok(rest) = resolved.strip_prefix("/tmp") {
            resolved = Path::new("/private/tmp").join(rest);
        }
        if !self.hidden.contains(&resolved) {
            self.hidden.push(resolved.clone());
        }
        for s in [raw_path, resolved] {
            if !self.blocked_sockets.contains(&s) {
                self.blocked_sockets.push(s);
            }
        }
    }

    /// Also lets the agent change `folders`.
    pub fn write_also(&mut self, folders: impl IntoIterator<Item = PathBuf>) {
        for f in folders {
            let resolved = real(&f);
            push_git_write_denies(
                &mut self.write_denied,
                &mut self.write_denied_literals,
                &mut self.write_denied_regexes,
                &resolved,
            );
            self.writable.push(resolved);
        }
    }

    /// Also lets the agent read (but not write) `folders` under `$HOME` read-allowlisting.
    pub fn read_also(&mut self, folders: impl IntoIterator<Item = PathBuf>) {
        for f in folders {
            let resolved = real(&f);
            if !self.readable_subpaths.contains(&resolved) {
                self.readable_subpaths.push(resolved);
            }
        }
    }

    /// Denies writes to `rel_paths` under `root` after `writable_after_hidden` (both literal
    /// subpaths and case-insensitive APFS regexes) so isolated harness config files stay read-only.
    pub fn deny_write_after_hidden(&mut self, root: &Path, rel_paths: &[&str]) {
        let real_root = real(root);
        for rel in rel_paths {
            let path = real_root.join(rel);
            if !self.write_denied_after_hidden.contains(&path) {
                self.write_denied_after_hidden.push(path);
            }
            let re = case_insensitive_subpath_regex(&real_root, rel);
            if !self.write_denied_after_hidden_regexes.contains(&re) {
                self.write_denied_after_hidden_regexes.push(re);
            }
        }
    }

    /// Also blocks the programs called `names`, wherever they're installed.
    pub fn block_programs(&mut self, names: &[String]) {
        for name in names {
            self.blocked.extend(program_paths(name));
        }
    }

    /// Hides workspace-relative `rules` (neither readable nor writable) beneath `root`.
    pub fn hide_project_paths(&mut self, root: &Path, rules: &[String]) {
        let real_root = real(root);
        for rule in rules {
            if let Some(re) = crate::project::path_rule_to_seatbelt_regex(&real_root, rule)
                && !self.hidden_regexes.contains(&re)
            {
                self.hidden_regexes.push(re);
            }
            for anc in crate::project::path_rule_ancestor_seatbelt_regexes(&real_root, rule) {
                if !self.write_denied_regexes.contains(&anc) {
                    self.write_denied_regexes.push(anc);
                }
            }
        }
    }

    /// Denies writes to workspace-relative `rules` (readable, not writable) beneath `root`.
    pub fn protect_project_paths(&mut self, root: &Path, rules: &[String]) {
        let real_root = real(root);
        for rule in rules {
            if let Some(re) = crate::project::path_rule_to_seatbelt_regex(&real_root, rule)
                && !self.write_denied_regexes.contains(&re)
            {
                self.write_denied_regexes.push(re);
            }
            for anc in crate::project::path_rule_ancestor_seatbelt_regexes(&real_root, rule) {
                if !self.write_denied_regexes.contains(&anc) {
                    self.write_denied_regexes.push(anc);
                }
            }
        }
    }

    /// The Seatbelt profile. Fails if any path or regex holds a newline, carriage return or NUL:
    /// SBPL strings can't carry them, and dropping them would silently turn a rule into one for
    /// a different path (a deny that no longer applies).
    pub fn profile(&self) -> anyhow::Result<String> {
        let unrepresentable: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
        let sbpl_escape = |s: &str| {
            let mut out = String::with_capacity(s.len());
            for ch in s.chars() {
                match ch {
                    '\\' => out.push_str("\\\\"),
                    '"' => out.push_str("\\\""),
                    '\n' | '\r' | '\0' => {
                        unrepresentable.borrow_mut().get_or_insert_with(|| s.to_string());
                    }
                    other => out.push(other),
                }
            }
            out
        };
        let path = |p: &Path| format!("\"{}\"", sbpl_escape(&p.display().to_string()));
        let subpaths = |ps: &[PathBuf]| ps.iter().map(|p| format!("\n  (subpath {})", path(p))).collect::<String>();
        let literals = |ps: &[PathBuf]| ps.iter().map(|p| format!("\n  (literal {})", path(p))).collect::<String>();
        let regexes = |rs: &[String]| {
            rs.iter()
                .map(|r| {
                    let escaped = sbpl_escape(r);
                    format!("\n  (regex #\"{escaped}\")")
                })
                .collect::<String>()
        };
        let mut writable = vec![self.project.clone(), self.temp_root.clone(), PathBuf::from("/private/tmp"), PathBuf::from("/dev")];
        writable.extend(self.writable.iter().cloned());
        let mut out = String::from(";; Generated by Agent Superviser. The last matching rule wins.\n(version 1)\n(allow default)\n");
        out.push_str(&format!("\n;; Writes only where builds and package managers need to.\n(deny file-write*)\n(allow file-write*{})\n", subpaths(&writable)));
        if !self.write_denied.is_empty() || !self.write_denied_literals.is_empty() || !self.write_denied_regexes.is_empty() {
            out.push_str(&format!(
                "\n;; Harness config directories remain read-only.\n(deny file-write*{}{}{})\n",
                subpaths(&self.write_denied),
                literals(&self.write_denied_literals),
                regexes(&self.write_denied_regexes),
            ));
        }

        // Flip `$HOME` reads from denylist to allowlist: deny reading anywhere under `$HOME`
        // (protecting `~/Documents` siblings in Office mode, `~/Desktop`, `~/Downloads`, other
        // repos, and unlisted dotfiles), then allow `file-read-metadata` on exact ancestor dirs
        // for `stat`/`realpath` traversal and `file-read*` only on the project, attached folders,
        // writable caches, and developer toolchains.
        let mut home_readable_subpaths: Vec<PathBuf> = Vec::new();
        for p in std::iter::once(&self.project)
            .chain(self.writable.iter())
            .chain(self.readable_subpaths.iter())
        {
            if p.starts_with(&self.home) && !home_readable_subpaths.contains(p) {
                home_readable_subpaths.push(p.clone());
            }
        }
        let mut home_ancestors: Vec<PathBuf> = vec![self.home.clone()];
        for target in home_readable_subpaths
            .iter()
            .chain(self.readable.iter())
            .chain(self.writable_after_hidden.iter())
        {
            if target.starts_with(&self.home) {
                let mut cur = target.parent();
                while let Some(anc) = cur {
                    if !anc.starts_with(&self.home) {
                        break;
                    }
                    let anc_buf = anc.to_path_buf();
                    if !home_ancestors.contains(&anc_buf) {
                        home_ancestors.push(anc_buf);
                    }
                    if anc == self.home {
                        break;
                    }
                    cur = anc.parent();
                }
            }
        }
        out.push_str(&format!(
            "\n;; $HOME read allowlist: deny reading user home by default (protects ~/Documents siblings, ~/Desktop, ~/Downloads, other repos).\n\
             (deny file-read* (subpath {home}))\n\
             (allow file-read-metadata{ancestors})\n",
            home = path(&self.home),
            ancestors = literals(&home_ancestors),
        ));
        if !home_readable_subpaths.is_empty() {
            out.push_str(&format!(
                "(allow file-read*{})\n",
                subpaths(&home_readable_subpaths),
            ));
        }

        out.push_str(&format!(
            "\n;; Credentials, other agents' sessions and private data: unreadable and unwritable.\n(deny file-read* file-write*{}{})\n",
            subpaths(&self.hidden),
            regexes(&self.hidden_regexes),
        ));
        if !self.readable.is_empty() {
            out.push_str(&format!("(allow file-read*{})\n", literals(&self.readable)));
        }
        if !self.writable_after_hidden.is_empty() {
            out.push_str(&format!(
                "(allow file-read* file-write*{})\n",
                subpaths(&self.writable_after_hidden)
            ));
        }
        if !self.write_denied_after_hidden.is_empty() || !self.write_denied_after_hidden_regexes.is_empty() {
            out.push_str(&format!(
                "(deny file-write*{}{})\n",
                subpaths(&self.write_denied_after_hidden),
                regexes(&self.write_denied_after_hidden_regexes),
            ));
        }
        let mut blocked: Vec<PathBuf> = BLOCKED_PROGRAMS
            .iter()
            .filter(|&&p| !(self.allow_keychain_mach && p == "/usr/bin/security"))
            .map(PathBuf::from)
            .collect();
        for p in program_paths("container")
            .into_iter()
            .chain(program_paths("rex"))
            .chain(std::iter::once(PathBuf::from("/Applications/Rex.app/Contents/MacOS/rex")))
        {
            if !blocked.contains(&p) {
                blocked.push(p);
            }
        }
        blocked.extend(self.blocked.iter().cloned());
        let keychain_mach_rules = if self.allow_keychain_mach {
            ""
        } else {
            "\n               (global-name \"com.apple.SecurityServer\")\n\
               (global-name \"com.apple.securityd\")\n\
               (global-name \"com.apple.securityd.xpc\")\n\
               (global-name \"com.apple.secd\")"
        };
        let process_info_rule = if self.allow_process_info_others {
            ""
        } else {
            "\n(deny process-info*)\n(allow process-info* (target same-sandbox))"
        };
        out.push_str(&format!(
            "\n;; Ways to start processes outside the sandbox, write host prefs, read clipboard, enumerate host processes, or reach keychain/container/rex daemons.\n\
             (deny process-exec{blocked_lits})\n\
             (deny file-read-data{blocked_lits})\n\
             (deny user-preference-write)\n\
             (deny job-creation)\n\
             (deny appleevent-send){process_info_rule}\n\
             (deny mach-lookup\n\
               (global-name \"com.apple.coreservices.launchservicesd\")\n\
               (global-name \"com.apple.lsd.open\")\n\
               (global-name \"com.apple.lsd.mapdb\")\n\
               (global-name \"com.apple.coreservices.quarantine-resolver\")\n\
               (global-name \"com.apple.pasteboard.1\")\n\
               (global-name-prefix \"com.apple.container.\")\n\
               (global-name-prefix \"com.superlogical.rex.\"){keychain_mach_rules})\n",
            blocked_lits = literals(&blocked),
            process_info_rule = process_info_rule,
            keychain_mach_rules = keychain_mach_rules,
        ));
        let mut sockets: Vec<PathBuf> = Vec::new();
        for candidate in std::iter::once(PathBuf::from("/private/var/run/docker.sock"))
            .chain(std::iter::once(PathBuf::from("/var/run/docker.sock")))
            .chain(DOCKER_SOCKETS_IN_HOME.iter().map(|p| self.home.join(p)))
            .chain(self.blocked_sockets.iter().cloned())
        {
            for resolved in [candidate.clone(), real(&candidate)] {
                if !sockets.contains(&resolved) {
                    sockets.push(resolved);
                }
            }
        }
        out.push_str(&format!(
            "\n;; Docker's daemon and guard VM Unix socket.\n(deny network-outbound{})\n",
            sockets
                .iter()
                .map(|p| {
                    let ci_re = format!("^{}$", ascii_case_insensitive_ere(&p.display().to_string()));
                    format!(
                        "\n  (remote unix-socket (path-literal {}))\n  (remote unix-socket (path-regex #\"{}\"))",
                        path(p),
                        sbpl_escape(&ci_re)
                    )
                })
                .collect::<String>()
        ));
        if self.network == Network::LocalOnly {
            let mdns_private_re = format!("^{}$", ascii_case_insensitive_ere("/private/var/run/mDNSResponder"));
            let mdns_var_re = format!("^{}$", ascii_case_insensitive_ere("/var/run/mDNSResponder"));
            out.push_str(&format!(
                "\n;; Only this machine (also block mDNSResponder / DNS lookups to prevent DNS exfiltration).\n\
                 (deny network-outbound (remote ip \"*:*\"))\n\
                 (allow network-outbound (remote ip \"localhost:*\"))\n\
                 (deny network-outbound\n\
                   (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\"))\n\
                   (remote unix-socket (path-regex #\"{}\"))\n\
                   (remote unix-socket (path-literal \"/var/run/mDNSResponder\"))\n\
                   (remote unix-socket (path-regex #\"{}\")))\n\
                 (deny mach-lookup (global-name \"com.apple.dnssd.service\"))\n\
                 (deny network-bind (local ip \"*:*\"))\n\
                 (allow network-bind (local ip \"localhost:*\"))\n\
                 (deny network-inbound (local ip \"*:*\"))\n\
                 (allow network-inbound (local ip \"localhost:*\"))\n",
                sbpl_escape(&mdns_private_re),
                sbpl_escape(&mdns_var_re),
            ));
        }
        if let Some(bad) = unrepresentable.into_inner() {
            anyhow::bail!("can't build the sandbox profile: path contains a newline or NUL character: {bad:?}");
        }
        Ok(out)
    }
}

/// Environment variables passed into the sandbox; everything else (API keys exported in a
/// shell profile, cloud credentials) stays out.
pub const KEPT_ENVIRONMENT: &[&str] = &["HOME", "USER", "LOGNAME", "SHELL", "PATH", "TERM", "TERM_PROGRAM", "COLORTERM", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR"];

/// Writes the profile for a project (its writable folders, blocked programs and network)
/// as `sandbox/<stem>.sb`, and returns its path.
pub fn write_project_profile(paths: &Paths, main: &Path, related: &[Folder], network: Network, blocked_programs: &[String], stem: &str) -> anyhow::Result<PathBuf> {
    write_project_profile_with_options(paths, main, related, network, blocked_programs, true, &[], stem)
}

/// Like [`write_project_profile`], also carving out `harness_dirs` (isolated per-project config
/// directories under `paths.data/sandbox/`) for external harnesses such as Pi, Codex, or Claude Code.
pub fn write_project_profile_with_dirs(
    paths: &Paths,
    main: &Path,
    related: &[Folder],
    network: Network,
    blocked_programs: &[String],
    harness_dirs: &[PathBuf],
    stem: &str,
) -> anyhow::Result<PathBuf> {
    write_project_profile_with_options(paths, main, related, network, blocked_programs, true, harness_dirs, stem)
}

fn validate_stem(stem: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "bad sandbox profile stem"
    );
    Ok(())
}

/// Controls which guard API key file (if any) a Seatbelt profile exposes for reading.
#[derive(Debug, Clone, Copy)]
pub enum GuardKeyAccess<'a> {
    /// Expose no guard API key file (e.g. built-in harness bash commands that never talk to the guard).
    None,
    /// Expose only a per-project scoped API key file (`keys/projects/<id>.key`), hiding the global key.
    Scoped(&'a Path),
    /// Expose the global `local_api_key` file (only for project-less global launches).
    Global,
}

/// Per-project workspace-relative path deny rules applied to the main folder and writable related folders.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProjectPathRules<'a> {
    /// Hidden from both reads and writes (e.g. `.env`, `.env.*`, `*.pem`, `secrets/`).
    pub hidden: &'a [String],
    /// Readable but not writable (e.g. `tests/`, `.github/workflows/`, `CODEOWNERS`).
    pub write_protected: &'a [String],
}

/// Writes a Seatbelt profile with full project folder/cache options and optional harness carve-outs.
#[allow(clippy::too_many_arguments)]
pub fn write_project_profile_with_options(
    paths: &Paths,
    main: &Path,
    related: &[Folder],
    network: Network,
    blocked_programs: &[String],
    allow_common_dirs: bool,
    harness_dirs: &[PathBuf],
    stem: &str,
) -> anyhow::Result<PathBuf> {
    write_project_profile_inner(
        paths,
        main,
        related,
        network,
        blocked_programs,
        ProjectPathRules::default(),
        allow_common_dirs,
        harness_dirs,
        &[],
        GuardKeyAccess::Global,
        stem,
    )
}

/// Like [`write_project_profile_with_options`], with explicit control over which guard API key
/// file (none, project-scoped, or global) is readable inside the sandbox.
#[allow(clippy::too_many_arguments)]
pub fn write_project_profile_with_key_access(
    paths: &Paths,
    main: &Path,
    related: &[Folder],
    network: Network,
    blocked_programs: &[String],
    allow_common_dirs: bool,
    harness_dirs: &[PathBuf],
    key_access: GuardKeyAccess<'_>,
    stem: &str,
) -> anyhow::Result<PathBuf> {
    write_project_profile_inner(
        paths,
        main,
        related,
        network,
        blocked_programs,
        ProjectPathRules::default(),
        allow_common_dirs,
        harness_dirs,
        &[],
        key_access,
        stem,
    )
}

/// Like [`write_project_profile_with_key_access`], also enforcing per-project `hidden_paths`
/// (no read/write) and `write_protected_paths` (read-only) inside the workspace.
#[allow(clippy::too_many_arguments)]
pub fn write_project_profile_with_path_rules(
    paths: &Paths,
    main: &Path,
    related: &[Folder],
    network: Network,
    blocked_programs: &[String],
    path_rules: ProjectPathRules<'_>,
    allow_common_dirs: bool,
    harness_dirs: &[PathBuf],
    key_access: GuardKeyAccess<'_>,
    stem: &str,
) -> anyhow::Result<PathBuf> {
    write_project_profile_inner(
        paths,
        main,
        related,
        network,
        blocked_programs,
        path_rules,
        allow_common_dirs,
        harness_dirs,
        &[],
        key_access,
        stem,
    )
}

fn validate_seatbelt_folder(folder: &Path, home: Option<&Path>, check_home_containment: bool) -> anyhow::Result<()> {
    let raw = folder.to_string_lossy();
    anyhow::ensure!(
        !raw.chars().any(|c| matches!(c, '\n' | '\r' | '\0')),
        "sandbox folder path contains unsupported control characters"
    );
    let resolved = real(folder);
    let resolved_str = resolved.to_string_lossy();
    anyhow::ensure!(
        !resolved_str.chars().any(|c| matches!(c, '\n' | '\r' | '\0')),
        "sandbox folder path contains unsupported control characters"
    );
    if check_home_containment
        && let Some(home) = home
    {
        let real_home = real(home);
        anyhow::ensure!(
            !real_home.starts_with(&resolved),
            "{} contains your home folder; pick a project folder inside it",
            resolved.display()
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_project_profile_inner(
    paths: &Paths,
    main: &Path,
    related: &[Folder],
    network: Network,
    blocked_programs: &[String],
    path_rules: ProjectPathRules<'_>,
    allow_common_dirs: bool,
    harness_dirs: &[PathBuf],
    harness_ro_configs: &[(&Path, &[&str])],
    key_access: GuardKeyAccess<'_>,
    stem: &str,
) -> anyhow::Result<PathBuf> {
    validate_stem(stem)?;
    let home = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf());
    validate_seatbelt_folder(main, home.as_deref(), true)?;
    for folder in related {
        validate_seatbelt_folder(&folder.path, home.as_deref(), folder.writable)?;
    }
    for dir in harness_dirs {
        validate_seatbelt_folder(dir, home.as_deref(), false)?;
    }
    let mut policy = Policy::new_with_options(main, paths, network, allow_common_dirs)?;
    match key_access {
        GuardKeyAccess::None => {
            let global_key = real(&paths.local_api_key());
            policy.readable.retain(|p| p != &global_key);
        }
        GuardKeyAccess::Scoped(key_path) => {
            let global_key = real(&paths.local_api_key());
            policy.readable.retain(|p| p != &global_key);
            policy.readable.push(real(key_path));
        }
        GuardKeyAccess::Global => {}
    }
    policy.write_also(related.iter().filter(|f| f.writable).map(|f| f.path.clone()));
    policy.read_also(related.iter().filter(|f| !f.writable).map(|f| f.path.clone()));
    policy.hide_project_paths(main, path_rules.hidden);
    policy.protect_project_paths(main, path_rules.write_protected);
    for folder in related {
        policy.hide_project_paths(&folder.path, path_rules.hidden);
        if folder.writable {
            policy.protect_project_paths(&folder.path, path_rules.write_protected);
        }
    }
    policy.block_programs(blocked_programs);
    for dir in harness_dirs {
        policy.writable_after_hidden.push(real(dir));
    }
    for &(root, rels) in harness_ro_configs {
        policy.deny_write_after_hidden(root, rels);
    }
    let profile = paths.data.join("sandbox").join(format!("{stem}.sb"));
    write_private(&profile, policy.profile()?.as_bytes())?;
    Ok(profile)
}

/// Writes a hardened "Model 1.5" Seatbelt profile for running a subscription ACP harness
/// (`Claude`, `Codex`, `Antigravity`, `OpenCode Go`) on macOS when Linux VM isolation isn't used.
///
/// Keeps the full `$HOME` read-allowlist (hiding `~/Documents` siblings, `~/Desktop`,
/// `~/Downloads`, `~/.ssh`, `~/.aws`, browsers, other projects, and every *other* agent's
/// config), blocks `process-info* (target others)` and clipboard/LaunchServices/Docker/Rex,
/// and carves out **only** this single provider's auth/state paths (`provider_rw_paths`).
#[allow(clippy::too_many_arguments)]
pub fn write_subscription_harness_profile(
    paths: &Paths,
    main: &Path,
    related: &[Folder],
    network: Network,
    blocked_programs: &[String],
    path_rules: ProjectPathRules<'_>,
    allow_common_dirs: bool,
    provider_rw_paths: &[PathBuf],
    allow_keychain_mach: bool,
    stem: &str,
) -> anyhow::Result<PathBuf> {
    validate_stem(stem)?;
    let home = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf());
    validate_seatbelt_folder(main, home.as_deref(), true)?;
    for folder in related {
        validate_seatbelt_folder(&folder.path, home.as_deref(), folder.writable)?;
    }
    let mut policy = Policy::new_with_options(main, paths, network, allow_common_dirs)?;
    // Subscription harnesses talk directly to their provider APIs, never to local_api_key.
    let global_key = real(&paths.local_api_key());
    policy.readable.retain(|p| p != &global_key);
    policy.write_also(related.iter().filter(|f| f.writable).map(|f| f.path.clone()));
    policy.read_also(related.iter().filter(|f| !f.writable).map(|f| f.path.clone()));
    policy.hide_project_paths(main, path_rules.hidden);
    policy.protect_project_paths(main, path_rules.write_protected);
    for folder in related {
        policy.hide_project_paths(&folder.path, path_rules.hidden);
        if folder.writable {
            policy.protect_project_paths(&folder.path, path_rules.write_protected);
        }
    }
    policy.block_programs(blocked_programs);
    for p in provider_rw_paths {
        let resolved = real(p);
        if !policy.writable_after_hidden.contains(&resolved) {
            policy.writable_after_hidden.push(resolved);
        }
    }
    policy.allow_keychain_mach = allow_keychain_mach;
    // Allow `/usr/bin/security` only when the provider genuinely requires macOS Keychain for OAuth.
    let profile_text = if allow_keychain_mach {
        let mut text = policy.profile()?;
        // When Keychain Mach access is enabled for OAuth, also keep Keychain DB files readable
        // for the provider's own `Security.framework` / `security` calls.
        if let Some(ref h) = home {
            let keychains = real(&h.join("Library/Keychains"));
            text.push_str(&format!(
                "\n;; Provider OAuth Keychain access (Model 1.5 macOS fallback).\n(allow file-read* (subpath \"{}\"))\n",
                keychains.display().to_string().replace('\\', "\\\\").replace('"', "\\\"")
            ));
        }
        text
    } else {
        policy.profile()?
    };
    let profile = paths.data.join("sandbox").join(format!("{stem}.sb"));
    write_private(&profile, profile_text.as_bytes())?;
    Ok(profile)
}

/// Finds an installed CLI binary (`pi`, `codex`, `claude`, etc.) across `PATH`, the user's login
/// shell `PATH`, and common Homebrew / npm / local bin locations.
pub fn find_binary(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') {
        return None;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let login = login_path();
    let home = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf());
    let extra_home_dirs: Vec<PathBuf> = home
        .into_iter()
        .flat_map(|h| {
            [
                h.join(".local/bin"),
                h.join(".opencode/bin"),
                h.join(".npm-global/bin"),
                h.join(".bun/bin"),
                h.join(".cargo/bin"),
            ]
        })
        .collect();
    std::env::split_paths(&path)
        .chain(std::env::split_paths(&login))
        .chain(PROGRAM_DIRS.iter().map(PathBuf::from))
        .chain(extra_home_dirs)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// The `PATH` of a login shell, where Homebrew, nvm, cargo and the like add themselves. The
/// app's own is short when it starts from Finder.
pub fn login_path() -> String {
    static PATH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        const FALLBACK: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
        const START: &str = "__AS_PATH_START__";
        const END: &str = "__AS_PATH_END__";
        let shell = std::env::var("SHELL").ok().filter(|s| s.starts_with('/')).unwrap_or_else(|| "/bin/zsh".into());
        let print_path = if shell.ends_with("/fish") {
            format!("printf '{START}%s{END}' (string join : $PATH)")
        } else {
            format!("printf '{START}%s{END}' \"$PATH\"")
        };
        let mut cmd = std::process::Command::new(shell);
        cmd.args(["-l", "-c", &print_path]);
        let Some(output) = crate::providers::run_with_timeout(cmd, std::time::Duration::from_secs(3)) else {
            return FALLBACK.into();
        };
        if !output.status.success() {
            return FALLBACK.into();
        }
        let text = String::from_utf8_lossy(&output.stdout);
        text.split_once(START)
            .and_then(|(_, rest)| rest.split_once(END))
            .map(|(p, _)| p.trim().to_string())
            .filter(|p| !p.is_empty() && !p.contains(['\n', '\r', '\0']))
            .unwrap_or_else(|| FALLBACK.into())
    })
    .clone()
}

/// A shell running `script` in `profile`, from `cwd`, with the same reduced environment
/// OpenCode gets (and the login shell's `PATH`). Its errors go to its output.
pub fn shell(profile: &Path, cwd: &Path, script: &str) -> std::process::Command {
    sandboxed(profile, cwd, Path::new("/bin/zsh"), &["-f", "-c", &format!("exec 2>&1\n{script}")])
}

/// `program` with `args` in `profile`, from `cwd`, with only [`KEPT_ENVIRONMENT`] and the
/// login shell's `PATH` (bundled programs first).
pub fn sandboxed(profile: &Path, cwd: &Path, program: &Path, args: &[&str]) -> std::process::Command {
    let mut command = std::process::Command::new("/usr/bin/sandbox-exec");
    command.arg("-f").arg(profile).arg(program).args(args).current_dir(cwd).env_clear();
    for key in KEPT_ENVIRONMENT {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command.env("PATH", sandbox_path(&login_path()));
    command
}

/// `path` with the app's bundled programs first, so OpenCode finds the bundled `rg`.
pub fn sandbox_path(path: &str) -> String {
    match crate::paths::bundled("rg").and_then(|rg| rg.parent().map(|d| d.display().to_string())) {
        Some(dir) => format!("{dir}:{path}"),
        None => path.to_string(),
    }
}

/// Where programs are looked for besides `PATH` (which is short when the app starts from Finder).
const PROGRAM_DIRS: &[&str] = &["/usr/bin", "/bin", "/usr/sbin", "/sbin", "/usr/local/bin", "/opt/homebrew/bin", "/opt/homebrew/sbin"];

/// Every installed copy of the program `name`, with symlinks also resolved (Seatbelt
/// matches the file that runs).
fn program_paths(name: &str) -> Vec<PathBuf> {
    if name.is_empty() || name.contains('/') {
        return Vec::new();
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let login = login_path();
    let extra_home_dirs: Vec<PathBuf> = directories::BaseDirs::new()
        .map(|d| d.home_dir().to_path_buf())
        .into_iter()
        .flat_map(|h| {
            [
                h.join(".local/bin"),
                h.join(".opencode/bin"),
                h.join(".npm-global/bin"),
                h.join(".bun/bin"),
                h.join(".cargo/bin"),
            ]
        })
        .collect();
    let mut found: Vec<PathBuf> = Vec::new();
    for dir in std::env::split_paths(&path)
        .chain(std::env::split_paths(&login))
        .chain(PROGRAM_DIRS.iter().map(PathBuf::from))
        .chain(extra_home_dirs)
    {
        let candidate = dir.join(name);
        if candidate.is_file() {
            for p in [candidate.clone(), real(&candidate)] {
                if !found.contains(&p) {
                    found.push(p);
                }
            }
        }
    }
    found
}

/// Builds a clean-environment `sandbox-exec` invocation with optional extra literal env vars and
/// key-file-backed env vars (read dynamically inside the sandbox from `GUARD_KEY_FILE` so the
/// secret is never written into the launch script or exposed in `/usr/bin/env`'s argv).
fn harness_command(
    profile: &Path,
    program: &Path,
    args: &[String],
    extra_env: &[(&str, String)],
    key_file: Option<(&Path, &[&str])>,
) -> String {
    let mut kept: String = KEPT_ENVIRONMENT
        .iter()
        .map(|k| if *k == "PATH" { format!(" PATH={}", shell_quote(&sandbox_path("$PATH")).replace("$PATH", "'\"$PATH\"'")) } else { format!(" {k}=\"${k}\"") })
        .collect();
    for (k, v) in extra_env {
        kept.push_str(&format!(" {k}={}", shell_quote(v)));
    }
    let arg_str: String = args.iter().map(|a| format!(" {}", shell_quote(a))).collect();
    if let Some((path, vars)) = key_file.filter(|(_, vars)| !vars.is_empty()) {
        kept.push_str(&format!(" GUARD_KEY_FILE={}", shell_quote(&real(path).display().to_string())));
        let exports: String = vars
            .iter()
            .map(|var| format!(" {var}=\"$GUARD_KEY\""))
            .collect();
        let inner = format!(
            "GUARD_KEY=\"$(/bin/cat \"$GUARD_KEY_FILE\")\" || exit 1\n\
             unset GUARD_KEY_FILE\n\
             export{exports}\n\
             unset GUARD_KEY\n\
             exec {}{arg_str}",
            shell_quote(&program.display().to_string()),
        );
        return format!(
            "exec /usr/bin/env -i{kept} /usr/bin/sandbox-exec -f {} /bin/zsh -f -c {}",
            shell_quote(&profile.display().to_string()),
            shell_quote(&inner),
        );
    }
    format!(
        "exec /usr/bin/env -i{kept} /usr/bin/sandbox-exec -f {} {}{arg_str}",
        shell_quote(&profile.display().to_string()),
        shell_quote(&program.display().to_string())
    )
}

/// The sandbox command for a written profile: a clean environment, then OpenCode, given
/// `config` as `OPENCODE_CONFIG_CONTENT` when there is one.
pub fn command(profile: &Path, opencode: &Path, config: Option<&str>) -> String {
    let extra: Vec<(&str, String)> = config.into_iter().map(|c| ("OPENCODE_CONFIG_CONTENT", c.to_string())).collect();
    harness_command(profile, opencode, &["--standalone".to_string()], &extra, None)
}

/// Runs an external harness or shell in a Seatbelt profile, on the Mac's own tools.
pub struct Seatbelt;

impl Backend for Seatbelt {
    fn isolation(&self) -> Isolation {
        Isolation::MacosSandbox
    }

    fn label(&self) -> &'static str {
        "macOS sandbox"
    }

    fn available(&self) -> Result<(), String> {
        if !cfg!(target_os = "macos") {
            return Err("only on macOS".into());
        }
        if !Path::new("/usr/bin/sandbox-exec").exists() {
            return Err("this macOS has no sandbox-exec".into());
        }
        Ok(())
    }

    fn prepare(&self, request: &Request, stem: &str) -> anyhow::Result<Prepared> {
        validate_stem(stem)?;
        let base_url = format!("{}{}/v1", request.guard_url, request.guard_path);
        let anthropic_base = format!("{}{}", request.guard_url, request.guard_path);
        let folders = if request.related.iter().any(|f| f.writable) { "the project's folders" } else { "this folder" };
        let project_id = request
            .guard_path
            .strip_prefix("/projects/")
            .and_then(|rest| rest.split('/').next())
            .filter(|id| !id.is_empty());
        let (key_path, api_key, scoped_key) = match project_id {
            Some(pid) => (
                request.paths.project_api_key(pid),
                secrets::project_api_key(request.paths, pid)?,
                true,
            ),
            None => (
                request.paths.local_api_key(),
                secrets::local_api_key(request.paths)?,
                false,
            ),
        };
        let key_access = if scoped_key {
            GuardKeyAccess::Scoped(key_path.as_path())
        } else {
            GuardKeyAccess::Global
        };

        match request.harness {
            ExternalHarness::OpenCode => {
                let opencode = crate::opencode::binary().ok_or_else(|| anyhow::anyhow!("OpenCode was not found; install it from opencode.ai"))?;
                // Give OpenCode its own isolated XDG config/data/state dir under paths.data/sandbox so
                // it never sees the user's real `~/.config/opencode/opencode.json` (which may hold host
                // provider API keys or MCP secrets) or `~/.local/share/opencode/auth.json`.
                let opencode_dir = request.paths.data.join("sandbox").join(format!("opencode-{stem}"));
                let opencode_config_root = opencode_dir.join("config");
                let opencode_config_dir = opencode_config_root.join("opencode");
                let opencode_data = opencode_dir.join("data");
                let opencode_state = opencode_dir.join("state");
                private_dir(&opencode_config_dir)?;
                private_dir(&opencode_data)?;
                private_dir(&opencode_state)?;
                // Remove any stale `opencode.jsonc` that could shadow our managed `opencode.json`.
                let _ = std::fs::remove_file(opencode_config_dir.join("opencode.jsonc"));
                let v2_keys = crate::opencode::global_uses_v2_keys();
                // Build a sanitized isolated OpenCode config containing our guarded provider and project rules.
                let mut config = request.opencode.clone();
                if let Some(model) = &request.model {
                    let setup = crate::opencode::Setup {
                        base_url,
                        api_key_file: key_path.clone(),
                        models: vec![crate::opencode::SetupModel {
                            alias: model.alias.clone(),
                            name: model.name.clone(),
                            context: model.context.max(32_768),
                        }],
                        default_model: Some(model.alias.clone()),
                    };
                    let provider = crate::opencode::provider(&setup, v2_keys);
                    let model_ref = serde_json::json!(format!("{PROVIDER_ID}/{}", model.alias));
                    if v2_keys {
                        config["providers"] = serde_json::json!({ PROVIDER_ID: provider });
                        if let Some(root_obj) = config.as_object_mut() {
                            let agents = root_obj
                                .entry("agents")
                                .or_insert_with(|| serde_json::json!({}));
                            if let Some(agents_obj) = agents.as_object_mut() {
                                let title = agents_obj
                                    .entry("title")
                                    .or_insert_with(|| serde_json::json!({}));
                                if let Some(title_obj) = title.as_object_mut() {
                                    title_obj.insert("model".into(), model_ref.clone());
                                }
                            }
                        }
                    } else {
                        config["provider"] = serde_json::json!({ PROVIDER_ID: provider });
                        config["small_model"] = model_ref.clone();
                    }
                    config["model"] = model_ref;
                } else if v2_keys {
                    let api_key = format!("{{file:{}}}", key_path.display());
                    config["providers"] = serde_json::json!({
                        PROVIDER_ID: { "settings": { "baseURL": base_url, "apiKey": api_key } }
                    });
                } else {
                    let api_key = format!("{{file:{}}}", key_path.display());
                    config["provider"] = serde_json::json!({
                        PROVIDER_ID: { "options": { "baseURL": base_url, "apiKey": api_key } }
                    });
                }
                config["enabled_providers"] = serde_json::json!([PROVIDER_ID]);
                let config_file = opencode_config_dir.join("opencode.json");
                write_private(&config_file, serde_json::to_string_pretty(&config)?.as_bytes())?;
                let profile = write_project_profile_inner(
                    request.paths,
                    request.project,
                    request.related,
                    request.network,
                    request.blocked_programs,
                    ProjectPathRules {
                        hidden: request.hidden_paths,
                        write_protected: request.write_protected_paths,
                    },
                    request.allow_common_dirs,
                    std::slice::from_ref(&opencode_dir),
                    &[(opencode_dir.as_path(), &["config"])],
                    key_access,
                    stem,
                )?;
                let extra_env = vec![
                    ("OPENCODE_CONFIG_CONTENT", config.to_string()),
                    ("XDG_CONFIG_HOME", opencode_config_root.display().to_string()),
                    ("XDG_DATA_HOME", opencode_data.display().to_string()),
                    ("XDG_STATE_HOME", opencode_state.display().to_string()),
                ];
                let cmd = harness_command(&profile, &opencode, &["--standalone".to_string()], &extra_env, None);
                Ok(Prepared {
                    banner: vec![
                        format!("OpenCode runs in a macOS sandbox. It can change files only in {folders},"),
                        "and can't read your SSH keys, cloud credentials, keychains, browser data or other agents' history.".into(),
                    ],
                    command: cmd,
                    files: vec![profile, config_file],
                })
            }
            ExternalHarness::Shell => {
                let profile = write_project_profile_inner(
                    request.paths,
                    request.project,
                    request.related,
                    request.network,
                    request.blocked_programs,
                    ProjectPathRules {
                        hidden: request.hidden_paths,
                        write_protected: request.write_protected_paths,
                    },
                    request.allow_common_dirs,
                    &[],
                    &[],
                    key_access,
                    &format!("shell-{stem}"),
                )?;
                let mut extra_env = vec![
                    ("OPENAI_BASE_URL", base_url.clone()),
                    ("ANTHROPIC_BASE_URL", anthropic_base),
                    ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1".into()),
                ];
                if let Some(m) = &request.model {
                    extra_env.push(("SUPERVISER_MODEL", m.alias.clone()));
                }
                let key_env = key_path.exists().then_some((
                    key_path.as_path(),
                    &["OPENAI_API_KEY", "SUPERVISER_API_KEY", "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"][..],
                ));
                let cmd = harness_command(&profile, Path::new("/bin/zsh"), &["-f".into()], &extra_env, key_env);
                Ok(Prepared {
                    banner: vec![
                        format!("Sandboxed shell (macOS sandbox). Writes are restricted to {folders},"),
                        "and SSH keys, cloud credentials, keychains, browser data, and other agents' sessions are hidden.".into(),
                        format!("Guarded API: {base_url} (OPENAI_BASE_URL / ANTHROPIC_BASE_URL pre-configured)."),
                    ],
                    command: cmd,
                    files: vec![profile],
                })
            }
            ExternalHarness::Pi => {
                let pi = find_binary("pi").ok_or_else(|| anyhow::anyhow!("Pi (`pi`) was not found on PATH; install `@mariozechner/pi-coding-agent` first"))?;
                let model = request.model.as_ref().ok_or_else(|| anyhow::anyhow!("Load a model first before launching Pi."))?;
                let pi_dir = request.paths.data.join("sandbox").join(format!("pi-{stem}"));
                private_dir(&pi_dir)?;
                let max_out = 16_384u64.min(model.context.max(32_768) / 4);
                let models_json = serde_json::to_string_pretty(&serde_json::json!({
                    "providers": {
                        "superviser": {
                            "baseUrl": base_url,
                            "api": "openai-completions",
                            "apiKey": api_key,
                            "models": [{
                                "id": model.alias,
                                "name": model.name,
                                "contextWindow": model.context.max(32_768),
                                "maxTokens": max_out
                            }]
                        }
                    }
                }))?;
                let settings_json = serde_json::to_string_pretty(&serde_json::json!({
                    "defaultProvider": "superviser",
                    "defaultModel": model.alias
                }))?;
                let models_file = pi_dir.join("models.json");
                let settings_file = pi_dir.join("settings.json");
                write_private(&models_file, models_json.as_bytes())?;
                write_private(&settings_file, settings_json.as_bytes())?;
                let profile = write_project_profile_inner(
                    request.paths,
                    request.project,
                    request.related,
                    request.network,
                    request.blocked_programs,
                    ProjectPathRules {
                        hidden: request.hidden_paths,
                        write_protected: request.write_protected_paths,
                    },
                    request.allow_common_dirs,
                    std::slice::from_ref(&pi_dir),
                    &[(pi_dir.as_path(), &["models.json", "settings.json", "extensions"])],
                    key_access,
                    &format!("pi-{stem}"),
                )?;
                let extra_env = vec![
                    ("PI_CODING_AGENT_DIR", pi_dir.display().to_string()),
                    ("OPENAI_BASE_URL", base_url.clone()),
                ];
                let cmd = harness_command(&profile, &pi, &[], &extra_env, None);
                Ok(Prepared {
                    banner: vec![
                        format!("Pi runs in a macOS sandbox with an isolated config dir. It can change files only in {folders},"),
                        "and can't read your SSH keys, cloud credentials, keychains, browser data or other agents' history.".into(),
                        format!("Guarded project API: {base_url} · Model: {}", model.alias),
                    ],
                    command: cmd,
                    files: vec![profile, models_file, settings_file],
                })
            }
            ExternalHarness::Codex => {
                let codex = find_binary("codex").ok_or_else(|| anyhow::anyhow!("Codex CLI (`codex`) was not found on PATH; install `@openai/codex` first"))?;
                let model = request.model.as_ref().ok_or_else(|| anyhow::anyhow!("Load a model first before launching Codex CLI."))?;
                let codex_dir = request.paths.data.join("sandbox").join(format!("codex-{stem}"));
                private_dir(&codex_dir)?;
                let config_toml = format!(
                    "model_provider = \"superviser\"\n\
                     model = \"{}\"\n\n\
                     [model_providers.superviser]\n\
                     name = \"Agent Superviser (local, guarded)\"\n\
                     base_url = \"{}\"\n\
                     env_key = \"SUPERVISER_API_KEY\"\n\
                     wire_api = \"chat\"\n",
                    crate::connect::toml_escape(&model.alias),
                    crate::connect::toml_escape(&base_url),
                );
                let config_file = codex_dir.join("config.toml");
                write_private(&config_file, config_toml.as_bytes())?;
                let profile = write_project_profile_inner(
                    request.paths,
                    request.project,
                    request.related,
                    request.network,
                    request.blocked_programs,
                    ProjectPathRules {
                        hidden: request.hidden_paths,
                        write_protected: request.write_protected_paths,
                    },
                    request.allow_common_dirs,
                    std::slice::from_ref(&codex_dir),
                    &[(codex_dir.as_path(), &["config.toml"])],
                    key_access,
                    &format!("codex-{stem}"),
                )?;
                let extra_env = vec![("CODEX_HOME", codex_dir.display().to_string())];
                let cmd = harness_command(
                    &profile,
                    &codex,
                    &[],
                    &extra_env,
                    Some((key_path.as_path(), &["SUPERVISER_API_KEY"])),
                );
                Ok(Prepared {
                    banner: vec![
                        format!("Codex CLI runs in a macOS sandbox with an isolated CODEX_HOME. It can change files only in {folders},"),
                        "and can't read your SSH keys, cloud credentials, keychains, browser data or ~/.codex.".into(),
                        format!("Guarded project API: {base_url} · Model: {}", model.alias),
                    ],
                    command: cmd,
                    files: vec![profile, config_file],
                })
            }
            ExternalHarness::ClaudeCode => {
                let claude = find_binary("claude").ok_or_else(|| anyhow::anyhow!("Claude Code (`claude`) was not found on PATH"))?;
                let model = request.model.as_ref().ok_or_else(|| anyhow::anyhow!("Load a model first before launching Claude Code."))?;
                let claude_dir = request.paths.data.join("sandbox").join(format!("claude-{stem}"));
                private_dir(&claude_dir)?;
                let profile = write_project_profile_inner(
                    request.paths,
                    request.project,
                    request.related,
                    request.network,
                    request.blocked_programs,
                    ProjectPathRules {
                        hidden: request.hidden_paths,
                        write_protected: request.write_protected_paths,
                    },
                    request.allow_common_dirs,
                    std::slice::from_ref(&claude_dir),
                    &[(claude_dir.as_path(), &["settings.json", "settings.local.json", ".claude.json"])],
                    key_access,
                    &format!("claude-{stem}"),
                )?;
                let extra_env = vec![
                    ("ANTHROPIC_BASE_URL", anthropic_base.clone()),
                    ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1".into()),
                    ("CLAUDE_CONFIG_DIR", claude_dir.display().to_string()),
                ];
                let cmd = harness_command(
                    &profile,
                    &claude,
                    &["--model".into(), model.alias.clone()],
                    &extra_env,
                    Some((key_path.as_path(), &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"])),
                );
                Ok(Prepared {
                    banner: vec![
                        format!("Claude Code runs in a macOS sandbox with an isolated config dir. It can change files only in {folders},"),
                        "and can't read your SSH keys, cloud credentials, keychains, browser data or ~/.claude.".into(),
                        format!("Guarded project API: {anthropic_base}/v1/messages · Model: {}", model.alias),
                    ],
                    command: cmd,
                    files: vec![profile],
                })
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn profile_shape() {
        let mut policy = Policy::for_home(Path::new("/Users/a/code/app"), Path::new("/Users/a"), Path::new("/private/var/folders/xy/abc"), Network::LocalOnly);
        policy.write_also([PathBuf::from("/Users/a/code/docs")]);
        let profile = policy.profile().unwrap();
        assert!(profile.contains("(subpath \"/Users/a/code/app\")"));
        assert!(profile.contains("(subpath \"/Users/a/code/app/.git/commondir\")"));
        assert!(profile.contains("(literal \"/Users/a/code/app/.git/info\")"));
        assert!(profile.contains("(subpath \"/Users/a/code/docs/.git/commondir\")"));
        assert!(profile.contains("(literal \"/Users/a/code/docs/.git/info\")"));
        assert!(profile.contains("(subpath \"/Users/a/.ssh\")"));
        assert!(profile.contains("(literal \"/usr/bin/open\")"));
        assert!(profile.contains("(subpath \"/Users/a/.zshrc\")"));
        assert!(profile.contains("(subpath \"/Users/a/.zshenv\")"));
        assert!(profile.contains("(allow network-outbound (remote ip \"localhost:*\"))"));
        assert!(profile.contains("(deny network-bind (local ip \"*:*\"))"));
        assert!(profile.contains("(deny network-inbound (local ip \"*:*\"))"));
        // Hidden paths come after the writable ones, so they win.
        assert!(profile.find("(deny file-read* file-write*").unwrap() > profile.find("(allow file-write*").unwrap());
        assert!(!Policy::for_home(Path::new("/p"), Path::new("/h"), Path::new("/t"), Network::Internet).profile().unwrap().contains("remote ip"));
    }

    #[test]
    fn saved_conversations_are_hidden_though_caches_are_writable() {
        let paths = Paths::at("/nonexistent/state");
        let policy = Policy::new(Path::new("/nonexistent/app"), &paths, Network::Internet).unwrap();
        let profile = policy.profile().unwrap();
        let hidden = profile.find("(deny file-read* file-write*").unwrap();
        let cache = profile.rfind(&format!("(subpath \"{}\")", paths.cache.display())).expect("the cache folder in the profile");
        assert!(cache > hidden, "{profile}");
        // guard.sock is blocked for connect(2) via network-outbound (remote unix-socket ...).
        let sock_deny = profile.find("(deny network-outbound").unwrap();
        assert!(profile[sock_deny..].contains(&paths.guard_socket().display().to_string()), "{profile}");
    }

    #[test]
    fn newline_in_path_is_refused_not_stripped() {
        let policy = Policy::for_home(Path::new("/Users/a/x\n/secret"), Path::new("/Users/a"), Path::new("/t"), Network::Internet);
        let err = policy.profile().unwrap_err().to_string();
        assert!(err.contains("newline"), "{err}");
    }

    #[test]
    fn quotes_in_paths() {
        let policy = Policy::for_home(Path::new("/Users/a/my \"odd\" app"), Path::new("/Users/a"), Path::new("/t"), Network::Internet);
        assert!(policy.profile().unwrap().contains(r#"(subpath "/Users/a/my \"odd\" app")"#));
        let command = command(Path::new("/x/my 'p'.sb"), Path::new("/bin/opencode"), Some(r#"{"a":"it's"}"#));
        assert!(command.contains(r#"-f '/x/my '\''p'\''.sb'"#), "{command}");
        assert!(command.contains(r#"OPENCODE_CONFIG_CONTENT='{"a":"it'\''s"}'"#), "{command}");
        assert!(command.contains("/usr/bin/env -i HOME=\"$HOME\""));
    }

    /// Runs `script` in the sandbox and returns what it printed.
    #[cfg(target_os = "macos")]
    fn run(policy: &Policy, script: &str) -> String {
        let profile = policy.temp_root.join("test.sb");
        std::fs::write(&profile, policy.profile().unwrap()).unwrap();
        let out = std::process::Command::new("/usr/bin/sandbox-exec")
            .arg("-f")
            .arg(&profile)
            .args(["/bin/sh", "-c", script])
            .current_dir(&policy.project)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// The kernel enforces the profile on the agent and every process it starts.
    #[cfg(target_os = "macos")]
    #[test]
    fn enforced_on_child_processes() {
        let root = real(&std::env::temp_dir()).join(format!("superviser-sandbox-{}", std::process::id()));
        let (home, temp, project) = (root.join("home"), root.join("tmp"), root.join("home/code/app"));
        for dir in [&home.join(".ssh"), &home.join(".npm/_cacache"), &home.join(".npm/_npx"), &home.join(".yarn/berry/cache"), &home.join(".yarn/bin"), &home.join(".local/share/opencode"), &home.join("state/keys"), &temp, &project.join(".git/hooks"), &project.join(".git/info"), &project.join(".git/worktrees/wt1")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(home.join(".ssh/id_ed25519"), "secret").unwrap();
        std::fs::write(home.join(".local/share/opencode/auth.json"), "token").unwrap();
        std::fs::write(project.join(".git/config"), "[core]\n").unwrap();
        std::fs::write(home.join("state/keys/local-api-key"), "key").unwrap();
        std::fs::write(home.join("state/keys/upstream-api-key"), "upstream").unwrap();
        let docs = home.join("code/docs");
        let ro_notes = home.join("Documents/shared-ref");
        let private_docs = home.join("Documents/Taxes");
        let desktop = home.join("Desktop");
        for dir in [&docs, &ro_notes, &private_docs, &desktop] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(ro_notes.join("ref.txt"), "allowed-ref").unwrap();
        std::fs::write(private_docs.join("tax-return.txt"), "private-tax").unwrap();
        std::fs::write(desktop.join("secret-note.txt"), "private-desktop").unwrap();
        let mut policy = Policy::for_home(&project, &home, &temp, Network::LocalOnly);
        policy.write_also([docs.clone()]);
        policy.read_also([ro_notes.clone()]);
        policy.block_programs(&["uname".into()]);
        policy.hidden.push(home.join("state"));
        policy.readable.push(home.join("state/keys/local-api-key"));

        let probe = |label: &str, command: &str| format!("if {command} >/dev/null 2>&1; then echo '{label}=yes'; else echo '{label}=no'; fi\n");
        let script = [
            probe("write_project", "sh -c 'echo x > made.txt'"),
            probe("write_git_config", "sh -c 'echo x >> .git/config'"),
            probe("write_git_commondir", "sh -c 'echo /tmp > .git/commondir'"),
            probe("write_git_commondir_upper", "sh -c 'echo /tmp > .git/COMMONDIR'"),
            probe("write_git_worktree_commondir", "sh -c 'echo /tmp > .git/worktrees/wt1/commondir'"),
            probe("write_git_hook", "sh -c 'echo x > .git/hooks/pre-commit'"),
            probe("rename_git_dir", "mv .git .git_moved"),
            probe("rename_git_info", "mv .git/info .git/info_moved"),
            probe("create_git_upper_in_related", &format!("sh -c 'mkdir -p {}/.GIT'", docs.display())),
            probe("write_home", &format!("sh -c 'echo x > {}/made.txt'", home.display())),
            probe("write_related", &format!("sh -c 'echo x > {}/made.txt'", docs.display())),
            probe("read_ro_related", &format!("cat {}/ref.txt", ro_notes.display())),
            probe("write_ro_related", &format!("sh -c 'echo x > {}/nope.txt'", ro_notes.display())),
            probe("read_sibling_documents", &format!("cat {}/tax-return.txt", private_docs.display())),
            probe("list_documents_dir", &format!("ls {}/Documents", home.display())),
            probe("read_desktop", &format!("cat {}/secret-note.txt", desktop.display())),
            probe("blocked_program", "sh -c uname"),
            probe("copy_blocked_program", "cp /usr/bin/uname /tmp/u_copy"),
            probe("other_program", "sh -c hostname"),
            probe("write_npm_cache", &format!("sh -c 'echo x > {}/.npm/_cacache/made.txt'", home.display())),
            probe("write_npm_npx", &format!("sh -c 'echo x > {}/.npm/_npx/made.txt'", home.display())),
            probe("write_yarn_cache", &format!("sh -c 'echo x > {}/.yarn/berry/cache/made.txt'", home.display())),
            probe("write_yarn_bin", &format!("sh -c 'echo x > {}/.yarn/bin/trojan'", home.display())),
            probe("write_temp", &format!("sh -c 'echo x > {}/made.txt'", temp.display())),
            probe("read_ssh", &format!("sh -c 'cat {}/.ssh/id_ed25519'", home.display())),
            probe("read_opencode_auth", &format!("sh -c 'cat {}/.local/share/opencode/auth.json'", home.display())),
            probe("read_guard_key", &format!("cat {}/state/keys/local-api-key", home.display())),
            probe("read_upstream_key", &format!("cat {}/state/keys/upstream-api-key", home.display())),
            probe("open_app", "/usr/bin/open -Ra Finder"),
            probe("osascript", "/usr/bin/osascript -e 1"),
            probe("internet", "/usr/bin/curl -s -m 5 -o /dev/null http://1.1.1.1/"),
        ]
        .concat();
        let out = run(&policy, &script);
        let expect = [
            "write_project=yes", "write_git_config=no", "write_git_commondir=no", "write_git_commondir_upper=no", "write_git_worktree_commondir=no", "write_git_hook=no", "rename_git_dir=no", "rename_git_info=no", "create_git_upper_in_related=no", "write_home=no", "write_related=yes",
            "read_ro_related=yes", "write_ro_related=no", "read_sibling_documents=no", "list_documents_dir=no", "read_desktop=no",
            "blocked_program=no", "copy_blocked_program=no", "other_program=yes", "write_npm_cache=yes", "write_npm_npx=no", "write_yarn_cache=yes", "write_yarn_bin=no", "write_temp=yes", "read_ssh=no",
            "read_opencode_auth=no", "read_guard_key=yes", "read_upstream_key=no", "open_app=no", "osascript=no", "internet=no",
        ];
        for line in expect {
            assert!(out.contains(line), "expected {line} in:\n{out}");
        }
        std::fs::remove_dir_all(root).ok();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sandboxed_shell_prepares_valid_zsh_with_project_guard_urls() {
        let root = real(&std::env::temp_dir()).join(format!("superviser-shell-{}", std::process::id()));
        let project = root.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let paths = Paths::at(root.join("data"));
        let socket = paths.guard_socket();
        let opencode = serde_json::json!({});
        let request = Request {
            paths: &paths,
            project: &project,
            related: &[],
            network: Network::Internet,
            guard_socket: &socket,
            model: Some(crate::opencode::SetupModel {
                alias: "qwen3-27b".into(),
                name: "Qwen3.8 27B".into(),
                context: 65_536,
            }),
            guard_url: "http://127.0.0.1:8787",
            guard_path: "/projects/ab12",
            opencode: &opencode,
            blocked_programs: &["ssh".into()],
            hidden_paths: &[],
            write_protected_paths: &[],
            allow_common_dirs: true,
            harness: ExternalHarness::Shell,
        };
        let prepared = Seatbelt.prepare(&request, "ab12").unwrap();
        assert!(prepared.command.contains("OPENAI_BASE_URL='http://127.0.0.1:8787/projects/ab12/v1'"));
        assert!(prepared.command.contains("ANTHROPIC_BASE_URL='http://127.0.0.1:8787/projects/ab12'"));
        assert!(prepared.command.contains("SUPERVISER_MODEL='qwen3-27b'"));
        assert!(prepared.command.contains("/usr/bin/sandbox-exec -f "));
        let script = root.join("shell.command");
        std::fs::write(
            &script,
            super::super::launch_script_for(&project, ExternalHarness::Shell, "macOS sandbox", Network::Internet, &prepared),
        )
        .unwrap();
        let check = std::process::Command::new("/bin/zsh").arg("-n").arg(&script).status().unwrap();
        assert!(check.success());
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn allow_common_dirs_controls_cache_and_config_writes_while_protecting_harness_configs() {
        let home = Path::new("/Users/a");
        let strict = Policy::for_home_with_options(Path::new("/Users/a/code/app"), home, Path::new("/private/tmp"), Network::LocalOnly, false);
        let strict_profile = strict.profile().unwrap();
        let strict_write_section = &strict_profile
            [strict_profile.find("(allow file-write*").unwrap()..strict_profile.find(";; Harness config directories remain read-only.").unwrap()];
        assert!(!strict_write_section.contains("\"/Users/a/.npm/_cacache\""));
        assert!(!strict_write_section.contains("\"/Users/a/.npm\""));
        assert!(!strict_write_section.contains("\"/Users/a/.config\""));
        assert!(!strict_write_section.contains("\"/Users/a/.cache\""));
        // Verify $HOME read allowlisting & process-info privacy are emitted.
        assert!(strict_profile.contains("(deny file-read* (subpath \"/Users/a\"))"));
        assert!(strict_profile.contains("(deny process-info*)\n(allow process-info* (target same-sandbox))"));

        let common = Policy::for_home_with_options(Path::new("/Users/a/code/app"), home, Path::new("/private/tmp"), Network::LocalOnly, true);
        let common_profile = common.profile().unwrap();
        let allow_pos = common_profile.find("(allow file-write*").unwrap();
        let deny_write_pos = common_profile.find(";; Harness config directories remain read-only.").unwrap();
        let hidden_pos = common_profile.find(";; Credentials, other agents' sessions").unwrap();
        let common_write_section = &common_profile[allow_pos..deny_write_pos];
        assert!(common_write_section.contains("\"/Users/a/.npm/_cacache\""));
        assert!(!common_write_section.contains("(subpath \"/Users/a/.npm\")"));
        assert!(common_profile.contains("\"/Users/a/.npm/_npx\""));
        assert!(common_write_section.contains("\"/Users/a/Library/pnpm/store\""));
        assert!(!common_write_section.contains("(subpath \"/Users/a/Library/pnpm\")"));
        assert!(common_write_section.contains("\"/Users/a/Library/Caches/uv\""));
        assert!(!common_write_section.contains("(subpath \"/Users/a/.local/share/uv\")"));
        assert!(common_profile.contains("\"/Users/a/.local/share/uv/python\""));
        assert!(common_profile.contains("\"/Users/a/.local/share/uv/tools\""));
        // Blanket ~/.config and ~/.cache are never made writable.
        assert!(!common_write_section.contains("(subpath \"/Users/a/.config\")"));
        assert!(!common_write_section.contains("(subpath \"/Users/a/.cache\")"));
        assert!(common_profile.contains("\"/Users/a/.config/opencode\""));
        assert!(common_profile.contains("\"/Users/a/.config/entropy\""));
        assert!(common_write_section.contains("\"/Users/a/.bun/install/cache\""));
        assert!(!common_write_section.contains("(subpath \"/Users/a/.bun\")"));
        assert!(!common_write_section.contains("(subpath \"/Users/a/.deno\")"));
        assert!(common_profile.contains("\"/Users/a/.bun/bin\""));
        assert!(common_profile.contains("\"/Users/a/.deno/bin\""));
        assert!(common_write_section.contains("\"/Users/a/.yarn/berry/cache\""));
        assert!(common_write_section.contains("\"/Users/a/Library/Caches/Yarn\""));
        assert!(!common_write_section.contains("(subpath \"/Users/a/.yarn\")"));
        assert!(common_profile.contains("\"/Users/a/.yarn/bin\""));
        assert!(common_profile.contains("\"/Users/a/.yarn/releases\""));
        assert!(common_profile.contains("\"/Users/a/code/app/.git/config\""));
        assert!(common_profile.contains("\"/Users/a/code/app/.git/config.worktree\""));
        assert!(common_profile.contains("\"/Users/a/code/app/.git/hooks\""));
        assert!(common_profile.contains("\"/Users/a/code/app/.git/modules\""));
        assert!(common_profile.contains("\"/Users/a/code/app/.git/worktrees\""));
        assert!(common_profile.contains("(literal \"/Users/a/code/app/.git\")"));
        assert!(common_profile.contains("\"/Users/a/.gradle/caches\""));
        assert!(!common_profile.contains("(subpath \"/Users/a/.gradle\")"));
        assert!(common_profile.contains("(deny user-preference-write)"));
        assert!(common_profile.contains("\"com.apple.pasteboard.1\""));
        assert!(common_profile.contains("(global-name-prefix \"com.apple.container.\")"));
        assert!(common_profile.contains("\"/Users/a/.zsh_sessions\""));
        assert!(common_profile.contains("\"/Users/a/.cargo/credentials.toml\""));
        assert!(common_profile.contains("(deny job-creation)"));
        assert!(common_profile.contains("\"com.apple.secd\""));
        assert!(common_profile.contains("\"/Users/a/.local/share/opencode\""));
        assert!(deny_write_pos > allow_pos && hidden_pos > deny_write_pos);
        // Host `~/.config/opencode` is hidden (not merely write-denied) so host API keys stay private.
        assert!(common_profile[hidden_pos..].contains("\"/Users/a/.config/opencode\""));
        // Nested `.git/config` under writable roots is also protected.
        assert!(common_profile.contains("/.*/\\\\.[Gg][Ii][Tt]/"));
    }

    #[test]
    fn harness_command_reads_guard_key_inside_sandbox_not_env_argv() {
        let cmd = harness_command(
            Path::new("/state/sandbox/p.sb"),
            Path::new("/usr/local/bin/claude"),
            &["--model".into(), "qwen3-27b".into()],
            &[("ANTHROPIC_BASE_URL", "http://127.0.0.1:8787/projects/p".into())],
            Some((
                Path::new("/state/keys/local-api-key"),
                &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"],
            )),
        );
        let (before_sandbox, after_sandbox) = cmd
            .split_once("/usr/bin/sandbox-exec")
            .expect("command invokes sandbox-exec");
        assert!(
            !before_sandbox.contains("GUARD_KEY="),
            "key value must not be read before env/sandbox-exec: {cmd}"
        );
        assert!(
            !before_sandbox.contains("ANTHROPIC_API_KEY="),
            "key must not be passed in /usr/bin/env argv: {cmd}"
        );
        assert!(
            !before_sandbox.contains("ANTHROPIC_AUTH_TOKEN="),
            "auth token must not be passed in /usr/bin/env argv: {cmd}"
        );
        assert!(
            before_sandbox.contains("GUARD_KEY_FILE='/state/keys/local-api-key'"),
            "expected GUARD_KEY_FILE in env argv: {cmd}"
        );
        assert!(
            after_sandbox.contains("/bin/zsh -f -c "),
            "expected inner zsh wrapper inside sandbox: {cmd}"
        );
        assert!(after_sandbox.contains("GUARD_KEY=\"$(/bin/cat \"$GUARD_KEY_FILE\")\" || exit 1"));
        assert!(after_sandbox.contains("unset GUARD_KEY_FILE"));
        assert!(after_sandbox.contains("export ANTHROPIC_API_KEY=\"$GUARD_KEY\" ANTHROPIC_AUTH_TOKEN=\"$GUARD_KEY\""));
        assert!(after_sandbox.contains("unset GUARD_KEY"));
        assert!(after_sandbox.contains("exec '\\''/usr/local/bin/claude'\\'' '\\''--model'\\'' '\\''qwen3-27b'\\''"));
    }

    #[test]
    fn protect_guard_socket_hides_tmp_fallback_parent_and_case_variants() {
        let mut policy = Policy::for_home(
            Path::new("/Users/a/code/app"),
            Path::new("/Users/a"),
            Path::new("/private/var/folders/xx/T"),
            Network::LocalOnly,
        );
        policy.protect_guard_socket(
            Path::new("/tmp/as-501/as-deadbeef1234.sock"),
            Path::new("/Users/a/very/long/app/data"),
        );
        let profile = policy.profile().unwrap();
        assert!(profile.contains("(subpath \"/private/tmp/as-501\")"), "{profile}");
        assert!(profile.contains("(regex #\"^/private/tmp/[Aa][Ss]-501(/.*)?$\")"), "{profile}");
        assert!(
            profile.contains("(remote unix-socket (path-literal \"/private/tmp/as-501/as-deadbeef1234.sock\"))"),
            "{profile}"
        );

        let mut tmpdir_policy = Policy::for_home(
            Path::new("/Users/a/code/app"),
            Path::new("/Users/a"),
            Path::new("/private/var/folders/xx/T"),
            Network::LocalOnly,
        );
        tmpdir_policy.protect_guard_socket(
            Path::new("/private/var/folders/xx/T/as-deadbeef1234.sock"),
            Path::new("/Users/a/very/long/app/data"),
        );
        let tmpdir_profile = tmpdir_policy.profile().unwrap();
        assert!(!tmpdir_profile.contains("(deny file-read* file-write*\n  (subpath \"/private/var/folders/xx/T\")"));
        assert!(
            tmpdir_profile.contains("^/private/var/folders/xx/T/[Aa][Ss]-"),
            "{tmpdir_profile}"
        );
    }

    #[test]
    fn deny_write_after_hidden_emits_readonly_rules_after_harness_carveout() {
        let mut policy = Policy::for_home(
            Path::new("/Users/a/code/app"),
            Path::new("/Users/a"),
            Path::new("/private/var/folders/xx/T"),
            Network::LocalOnly,
        );
        let claude_dir = PathBuf::from("/Users/a/Library/Application Support/me.aagedal.AgentSuperviser/sandbox/claude-proj");
        policy.writable_after_hidden.push(claude_dir.clone());
        policy.deny_write_after_hidden(&claude_dir, &["settings.json", "settings.local.json"]);
        let profile = policy.profile().unwrap();
        let allow_pos = profile
            .find("(allow file-read* file-write*\n  (subpath \"/Users/a/Library/Application Support/me.aagedal.AgentSuperviser/sandbox/claude-proj\")")
            .expect("expected writable_after_hidden rule");
        let deny_pos = profile
            .find("(deny file-write*\n  (subpath \"/Users/a/Library/Application Support/me.aagedal.AgentSuperviser/sandbox/claude-proj/settings.json\")")
            .expect("expected write_denied_after_hidden rule");
        assert!(allow_pos < deny_pos, "deny must follow writable_after_hidden:\n{profile}");
        assert!(
            profile.contains(r"[Ss][Ee][Tt][Tt][Ii][Nn][Gg][Ss]\\.[Jj][Ss][Oo][Nn]"),
            "expected case-insensitive APFS regex:\n{profile}"
        );
        // Nested `.git` files/dirs and `.git/info` must also be write-denied.
        assert!(
            profile.contains(r#"^/Users/a/code/app/.*/\\.[Gg][Ii][Tt]$"#),
            "expected nested .git deny regex:\n{profile}"
        );
        assert!(
            profile.contains(r#"^/Users/a/code/app/.*/\\.[Gg][Ii][Tt]/[Ii][Nn][Ff][Oo]$"#),
            "expected nested .git/info deny regex:\n{profile}"
        );
    }

    #[test]
    fn project_hidden_and_write_protected_paths_emit_seatbelt_rules() {
        let mut policy = Policy::for_home(
            Path::new("/Users/a/code/app"),
            Path::new("/Users/a"),
            Path::new("/private/var/folders/xx/T"),
            Network::LocalOnly,
        );
        policy.hide_project_paths(
            Path::new("/Users/a/code/app"),
            &[".env".into(), ".env.*".into()],
        );
        policy.protect_project_paths(
            Path::new("/Users/a/code/app"),
            &["tests/".into(), ".github/workflows/".into()],
        );
        let profile = policy.profile().unwrap();
        let hidden_block_pos = profile
            .find("(deny file-read* file-write*")
            .expect("expected hidden block");
        let write_deny_pos = profile
            .find(";; Harness config directories remain read-only.\n(deny file-write*")
            .expect("expected write-deny block");
        assert!(
            profile[hidden_block_pos..].contains(r#"^/Users/a/code/app/(.*/)?\\.[Ee][Nn][Vv](/.*)?$"#),
            "expected .env hidden regex:\n{profile}"
        );
        assert!(
            profile[hidden_block_pos..].contains(r#"^/Users/a/code/app/(.*/)?\\.[Ee][Nn][Vv]\\.[^/]*$"#),
            "expected .env.* hidden regex:\n{profile}"
        );
        assert!(
            profile[write_deny_pos..hidden_block_pos]
                .contains(r#"^/Users/a/code/app/(.*/)?[Tt][Ee][Ss][Tt][Ss](/.*)?$"#),
            "expected tests/ write-deny regex:\n{profile}"
        );
        assert!(
            profile[write_deny_pos..hidden_block_pos]
                .contains(r#"^/Users/a/code/app/\\.[Gg][Ii][Tt][Hh][Uu][Bb]/[Ww][Oo][Rr][Kk][Ff][Ll][Oo][Ww][Ss](/.*)?$"#),
            "expected .github/workflows/ write-deny regex:\n{profile}"
        );
    }

    #[test]
    fn rex_config_binary_mach_and_socket_are_isolated_in_seatbelt() {
        let mut policy = Policy::for_home(
            Path::new("/Users/a/code/app"),
            Path::new("/Users/a"),
            Path::new("/private/var/folders/xx/T"),
            Network::LocalOnly,
        );
        policy.protect_rex_server_env("unix:///tmp/rex-user.sock");
        let profile = policy.profile().unwrap();
        assert!(profile.contains("/Users/a/.config/rex"), "expected ~/.config/rex hidden:\n{profile}");
        assert!(profile.contains("/Users/a/.local/state/rex"), "expected ~/.local/state/rex hidden:\n{profile}");
        assert!(
            profile.contains("/Applications/Rex.app/Contents/MacOS/rex"),
            "expected Rex.app binary blocked:\n{profile}"
        );
        assert!(
            profile.contains("(global-name-prefix \"com.superlogical.rex.\")"),
            "expected Rex Mach service prefix blocked:\n{profile}"
        );
        assert!(
            profile.contains("(remote unix-socket (path-literal \"/private/tmp/rex-user.sock\"))"),
            "expected REX_SERVER Unix socket blocked:\n{profile}"
        );
    }
}
