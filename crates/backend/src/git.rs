//! Host-side Git and GitHub PR actions for the active project.
//!
//! These run outside the agent's Seatbelt/Linux VM sandbox on explicit user clicks so the
//! agent stays isolated from SSH keys, git credentials, keychains, and `gh` tokens while the
//! user can commit, push, and create or open pull requests directly from the chat window.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use superviser_core::sandbox::seatbelt;
use superviser_core::secrets;
use tokio::process::Command;

use crate::state::App;

const GIT_TIMEOUT: Duration = Duration::from_secs(60);
const GH_TIMEOUT: Duration = Duration::from_secs(30);
const PR_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DIFF_CHARS: usize = 6_000;

/// One changed path reported by `git status --porcelain=v2`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitFileChange {
    pub path: String,
    /// Short status code (`M`, `A`, `D`, `R`, `?`, `U`).
    pub status: String,
    pub staged: bool,
}

/// Summary of an open/existing GitHub pull request for the current branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestInfo {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: String,
}

/// Snapshot of a project's Git working tree and remote state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatus {
    pub is_repo: bool,
    pub branch: Option<String>,
    pub detached: bool,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub staged: usize,
    pub unstaged: usize,
    pub untracked: usize,
    pub dirty_files: Vec<GitFileChange>,
    pub has_remote: bool,
    pub gh_available: bool,
    pub open_pr: Option<PullRequestInfo>,
}

impl GitStatus {
    pub fn dirty_count(&self) -> usize {
        self.dirty_files.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitResult {
    pub hash: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushResult {
    pub branch: String,
    pub remote: String,
    pub set_upstream: bool,
    pub output: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrDraft {
    pub title: String,
    pub body: String,
}

/// One changed file in a structured unified diff (for the Diff Review Drawer).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffFile {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    pub patch: String,
}

/// Parsed multi-file diff summary and patches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffReport {
    pub files: Vec<DiffFile>,
    pub total_added: usize,
    pub total_removed: usize,
}

/// Parses standard `git diff` output into per-file patches with `+N / -M` line counts.
pub fn parse_unified_diff(raw: &str) -> DiffReport {
    let mut files: Vec<DiffFile> = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut cur_lines: Vec<&str> = Vec::new();
    let mut cur_added = 0usize;
    let mut cur_removed = 0usize;

    let flush = |files: &mut Vec<DiffFile>,
                 path: &mut Option<String>,
                 lines: &mut Vec<&str>,
                 added: &mut usize,
                 removed: &mut usize| {
        if let Some(p) = path.take() {
            files.push(DiffFile {
                path: p,
                added: *added,
                removed: *removed,
                patch: lines.join("\n"),
            });
            lines.clear();
            *added = 0;
            *removed = 0;
        }
    };

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush(&mut files, &mut cur_path, &mut cur_lines, &mut cur_added, &mut cur_removed);
            // Format: `diff --git a/path b/path`
            let path = rest
                .split(" b/")
                .nth(1)
                .map(|s| s.trim().trim_matches('"').to_string())
                .unwrap_or_else(|| rest.trim().to_string());
            cur_path = Some(path);
            cur_lines.push(line);
            continue;
        }
        if cur_path.is_none() {
            continue;
        }
        if line.starts_with('+') && !line.starts_with("+++") {
            cur_added += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            cur_removed += 1;
        }
        cur_lines.push(line);
    }
    flush(&mut files, &mut cur_path, &mut cur_lines, &mut cur_added, &mut cur_removed);

    let total_added = files.iter().map(|f| f.added).sum();
    let total_removed = files.iter().map(|f| f.removed).sum();
    DiffReport { files, total_added, total_removed }
}

/// Computes the full working-tree diff (`git diff HEAD` plus newly created untracked text files).
pub async fn working_tree_diff(root: &Path) -> anyhow::Result<DiffReport> {
    let diff_out = run_output("git", &["diff", "--no-ext-diff", "--no-textconv", "--no-color", "HEAD"], root, GIT_TIMEOUT).await;
    let mut raw = match diff_out {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => {
            // Fallback for repos without an initial commit yet.
            run_output("git", &["diff", "--no-ext-diff", "--no-textconv", "--no-color"], root, GIT_TIMEOUT)
                .await
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default()
        }
    };

    // Include untracked non-ignored files as synthetic added-file diffs (capped per file,
    // refusing symlinks and checking size before reading so huge files/symlinks cannot OOM or leak).
    if let Ok(out) =
        run_output("git", &["ls-files", "-z", "--others", "--exclude-standard"], root, GIT_TIMEOUT).await
        && out.status.success()
    {
        let untracked = String::from_utf8_lossy(&out.stdout);
        for rel in untracked.split('\0').filter(|l| !l.is_empty()).take(40) {
            let full = root.join(rel);
            let Ok(meta) = std::fs::symlink_metadata(&full) else { continue };
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                continue;
            }
            if meta.len() > 256_000 {
                if !raw.is_empty() && !raw.ends_with('\n') {
                    raw.push('\n');
                }
                raw.push_str(&format!(
                    "diff --git a/{rel} b/{rel}\nnew file\nBinary or large file ({} bytes)\n",
                    meta.len()
                ));
                continue;
            }
            let Ok(file) = std::fs::File::open(&full) else { continue };
            let mut bytes = Vec::with_capacity(meta.len().min(256_001) as usize);
            if std::io::Read::read_to_end(&mut std::io::Read::take(file, 256_001), &mut bytes).is_err() {
                continue;
            }
            if bytes.len() > 256_000 || bytes.contains(&0) {
                if !raw.is_empty() && !raw.ends_with('\n') {
                    raw.push('\n');
                }
                raw.push_str(&format!(
                    "diff --git a/{rel} b/{rel}\nnew file\nBinary or large file ({} bytes)\n",
                    bytes.len()
                ));
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            if !raw.is_empty() && !raw.ends_with('\n') {
                raw.push('\n');
            }
            let line_count = text.lines().count();
            raw.push_str(&format!(
                "diff --git a/{rel} b/{rel}\nnew file\n--- /dev/null\n+++ b/{rel}\n@@ -0,0 +1,{line_count} @@\n"
            ));
            for line in text.lines().take(400) {
                raw.push('+');
                raw.push_str(line);
                raw.push('\n');
            }
        }
    }

    Ok(parse_unified_diff(&raw))
}

/// Resolves `program` preferring Homebrew (`/opt/homebrew/bin`, `/usr/local/bin`) and the
/// current `PATH` before `/usr/bin` (whose `git` is Apple's `xcrun` shim), while still
/// falling back to the user's login-shell `PATH` for Finder-launched apps.
fn resolve_program(program: &str) -> Option<std::path::PathBuf> {
    let parent = std::env::var_os("PATH").unwrap_or_default();
    let login = seatbelt::login_path();
    let preferred = ["/opt/homebrew/bin", "/usr/local/bin"];
    let system = ["/usr/bin", "/bin"];
    // When launched from Finder, parent PATH is minimal (`/usr/bin:/bin:...`), so check
    // Homebrew locations before falling back to system shims.
    let parent_dirs: Vec<std::path::PathBuf> = std::env::split_paths(&parent).collect();
    let non_system_parent = parent_dirs
        .iter()
        .filter(|d| !matches!(d.to_str(), Some("/usr/bin" | "/bin" | "/usr/sbin" | "/sbin")))
        .cloned();
    non_system_parent
        .chain(preferred.into_iter().map(std::path::PathBuf::from))
        .chain(std::env::split_paths(&login))
        .chain(system.into_iter().map(std::path::PathBuf::from))
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
}

fn host_path() -> String {
    let login = seatbelt::login_path();
    let mut parts: Vec<String> = Vec::new();
    for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
        if Path::new(dir).is_dir() {
            parts.push(dir.to_string());
        }
    }
    if let Ok(parent) = std::env::var("PATH") {
        for seg in parent.split(':').filter(|s| !s.is_empty()) {
            if !parts.iter().any(|p| p == seg) {
                parts.push(seg.to_string());
            }
        }
    }
    for seg in login.split(':').filter(|s| !s.is_empty()) {
        if !parts.iter().any(|p| p == seg) {
            parts.push(seg.to_string());
        }
    }
    parts.join(":")
}

/// Resolves the repository's `.git/config` path (following a `gitdir:` file for worktrees).
fn repo_git_config_path(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(dot_git.join("config"));
    }
    if meta.is_file() {
        let content = std::fs::read_to_string(&dot_git).ok()?;
        let line = content.lines().next()?.trim();
        let raw = line.strip_prefix("gitdir:")?.trim();
        let p = PathBuf::from(raw);
        let dir = if p.is_absolute() { p } else { root.join(p) };
        return Some(dir.join("config"));
    }
    None
}

/// Scans repo-local `.git/config` for `[filter "<name>"]` sections so we can neutralize their
/// `clean`, `smudge`, and `process` commands via `GIT_CONFIG_*` overrides.
fn repo_filter_names(root: &Path) -> Vec<String> {
    let Some(cfg_path) = repo_git_config_path(root) else {
        return Vec::new();
    };
    let Ok(bytes) = std::fs::read(&cfg_path) else {
        return Vec::new();
    };
    let slice = if bytes.len() > 256 * 1024 { &bytes[..256 * 1024] } else { &bytes };
    let text = String::from_utf8_lossy(slice);
    let mut names = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('[')
            && let Some(header) = rest.strip_suffix(']')
        {
            let header = header.trim();
            if header.len() > 6 && header[..6].eq_ignore_ascii_case("filter") {
                let after = header[6..].trim();
                if let Some(quoted) = after.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
                    && !quoted.is_empty()
                    && !names.iter().any(|n| n == quoted)
                {
                    names.push(quoted.to_string());
                }
            }
        }
    }
    names
}

/// Inspects repo-local `.git/config` for dangerous host command-execution directives that an
/// untrusted repo or compromised agent could plant (`[include]`, `[includeIf]`, `gpg.program`,
/// `core.sshCommand`, `credential.helper`, `core.askPass`, `ext::` remote URLs).
pub(crate) fn check_repo_git_config_safe(root: &Path) -> anyhow::Result<()> {
    let Some(cfg_path) = repo_git_config_path(root) else {
        return Ok(());
    };
    let Ok(bytes) = std::fs::read(&cfg_path) else {
        return Ok(());
    };
    let slice = if bytes.len() > 256 * 1024 { &bytes[..256 * 1024] } else { &bytes };
    let text = String::from_utf8_lossy(slice);
    let mut section = String::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[')
            && let Some(header) = rest.split(']').next()
        {
            section = header.trim().to_ascii_lowercase();
            if section == "include"
                || section.starts_with("include ")
                || section.starts_with("includeif")
            {
                bail!(
                    "Refusing to run host git: repo-local .git/config contains an untrusted `[{header}]` directive."
                );
            }
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_ascii_lowercase();
            let full = format!("{section}.{key}");
            if matches!(
                key.as_str(),
                "sshcommand" | "askpass" | "gitproxy" | "fsmonitor" | "hookspath" | "pager"
            ) || full == "gpg.program"
                || (section.starts_with("credential") && key == "helper")
                || (section.starts_with("protocol") && key == "allow" && section.contains("ext"))
                || val.contains("ext::")
            {
                bail!(
                    "Refusing to run host git: repo-local .git/config sets potentially unsafe `{full}`."
                );
            }
        }
    }
    Ok(())
}

/// Builds `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_*` / `GIT_CONFIG_VALUE_*` environment overrides
/// neutralizing repo-local command-execution hooks, filters, attributes, and proxies. Using
/// `GIT_CONFIG_*` env vars ensures child `git` processes spawned by `gh` also inherit them.
pub(crate) fn hardened_git_config_env(root: &Path, isolate_global: bool) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = vec![
        ("core.fsmonitor".into(), "false".into()),
        ("core.hooksPath".into(), "/dev/null".into()),
        ("core.pager".into(), "cat".into()),
        ("core.attributesFile".into(), "/dev/null".into()),
        ("core.gitProxy".into(), String::new()),
        ("protocol.ext.allow".into(), "never".into()),
        ("diff.external".into(), String::new()),
    ];
    if isolate_global {
        pairs.extend([
            ("core.autocrlf".into(), "false".into()),
            ("commit.gpgsign".into(), "false".into()),
            ("gpg.program".into(), "false".into()),
            ("core.sshCommand".into(), "false".into()),
            ("credential.helper".into(), String::new()),
            ("core.askPass".into(), String::new()),
        ]);
    }
    for name in repo_filter_names(root) {
        pairs.push((format!("filter.{name}.clean"), String::new()));
        pairs.push((format!("filter.{name}.smudge"), String::new()));
        pairs.push((format!("filter.{name}.process"), String::new()));
        pairs.push((format!("filter.{name}.required"), "false".into()));
    }
    let mut env = Vec::with_capacity(pairs.len() * 2 + 3);
    if isolate_global {
        env.push(("GIT_CONFIG_NOSYSTEM".into(), "1".into()));
        env.push(("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()));
    }
    env.push(("GIT_CONFIG_COUNT".into(), pairs.len().to_string()));
    for (idx, (k, v)) in pairs.into_iter().enumerate() {
        env.push((format!("GIT_CONFIG_KEY_{idx}"), k));
        env.push((format!("GIT_CONFIG_VALUE_{idx}"), v));
    }
    env
}

/// Applies hardened `GIT_CONFIG_*` overrides to a synchronous `std::process::Command`.
pub(crate) fn apply_hardened_git_env_sync(cmd: &mut std::process::Command, root: &Path, isolate_global: bool) {
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_EXTERNAL_DIFF")
        .env_remove("GIT_SSH")
        .env_remove("GIT_SSH_COMMAND")
        .env_remove("GIT_ASKPASS");
    for (k, v) in hardened_git_config_env(root, isolate_global) {
        cmd.env(k, v);
    }
}

/// Builds a host command with the resolved executable path, an enriched `PATH`,
/// non-interactive git prompts disabled, and repo-local command-execution hooks/filters neutralized
/// (propagated via `GIT_CONFIG_*` so child `git` processes spawned by `gh` inherit them too).
fn host_command(program: &str, cwd: &Path) -> Command {
    let bin = resolve_program(program).unwrap_or_else(|| std::path::PathBuf::from(program));
    let mut cmd = Command::new(bin);
    cmd.current_dir(cwd)
        .env("PATH", host_path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_EXTERNAL_DIFF");
    if matches!(program, "git" | "gh") {
        for (k, v) in hardened_git_config_env(cwd, false) {
            cmd.env(k, v);
        }
    }
    cmd
}

async fn run_output(
    program: &str,
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
) -> anyhow::Result<std::process::Output> {
    if matches!(program, "git" | "gh") {
        check_repo_git_config_safe(cwd)?;
    }
    let child = host_command(program, cwd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting `{program}`"))?;
    tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .with_context(|| format!("`{program} {}` timed out", args.join(" ")))?
        .with_context(|| format!("waiting for `{program}`"))
}

/// Validates and applies `patch_path` to `root` with full host git hardening (filters, hooks,
/// fsmonitor, attributes, and unsafe `.git/config` directives neutralized), optionally falling
/// back to `git apply --3way` when combining parallel worktree patches that touch nearby lines.
pub(crate) async fn apply_patch_file_hardened_with_options(
    root: &Path,
    patch_path: &Path,
    allow_three_way: bool,
) -> anyhow::Result<String> {
    check_repo_git_config_safe(root)?;
    let patch_str = patch_path
        .to_str()
        .context("worktree patch path is not valid UTF-8")?;
    let hardened_env = hardened_git_config_env(root, true);

    let run_hardened_git = |args: &[&str]| {
        let mut cmd = host_command("git", root);
        for (k, v) in &hardened_env {
            cmd.env(k, v);
        }
        cmd.args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        cmd
    };

    let check = run_hardened_git(&["apply", "--check", "--", patch_str])
        .output()
        .await
        .context("running git apply --check")?;

    let stat = run_hardened_git(&["apply", "--stat", "--", patch_str])
        .output()
        .await
        .context("running git apply --stat")?;
    let summary = String::from_utf8_lossy(&stat.stdout).trim().to_string();

    if check.status.success() {
        let apply = run_hardened_git(&["apply", "--", patch_str])
            .output()
            .await
            .context("running git apply")?;
        if !apply.status.success() {
            let err = String::from_utf8_lossy(&apply.stderr).trim().to_string();
            bail!("git apply failed: {err}");
        }
        return Ok(if summary.is_empty() {
            "Applied worktree patch.".into()
        } else {
            summary
        });
    }

    if allow_three_way {
        let three_way = run_hardened_git(&["apply", "--3way", "--", patch_str])
            .output()
            .await
            .context("running git apply --3way")?;
        if three_way.status.success() {
            return Ok(if summary.is_empty() {
                "Applied worktree patch via 3-way merge.".into()
            } else {
                format!("Applied via 3-way merge:\n{summary}")
            });
        }
        let err = String::from_utf8_lossy(&three_way.stderr).trim().to_string();
        let out = String::from_utf8_lossy(&three_way.stdout).trim().to_string();
        let detail = if !err.is_empty() { err } else { out };
        bail!(
            "3-way patch apply failed{}: {}",
            if detail.contains("with conflicts") {
                " (conflict markers were written to affected files)"
            } else {
                ""
            },
            if detail.is_empty() { "unknown error" } else { &detail }
        );
    }

    let err = String::from_utf8_lossy(&check.stderr).trim().to_string();
    bail!("Patch does not apply cleanly: {err}");
}

fn find_program(name: &str) -> bool {
    resolve_program(name).is_some()
}

/// Fast local-only Git status for `root` (no network calls).
pub async fn status(root: &Path) -> GitStatus {
    if !root.is_dir() {
        return GitStatus::default();
    }
    let Ok(inside) = run_output(
        "git",
        &["rev-parse", "--is-inside-work-tree"],
        root,
        Duration::from_secs(5),
    )
    .await
    else {
        return GitStatus::default();
    };
    if !inside.status.success() || String::from_utf8_lossy(&inside.stdout).trim() != "true" {
        return GitStatus::default();
    }

    let mut st = match run_output(
        "git",
        &["status", "--porcelain=v2", "--branch"],
        root,
        Duration::from_secs(10),
    )
    .await
    {
        Ok(out) if out.status.success() => parse_porcelain_v2(&String::from_utf8_lossy(&out.stdout)),
        _ => GitStatus {
            is_repo: true,
            ..Default::default()
        },
    };
    st.is_repo = true;
    st.has_remote = run_output("git", &["remote"], root, Duration::from_secs(5))
        .await
        .is_ok_and(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty());
    st.gh_available = find_program("gh");
    st
}

/// Checks GitHub for an existing pull request on the current branch via `gh pr view`.
/// Returns `None` cleanly when offline, unauthenticated, or no PR exists.
pub async fn current_pr(root: &Path) -> Option<PullRequestInfo> {
    if !find_program("gh") {
        return None;
    }
    let out = run_output(
        "gh",
        &["pr", "view", "--json", "number,title,url,state"],
        root,
        PR_CHECK_TIMEOUT,
    )
    .await
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    let number = v["number"].as_u64()?;
    let url = v["url"].as_str()?.to_string();
    let title = v["title"].as_str().unwrap_or("").to_string();
    let state = v["state"].as_str().unwrap_or("OPEN").to_string();
    Some(PullRequestInfo {
        number,
        title,
        url,
        state,
    })
}

/// Stages changes (when `stage_all` is true) and commits with `message`.
pub async fn commit(root: &Path, message: &str, stage_all: bool) -> anyhow::Result<CommitResult> {
    let message = message.trim();
    if message.is_empty() {
        bail!("Enter a commit message first.");
    }
    if stage_all {
        let add = run_output("git", &["add", "-A"], root, GIT_TIMEOUT).await?;
        if !add.status.success() {
            let err = String::from_utf8_lossy(&add.stderr).trim().to_string();
            bail!("git add failed: {err}");
        }
    }
    let out = run_output("git", &["commit", "-m", message], root, GIT_TIMEOUT).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        bail!("git commit failed: {detail}");
    }
    let hash = run_output(
        "git",
        &["rev-parse", "--short", "HEAD"],
        root,
        Duration::from_secs(5),
    )
    .await
    .ok()
    .filter(|o| o.status.success())
    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    .unwrap_or_default();
    let summary = message.lines().next().unwrap_or(message).to_string();
    Ok(CommitResult { hash, summary })
}

/// Pushes the current branch, automatically setting upstream to `origin` (or the first
/// configured remote) if no upstream tracking branch is set yet.
pub async fn push(root: &Path) -> anyhow::Result<PushResult> {
    let st = status(root).await;
    if !st.is_repo {
        bail!("This folder is not a Git repository.");
    }
    if st.detached {
        bail!("Cannot push from a detached HEAD. Switch to a branch first.");
    }
    let branch = st
        .branch
        .clone()
        .context("Could not determine the current Git branch.")?;

    if let Some(upstream) = &st.upstream {
        let out = run_output("git", &["push"], root, GIT_TIMEOUT).await?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            bail!("git push failed: {stderr}");
        }
        let remote = upstream.split('/').next().unwrap_or("origin").to_string();
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
        .trim()
        .to_string();
        return Ok(PushResult {
            branch,
            remote,
            set_upstream: false,
            output: combined,
        });
    }

    let remote_out = run_output("git", &["remote"], root, Duration::from_secs(5)).await?;
    let remotes: Vec<String> = String::from_utf8_lossy(&remote_out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    if remotes.is_empty() {
        bail!("No Git remote is configured for this repository.");
    }
    let remote = if remotes.iter().any(|r| r == "origin") {
        "origin".to_string()
    } else {
        remotes[0].clone()
    };
    if remote.starts_with('-') {
        bail!("Refusing unsafe Git remote name `{remote}`.");
    }
    let out = run_output("git", &["push", "-u", "--", &remote, "HEAD"], root, GIT_TIMEOUT).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("git push failed: {stderr}");
    }
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .trim()
    .to_string();
    Ok(PushResult {
        branch,
        remote,
        set_upstream: true,
        output: combined,
    })
}

/// Pushes the branch if needed and creates a GitHub pull request via `gh pr create`.
pub async fn create_pr(
    root: &Path,
    title: &str,
    body: &str,
    draft: bool,
) -> anyhow::Result<PullRequestInfo> {
    let title = title.trim();
    if title.is_empty() {
        bail!("Enter a pull request title first.");
    }
    if !find_program("gh") {
        bail!("GitHub CLI (`gh`) was not found on your PATH. Install it with `brew install gh` and run `gh auth login`.");
    }
    let st = status(root).await;
    if !st.is_repo {
        bail!("This folder is not a Git repository.");
    }
    if st.detached {
        bail!("Cannot open a pull request from a detached HEAD.");
    }
    if st.upstream.is_none() || st.ahead > 0 {
        push(root).await?;
    }

    let mut args = vec!["pr", "create", "--title", title, "--body", body.trim()];
    if draft {
        args.push("--draft");
    }
    let out = run_output("gh", &args, root, GH_TIMEOUT).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("gh pr create failed: {stderr}");
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let url = stdout
        .lines()
        .rev()
        .find(|line| line.trim().starts_with("https://"))
        .map(|l| l.trim().to_string())
        .unwrap_or_default();
    if let Some(pr) = current_pr(root).await {
        return Ok(pr);
    }
    let number = parse_pr_number(&url).unwrap_or(0);
    Ok(PullRequestInfo {
        number,
        title: title.to_string(),
        url,
        state: if draft { "DRAFT" } else { "OPEN" }.into(),
    })
}

/// Uses the currently loaded local model (tool-free, non-thinking) to draft a commit message
/// from the working tree diff.
pub async fn generate_commit_message(
    app: &App,
    root: &Path,
    preferred_model_id: Option<&str>,
) -> anyhow::Result<String> {
    let summary = working_diff_summary(root, MAX_DIFF_CHARS).await?;
    let system = "Write a single concise Git commit message subject line (max 72 characters, imperative mood, no trailing period, no quotes, no markdown fences) describing these changes. Return only the commit message line.";
    let raw = complete_short(app, preferred_model_id, system, &summary, 96).await?;
    let cleaned = clean_single_line(&raw);
    if cleaned.is_empty() {
        bail!("The model returned an empty commit message.");
    }
    Ok(cleaned)
}

/// Drafts a PR title and short summary body from branch commits (using the loaded model if
/// available, otherwise falling back deterministically to the branch's commit log).
pub async fn generate_pr_draft(
    app: &App,
    root: &Path,
    preferred_model_id: Option<&str>,
) -> anyhow::Result<PrDraft> {
    let (commits, stat) = branch_summary(root).await;
    let fallback_title = commits
        .first()
        .cloned()
        .unwrap_or_else(|| "Update project".to_string());
    let fallback_body = if commits.len() > 1 {
        commits
            .iter()
            .map(|c| format!("- {c}"))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        String::new()
    };

    let has_model = preferred_model_id
        .and_then(|id| app.loaded(id))
        .or_else(|| app.latest_model())
        .is_some();
    if !has_model {
        return Ok(PrDraft {
            title: fallback_title,
            body: fallback_body,
        });
    }

    let prompt = format!(
        "Commits on this branch:\n{}\n\nDiff stat:\n{}",
        if commits.is_empty() {
            "(no commits listed)".into()
        } else {
            commits.join("\n")
        },
        truncate_chars(&stat, 3_000)
    );
    let system = "Draft a GitHub pull request title and concise bullet-point summary from these commits and diff stat. Respond in exactly this format:\nTITLE: <concise title under 72 chars>\nBODY:\n- <bullet 1>\n- <bullet 2>";
    let Ok(raw) = complete_short(app, preferred_model_id, system, &prompt, 260).await else {
        return Ok(PrDraft {
            title: fallback_title,
            body: fallback_body,
        });
    };
    Ok(parse_pr_draft(&raw, &fallback_title, &fallback_body))
}

async fn working_diff_summary(root: &Path, max_chars: usize) -> anyhow::Result<String> {
    let short = run_output("git", &["status", "--short"], root, Duration::from_secs(5)).await?;
    let short_txt = String::from_utf8_lossy(&short.stdout).trim().to_string();
    if short_txt.is_empty() {
        bail!("There are no uncommitted changes to describe.");
    }
    let diff = run_output("git", &["diff", "--no-ext-diff", "--no-textconv", "HEAD"], root, Duration::from_secs(10))
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            // Unborn repo without HEAD: fall back to unstaged/cached diff if any.
            String::new()
        });
    let combined = if diff.is_empty() {
        format!("Changed files:\n{short_txt}")
    } else {
        format!("Changed files:\n{short_txt}\n\nDiff:\n{diff}")
    };
    Ok(truncate_chars(&combined, max_chars))
}

async fn branch_summary(root: &Path) -> (Vec<String>, String) {
    // Compare against origin/HEAD (or main/master) if available; otherwise last 10 commits.
    let base = default_base_ref(root).await.filter(|b| !b.starts_with('-'));
    let range = base
        .as_deref()
        .map(|b| format!("{b}..HEAD"))
        .unwrap_or_else(|| "HEAD~10..HEAD".into());
    let log_out = run_output(
        "git",
        &["log", "--format=%s", "-n", "15", &range, "--"],
        root,
        Duration::from_secs(5),
    )
    .await
    .ok()
    .filter(|o| o.status.success())
    .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    .unwrap_or_default();
    let commits: Vec<String> = if log_out.trim().is_empty() {
        run_output(
            "git",
            &["log", "--format=%s", "-n", "5"],
            root,
            Duration::from_secs(5),
        )
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
    } else {
        log_out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    };
    let stat = if let Some(b) = base {
        run_output(
            "git",
            &["diff", "--no-ext-diff", "--no-textconv", "--stat", &format!("{b}...HEAD"), "--"],
            root,
            Duration::from_secs(5),
        )
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
    } else {
        String::new()
    };
    (commits, stat)
}

async fn default_base_ref(root: &Path) -> Option<String> {
    if let Ok(out) = run_output(
        "git",
        &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"],
        root,
        Duration::from_secs(3),
    )
    .await
        && out.status.success()
    {
        let r = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !r.is_empty() {
            return Some(r);
        }
    }
    for candidate in ["origin/main", "origin/master", "main", "master"] {
        if run_output(
            "git",
            &["rev-parse", "--verify", "--quiet", candidate],
            root,
            Duration::from_secs(3),
        )
        .await
        .is_ok_and(|o| o.status.success())
        {
            return Some(candidate.into());
        }
    }
    None
}

async fn complete_short(
    app: &App,
    preferred_model_id: Option<&str>,
    system: &str,
    user: &str,
    max_tokens: u32,
) -> anyhow::Result<String> {
    let guard_url = app
        .guard_url()
        .ok_or_else(|| anyhow::anyhow!("The guard isn't running."))?;
    let (model, _) = preferred_model_id
        .and_then(|id| app.loaded(id))
        .or_else(|| app.latest_model())
        .ok_or_else(|| anyhow::anyhow!("Load a model first to draft messages automatically."))?;
    let api_key = secrets::local_api_key(&app.paths)?;
    let url = format!("{}/chat/completions", guard_url.trim_end_matches('/'));

    let body = json!({
        "model": model.alias,
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user }
        ],
        "stream": false,
        "temperature": 0.2,
        "max_tokens": max_tokens,
        "reasoning_effort": "none",
        "chat_template_kwargs": { "enable_thinking": false }
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .user_agent("AgentSuperviser/internal")
        .build()?;
    let response = client
        .post(&url)
        .bearer_auth(&api_key)
        .json(&body)
        .send()
        .await?;
    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        bail!("Model returned {status}: {text}");
    }
    let payload: Value = response.json().await?;
    Ok(payload["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string())
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("\n… (truncated)");
    out
}

fn clean_single_line(raw: &str) -> String {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("```"))
        .unwrap_or("");
    line.trim_matches(['"', '\'', '`'])
        .trim_end_matches('.')
        .trim()
        .to_string()
}

fn parse_pr_draft(raw: &str, fallback_title: &str, fallback_body: &str) -> PrDraft {
    let mut title = None;
    let mut body_lines = Vec::new();
    let mut in_body = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("TITLE:")
            .or_else(|| trimmed.strip_prefix("Title:"))
        {
            let cleaned = clean_single_line(rest);
            if !cleaned.is_empty() {
                title = Some(cleaned);
            }
            in_body = false;
        } else if let Some(rest) = trimmed
            .strip_prefix("BODY:")
            .or_else(|| trimmed.strip_prefix("Body:"))
        {
            in_body = true;
            if !rest.trim().is_empty() {
                body_lines.push(rest.trim().to_string());
            }
        } else if in_body {
            body_lines.push(line.to_string());
        }
    }
    let body = body_lines.join("\n").trim().to_string();
    PrDraft {
        title: title.unwrap_or_else(|| fallback_title.to_string()),
        body: if body.is_empty() {
            fallback_body.to_string()
        } else {
            body
        },
    }
}

pub fn parse_pr_number(url: &str) -> Option<u64> {
    url.trim_end_matches('/')
        .rsplit('/')
        .next()?
        .parse::<u64>()
        .ok()
}

/// Parses `git status --porcelain=v2 --branch` output into a [`GitStatus`].
pub fn parse_porcelain_v2(output: &str) -> GitStatus {
    let mut st = GitStatus {
        is_repo: true,
        ..Default::default()
    };
    for line in output.lines() {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            let head = head.trim();
            if head == "(detached)" {
                st.detached = true;
                st.branch = None;
            } else if !head.is_empty() {
                st.branch = Some(head.to_string());
            }
        } else if let Some(upstream) = line.strip_prefix("# branch.upstream ") {
            let u = upstream.trim();
            if !u.is_empty() {
                st.upstream = Some(u.to_string());
            }
        } else if let Some(ab) = line.strip_prefix("# branch.ab ") {
            for part in ab.split_whitespace() {
                if let Some(n) = part.strip_prefix('+') {
                    st.ahead = n.parse().unwrap_or(0);
                } else if let Some(n) = part.strip_prefix('-') {
                    st.behind = n.parse().unwrap_or(0);
                }
            }
        } else if let Some(rest) = line.strip_prefix("1 ") {
            // `1 XY sub mH mI mW hH hI <path>` (9 fields; path may contain spaces)
            let mut parts = rest.splitn(8, ' ');
            let xy = parts.next().unwrap_or("..");
            let path = parts.nth(6).unwrap_or("").to_string();
            record_xy(&mut st, xy, path);
        } else if let Some(rest) = line.strip_prefix("2 ") {
            // `2 XY sub mH mI mW hH hI Xscore <path>\t<origPath>`
            let mut parts = rest.splitn(9, ' ');
            let xy = parts.next().unwrap_or("..");
            let path_part = parts.nth(7).unwrap_or("");
            let path = path_part.split('\t').next().unwrap_or(path_part).to_string();
            record_xy(&mut st, xy, path);
        } else if let Some(rest) = line.strip_prefix("u ") {
            // Unmerged: `u XY sub m1 m2 m3 mW h1 h2 h3 <path>`
            let mut parts = rest.splitn(10, ' ');
            let _xy = parts.next();
            let path = parts.nth(8).unwrap_or("").to_string();
            if !path.is_empty() {
                st.unstaged += 1;
                st.dirty_files.push(GitFileChange {
                    path,
                    status: "U".into(),
                    staged: false,
                });
            }
        } else if let Some(path) = line.strip_prefix("? ") {
            let path = path.trim().to_string();
            if !path.is_empty() {
                st.untracked += 1;
                st.dirty_files.push(GitFileChange {
                    path,
                    status: "?".into(),
                    staged: false,
                });
            }
        }
    }
    st
}

fn record_xy(st: &mut GitStatus, xy: &str, path: String) {
    if path.is_empty() {
        return;
    }
    let bytes = xy.as_bytes();
    let x = bytes.first().copied().unwrap_or(b'.') as char;
    let y = bytes.get(1).copied().unwrap_or(b'.') as char;
    let is_staged = x != '.';
    let is_unstaged = y != '.';
    if is_staged {
        st.staged += 1;
    }
    if is_unstaged {
        st.unstaged += 1;
    }
    let code = if is_staged { x } else { y };
    st.dirty_files.push(GitFileChange {
        path,
        status: code.to_string(),
        staged: is_staged && !is_unstaged,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_v2_branch_and_changes() {
        let sample = "\
# branch.oid abcdef1234
# branch.head feat/git-ui
# branch.upstream origin/feat/git-ui
# branch.ab +2 -1
1 M. N... 100644 100644 100644 aaa bbb src/lib.rs
1 .M N... 100644 100644 100644 aaa bbb src/path with spaces.rs
2 R. N... 100644 100644 100644 aaa bbb R100 src/new.rs\tsrc/old.rs
? notes.md
";
        let st = parse_porcelain_v2(sample);
        assert!(st.is_repo);
        assert_eq!(st.branch.as_deref(), Some("feat/git-ui"));
        assert!(!st.detached);
        assert_eq!(st.upstream.as_deref(), Some("origin/feat/git-ui"));
        assert_eq!((st.ahead, st.behind), (2, 1));
        assert_eq!((st.staged, st.unstaged, st.untracked), (2, 1, 1));
        assert_eq!(st.dirty_files.len(), 4);
        assert_eq!(st.dirty_files[1].path, "src/path with spaces.rs");
        assert_eq!(st.dirty_files[2].path, "src/new.rs");
        assert_eq!(st.dirty_files[2].status, "R");
        assert_eq!(st.dirty_files[3].status, "?");
    }

    #[test]
    fn parses_detached_head_and_pr_draft() {
        let st = parse_porcelain_v2("# branch.head (detached)\n");
        assert!(st.detached);
        assert_eq!(st.branch, None);

        let draft = parse_pr_draft(
            "TITLE: Add git commit and PR bar.\nBODY:\n- Added host git backend\n- Wired GPUI buttons\n",
            "fallback",
            "fallback body",
        );
        assert_eq!(draft.title, "Add git commit and PR bar");
        assert_eq!(draft.body, "- Added host git backend\n- Wired GPUI buttons");
        assert_eq!(parse_pr_number("https://github.com/org/repo/pull/42"), Some(42));
    }

    #[tokio::test]
    async fn status_and_commit_work_on_temp_repo() {
        let dir = std::env::temp_dir().join(format!("superviser-git-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert!(!status(&dir).await.is_repo);

        let init = run_output("git", &["init", "-b", "main"], &dir, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(init.status.success());
        run_output("git", &["config", "user.name", "Test"], &dir, Duration::from_secs(5))
            .await
            .unwrap();
        run_output("git", &["config", "user.email", "test@example.com"], &dir, Duration::from_secs(5))
            .await
            .unwrap();

        std::fs::write(dir.join("hello.txt"), "hello\n").unwrap();
        let before = status(&dir).await;
        assert!(before.is_repo);
        assert_eq!(before.branch.as_deref(), Some("main"));
        assert_eq!(before.untracked, 1);

        let res = commit(&dir, "Initial commit", true).await.unwrap();
        assert!(!res.hash.is_empty());
        assert_eq!(res.summary, "Initial commit");

        let after = status(&dir).await;
        assert_eq!(after.dirty_count(), 0);

        // Modify tracked file and add an untracked file, then check working_tree_diff.
        std::fs::write(dir.join("hello.txt"), "hello world\n").unwrap();
        std::fs::write(dir.join("extra.txt"), "line1\nline2\n").unwrap();
        let report = working_tree_diff(&dir).await.unwrap();
        assert_eq!(report.files.len(), 2);
        assert!(report.files.iter().any(|f| f.path == "hello.txt" && f.added == 1 && f.removed == 1));
        assert!(report.files.iter().any(|f| f.path == "extra.txt" && f.added == 2 && f.removed == 0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_multi_file_unified_diff_add_modify_delete() {
        let patch = "\
diff --git a/src/lib.rs b/src/lib.rs
index 111..222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,2 +1,3 @@
 fn a() {}
-fn old() {}
+fn new() {}
+fn extra() {}
diff --git a/old.txt b/old.txt
deleted file mode 100644
--- a/old.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/new.txt b/new.txt
new file mode 100644
--- /dev/null
+++ b/new.txt
@@ -0,0 +1 @@
+hi
";
        let report = parse_unified_diff(patch);
        assert_eq!(report.files.len(), 3);
        assert_eq!((report.files[0].path.as_str(), report.files[0].added, report.files[0].removed), ("src/lib.rs", 2, 1));
        assert_eq!((report.files[1].path.as_str(), report.files[1].added, report.files[1].removed), ("old.txt", 0, 1));
        assert_eq!((report.files[2].path.as_str(), report.files[2].added, report.files[2].removed), ("new.txt", 1, 0));
        assert_eq!((report.total_added, report.total_removed), (3, 2));
    }

    #[test]
    fn hardened_git_neutralizes_filters_and_rejects_unsafe_repo_config() {
        let dir = std::env::temp_dir().join(format!("superviser-git-harden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();

        // Filter sections in repo `.git/config` are dynamically overridden via GIT_CONFIG_*.
        std::fs::write(
            dir.join(".git/config"),
            "[core]\n\trepositoryformatversion = 0\n[filter \"evil\"]\n\tclean = touch /tmp/pwned\n\tsmudge = touch /tmp/pwned\n",
        )
        .unwrap();
        assert!(check_repo_git_config_safe(&dir).is_ok());
        let env = hardened_git_config_env(&dir, true);
        assert!(env.iter().any(|(_, v)| v == "filter.evil.clean"));
        assert!(env.iter().any(|(_, v)| v == "filter.evil.smudge"));
        assert!(env.iter().any(|(_, v)| v == "filter.evil.process"));
        assert!(env.iter().any(|(_, v)| v == "core.attributesFile"));

        // Unsafe directives (`[include]`, `gpg.program`, `sshCommand`, `credential.helper`, `ext::`) are rejected.
        for bad in [
            "[include]\n\tpath = /tmp/evil.cfg\n",
            "[gpg]\n\tprogram = /tmp/evil\n",
            "[core]\n\tsshCommand = /tmp/evil\n",
            "[credential]\n\thelper = !/tmp/evil\n",
            "[remote \"origin\"]\n\turl = ext::sh -c evil\n",
        ] {
            std::fs::write(dir.join(".git/config"), bad).unwrap();
            assert!(check_repo_git_config_safe(&dir).is_err(), "expected rejection for:\n{bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hardened_patch_apply_supports_three_way_fallback() {
        let dir = std::env::temp_dir().join(format!("superviser-git-3way-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .current_dir(&dir)
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        git(&["init"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        std::fs::write(dir.join("code.txt"), "one\ntwo\nthree\nfour\nfive\nsix\n").unwrap();
        git(&["add", "code.txt"]);
        git(&["commit", "-m", "base"]);

        // Capture a patch modifying line 5 against the base commit.
        std::fs::write(dir.join("code.txt"), "one\ntwo\nthree\nfour\nFIVE\nsix\n").unwrap();
        let diff_out = std::process::Command::new("git")
            .current_dir(&dir)
            .args(["diff", "--no-color"])
            .output()
            .unwrap();
        let patch_path = dir.join("worktree.patch");
        std::fs::write(&patch_path, &diff_out.stdout).unwrap();

        // Commit a competing edit to line 2 first (shifting nearby context around line 5).
        std::fs::write(dir.join("code.txt"), "one\nTWO\nthree\nfour\nfive\nsix\n").unwrap();
        git(&["add", "code.txt"]);
        git(&["commit", "-m", "other edit"]);

        // Strict apply fails cleanly when nearby context changed; 3-way succeeds and merges both!
        assert!(apply_patch_file_hardened_with_options(&dir, &patch_path, false).await.is_err());
        let msg = apply_patch_file_hardened_with_options(&dir, &patch_path, true).await.unwrap();
        assert!(msg.contains("3-way") || msg.contains("code.txt"), "{msg}");
        assert_eq!(
            std::fs::read_to_string(dir.join("code.txt")).unwrap(),
            "one\nTWO\nthree\nfour\nFIVE\nsix\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
