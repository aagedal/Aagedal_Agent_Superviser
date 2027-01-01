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
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);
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

/// Compact GitHub pull request entry used for contextual `#` PR suggestions and prompt references.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrListItem {
    pub number: u64,
    pub title: String,
    pub url: String,
    /// Uppercase GitHub PR state (`"OPEN"`, `"MERGED"`, `"CLOSED"`).
    pub state: String,
    #[serde(default)]
    pub is_draft: bool,
    #[serde(default)]
    pub head_ref: String,
    #[serde(default)]
    pub base_ref: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub updated_at: String,
}

impl PrListItem {
    pub fn is_open(&self) -> bool {
        self.state.eq_ignore_ascii_case("OPEN")
    }

    pub fn is_merged(&self) -> bool {
        self.state.eq_ignore_ascii_case("MERGED")
    }

    pub fn is_closed(&self) -> bool {
        self.state.eq_ignore_ascii_case("CLOSED")
    }

    pub fn from_pull_request_info(pr: &PullRequestInfo) -> Self {
        let state = pr.state.trim().to_ascii_uppercase();
        let is_draft = state == "DRAFT";
        let normalized_state = if is_draft || state.is_empty() {
            "OPEN".to_string()
        } else {
            state
        };
        Self {
            number: pr.number,
            title: pr.title.clone(),
            url: pr.url.clone(),
            state: normalized_state,
            is_draft,
            head_ref: String::new(),
            base_ref: String::new(),
            author: String::new(),
            updated_at: String::new(),
        }
    }
}

/// Normalized status of one CI check run or commit status context on a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrCheckState {
    Pending,
    Passing,
    Failing,
    Neutral,
    Cancelled,
    Skipped,
}

impl PrCheckState {
    pub fn is_failing(self) -> bool {
        matches!(self, Self::Failing | Self::Cancelled)
    }

    pub fn is_pending(self) -> bool {
        matches!(self, Self::Pending)
    }

    pub fn is_passing(self) -> bool {
        matches!(self, Self::Passing | Self::Neutral | Self::Skipped)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Passing => "passing",
            Self::Failing => "failing",
            Self::Neutral => "neutral",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
        }
    }
}

/// Aggregate CI status across all checks reported on a pull request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiSummary {
    #[default]
    None,
    Pending,
    Passing,
    Failing,
}

impl CiSummary {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "No checks",
            Self::Pending => "CI running",
            Self::Passing => "CI passing",
            Self::Failing => "CI failing",
        }
    }
}

/// One CI check run or status context reported by `gh pr view --json statusCheckRollup`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrCheckItem {
    pub name: String,
    pub state: PrCheckState,
    #[serde(default)]
    pub workflow: Option<String>,
    #[serde(default)]
    pub detail_url: Option<String>,
    #[serde(default)]
    pub run_id: Option<u64>,
    #[serde(default)]
    pub description: Option<String>,
}

/// One GitHub PR review entry (e.g. `CHANGES_REQUESTED`, `APPROVED`, `COMMENTED`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrReviewItem {
    pub author: String,
    pub state: String,
    pub body: String,
    #[serde(default)]
    pub submitted_at: String,
}

/// Strategy passed to `gh pr merge`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrMergeMethod {
    #[default]
    Squash,
    Merge,
    Rebase,
}

impl PrMergeMethod {
    pub const ALL: &'static [Self] = &[Self::Squash, Self::Merge, Self::Rebase];

    pub fn gh_flag(self) -> &'static str {
        match self {
            Self::Squash => "--squash",
            Self::Merge => "--merge",
            Self::Rebase => "--rebase",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Squash => "Squash",
            Self::Merge => "Merge commit",
            Self::Rebase => "Rebase",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "squash" => Some(Self::Squash),
            "merge" | "merge_commit" => Some(Self::Merge),
            "rebase" => Some(Self::Rebase),
            _ => None,
        }
    }
}

/// Rich live snapshot of a GitHub pull request's CI checks, reviews, and merge readiness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrSnapshot {
    pub number: u64,
    pub url: String,
    pub title: String,
    /// `OPEN`, `MERGED`, or `CLOSED`.
    pub state: String,
    pub is_draft: bool,
    pub head_ref: String,
    pub base_ref: String,
    pub head_sha: String,
    /// `MERGEABLE`, `CONFLICTING`, or `UNKNOWN`.
    pub mergeable: String,
    /// `CLEAN`, `UNSTABLE`, `BLOCKED`, `BEHIND`, `DIRTY`, `DRAFT`, `HAS_HOOKS`, `UNKNOWN`.
    pub merge_state_status: String,
    /// `APPROVED`, `CHANGES_REQUESTED`, `REVIEW_REQUIRED`, or empty.
    pub review_decision: String,
    pub checks: Vec<PrCheckItem>,
    pub ci_summary: CiSummary,
    #[serde(default)]
    pub reviews: Vec<PrReviewItem>,
}

impl PrSnapshot {
    pub fn is_open(&self) -> bool {
        self.state.eq_ignore_ascii_case("OPEN")
    }

    pub fn is_merged(&self) -> bool {
        self.state.eq_ignore_ascii_case("MERGED")
    }

    pub fn is_closed(&self) -> bool {
        self.state.eq_ignore_ascii_case("CLOSED")
    }

    pub fn has_conflicts(&self) -> bool {
        self.mergeable.eq_ignore_ascii_case("CONFLICTING")
            || self.merge_state_status.eq_ignore_ascii_case("DIRTY")
    }

    pub fn is_changes_requested(&self) -> bool {
        self.review_decision.eq_ignore_ascii_case("CHANGES_REQUESTED")
    }

    pub fn is_approved(&self) -> bool {
        self.review_decision.eq_ignore_ascii_case("APPROVED")
    }

    pub fn failing_checks(&self) -> Vec<&PrCheckItem> {
        self.checks.iter().filter(|c| c.state.is_failing()).collect()
    }

    pub fn pending_checks(&self) -> Vec<&PrCheckItem> {
        self.checks.iter().filter(|c| c.state.is_pending()).collect()
    }

    pub fn passing_checks(&self) -> Vec<&PrCheckItem> {
        self.checks.iter().filter(|c| c.state.is_passing()).collect()
    }

    /// True when the PR is open, not a draft, has no conflicts or requested changes, GitHub has
    /// finished computing mergeability (`mergeable != UNKNOWN` and `merge_state_status` is not
    /// `UNKNOWN`/`BLOCKED`/`BEHIND`/`DIRTY`/`DRAFT`), all CI checks have completed and passed (or
    /// there are none when GitHub reports `CLEAN`), and review approval requirements are satisfied.
    pub fn is_ready_to_merge(&self, require_approval: bool) -> bool {
        if !self.is_open() || self.is_draft || self.has_conflicts() || self.is_changes_requested() {
            return false;
        }
        if self.mergeable.eq_ignore_ascii_case("UNKNOWN") {
            return false;
        }
        if self.merge_state_status.eq_ignore_ascii_case("UNKNOWN")
            || self.merge_state_status.eq_ignore_ascii_case("BLOCKED")
            || self.merge_state_status.eq_ignore_ascii_case("BEHIND")
            || self.merge_state_status.eq_ignore_ascii_case("DIRTY")
            || self.merge_state_status.eq_ignore_ascii_case("DRAFT")
        {
            return false;
        }
        if require_approval && !self.is_approved() {
            return false;
        }
        match self.ci_summary {
            CiSummary::Passing => true,
            CiSummary::None => self.merge_state_status.eq_ignore_ascii_case("CLEAN"),
            CiSummary::Pending | CiSummary::Failing => false,
        }
    }

    pub fn short_sha(&self) -> &str {
        self.head_sha.get(..7).unwrap_or(&self.head_sha)
    }

    pub fn to_info(&self) -> PullRequestInfo {
        PullRequestInfo {
            number: self.number,
            title: self.title.clone(),
            url: self.url.clone(),
            state: if self.is_draft && self.is_open() {
                "DRAFT".into()
            } else {
                self.state.clone()
            },
        }
    }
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
    pub total_added: usize,
    pub total_removed: usize,
    pub has_remote: bool,
    pub gh_available: bool,
    #[serde(default)]
    pub gh_authenticated: bool,
    #[serde(default)]
    pub git_identity_configured: bool,
    pub open_pr: Option<PullRequestInfo>,
}

/// Local readiness snapshot for beginner-friendly Git & GitHub CLI setup.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitSetupStatus {
    pub git_installed: bool,
    pub git_user_name: Option<String>,
    pub git_user_email: Option<String>,
    pub gh_installed: bool,
    pub gh_authenticated: bool,
    pub gh_username: Option<String>,
    pub brew_installed: bool,
}

impl GitSetupStatus {
    pub fn has_identity(&self) -> bool {
        self.git_user_name
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            && self
                .git_user_email
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }

    pub fn ready_for_github(&self) -> bool {
        self.git_installed && self.has_identity() && self.gh_installed && self.gh_authenticated
    }
}

/// One local branch returned by [`list_branches`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchInfo {
    pub name: String,
    pub is_current: bool,
}

/// Result of creating a linked Git worktree for a chat thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeCreated {
    pub path: PathBuf,
    pub branch: String,
    pub base_branch: String,
}

/// Result of a one-click AI-assisted Commit + Push + PR workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OneClickShipResult {
    pub branch: String,
    pub created_branch: bool,
    pub commit: Option<CommitResult>,
    pub pushed: bool,
    pub pr: Option<PullRequestInfo>,
    pub summary: String,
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

/// Extracts the target path from a `diff --git ...` header line, handling both plain
/// (`diff --git a/foo b/foo`) and C-quoted (`diff --git "a/caf\303\251" "b/caf\303\251"`) forms.
fn parse_diff_git_header_path(rest: &str) -> String {
    let trimmed = rest.trim();
    if let Some(after_b) = trimmed.rsplit(" \"b/").next().filter(|s| *s != trimmed) {
        return after_b.trim_end_matches('"').to_string();
    }
    if let Some(after_b) = trimmed.rsplit(" b/").next().filter(|s| *s != trimmed) {
        return after_b.trim().trim_matches('"').to_string();
    }
    trimmed.to_string()
}

/// Parses standard `git diff` output into per-file patches with `+N / -M` line counts.
pub fn parse_unified_diff(raw: &str) -> DiffReport {
    let mut files: Vec<DiffFile> = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut cur_lines: Vec<&str> = Vec::new();
    let mut cur_added = 0usize;
    let mut cur_removed = 0usize;
    let mut in_hunk = false;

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
            cur_path = Some(parse_diff_git_header_path(rest));
            in_hunk = false;
            cur_lines.push(line);
            continue;
        }
        if cur_path.is_none() {
            continue;
        }
        if !in_hunk {
            if let Some(dst) = line.strip_prefix("+++ b/") {
                let dst = dst.trim();
                if !dst.is_empty() {
                    cur_path = Some(dst.to_string());
                }
            } else if let Some(dst) = line.strip_prefix("+++ \"b/") {
                let dst = dst.trim().trim_end_matches('"');
                if !dst.is_empty() {
                    cur_path = Some(dst.to_string());
                }
            } else if line.starts_with("@@ ") {
                in_hunk = true;
            }
        } else if line.starts_with("@@ ") {
            // Subsequent hunk header inside the same file.
        } else if line.starts_with('+') {
            cur_added += 1;
        } else if line.starts_with('-') {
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
    let diff_out = run_output(
        "git",
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--ignore-submodules=all",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "HEAD",
        ],
        root,
        GIT_TIMEOUT,
    )
    .await;
    let mut raw = match diff_out {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => {
            // Fallback for unborn repos without an initial commit yet: include both staged
            // (`--cached`) and unstaged changes so staged files awaiting the initial commit appear.
            let cached = run_output(
                "git",
                &[
                    "diff",
                    "--cached",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--ignore-submodules=all",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                ],
                root,
                GIT_TIMEOUT,
            )
            .await
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
            let unstaged = run_output(
                "git",
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--ignore-submodules=all",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                ],
                root,
                GIT_TIMEOUT,
            )
            .await
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
            let mut combined = cached;
            if !unstaged.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&unstaged);
            }
            combined
        }
    };

    // Include untracked non-ignored files as synthetic added-file diffs (capped per file,
    // refusing symlinks and checking size before reading so huge files/symlinks cannot OOM or leak).
    if let Ok(out) =
        run_output("git", &["ls-files", "-z", "--others", "--exclude-standard"], root, GIT_TIMEOUT).await
        && out.status.success()
    {
        let root_buf = root.to_path_buf();
        let untracked_bytes = out.stdout;
        let extra = tokio::task::spawn_blocking(move || {
            let mut acc = String::new();
            let untracked = String::from_utf8_lossy(&untracked_bytes);
            for rel in untracked.split('\0').filter(|l| !l.is_empty()).take(40) {
                let full = root_buf.join(rel);
                let Ok(meta) = std::fs::symlink_metadata(&full) else { continue };
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    continue;
                }
                if meta.len() > 256_000 {
                    if !acc.is_empty() && !acc.ends_with('\n') {
                        acc.push('\n');
                    }
                    acc.push_str(&format!(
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
                    if !acc.is_empty() && !acc.ends_with('\n') {
                        acc.push('\n');
                    }
                    acc.push_str(&format!(
                        "diff --git a/{rel} b/{rel}\nnew file\nBinary or large file ({} bytes)\n",
                        bytes.len()
                    ));
                    continue;
                }
                let text = String::from_utf8_lossy(&bytes);
                if !acc.is_empty() && !acc.ends_with('\n') {
                    acc.push('\n');
                }
                let line_count = text.lines().count();
                acc.push_str(&format!(
                    "diff --git a/{rel} b/{rel}\nnew file\n--- /dev/null\n+++ b/{rel}\n@@ -0,0 +1,{line_count} @@\n"
                ));
                for line in text.lines().take(400) {
                    acc.push('+');
                    acc.push_str(line);
                    acc.push('\n');
                }
            }
            acc
        })
        .await
        .unwrap_or_default();
        if !extra.is_empty() {
            if !raw.is_empty() && !raw.ends_with('\n') {
                raw.push('\n');
            }
            raw.push_str(&extra);
        }
    }

    Ok(parse_unified_diff(&raw))
}

/// Resolves `program` preferring Homebrew (`/opt/homebrew/bin`, `/usr/local/bin`) and the
/// current `PATH` before `/usr/bin` (whose `git` is Apple's `xcrun` shim), while still
/// falling back to the user's login-shell `PATH` for Finder-launched apps.
fn resolve_program(program: &str) -> Option<std::path::PathBuf> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;
    type Cache = Mutex<HashMap<String, (Instant, Option<std::path::PathBuf>)>>;
    static CACHE: OnceLock<Cache> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some((at, path)) = guard.get(program)
        && at.elapsed() < Duration::from_secs(60)
    {
        return path.clone();
    }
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
    let found = non_system_parent
        .chain(preferred.into_iter().map(std::path::PathBuf::from))
        .chain(std::env::split_paths(&login))
        .chain(system.into_iter().map(std::path::PathBuf::from))
        .map(|dir| dir.join(program))
        .find(|p| p.is_file());
    if let Ok(mut guard) = cache.lock() {
        guard.insert(program.to_string(), (Instant::now(), found.clone()));
    }
    found
}

fn host_path() -> String {
    use std::sync::OnceLock;
    static HOST_PATH: OnceLock<String> = OnceLock::new();
    HOST_PATH
        .get_or_init(|| {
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
        })
        .clone()
}

const MAX_GIT_CONFIG_BYTES: usize = 256 * 1024;

/// Resolves all repo-local Git config files applicable to `root`, walking ancestor directories
/// to find the nearest `.git`, refusing symlinked `.git` entries, and following worktree
/// `gitdir:` + `commondir` + `config.worktree` files.
fn repo_git_config_paths(root: &Path) -> anyhow::Result<Vec<PathBuf>> {
    for dir in root.ancestors() {
        let dot_git = dir.join(".git");
        let dot_git_meta = match std::fs::symlink_metadata(&dot_git) {
            Ok(m) => Some(m),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("inspecting {}", dot_git.display())),
        };
        let is_bare_git_dir = if dot_git_meta.is_none() {
            std::fs::symlink_metadata(dir.join("HEAD")).is_ok()
                && (std::fs::symlink_metadata(dir.join("objects")).is_ok()
                    || std::fs::symlink_metadata(dir.join("config")).is_ok())
        } else {
            false
        };
        if dot_git_meta.is_none() && !is_bare_git_dir {
            continue;
        }
        if let Some(ref meta) = dot_git_meta
            && meta.file_type().is_symlink()
        {
            bail!(
                "Refusing to run host git: .git is a symlink ({}).",
                dot_git.display()
            );
        }
        let mut paths = Vec::new();
        let mut push_unique = |p: PathBuf| {
            if !paths.iter().any(|existing| existing == &p) {
                paths.push(p);
            }
        };
        let reject_symlink_in_rel = |base: &Path, rel: &Path, label: &str| -> anyhow::Result<()> {
            let mut cur = base.to_path_buf();
            for comp in rel.components() {
                match comp {
                    std::path::Component::Normal(seg) => {
                        cur.push(seg);
                        if let Ok(m) = std::fs::symlink_metadata(&cur)
                            && m.file_type().is_symlink()
                        {
                            bail!("Refusing to run host git: {label} traverses a symlink ({}).", cur.display());
                        }
                    }
                    std::path::Component::ParentDir => {
                        cur.push("..");
                    }
                    std::path::Component::RootDir => {
                        cur = PathBuf::from("/");
                    }
                    _ => {}
                }
            }
            Ok(())
        };
        let reject_config_symlink = |cfg: &Path, label: &str| -> anyhow::Result<()> {
            if let Ok(m) = std::fs::symlink_metadata(cfg)
                && m.file_type().is_symlink()
            {
                bail!("Refusing to run host git: {label} is a symlink ({}).", cfg.display());
            }
            Ok(())
        };
        let scan_modules_dir = |modules_dir: PathBuf,
                                push_unique: &mut dyn FnMut(PathBuf)|
         -> anyhow::Result<()> {
            if let Ok(m_meta) = std::fs::symlink_metadata(&modules_dir) {
                if m_meta.file_type().is_symlink() {
                    bail!(
                        "Refusing to run host git: modules directory is a symlink ({}).",
                        modules_dir.display()
                    );
                }
                if m_meta.is_dir() {
                    let mut stack = vec![(modules_dir, 0usize)];
                    let mut visited = 0usize;
                    while let Some((cur, depth)) = stack.pop() {
                        if depth > 6 || visited >= 64 {
                            bail!(
                                "Refusing to run host git: submodule hierarchy exceeds safety inspection limit ({}).",
                                cur.display()
                            );
                        }
                        visited += 1;
                        let cfg = cur.join("config");
                        if let Ok(cmeta) = std::fs::symlink_metadata(&cfg) {
                            if cmeta.file_type().is_symlink() {
                                bail!(
                                    "Refusing to run host git: submodule config is a symlink ({}).",
                                    cfg.display()
                                );
                            }
                            if cmeta.is_file() {
                                push_unique(cfg);
                            }
                        }
                        let wt = cur.join("config.worktree");
                        if let Ok(wmeta) = std::fs::symlink_metadata(&wt) {
                            if wmeta.file_type().is_symlink() {
                                bail!(
                                    "Refusing to run host git: submodule worktree config is a symlink ({}).",
                                    wt.display()
                                );
                            }
                            if wmeta.is_file() {
                                push_unique(wt);
                            }
                        }
                        if let Ok(rd) = std::fs::read_dir(&cur) {
                            for entry in rd.flatten() {
                                let p = entry.path();
                                if let Ok(em) = std::fs::symlink_metadata(&p)
                                    && !em.file_type().is_symlink()
                                    && em.is_dir()
                                {
                                    let name = entry.file_name();
                                    let name = name.to_string_lossy();
                                    if !matches!(name.as_ref(), "objects" | "refs" | "logs" | "hooks" | "info" | "branches") {
                                        stack.push((p, depth + 1));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Ok(())
        };
        let collect_git_dir_configs = |git_dir: &Path,
                                       push_unique: &mut dyn FnMut(PathBuf)|
         -> anyhow::Result<()> {
            let main_cfg = git_dir.join("config");
            reject_config_symlink(&main_cfg, "repo config")?;
            push_unique(main_cfg);
            let wt_cfg = git_dir.join("config.worktree");
            reject_config_symlink(&wt_cfg, "worktree config")?;
            if std::fs::symlink_metadata(&wt_cfg).is_ok() {
                push_unique(wt_cfg);
            }
            let commondir_file = git_dir.join("commondir");
            if let Ok(cd_meta) = std::fs::symlink_metadata(&commondir_file) {
                if cd_meta.file_type().is_symlink() {
                    bail!(
                        "Refusing to run host git: commondir is a symlink ({}).",
                        commondir_file.display()
                    );
                }
                if cd_meta.is_file() {
                    let cd_text = std::fs::read_to_string(&commondir_file)
                        .with_context(|| format!("reading {}", commondir_file.display()))?;
                    if let Some(cd_raw) = cd_text.lines().next().map(str::trim).filter(|s| !s.is_empty()) {
                        let cd_trimmed = cd_raw.trim_end_matches('/');
                        let cd_path = PathBuf::from(if cd_trimmed.is_empty() { "/" } else { cd_trimmed });
                        let common_dir = if cd_path.is_absolute() {
                            cd_path.clone()
                        } else {
                            reject_symlink_in_rel(git_dir, &cd_path, "commondir")?;
                            git_dir.join(&cd_path)
                        };
                        if let Ok(cm_meta) = std::fs::symlink_metadata(&common_dir)
                            && cm_meta.file_type().is_symlink()
                        {
                            bail!(
                                "Refusing to run host git: commondir target is a symlink ({}).",
                                common_dir.display()
                            );
                        }
                        let common_cfg = common_dir.join("config");
                        reject_config_symlink(&common_cfg, "commondir config")?;
                        push_unique(common_cfg);
                        let common_wt = common_dir.join("config.worktree");
                        reject_config_symlink(&common_wt, "commondir worktree config")?;
                        if std::fs::symlink_metadata(&common_wt).is_ok() {
                            push_unique(common_wt);
                        }
                        // Linked worktrees store submodule gitdirs under `<common_dir>/modules/**`.
                        scan_modules_dir(common_dir.join("modules"), push_unique)?;
                    }
                }
            }
            // Inspect submodule gitdir configs under `<git_dir>/modules/**` (bounded, no symlinks).
            scan_modules_dir(git_dir.join("modules"), push_unique)?;
            Ok(())
        };
        if is_bare_git_dir {
            collect_git_dir_configs(dir, &mut push_unique)?;
            return Ok(paths);
        }
        let meta = dot_git_meta.expect("dot_git_meta present when not bare git dir");
        if meta.is_dir() {
            collect_git_dir_configs(&dot_git, &mut push_unique)?;
            return Ok(paths);
        }
        if meta.is_file() {
            let content = std::fs::read_to_string(&dot_git)
                .with_context(|| format!("reading .git file {}", dot_git.display()))?;
            let line = content
                .lines()
                .next()
                .map(str::trim)
                .unwrap_or("");
            let Some(raw) = line.strip_prefix("gitdir:").map(str::trim).filter(|s| !s.is_empty()) else {
                bail!("Refusing to run host git: invalid .git file ({}).", dot_git.display());
            };
            let raw_trimmed = raw.trim_end_matches('/');
            let raw_path = PathBuf::from(if raw_trimmed.is_empty() { "/" } else { raw_trimmed });
            let git_dir = if raw_path.is_absolute() {
                raw_path
            } else {
                reject_symlink_in_rel(dir, &raw_path, "gitdir")?;
                dir.join(raw_path)
            };
            if let Ok(gd_meta) = std::fs::symlink_metadata(&git_dir)
                && gd_meta.file_type().is_symlink()
            {
                bail!(
                    "Refusing to run host git: gitdir target is a symlink ({}).",
                    git_dir.display()
                );
            }
            collect_git_dir_configs(&git_dir, &mut push_unique)?;
            return Ok(paths);
        }
        bail!(
            "Refusing to run host git: unsupported .git entry type ({}).",
            dot_git.display()
        );
    }
    Ok(Vec::new())
}

/// Reads a Git config file up to `MAX_GIT_CONFIG_BYTES`, refusing files larger than 256 KiB
/// instead of silently truncating.
fn read_git_config_bounded(path: &Path) -> anyhow::Result<Option<String>> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
    };
    let mut bytes = Vec::new();
    file.take(MAX_GIT_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {}", path.display()))?;
    if bytes.len() > MAX_GIT_CONFIG_BYTES {
        bail!(
            "Refusing to run host git: repo-local config {} exceeds {} bytes.",
            path.display(),
            MAX_GIT_CONFIG_BYTES
        );
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        anyhow::anyhow!(
            "Refusing to run host git: repo-local config {} is not valid UTF-8.",
            path.display()
        )
    })?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    Ok(Some(text.to_string()))
}

/// Joins Git config `\` line continuations while respecting comments (`#` / `;`) and
/// double-quoted strings: comments end at the physical newline and never continue onto
/// the next line, even if they end with `\`.
fn join_git_config_continuations(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut continuing = false;
    let mut in_quotes = false;
    for raw_line in text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let mut comment_at = None;
        let mut escaped = false;
        for (idx, ch) in line.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == '"' {
                in_quotes = !in_quotes;
                continue;
            }
            if !in_quotes && (ch == '#' || ch == ';') {
                comment_at = Some(idx);
                break;
            }
        }
        let effective = match comment_at {
            Some(idx) => &line[..idx],
            None => line,
        };
        let trailing_bs = if comment_at.is_some() {
            0
        } else {
            effective.bytes().rev().take_while(|&b| b == b'\\').count()
        };
        if trailing_bs % 2 == 1 {
            current.push_str(&effective[..effective.len() - 1]);
            continuing = true;
        } else {
            if continuing {
                current.push_str(effective);
                out.push(std::mem::take(&mut current));
                continuing = false;
            } else {
                out.push(effective.to_string());
            }
            in_quotes = false;
        }
    }
    if continuing {
        out.push(current);
    }
    out
}

/// Splits a `[section]` or `[section "sub"] remainder` line into `(header, remainder)`,
/// respecting double-quoted subsections so `]` inside quotes does not prematurely close the header.
fn split_section_header(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix('[')?;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in rest.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }
        match ch {
            '"' => in_quotes = true,
            ']' => return Some((&rest[..idx], &rest[idx + 1..])),
            _ => {}
        }
    }
    None
}

/// Extracts the base section name (lowercased) from a Git config section header like
/// `filter "evil"` or `gpg.ssh` or `remote "origin"`.
fn base_section_name(header: &str) -> String {
    let trimmed = header.trim();
    let cut = trimmed
        .find(|c: char| c.is_ascii_whitespace() || c == '"' || c == '.')
        .unwrap_or(trimmed.len());
    trimmed[..cut].to_ascii_lowercase()
}

/// Unescapes a Git double-quoted subsection name (`\"`, `\\`, or `\x` -> `x`).
fn unescape_git_subsection(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut escaped = false;
    for ch in raw.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else {
            out.push(ch);
        }
    }
    out
}

/// Extracts the normalized filter subsection name from `[filter "<name>"]` (with Git backslash
/// unescaping) or legacy `[filter.<name>]` (lowercased per Git rules).
fn extract_filter_name(header: &str) -> Option<String> {
    let trimmed = header.trim();
    if !trimmed
        .as_bytes()
        .get(..6)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"filter"))
    {
        return None;
    }
    let rest = &trimmed[6..];
    if let Some(dot_sub) = rest.strip_prefix('.') {
        let sub = dot_sub.trim().to_ascii_lowercase();
        if !sub.is_empty() && !sub.chars().any(|c| c.is_control()) {
            return Some(sub);
        }
        return None;
    }
    if rest.as_bytes().first().is_some_and(u8::is_ascii_whitespace) {
        let after = rest.trim();
        if let Some(quoted) = after.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            let name = unescape_git_subsection(quoted);
            if !name.is_empty() && !name.chars().any(|c| c.is_control()) {
                return Some(name);
            }
        }
    }
    None
}

/// Scans repo-local `.git/config` (and worktree/commondir configs) for `[filter "<name>"]`
/// and `[filter.<name>]` sections (including chained headers on one line) so we can neutralize
/// their `clean`, `smudge`, and `process` commands via `GIT_CONFIG_*` overrides.
fn repo_filter_names(root: &Path) -> Vec<String> {
    let Ok(cfg_paths) = repo_git_config_paths(root) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for cfg_path in cfg_paths {
        let Ok(Some(text)) = read_git_config_bounded(&cfg_path) else {
            continue;
        };
        for raw_line in join_git_config_continuations(&text) {
            let mut rem = raw_line.trim();
            while rem.starts_with('[') {
                let Some((header, rest)) = split_section_header(rem) else {
                    break;
                };
                if let Some(name) = extract_filter_name(header)
                    && !names.iter().any(|n| n == &name)
                {
                    names.push(name);
                }
                rem = rest.trim();
            }
        }
    }
    names
}

/// Inspects repo-local `.git/config` (including worktree/commondir configs) for dangerous host
/// command-execution directives that an untrusted repo or compromised agent could plant.
pub(crate) fn check_repo_git_config_safe(root: &Path) -> anyhow::Result<()> {
    let cfg_paths = repo_git_config_paths(root)?;
    for cfg_path in cfg_paths {
        let Some(text) = read_git_config_bounded(&cfg_path)? else {
            continue;
        };
        let mut section_full = String::new();
        let mut section_base = String::new();
        for raw_line in join_git_config_continuations(&text) {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let mut rem = line;
            while rem.starts_with('[') {
                let Some((header, remainder)) = split_section_header(rem) else {
                    bail!(
                        "Refusing to run host git: malformed section header in {}.",
                        cfg_path.display()
                    );
                };
                section_full = if let Some((sec, rest)) =
                    header.trim().split_once(|c: char| c.is_ascii_whitespace())
                    && let Some(quoted) = rest.trim().strip_prefix('"').and_then(|s| s.strip_suffix('"'))
                {
                    format!(
                        "{} \"{}\"",
                        sec.to_ascii_lowercase(),
                        unescape_git_subsection(quoted).to_ascii_lowercase()
                    )
                } else {
                    header.trim().to_ascii_lowercase()
                };
                section_base = base_section_name(header);
                if section_base == "include" || section_base == "includeif" {
                    bail!(
                        "Refusing to run host git: repo-local .git/config contains an untrusted `[{header}]` directive."
                    );
                }
                if section_base == "filter" && extract_filter_name(header).is_none() {
                    bail!(
                        "Refusing to run host git: repo-local .git/config contains an unrecognized `[{header}]` filter section."
                    );
                }
                rem = remainder.trim();
            }
            if rem.is_empty() || rem.starts_with('#') || rem.starts_with(';') {
                continue;
            }
            let directive = rem;
            let (raw_k, raw_v) = match directive.split_once('=') {
                Some((k, v)) => (k, v),
                // Git config treats a bare key without `=` as boolean `true` (e.g. `[core]\n\tbare`).
                None => (directive, "true"),
            };
            let key = raw_k.trim().to_ascii_lowercase();
            // Unquote Git config values (concatenating adjacent quoted/unquoted segments like `"ex"t::`).
            let val: String = {
                let mut out = String::with_capacity(raw_v.len());
                let mut in_quote = false;
                let mut escaped = false;
                for ch in raw_v.trim().chars() {
                    if escaped {
                        out.push(ch.to_ascii_lowercase());
                        escaped = false;
                        continue;
                    }
                    match ch {
                        '\\' => escaped = true,
                        '"' => in_quote = !in_quote,
                        '#' | ';' if !in_quote => break,
                        other => out.push(other.to_ascii_lowercase()),
                    }
                }
                out.trim().to_string()
            };
            let full = format!("{section_full}.{key}");
            let is_unsafe = matches!(
                key.as_str(),
                "sshcommand"
                    | "askpass"
                    | "gitproxy"
                    | "fsmonitor"
                    | "hookspath"
                    | "pager"
                    | "alternaterefscommand"
            ) || (section_base == "ssh" && key == "variant")
                || (section_base == "gpg"
                    && matches!(key.as_str(), "program" | "defaultkeycommand"))
                || section_base == "hook"
                || section_base == "alias"
                || (section_base == "credential" && key == "helper")
                || (section_base == "protocol"
                    && key == "allow"
                    && !matches!(val.as_str(), "never" | "user"))
                || (section_base == "remote"
                    && matches!(
                        key.as_str(),
                        "uploadpack" | "receivepack" | "push" | "pushurl" | "proxy" | "proxyauthmethod"
                    ))
                || (section_base == "url"
                    && matches!(key.as_str(), "insteadof" | "pushinsteadof"))
                || (section_base == "push" && key == "default")
                || (section_base == "http"
                    && matches!(key.as_str(), "proxy" | "extraheader" | "sslverify"))
                || (section_base == "core"
                    && matches!(key.as_str(), "editor" | "worktree" | "attributesfile"))
                || (section_base == "core" && key == "bare" && !matches!(val.as_str(), "false" | "no" | "off" | "0"))
                || (section_base == "sequence" && key == "editor")
                || (section_base == "diff"
                    && matches!(key.as_str(), "command" | "textconv" | "external"))
                || (section_base == "merge" && key == "driver")
                || val.contains("ext::")
                || section_full.contains("ext::");
            if is_unsafe {
                bail!(
                    "Refusing to run host git: repo-local .git/config sets potentially unsafe `{full}`."
                );
            }
        }
    }
    Ok(())
}

/// Validates that running an unhardened host `git worktree add` (inside `entropy`, which does not
/// inject `GIT_CONFIG_*` hook/filter overrides) cannot execute attacker-controlled hooks or filters
/// from repo-local `.git` metadata.
pub(crate) fn check_repo_safe_for_unhardened_worktree(root: &Path) -> anyhow::Result<()> {
    check_repo_git_config_safe(root)?;
    let filters = repo_filter_names(root);
    if !filters.is_empty() {
        bail!(
            "Refusing to create worktree sub-agent: repo-local .git/config defines `[filter]` section(s) ({}) that cannot be disabled during worktree checkout.",
            filters.join(", ")
        );
    }
    let cfg_paths = repo_git_config_paths(root)?;
    let mut git_dirs: Vec<PathBuf> = Vec::new();
    for cfg in cfg_paths {
        if let Some(dir) = cfg.parent().map(Path::to_path_buf)
            && !git_dirs.iter().any(|existing| existing == &dir)
        {
            git_dirs.push(dir);
        }
    }
    for git_dir in git_dirs {
        let hooks_dir = git_dir.join("hooks");
        let meta = match std::fs::symlink_metadata(&hooks_dir) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("inspecting {}", hooks_dir.display())),
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            bail!(
                "Refusing to create worktree sub-agent: {} is not a regular directory.",
                hooks_dir.display()
            );
        }
        for entry in std::fs::read_dir(&hooks_dir)
            .with_context(|| format!("reading {}", hooks_dir.display()))?
        {
            let entry = entry.with_context(|| format!("reading entry in {}", hooks_dir.display()))?;
            let file_type = entry
                .file_type()
                .with_context(|| format!("inspecting {}", entry.path().display()))?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if file_type.is_symlink() || !file_type.is_file() || !name_str.ends_with(".sample") {
                bail!(
                    "Refusing to create worktree sub-agent: active hook `{name_str}` in {} could execute unsandboxed on the host.",
                    hooks_dir.display()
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
        ("diff.mnemonicPrefix".into(), "false".into()),
        ("diff.noprefix".into(), "false".into()),
        ("core.quotePath".into(), "false".into()),
    ];
    if isolate_global {
        pairs.extend([
            ("core.autocrlf".into(), "false".into()),
            ("commit.gpgsign".into(), "false".into()),
            ("gpg.program".into(), "false".into()),
            ("gpg.ssh.defaultKeyCommand".into(), String::new()),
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
    let mut env = Vec::with_capacity(pairs.len() * 2 + 4);
    env.push(("GIT_LITERAL_PATHSPECS".into(), "1".into()));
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
    wait_output_bounded(child, program, args, timeout).await
}

async fn wait_output_bounded(
    mut child: tokio::process::Child,
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> anyhow::Result<std::process::Output> {
    const MAX_STDOUT_BYTES: u64 = 8 * 1024 * 1024;
    const MAX_STDERR_BYTES: u64 = 512 * 1024;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let read_fut = async {
        use tokio::io::AsyncReadExt;
        let read_out = async {
            let mut buf = Vec::new();
            if let Some(mut pipe) = stdout_pipe {
                let mut limited = (&mut pipe).take(MAX_STDOUT_BYTES);
                let _ = limited.read_to_end(&mut buf).await;
                // Drain any excess bytes past the cap so the child finishes with its true exit
                // status instead of dying with SIGPIPE.
                let _ = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await;
            }
            buf
        };
        let read_err = async {
            let mut buf = Vec::new();
            if let Some(mut pipe) = stderr_pipe {
                let mut limited = (&mut pipe).take(MAX_STDERR_BYTES);
                let _ = limited.read_to_end(&mut buf).await;
                let _ = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await;
            }
            buf
        };
        let (stdout, stderr) = tokio::join!(read_out, read_err);
        let status = child.wait().await?;
        Ok::<std::process::Output, std::io::Error>(std::process::Output { status, stdout, stderr })
    };
    tokio::time::timeout(timeout, read_fut)
        .await
        .with_context(|| format!("`{program} {}` timed out", args.join(" ")))?
        .with_context(|| format!("waiting for `{program}`"))
}

/// Unescapes a Git C-quoted path (e.g. `"caf\303\251/.env"` -> `café/.env`), matching Git's
/// `unquote_c_style`. Unquoted paths are returned verbatim.
pub(crate) fn unescape_git_c_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let bytes = inner.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 1;
                match bytes[i] {
                    b'a' => { out.push(0x07); i += 1; }
                    b'b' => { out.push(0x08); i += 1; }
                    b'f' => { out.push(0x0c); i += 1; }
                    b'n' => { out.push(b'\n'); i += 1; }
                    b'r' => { out.push(b'\r'); i += 1; }
                    b't' => { out.push(b'\t'); i += 1; }
                    b'v' => { out.push(0x0b); i += 1; }
                    b'\\' => { out.push(b'\\'); i += 1; }
                    b'"' => { out.push(b'"'); i += 1; }
                    b'0'..=b'7' => {
                        let mut val: u16 = 0;
                        let mut count = 0;
                        while i < bytes.len() && count < 3 && (b'0'..=b'7').contains(&bytes[i]) {
                            val = (val << 3) | u16::from(bytes[i] - b'0');
                            i += 1;
                            count += 1;
                        }
                        out.push((val & 0xff) as u8);
                    }
                    other => { out.push(other); i += 1; }
                }
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    } else {
        trimmed.to_string()
    }
}

fn build_hardened_git_command(
    root: &Path,
    git_bin: &Path,
    login_path: &str,
    hardened_env: &[(String, String)],
    args: &[&str],
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(git_bin);
    cmd.current_dir(root)
        .env("PATH", login_path)
        .env("GIT_TERMINAL_PROMPT", "0");
    for var in [
        "GIT_EXTERNAL_DIFF",
        "GIT_SSH",
        "GIT_SSH_COMMAND",
        "GIT_ASKPASS",
        "GIT_CONFIG_PARAMETERS",
        "GIT_DIR",
        "GIT_WORK_TREE",
    ] {
        cmd.env_remove(var);
    }
    for (k, v) in hardened_env {
        cmd.env(k, v);
    }
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    cmd
}

/// Returns all dirty, staged, renamed/copied (both old and new), and untracked file paths in
/// `root` using NUL-delimited `--porcelain=v2 --untracked-files=all -z` so untracked directories
/// are expanded and rename/copy source paths are preserved without C-quoting ambiguity.
pub(crate) async fn dirty_paths_for_policy_check(root: &Path) -> anyhow::Result<Vec<String>> {
    check_repo_git_config_safe(root)?;
    let hardened_env = hardened_git_config_env(root, true);
    let git_bin = resolve_program("git").unwrap_or_else(|| PathBuf::from("git"));
    let login_path = superviser_core::sandbox::seatbelt::login_path();

    let mut cmd = build_hardened_git_command(
        root,
        &git_bin,
        &login_path,
        &hardened_env,
        &[
            "status",
            "--porcelain=v2",
            "--untracked-files=all",
            "--ignore-submodules=all",
            "-z",
        ],
    );

    let out = tokio::time::timeout(GIT_TIMEOUT, cmd.output())
        .await
        .context("git status policy check timed out")?
        .context("running git status for policy check")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("git status failed during path policy check: {err}");
    }

    let mut paths = Vec::new();
    let mut records = out.stdout.split(|&b| b == 0);
    while let Some(rec) = records.next() {
        if rec.is_empty() {
            continue;
        }
        let s = String::from_utf8_lossy(rec);
        if let Some(rest) = s.strip_prefix("1 ") {
            if let Some(path) = nth_space_tail(rest, 7) {
                paths.push(path.to_string());
            }
        } else if let Some(rest) = s.strip_prefix("2 ") {
            if let Some(path) = nth_space_tail(rest, 8) {
                paths.push(path.to_string());
            }
            if let Some(orig) = records.next()
                && !orig.is_empty()
            {
                paths.push(String::from_utf8_lossy(orig).into_owned());
            }
        } else if let Some(rest) = s.strip_prefix("u ") {
            if let Some(path) = nth_space_tail(rest, 9) {
                paths.push(path.to_string());
            }
        } else if let Some(rest) = s.strip_prefix("? ")
            && !rest.is_empty()
        {
            paths.push(rest.to_string());
        }
    }
    Ok(paths)
}

fn nth_space_tail(s: &str, spaces_to_skip: usize) -> Option<&str> {
    let mut idx = 0;
    for _ in 0..spaces_to_skip {
        let pos = s[idx..].find(' ')?;
        idx += pos + 1;
    }
    let tail = &s[idx..];
    (!tail.is_empty()).then_some(tail)
}

/// Uses Git's own hardened `git apply --numstat -z` parser plus header inspection with full
/// C-unescaping to enumerate every path touched (modified, added, deleted, renamed, or copied)
/// by `patch_path`.
pub(crate) async fn patch_touched_paths_hardened(
    root: &Path,
    patch_path: &Path,
) -> anyhow::Result<Vec<String>> {
    check_repo_git_config_safe(root)?;
    let patch_str = patch_path
        .to_str()
        .context("worktree patch path is not valid UTF-8")?;
    let hardened_env = hardened_git_config_env(root, true);
    let git_bin = resolve_program("git").unwrap_or_else(|| PathBuf::from("git"));
    let login_path = superviser_core::sandbox::seatbelt::login_path();

    let mut cmd = build_hardened_git_command(
        root,
        &git_bin,
        &login_path,
        &hardened_env,
        &["apply", "--numstat", "-z", "--", patch_str],
    );

    let out = tokio::time::timeout(GIT_TIMEOUT, cmd.output())
        .await
        .context("git apply --numstat timed out")?
        .context("running git apply --numstat")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("git apply --numstat failed: {err}");
    }

    let mut paths: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut push_unique = |p: String| {
        if !p.is_empty() && p != "/dev/null" && seen.insert(p.clone()) {
            paths.push(p);
        }
    };

    let mut recs = out.stdout.split(|&b| b == 0);
    while let Some(rec) = recs.next() {
        if rec.is_empty() {
            continue;
        }
        let s = String::from_utf8_lossy(rec);
        let mut tabs = s.splitn(3, '\t');
        let _add = tabs.next();
        let _del = tabs.next();
        if let Some(p) = tabs.next() {
            if p.is_empty() {
                if let Some(old_p) = recs.next() {
                    push_unique(String::from_utf8_lossy(old_p).into_owned());
                }
                if let Some(new_p) = recs.next() {
                    push_unique(String::from_utf8_lossy(new_p).into_owned());
                }
            } else {
                push_unique(p.to_string());
            }
        }
    }

    if let Ok(bytes) = tokio::fs::read(patch_path).await {
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            for prefix in ["rename from ", "rename to ", "copy from ", "copy to "] {
                if let Some(rest) = line.strip_prefix(prefix) {
                    push_unique(unescape_git_c_path(rest));
                }
            }
            for prefix in ["--- ", "+++ "] {
                if let Some(rest) = line.strip_prefix(prefix) {
                    let raw = rest.split('\t').next().unwrap_or(rest).trim();
                    let unescaped = unescape_git_c_path(raw);
                    let stripped = unescaped
                        .strip_prefix("a/")
                        .or_else(|| unescaped.strip_prefix("b/"))
                        .unwrap_or(&unescaped);
                    if stripped != "/dev/null" {
                        push_unique(stripped.to_string());
                    }
                }
            }
        }
    }

    Ok(paths)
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
    let git_bin = resolve_program("git").unwrap_or_else(|| PathBuf::from("git"));
    let login_path = superviser_core::sandbox::seatbelt::login_path();

    let run_hardened_git = |args: &[&str]| {
        build_hardened_git_command(root, &git_bin, &login_path, &hardened_env, args)
    };

    let check = tokio::time::timeout(
        GIT_TIMEOUT,
        run_hardened_git(&["apply", "--check", "--", patch_str]).output(),
    )
    .await
    .context("git apply --check timed out")?
    .context("running git apply --check")?;

    let stat = tokio::time::timeout(
        GIT_TIMEOUT,
        run_hardened_git(&["apply", "--stat", "--", patch_str]).output(),
    )
    .await
    .context("git apply --stat timed out")?
    .context("running git apply --stat")?;
    let summary = String::from_utf8_lossy(&stat.stdout).trim().to_string();

    if check.status.success() {
        let apply = tokio::time::timeout(
            GIT_TIMEOUT,
            run_hardened_git(&["apply", "--", patch_str]).output(),
        )
        .await
        .context("git apply timed out")?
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
        let three_way = tokio::time::timeout(
            GIT_TIMEOUT,
            run_hardened_git(&["apply", "--3way", "--", patch_str]).output(),
        )
        .await
        .context("git apply --3way timed out")?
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

/// Returns `true` when the GitHub CLI (`gh`) binary is available on the host PATH.
pub fn gh_available() -> bool {
    find_program("gh")
}

/// Fast local-only Git status for `root` (no network calls).
pub async fn status(root: &Path) -> GitStatus {
    if !root.is_dir() {
        return GitStatus::default();
    }
    let Ok(porcelain) = run_output(
        "git",
        &["status", "--porcelain=v2", "--branch", "--ignore-submodules=all"],
        root,
        Duration::from_secs(10),
    )
    .await
    else {
        return GitStatus::default();
    };
    if !porcelain.status.success() {
        return GitStatus::default();
    }

    let mut st = parse_porcelain_v2(&String::from_utf8_lossy(&porcelain.stdout));
    st.is_repo = true;
    st.gh_available = find_program("gh");
    let has_dirty = !st.dirty_files.is_empty();
    let gh_avail = st.gh_available;

    let numstat_fut = async {
        if !has_dirty {
            return None;
        }
        run_output(
            "git",
            &["diff", "--numstat", "HEAD", "--ignore-submodules=all"],
            root,
            Duration::from_secs(5),
        )
        .await
        .ok()
        .filter(|o| o.status.success())
    };
    let remote_fut = run_output("git", &["remote"], root, Duration::from_secs(5));
    let identity_fut = read_git_identity(Some(root));
    let gh_auth_fut = async {
        if gh_avail {
            check_gh_authenticated_cached(Some(root)).await
        } else {
            false
        }
    };

    let (numstat_opt, remote_res, (user_name, user_email), gh_auth) =
        tokio::join!(numstat_fut, remote_fut, identity_fut, gh_auth_fut);

    if let Some(numstat) = numstat_opt {
        let (added, removed) = parse_numstat(&String::from_utf8_lossy(&numstat.stdout));
        st.total_added = added;
        st.total_removed = removed;
    }
    st.has_remote =
        remote_res.is_ok_and(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty());
    st.git_identity_configured = user_name.is_some() && user_email.is_some();
    st.gh_authenticated = gh_auth;
    st
}

/// Cached variant of [`check_gh_authenticated`] (30s TTL) so rapid Git status refreshes don't
/// spawn the Go `gh` binary repeatedly.
async fn check_gh_authenticated_cached(cwd: Option<&Path>) -> bool {
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;
    static CACHE: OnceLock<Mutex<Option<(Instant, bool)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((at, authed)) = *guard
        && at.elapsed() < Duration::from_secs(30)
    {
        return authed;
    }
    let authed = check_gh_authenticated(cwd).await;
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now(), authed));
    }
    authed
}

/// Fast local check for whether `gh` has a stored GitHub token (no network calls; never logs tokens).
async fn check_gh_authenticated(cwd: Option<&Path>) -> bool {
    let dir = cwd.map(Path::to_path_buf).unwrap_or_else(std::env::temp_dir);
    let Ok(out) = run_output("gh", &["auth", "token"], &dir, Duration::from_secs(5)).await else {
        return false;
    };
    out.status.success() && out.stdout.iter().any(|b| !b.is_ascii_whitespace())
}

/// Reads effective `user.name` and `user.email` from Git config in a single subprocess call.
async fn read_git_identity(cwd: Option<&Path>) -> (Option<String>, Option<String>) {
    let dir = cwd.map(Path::to_path_buf).unwrap_or_else(std::env::temp_dir);
    let args: &[&str] = if cwd.is_some() {
        &["config", "--get-regexp", "^user\\.(name|email)$"]
    } else {
        &["config", "--global", "--get-regexp", "^user\\.(name|email)$"]
    };
    let Ok(out) = run_output("git", args, &dir, Duration::from_secs(5)).await else {
        return (None, None);
    };
    if !out.status.success() {
        return (None, None);
    }
    let mut name: Option<String> = None;
    let mut email: Option<String> = None;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some((key, val)) = line.split_once(' ') {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                continue;
            }
            if key.eq_ignore_ascii_case("user.name") {
                name = Some(trimmed.to_string());
            } else if key.eq_ignore_ascii_case("user.email") {
                email = Some(trimmed.to_string());
            }
        }
    }
    (name, email)
}

/// Extracts the public GitHub username for `github.com` from `gh`'s `hosts.yml` (never touches tokens).
pub fn parse_gh_hosts_username(contents: &str) -> Option<String> {
    let mut in_github = false;
    for raw in contents.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw.len() - raw.trim_start_matches([' ', '\t']).len();
        if indent == 0 {
            in_github = trimmed == "github.com:" || trimmed.starts_with("github.com:");
            continue;
        }
        if in_github
            && let Some(rest) = trimmed.strip_prefix("user:")
        {
            let user = rest.trim().trim_matches(['"', '\'']).trim();
            if !user.is_empty() {
                return Some(user.to_string());
            }
        }
    }
    None
}

fn read_gh_username() -> Option<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let cfg_dir = std::env::var_os("GH_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config/gh"));
    let text = std::fs::read_to_string(cfg_dir.join("hosts.yml")).ok()?;
    parse_gh_hosts_username(&text)
}

/// Probes local Git installation, global author identity, and GitHub CLI login state.
pub async fn setup_status(root: Option<&Path>) -> GitSetupStatus {
    let git_installed = find_program("git");
    let gh_installed = find_program("gh");
    let brew_installed = find_program("brew");
    let (git_user_name, git_user_email) = if git_installed {
        read_git_identity(root).await
    } else {
        (None, None)
    };
    let gh_authenticated = if gh_installed {
        check_gh_authenticated(root).await
    } else {
        false
    };
    let gh_username = if gh_authenticated {
        read_gh_username()
    } else {
        None
    };
    GitSetupStatus {
        git_installed,
        git_user_name,
        git_user_email,
        gh_installed,
        gh_authenticated,
        gh_username,
        brew_installed,
    }
}

/// Saves global `user.name` and `user.email` in `~/.gitconfig` so new users can commit right away.
pub async fn set_global_identity(name: &str, email: &str) -> anyhow::Result<()> {
    let name = name.trim();
    let email = email.trim();
    if name.is_empty() {
        bail!("Enter your name first.");
    }
    if email.is_empty() || !email.contains('@') {
        bail!("Enter a valid email address.");
    }
    if name.contains(['\n', '\r']) || email.contains(['\n', '\r']) {
        bail!("Name and email must be single lines.");
    }
    let cwd = std::env::temp_dir();
    let out_name = run_output(
        "git",
        &["config", "--global", "--", "user.name", name],
        &cwd,
        Duration::from_secs(10),
    )
    .await?;
    if !out_name.status.success() {
        let stderr = String::from_utf8_lossy(&out_name.stderr).trim().to_string();
        bail!(
            "Could not save git user.name: {}",
            if stderr.is_empty() { "git config failed" } else { &stderr }
        );
    }
    let out_email = run_output(
        "git",
        &["config", "--global", "--", "user.email", email],
        &cwd,
        Duration::from_secs(10),
    )
    .await?;
    if !out_email.status.success() {
        let stderr = String::from_utf8_lossy(&out_email.stderr).trim().to_string();
        bail!(
            "Could not save git user.email: {}",
            if stderr.is_empty() { "git config failed" } else { &stderr }
        );
    }
    Ok(())
}

fn shell_quote_single(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Opens macOS Terminal running an interactive helper script (matching `providers::launch_login`).
fn launch_terminal_command(
    paths: &superviser_core::paths::Paths,
    filename: &str,
    script_body: &str,
) -> anyhow::Result<()> {
    if !cfg!(target_os = "macos") {
        bail!("Interactive Terminal setup is currently supported on macOS.");
    }
    let script = paths.data.join("sandbox").join(filename);
    superviser_core::paths::write_private(&script, script_body.as_bytes())?;
    #[cfg(unix)]
    std::fs::set_permissions(
        &script,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )?;
    let status = std::process::Command::new("/usr/bin/open")
        .args(["-a", "Terminal"])
        .arg(&script)
        .status()
        .context("launching macOS Terminal")?;
    anyhow::ensure!(status.success(), "Terminal didn't open");
    Ok(())
}

/// Opens Terminal running `gh auth login --web` so beginners can sign in to GitHub in their browser.
pub fn launch_gh_login(paths: &superviser_core::paths::Paths) -> anyhow::Result<()> {
    let gh = resolve_program("gh")
        .ok_or_else(|| anyhow::anyhow!("GitHub CLI (`gh`) is not installed yet."))?;
    let gh_q = shell_quote_single(&gh.display().to_string());
    let body = format!(
        "#!/bin/bash\n\
         clear\n\
         echo \"=== Sign in to GitHub for Agent Superviser ===\"\n\
         echo\n\
         echo \"This opens github.com in your browser so you can authorize GitHub CLI (gh).\"\n\
         echo \"Your credentials stay in your macOS Keychain — never inside the agent sandbox.\"\n\
         echo\n\
         {gh_q} auth login --hostname github.com --git-protocol https --web\n\
         echo\n\
         echo \"All set! Return to Agent Superviser and click Check again.\"\n\
         read -r -p \"Press Return to close this window...\" _\n"
    );
    launch_terminal_command(paths, "gh-login.command", &body)
}

/// Opens Terminal to install GitHub CLI via Homebrew (`brew install gh`) and then run `gh auth login`.
pub fn launch_gh_install(paths: &superviser_core::paths::Paths) -> anyhow::Result<()> {
    let brew = resolve_program("brew")
        .ok_or_else(|| anyhow::anyhow!("Homebrew (`brew`) was not found on PATH."))?;
    let brew_q = shell_quote_single(&brew.display().to_string());
    let body = format!(
        "#!/bin/bash\n\
         clear\n\
         echo \"=== Install GitHub CLI (gh) ===\"\n\
         echo\n\
         {brew_q} install gh && gh auth login --hostname github.com --git-protocol https --web\n\
         echo\n\
         echo \"Return to Agent Superviser and click Check again.\"\n\
         read -r -p \"Press Return to close this window...\" _\n"
    );
    launch_terminal_command(paths, "gh-install.command", &body)
}

/// Triggers Apple's Command Line Tools installer (`xcode-select --install`) on macOS when `git` is missing.
pub fn launch_git_install() -> anyhow::Result<()> {
    if cfg!(target_os = "macos") {
        let mut child = std::process::Command::new("/usr/bin/xcode-select")
            .arg("--install")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .context("starting xcode-select --install")?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    } else {
        crate::files::open_url("https://git-scm.com/downloads")
            .map_err(|e| anyhow::anyhow!("opening git-scm.com: {e}"))
    }
}

fn parse_numstat(output: &str) -> (usize, usize) {
    let mut added = 0usize;
    let mut removed = 0usize;
    for line in output.lines() {
        let mut parts = line.split('\t');
        let a = parts.next().and_then(|s| s.trim().parse::<usize>().ok()).unwrap_or(0);
        let r = parts.next().and_then(|s| s.trim().parse::<usize>().ok()).unwrap_or(0);
        added = added.saturating_add(a);
        removed = removed.saturating_add(r);
    }
    (added, removed)
}

/// Validates a user- or AI-supplied Git branch name against option injection and illegal ref syntax.
pub fn validate_branch_name(name: &str) -> anyhow::Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("Enter a branch name first.");
    }
    if trimmed.starts_with('-')
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.ends_with('.')
        || trimmed.ends_with(".lock")
        || trimmed.contains("..")
        || trimmed.contains("//")
        || trimmed.contains("@{")
        || trimmed.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
    {
        bail!("Invalid Git branch name `{trimmed}`.");
    }
    Ok(trimmed.to_string())
}

/// Converts a free-form prompt or commit subject into a clean lowercase branch slug (e.g.
/// `"Fix login redirect!"` → `"fix-login-redirect"`).
pub fn slugify_branch_name(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in input.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 36 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "work".into()
    } else {
        trimmed
    }
}

const STARTER_GITIGNORE: &str = "\
# macOS
.DS_Store

# Dependencies & build artifacts
node_modules/
target/
dist/
build/
.venv/
__pycache__/
*.pyc

# Local environment secrets
.env
.env.local
";

/// Initializes a new Git repository (`main` branch) in `root`, optionally writing a sensible
/// starter `.gitignore` (if none exists) and making an initial commit when files are present.
pub async fn init_repo(
    root: &Path,
    create_gitignore: bool,
    initial_commit: bool,
) -> anyhow::Result<String> {
    if !root.is_dir() {
        bail!("Project folder does not exist.");
    }
    let existing = status(root).await;
    if existing.is_repo {
        return Ok("This folder is already a Git repository.".into());
    }
    let init = run_output("git", &["init", "-b", "main"], root, GIT_TIMEOUT).await?;
    if !init.status.success() {
        let fallback = run_output("git", &["init"], root, GIT_TIMEOUT).await?;
        if !fallback.status.success() {
            let err = String::from_utf8_lossy(&fallback.stderr).trim().to_string();
            bail!("git init failed: {err}");
        }
    }
    let gitignore_path = root.join(".gitignore");
    let wrote_ignore = if create_gitignore {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&gitignore_path)
        {
            Ok(mut f) => {
                std::io::Write::write_all(&mut f, STARTER_GITIGNORE.as_bytes())
                    .with_context(|| format!("writing {}", gitignore_path.display()))?;
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
            Err(e) => {
                return Err(e).with_context(|| format!("writing {}", gitignore_path.display()));
            }
        }
    } else {
        false
    };
    if initial_commit {
        let st = status(root).await;
        if !st.dirty_files.is_empty() {
            let _ = commit(root, "Initial commit", true).await;
        }
    }
    if wrote_ignore {
        Ok("Initialized Git repository on `main` with a starter .gitignore.".into())
    } else {
        Ok("Initialized Git repository on `main`.".into())
    }
}

/// Lists local branches sorted by most recently committed first.
pub async fn list_branches(root: &Path) -> anyhow::Result<Vec<BranchInfo>> {
    let out = run_output(
        "git",
        &[
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(HEAD)\t%(refname:short)",
            "refs/heads",
        ],
        root,
        Duration::from_secs(10),
    )
    .await?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("Listing branches failed: {err}");
    }
    let mut branches = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some((head, name)) = line.split_once('\t') else {
            continue;
        };
        let name = name.trim();
        if !name.is_empty() {
            branches.push(BranchInfo {
                name: name.to_string(),
                is_current: head.trim() == "*",
            });
        }
    }
    Ok(branches)
}

/// Switches to an existing branch, or creates and switches to a new branch when `create_new` is true.
pub async fn checkout_branch(
    root: &Path,
    branch: &str,
    create_new: bool,
) -> anyhow::Result<String> {
    let branch = validate_branch_name(branch)?;
    // Use `git switch` rather than `git checkout` so a nonexistent branch name matching a
    // tracked filename (e.g. `Cargo.toml`) can never be interpreted as a pathspec and revert edits.
    let args: Vec<&str> = if create_new {
        vec!["switch", "-c", &branch]
    } else {
        vec!["switch", &branch]
    };
    let out = run_output("git", &args, root, GIT_TIMEOUT).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("git switch failed: {stderr}");
    }
    Ok(branch)
}

/// Fast-forward pulls updates from upstream (`git pull --ff-only`).
pub async fn pull_ff(root: &Path) -> anyhow::Result<String> {
    let out = run_output("git", &["pull", "--ff-only"], root, GIT_TIMEOUT).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("git pull failed: {stderr}");
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(if stdout.is_empty() {
        "Pulled latest changes.".into()
    } else {
        stdout
    })
}

/// Safely discards uncommitted changes to a single project-relative path (restoring tracked files
/// with `git checkout --`, removing staged-only new files with `git rm -f --`, or removing an
/// untracked file strictly inside `root` without traversing symlinks or touching `.git`).
pub async fn discard_file(root: &Path, rel_path: &str) -> anyhow::Result<()> {
    let rel_trimmed = rel_path.trim();
    if rel_trimmed.is_empty() || rel_trimmed.starts_with(':') {
        bail!("Refusing invalid file path `{rel_trimmed}`.");
    }
    let is_git_metadata_component = |os: &std::ffi::OsStr| -> bool {
        let s = os.to_string_lossy();
        let trimmed = s.trim_end_matches(['.', ' ']);
        s.eq_ignore_ascii_case(".git") || trimmed.eq_ignore_ascii_case(".git")
    };
    let rel = Path::new(rel_trimmed);
    let mut rel_components: Vec<&std::ffi::OsStr> = Vec::new();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(part) => {
                if is_git_metadata_component(part) {
                    bail!("Refusing to discard Git metadata path `{rel_trimmed}`.");
                }
                rel_components.push(part);
            }
            _ => bail!("Refusing invalid file path `{rel_trimmed}`."),
        }
    }
    if rel_components.is_empty() {
        bail!("Refusing invalid file path `{rel_trimmed}`.");
    }

    let root_canon = std::fs::canonicalize(root).context("resolving repository root")?;
    // Walk parent directories from `root_canon` refusing any symlinked parent so neither
    // regular files nor symlinks can be unlinked outside `root`.
    let mut cur = root_canon.clone();
    if let Some((_, parents)) = rel_components.split_last() {
        for parent_comp in parents {
            cur.push(parent_comp);
            match std::fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        bail!("Refusing to discard path through symlinked parent `{}`.", cur.display());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(e.into()),
            }
        }
    }

    let target = root_canon.join(rel);
    let target_meta = match std::fs::symlink_metadata(&target) {
        Ok(meta) => {
            if !meta.file_type().is_symlink() {
                let target_canon = std::fs::canonicalize(&target)?;
                if !target_canon.starts_with(&root_canon) || target_canon == root_canon {
                    bail!("Refusing to discard path outside the repository.");
                }
                if let Ok(canon_rel) = target_canon.strip_prefix(&root_canon)
                    && canon_rel.components().any(|c| match c {
                        std::path::Component::Normal(part) => is_git_metadata_component(part),
                        _ => false,
                    })
                {
                    bail!("Refusing to discard Git metadata path `{rel_trimmed}`.");
                }
            }
            Some(meta)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };

    // Check HEAD first (before `ls-files`) so committed files whose deletion was staged
    // (`git rm` / `git rm --cached`) are also restored from HEAD instead of being dropped.
    // Note: `git ls-tree` has no `--error-unmatch` flag, so check non-empty stdout.
    let in_head = run_output(
        "git",
        &["ls-tree", "-r", "-z", "--name-only", "HEAD", "--", rel_trimmed],
        root,
        Duration::from_secs(5),
    )
    .await
    .is_ok_and(|o| o.status.success() && !o.stdout.is_empty());

    if in_head {
        // `git checkout HEAD -- <path>` atomically restores both the index and working tree.
        let out = run_output("git", &["checkout", "HEAD", "--", rel_trimmed], root, GIT_TIMEOUT).await?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            bail!("Couldn't discard `{rel_trimmed}`: {stderr}");
        }
        return Ok(());
    }

    let tracked = run_output(
        "git",
        &["ls-files", "--error-unmatch", "--", rel_trimmed],
        root,
        Duration::from_secs(5),
    )
    .await
    .is_ok_and(|o| o.status.success());

    if tracked {
        // Newly staged file not present in HEAD: remove from index and working tree.
        let out = run_output("git", &["rm", "-f", "--", rel_trimmed], root, GIT_TIMEOUT).await?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            bail!("Couldn't discard newly staged `{rel_trimmed}`: {stderr}");
        }
    } else if let Some(meta) = target_meta {
        if meta.is_dir() && !meta.file_type().is_symlink() {
            tokio::fs::remove_dir_all(&target).await?;
        } else {
            tokio::fs::remove_file(&target).await?;
        }
    }
    Ok(())
}

/// Stages either all changes (`files: None`) or only the selected relative paths (`files: Some(...)`)
/// and commits with `message`.
pub async fn commit_selected(
    root: &Path,
    message: &str,
    files: Option<&[String]>,
) -> anyhow::Result<CommitResult> {
    let Some(paths) = files else {
        return commit(root, message, true).await;
    };
    if paths.is_empty() {
        bail!("Select at least one file to commit.");
    }
    let message = message.trim();
    if message.is_empty() {
        bail!("Enter a commit message first.");
    }
    let has_head = run_output(
        "git",
        &["rev-parse", "--verify", "--quiet", "HEAD"],
        root,
        Duration::from_secs(5),
    )
    .await
    .is_ok_and(|o| o.status.success());
    let reset_out = if has_head {
        run_output("git", &["reset"], root, GIT_TIMEOUT).await?
    } else {
        run_output("git", &["read-tree", "--empty"], root, GIT_TIMEOUT).await?
    };
    if !reset_out.status.success() {
        let err = String::from_utf8_lossy(&reset_out.stderr).trim().to_string();
        bail!("Failed to clear Git staging area before selective commit: {err}");
    }
    let mut add_args: Vec<&str> = Vec::with_capacity(paths.len() + 2);
    add_args.push("add");
    add_args.push("--");
    for p in paths {
        let trimmed = p.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            bail!("Refusing invalid file path `{trimmed}`.");
        }
        add_args.push(p.as_str());
    }
    let add = run_output("git", &add_args, root, GIT_TIMEOUT).await?;
    if !add.status.success() {
        let err = String::from_utf8_lossy(&add.stderr).trim().to_string();
        bail!("git add failed: {err}");
    }
    commit(root, message, false).await
}

/// Validates a GitHub username suitable for `gh auth token --user <account>`.
pub fn validate_gh_account(account: &str) -> anyhow::Result<String> {
    let trimmed = account.trim().trim_start_matches('@');
    if trimmed.is_empty()
        || trimmed.len() > 39
        || trimmed.starts_with('-')
        || trimmed.ends_with('-')
        || !trimmed.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        bail!("Invalid GitHub username `{trimmed}`.");
    }
    Ok(trimmed.to_string())
}

/// Parses logged-in GitHub account usernames from `gh auth status` output.
pub fn parse_gh_auth_accounts(status_output: &str) -> Vec<String> {
    let mut accounts = Vec::new();
    for line in status_output.lines() {
        if let Some(idx) = line.find("account ") {
            let after = &line[idx + "account ".len()..];
            let user = after
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
            if !user.is_empty()
                && validate_gh_account(user).is_ok()
                && !accounts.iter().any(|u: &String| u.eq_ignore_ascii_case(user))
            {
                accounts.push(user.to_string());
            }
        }
    }
    accounts
}

async fn resolve_gh_token_for_account(account: &str, cwd: &Path) -> anyhow::Result<String> {
    let user = validate_gh_account(account)?;
    let out = run_output("gh", &["auth", "token", "--user", &user], cwd, GH_TIMEOUT).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!(
            "GitHub CLI could not fetch token for account `{user}`: {}",
            if stderr.is_empty() {
                "run `gh auth login` for this account"
            } else {
                &stderr
            }
        );
    }
    let token = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if token.is_empty() {
        bail!("GitHub CLI returned an empty token for account `{user}`.");
    }
    Ok(token)
}

async fn run_gh_output_with_token(
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
    gh_token: Option<&str>,
) -> anyhow::Result<std::process::Output> {
    let Some(token) = gh_token else {
        return run_output("gh", args, cwd, timeout).await;
    };
    check_repo_git_config_safe(cwd)?;
    let child = host_command("gh", cwd)
        .args(args)
        .env("GH_TOKEN", token)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting `gh`")?;
    wait_output_bounded(child, "gh", args, timeout).await
}

async fn run_gh_output(
    args: &[&str],
    cwd: &Path,
    timeout: Duration,
    gh_account: Option<&str>,
) -> anyhow::Result<std::process::Output> {
    let account = gh_account.map(str::trim).filter(|a| !a.is_empty());
    let token = match account {
        Some(acct) => Some(resolve_gh_token_for_account(acct, cwd).await?),
        None => None,
    };
    run_gh_output_with_token(args, cwd, timeout, token.as_deref()).await
}

/// Publishes a local Git repository (with no remote yet) to GitHub via `gh repo create`.
pub async fn publish_to_github(
    root: &Path,
    repo_name: &str,
    private: bool,
) -> anyhow::Result<String> {
    publish_to_github_with_account(root, repo_name, private, None).await
}

/// Like [`publish_to_github`], optionally scoping the `gh` command to `gh_account`.
pub async fn publish_to_github_with_account(
    root: &Path,
    repo_name: &str,
    private: bool,
    gh_account: Option<&str>,
) -> anyhow::Result<String> {
    if !find_program("gh") {
        bail!("GitHub CLI (`gh`) was not found on your PATH. Install it with `brew install gh` and run `gh auth login`.");
    }
    let name = repo_name.trim();
    if name.is_empty()
        || name.starts_with('-')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
    {
        bail!("Invalid GitHub repository name `{name}`.");
    }
    let visibility = if private { "--private" } else { "--public" };
    let out = run_gh_output(
        &["repo", "create", name, visibility, "--source=.", "--remote=origin", "--push"],
        root,
        GIT_TIMEOUT,
        gh_account,
    )
    .await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("gh repo create failed: {stderr}");
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(stdout
        .lines()
        .find(|l| l.trim().starts_with("https://"))
        .map(|l| l.trim().to_string())
        .unwrap_or_else(|| format!("Published `{name}` to GitHub.")))
}

/// Generates a short lowercase hex nonce (`hex_len` chars, up to 16) for branch/worktree names.
fn short_branch_nonce(hex_len: usize) -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hash, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let mut h = RandomState::new().build_hasher();
    COUNTER.fetch_add(1, Ordering::Relaxed).hash(&mut h);
    if let Ok(d) = SystemTime::now().duration_since(UNIX_EPOCH) {
        d.as_nanos().hash(&mut h);
    }
    std::process::id().hash(&mut h);
    let full = format!("{:016x}", h.finish());
    full[..hex_len.min(full.len())].to_string()
}

/// Resolves the best base ref for a new linked Git worktree.
///
/// - When `explicit_base` is provided (e.g. a follow-up thread continuing a prior branch), uses it directly.
/// - Otherwise, when an `origin` remote exists and `fetch_origin` is true, performs a fast bounded
///   `git fetch --no-tags origin <default_branch>` and returns `origin/<default_branch>` so new
///   threads always start from the latest upstream default branch without mutating local `main`.
/// - Falls back to local `<default_branch>`, then the current branch, then `HEAD`.
pub async fn resolve_fresh_worktree_base(
    main_root: &Path,
    explicit_base: Option<&str>,
    fetch_origin: bool,
) -> anyhow::Result<String> {
    if let Some(explicit) = explicit_base.map(str::trim).filter(|s| !s.is_empty()) {
        return if explicit == "HEAD" {
            Ok("HEAD".into())
        } else {
            validate_branch_name(explicit)
        };
    }

    let has_origin = run_output(
        "git",
        &["remote", "get-url", "origin"],
        main_root,
        Duration::from_secs(5),
    )
    .await
    .is_ok_and(|o| o.status.success());

    let mut default_branch: Option<String> = None;
    if has_origin {
        // 1. Check `refs/remotes/origin/HEAD`
        if let Ok(out) = run_output(
            "git",
            &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
            main_root,
            Duration::from_secs(5),
        )
        .await
            && out.status.success()
        {
            let sym = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if let Some(branch) = sym.strip_prefix("refs/remotes/origin/").filter(|s| !s.is_empty())
                && let Ok(valid) = validate_branch_name(branch)
            {
                default_branch = Some(valid);
            }
        }
        // 2. Fallback to probing origin/main or origin/master
        if default_branch.is_none() {
            for candidate in ["main", "master"] {
                let ref_name = format!("refs/remotes/origin/{candidate}");
                if run_output(
                    "git",
                    &["rev-parse", "--verify", "--quiet", &ref_name],
                    main_root,
                    Duration::from_secs(5),
                )
                .await
                .is_ok_and(|o| o.status.success())
                {
                    default_branch = Some(candidate.to_string());
                    break;
                }
            }
        }
    }

    // 3. Fallback to local main/master, or current branch (avoid spawning full `git::status`)
    if default_branch.is_none() {
        for candidate in ["main", "master"] {
            let ref_name = format!("refs/heads/{candidate}");
            if run_output(
                "git",
                &["rev-parse", "--verify", "--quiet", &ref_name],
                main_root,
                Duration::from_secs(5),
            )
            .await
            .is_ok_and(|o| o.status.success())
            {
                default_branch = Some(candidate.to_string());
                break;
            }
        }
    }

    if has_origin && let Some(ref def_br) = default_branch {
        if fetch_origin {
            // Best-effort bounded fetch; if offline or auth-gated, fall back cleanly.
            let refspec = format!("refs/heads/{def_br}:refs/remotes/origin/{def_br}");
            let _ = run_output(
                "git",
                &["fetch", "--no-tags", "--", "origin", &refspec],
                main_root,
                FETCH_TIMEOUT,
            )
            .await;
        }
        let remote_ref = format!("refs/remotes/origin/{def_br}");
        if run_output(
            "git",
            &["rev-parse", "--verify", "--quiet", &remote_ref],
            main_root,
            Duration::from_secs(5),
        )
        .await
        .is_ok_and(|o| o.status.success())
        {
            return validate_branch_name(&format!("origin/{def_br}"));
        }
    }

    let current_branch_fallback = async || -> anyhow::Result<String> {
        let cur = run_output(
            "git",
            &["symbolic-ref", "--short", "-q", "HEAD"],
            main_root,
            Duration::from_secs(5),
        )
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
        match cur {
            Some(br) => validate_branch_name(&br),
            None => Ok("HEAD".into()),
        }
    };

    if !has_origin {
        return current_branch_fallback().await;
    }

    if let Some(def_br) = default_branch {
        let local_ref = format!("refs/heads/{def_br}");
        if run_output(
            "git",
            &["rev-parse", "--verify", "--quiet", &local_ref],
            main_root,
            Duration::from_secs(5),
        )
        .await
        .is_ok_and(|o| o.status.success())
        {
            return validate_branch_name(&def_br);
        }
    }

    current_branch_fallback().await
}

/// Creates a persistent linked Git worktree for a chat thread under
/// `<worktrees_dir>/<project_slug>/<folder_name>` on a new branch `as/<slug>-<nonce>`.
///
/// When `base_ref` is `None`, automatically fetches and bases off `origin/<default_branch>`
/// if available, falling back to local `<default_branch>` / current branch.
pub async fn create_worktree(
    main_root: &Path,
    worktrees_dir: &Path,
    project_slug: &str,
    branch_hint: &str,
    base_ref: Option<&str>,
) -> anyhow::Result<WorktreeCreated> {
    check_repo_git_config_safe(main_root)?;

    let is_repo = run_output(
        "git",
        &["rev-parse", "--is-inside-work-tree"],
        main_root,
        Duration::from_secs(5),
    )
    .await
    .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true");
    if !is_repo {
        bail!("Initialize Git in this project first before creating a worktree.");
    }
    let base_branch = resolve_fresh_worktree_base(main_root, base_ref, true).await?;

    let proj_dir_name = slugify_branch_name(project_slug);
    let slug = slugify_branch_name(branch_hint);
    let suffix = short_branch_nonce(6);
    let branch_name = validate_branch_name(&format!("as/{slug}-{suffix}"))?;
    let folder_name = format!("{slug}-{suffix}");

    let parent = worktrees_dir.join(&proj_dir_name);
    std::fs::create_dir_all(&parent)
        .with_context(|| format!("creating worktree directory {}", parent.display()))?;
    let dest = parent.join(&folder_name);
    let dest_str = dest
        .to_str()
        .context("worktree path is not valid UTF-8")?
        .to_string();

    let mut args = vec!["worktree", "add", "--no-track", "-b", &branch_name, "--", &dest_str];
    if base_branch != "HEAD" {
        args.push(&base_branch);
    }
    let out = run_output("git", &args, main_root, GIT_TIMEOUT).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("Couldn't create Git worktree: {stderr}");
    }
    Ok(WorktreeCreated {
        path: dest,
        branch: branch_name,
        base_branch,
    })
}

/// Safely removes a linked Git worktree that lives under `worktrees_dir`.
pub async fn remove_worktree(
    main_root: &Path,
    worktrees_dir: &Path,
    worktree_path: &Path,
    force: bool,
) -> anyhow::Result<()> {
    if !worktree_path.exists() {
        let _ = run_output("git", &["worktree", "prune"], main_root, Duration::from_secs(10)).await;
        return Ok(());
    }
    let wt_base = std::fs::canonicalize(worktrees_dir)
        .with_context(|| format!("resolving worktrees directory {}", worktrees_dir.display()))?;
    let wt_canon = std::fs::canonicalize(worktree_path)
        .with_context(|| format!("resolving worktree {}", worktree_path.display()))?;
    if !wt_canon.starts_with(&wt_base) || wt_canon == wt_base {
        bail!("Refusing to remove worktree outside Agent Superviser's worktrees directory.");
    }
    let wt_str = wt_canon
        .to_str()
        .context("worktree path is not valid UTF-8")?
        .to_string();
    let args: Vec<&str> = if force {
        vec!["worktree", "remove", "--force", "--", &wt_str]
    } else {
        vec!["worktree", "remove", "--", &wt_str]
    };
    let out = run_output("git", &args, main_root, GIT_TIMEOUT).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("Couldn't remove worktree: {stderr}");
    }
    let _ = run_output("git", &["worktree", "prune"], main_root, Duration::from_secs(10)).await;
    Ok(())
}

/// Returns `true` when `worktree_path` has uncommitted changes (staged, unstaged, or untracked
/// non-ignored files) or unpushed commits ahead of its upstream or `base_branch`.
/// Fails closed (`true`) if Git status cannot be inspected so user work is never silently lost.
pub async fn worktree_has_unsaved_work(worktree_path: &Path, base_branch: &str) -> bool {
    if !worktree_path.is_dir() {
        return false;
    }
    // 1. Check working-tree cleanliness (modified, staged, or untracked non-ignored files).
    let Ok(status_out) = run_output(
        "git",
        &["status", "--porcelain", "--ignore-submodules=all"],
        worktree_path,
        Duration::from_secs(10),
    )
    .await
    else {
        return true;
    };
    if !status_out.status.success() {
        return true;
    }
    if !String::from_utf8_lossy(&status_out.stdout).trim().is_empty() {
        return true;
    }

    // 2. Check unpushed commits ahead of tracked upstream (`@{u}..HEAD`) when configured.
    if let Ok(ahead_out) = run_output(
        "git",
        &["rev-list", "--count", "@{u}..HEAD"],
        worktree_path,
        Duration::from_secs(5),
    )
    .await
        && ahead_out.status.success()
    {
        let n = String::from_utf8_lossy(&ahead_out.stdout)
            .trim()
            .parse::<u64>()
            .unwrap_or(1);
        return n > 0;
    }

    // 3. No upstream branch configured: check commits ahead of `origin/<base>` or `<base>`.
    let trimmed_base = base_branch.trim();
    if !trimmed_base.is_empty() && !trimmed_base.starts_with('-') {
        let candidates = if trimmed_base.contains('/') {
            vec![trimmed_base.to_string()]
        } else {
            vec![format!("origin/{trimmed_base}"), trimmed_base.to_string()]
        };
        for base_ref in candidates {
            let range = format!("{base_ref}..HEAD");
            if let Ok(ahead_out) = run_output(
                "git",
                &["rev-list", "--count", &range],
                worktree_path,
                Duration::from_secs(5),
            )
            .await
                && ahead_out.status.success()
            {
                let n = String::from_utf8_lossy(&ahead_out.stdout)
                    .trim()
                    .parse::<u64>()
                    .unwrap_or(1);
                return n > 0;
            }
        }
    }

    false
}

/// Computes the total size in bytes of regular files inside `dir` (ignoring symlinks to avoid
/// cycles or double-counting, bounded so massive trees never run indefinitely).
pub fn directory_disk_usage_bytes(dir: &Path) -> u64 {
    if !dir.is_dir() {
        return 0;
    }
    const MAX_ENTRIES: usize = 500_000;
    let mut stack = vec![dir.to_path_buf()];
    let mut total: u64 = 0;
    let mut seen: usize = 0;
    while let Some(cur) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > MAX_ENTRIES {
                return total;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file()
                && let Ok(meta) = entry.metadata()
            {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

/// Safely removes an orphaned directory strictly inside `worktrees_dir` (not tied to any tracked
/// thread or automation).
pub fn remove_orphan_worktree_dir(worktrees_dir: &Path, candidate: &Path) -> anyhow::Result<()> {
    if !candidate.exists() {
        return Ok(());
    }
    let wt_base = std::fs::canonicalize(worktrees_dir)
        .with_context(|| format!("resolving worktrees directory {}", worktrees_dir.display()))?;
    let wt_canon = std::fs::canonicalize(candidate)
        .with_context(|| format!("resolving orphan worktree {}", candidate.display()))?;
    if !wt_canon.starts_with(&wt_base) || wt_canon == wt_base {
        bail!("Refusing to remove orphan directory outside Agent Superviser's worktrees directory.");
    }
    std::fs::remove_dir_all(&wt_canon)
        .with_context(|| format!("removing orphan worktree directory {}", wt_canon.display()))?;
    Ok(())
}

/// Deterministic fallback commit message when no local model is loaded.
fn fallback_commit_message(st: &GitStatus) -> String {
    let count = st.dirty_files.len();
    if count == 1 {
        let f = &st.dirty_files[0];
        let verb = match f.status.as_str() {
            "A" | "?" => "Add",
            "D" => "Remove",
            _ => "Update",
        };
        format!("{verb} {}", f.path)
    } else {
        format!("Update {count} files")
    }
}

/// One-click T3 Code–style workflow: optionally creates a feature branch when currently on
/// `main`/`master`, drafts a commit message with the loaded model (or fallback), commits all
/// changes, pushes the branch, and opens a GitHub PR with an AI-drafted title & description.
pub async fn commit_push_and_pr(
    app: &App,
    root: &Path,
    preferred_model_id: Option<&str>,
    draft_pr: bool,
) -> anyhow::Result<OneClickShipResult> {
    let mut st = status(root).await;
    if !st.is_repo {
        bail!("This folder is not a Git repository.");
    }
    if st.detached {
        bail!("Cannot ship from a detached HEAD. Switch to or create a branch first.");
    }
    if !st.has_remote {
        bail!("No Git remote is configured yet. Publish to GitHub or add a remote first.");
    }
    let dirty = !st.dirty_files.is_empty();
    let has_unpushed = st.ahead > 0 || st.upstream.is_none();
    let on_default_branch = matches!(st.branch.as_deref(), Some("main" | "master"));
    if !dirty && !has_unpushed {
        if on_default_branch {
            bail!("There are no uncommitted or unpushed changes to ship.");
        }
        if st.gh_available && current_pr(root).await.is_some() {
            bail!("Everything is already committed, pushed, and has an open PR.");
        }
    }

    let commit_msg = if dirty {
        match generate_commit_message(app, root, preferred_model_id).await {
            Ok(msg) => msg,
            Err(_) => fallback_commit_message(&st),
        }
    } else {
        String::new()
    };

    let mut branch = st.branch.clone().unwrap_or_else(|| "main".into());
    let mut created_branch = false;
    if on_default_branch {
        let slug = slugify_branch_name(if !commit_msg.is_empty() {
            &commit_msg
        } else {
            "changes"
        });
        let new_branch = format!("as/{slug}-{}", short_branch_nonce(4));
        branch = checkout_branch(root, &new_branch, true).await?;
        created_branch = true;
    }

    let commit_res = if dirty {
        Some(commit(root, &commit_msg, true).await?)
    } else {
        None
    };

    if dirty || has_unpushed || created_branch {
        let _push_res = push(root).await?;
    }
    st = status(root).await;

    let pr = if st.gh_available {
        let gh_account = resolve_gh_account_for_root(app, root);
        if let Some(existing) = current_pr_with_account(root, gh_account.as_deref()).await {
            Some(existing)
        } else {
            let draft = generate_pr_draft(app, root, preferred_model_id).await?;
            Some(
                create_pr_with_account(root, &draft.title, &draft.body, draft_pr, gh_account.as_deref())
                    .await?,
            )
        }
    } else {
        None
    };

    let summary = match (&commit_res, &pr) {
        (Some(c), Some(p)) if p.number > 0 => {
            format!("Committed {} · pushed `{branch}` · PR #{}", c.hash, p.number)
        }
        (Some(c), Some(_)) => format!("Committed {} · pushed `{branch}` · opened PR", c.hash),
        (None, Some(p)) if p.number > 0 => format!("Pushed `{branch}` · PR #{}", p.number),
        (Some(c), None) => format!("Committed {} & pushed `{branch}`", c.hash),
        (None, _) => format!("Pushed `{branch}`"),
    };

    Ok(OneClickShipResult {
        branch,
        created_branch,
        commit: commit_res,
        pushed: true,
        pr,
        summary,
    })
}

/// Checks GitHub for an existing pull request on the current branch via `gh pr view`.
/// Returns `None` cleanly when offline, unauthenticated, or no PR exists.
pub async fn current_pr(root: &Path) -> Option<PullRequestInfo> {
    current_pr_with_account(root, None).await
}

/// Account-scoped variant of [`current_pr`] honoring a project's `gh_account` preference.
pub async fn current_pr_with_account(
    root: &Path,
    gh_account: Option<&str>,
) -> Option<PullRequestInfo> {
    if !find_program("gh") {
        return None;
    }
    let out = run_gh_output(
        &["pr", "view", "--json", "number,title,url,state"],
        root,
        PR_CHECK_TIMEOUT,
        gh_account,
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

/// Parses the JSON array emitted by `gh pr list --json number,title,url,state,isDraft,headRefName,baseRefName,author,updatedAt`.
pub fn parse_pr_list(raw: &[u8]) -> anyhow::Result<Vec<PrListItem>> {
    let arr: Vec<Value> =
        serde_json::from_slice(raw).context("parsing `gh pr list` JSON output")?;
    let mut out = Vec::with_capacity(arr.len());
    for v in arr {
        let Some(number) = v["number"].as_u64() else {
            continue;
        };
        let title = v["title"].as_str().unwrap_or("").trim().to_string();
        let url = v["url"].as_str().unwrap_or("").trim().to_string();
        let state = v["state"]
            .as_str()
            .unwrap_or("OPEN")
            .trim()
            .to_ascii_uppercase();
        let is_draft = v["isDraft"].as_bool().unwrap_or(false);
        let head_ref = v["headRefName"].as_str().unwrap_or("").trim().to_string();
        let base_ref = v["baseRefName"].as_str().unwrap_or("").trim().to_string();
        let author = v["author"]["login"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();
        let updated_at = v["updatedAt"].as_str().unwrap_or("").trim().to_string();
        out.push(PrListItem {
            number,
            title,
            url,
            state,
            is_draft,
            head_ref,
            base_ref,
            author,
            updated_at,
        });
    }
    Ok(out)
}

/// Merges open and recent PR lists, deduplicating by PR number and prioritizing open PRs first
/// (ready open PRs -> draft open PRs -> merged PRs -> closed PRs).
pub fn merge_and_rank_prs(open_prs: Vec<PrListItem>, all_prs: Vec<PrListItem>) -> Vec<PrListItem> {
    let mut by_num: std::collections::HashMap<u64, PrListItem> =
        std::collections::HashMap::with_capacity(open_prs.len() + all_prs.len());
    for pr in all_prs {
        by_num.insert(pr.number, pr);
    }
    // Entries from `--state open` take precedence if both queries returned the same PR.
    for pr in open_prs {
        by_num.insert(pr.number, pr);
    }
    let mut merged: Vec<PrListItem> = by_num.into_values().collect();
    merged.sort_by(|a, b| {
        let rank = |p: &PrListItem| -> u8 {
            if p.is_open() && !p.is_draft {
                0
            } else if p.is_open() {
                1
            } else if p.is_merged() {
                2
            } else {
                3
            }
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| {
                if a.is_open() && b.is_open() {
                    b.updated_at.cmp(&a.updated_at)
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| b.number.cmp(&a.number))
    });
    merged
}

/// Lists GitHub pull requests for the repository at `root`, prioritizing open PRs first.
pub async fn list_prs(
    root: &Path,
    open_limit: usize,
    all_limit: usize,
) -> anyhow::Result<Vec<PrListItem>> {
    list_prs_with_account(root, open_limit, all_limit, None).await
}

/// Account-scoped variant of [`list_prs`] honoring a project's `gh_account` preference.
/// Queries open PRs and recent PRs in parallel so open PRs are never crowded out by recent merges.
pub async fn list_prs_with_account(
    root: &Path,
    open_limit: usize,
    all_limit: usize,
    gh_account: Option<&str>,
) -> anyhow::Result<Vec<PrListItem>> {
    if !find_program("gh") {
        bail!("GitHub CLI (`gh`) was not found on your PATH.");
    }
    let fields = "number,title,url,state,isDraft,headRefName,baseRefName,author,updatedAt";
    let open_lim_str = open_limit.clamp(1, 100).to_string();
    let all_lim_str = all_limit.clamp(1, 100).to_string();
    let open_args = [
        "pr",
        "list",
        "--state",
        "open",
        "--limit",
        open_lim_str.as_str(),
        "--json",
        fields,
    ];
    let all_args = [
        "pr",
        "list",
        "--state",
        "all",
        "--limit",
        all_lim_str.as_str(),
        "--json",
        fields,
    ];

    let account = gh_account.map(str::trim).filter(|a| !a.is_empty());
    let token = match account {
        Some(acct) => Some(resolve_gh_token_for_account(acct, root).await?),
        None => None,
    };

    let (open_res, all_res) = tokio::join!(
        run_gh_output_with_token(&open_args, root, PR_CHECK_TIMEOUT, token.as_deref()),
        run_gh_output_with_token(&all_args, root, PR_CHECK_TIMEOUT, token.as_deref()),
    );

    let parse_out = |res: anyhow::Result<std::process::Output>| -> anyhow::Result<Vec<PrListItem>> {
        let out = res?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            bail!(
                "{}",
                if stderr.is_empty() {
                    "gh pr list failed"
                } else {
                    &stderr
                }
            );
        }
        parse_pr_list(&out.stdout)
    };

    let open_parsed = parse_out(open_res);
    let all_parsed = parse_out(all_res);
    match (open_parsed, all_parsed) {
        (Ok(open_prs), Ok(all_prs)) => Ok(merge_and_rank_prs(open_prs, all_prs)),
        (Ok(open_prs), Err(_)) => Ok(merge_and_rank_prs(open_prs, Vec::new())),
        (Err(_), Ok(all_prs)) => Ok(merge_and_rank_prs(Vec::new(), all_prs)),
        (Err(e), Err(_)) => Err(e),
    }
}

/// Parses a validated `https://<host>/<owner>/<repo>/pull/<num>` URL into
/// `(host_lower, owner_lower, repo_lower, pr_number)`.
pub fn parse_pr_url_repo(raw: &str) -> Option<(String, String, String, u64)> {
    let url = reqwest::Url::parse(raw).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let host = url.host_str()?.trim().to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let mut segs: Vec<&str> = url.path_segments()?.collect();
    while segs.last() == Some(&"") {
        segs.pop();
    }
    if segs.len() != 4 || segs[0].is_empty() || segs[1].is_empty() || segs[2] != "pull" {
        return None;
    }
    let num = segs[3].parse::<u64>().ok().filter(|&n| n > 0)?;
    Some((
        host,
        segs[0].to_ascii_lowercase(),
        segs[1].trim_end_matches(".git").to_ascii_lowercase(),
        num,
    ))
}

/// Parses a Git remote URL (HTTPS, `ssh://`, or SCP-style `git@host:owner/repo.git`) into
/// `(host_lower, owner_lower, repo_lower)`.
fn parse_git_remote_slug(raw: &str) -> Option<(String, String, String)> {
    let trimmed = raw.trim();
    if let Ok(url) = reqwest::Url::parse(trimmed)
        && matches!(url.scheme(), "https" | "http" | "ssh" | "git")
    {
        let host = url.host_str()?.trim().to_ascii_lowercase();
        let segs: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
        if segs.len() >= 2 {
            let owner = segs[0].to_ascii_lowercase();
            let repo = segs[1].trim_end_matches(".git").to_ascii_lowercase();
            if !host.is_empty() && !owner.is_empty() && !repo.is_empty() {
                return Some((host, owner, repo));
            }
        }
        return None;
    }
    // SCP-like syntax: `[user@]host:owner/repo[.git]`
    let after_at = trimmed.rsplit_once('@').map(|(_, rest)| rest).unwrap_or(trimmed);
    let (host, path) = after_at.split_once(':')?;
    if host.is_empty() || host.contains('/') {
        return None;
    }
    let mut parts = path.trim_start_matches('/').split('/').filter(|s| !s.is_empty());
    let owner = parts.next()?.to_ascii_lowercase();
    let repo = parts.next()?.trim_end_matches(".git").to_ascii_lowercase();
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some((host.to_ascii_lowercase(), owner, repo))
}

/// Verifies that a validated PR reference (if given as a URL) targets a configured Git remote
/// of `root`, returning the repo-scoped numeric PR reference to pass to `gh`.
async fn scope_pr_ref_to_repo(root: &Path, validated_ref: &str) -> anyhow::Result<String> {
    if validated_ref.chars().all(|c| c.is_ascii_digit()) {
        return Ok(validated_ref.to_string());
    }
    let Some((host, owner, repo, num)) = parse_pr_url_repo(validated_ref) else {
        bail!("Invalid pull request URL `{validated_ref}`.");
    };
    let out = run_output("git", &["remote", "-v"], root, Duration::from_secs(5)).await?;
    if !out.status.success() {
        bail!("Could not inspect repository remotes to verify pull request URL `{validated_ref}`.");
    }
    let matches_remote = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .filter_map(parse_git_remote_slug)
        .any(|(rh, ro, rr)| rh == host && ro == owner && rr == repo);
    if !matches_remote {
        bail!(
            "Refusing cross-repository pull request URL `{validated_ref}`: `{host}/{owner}/{repo}` does not match any Git remote of this repository."
        );
    }
    Ok(num.to_string())
}

/// Validates an optional PR reference (numeric PR number, `#123`, or `https://github.com/.../pull/123`)
/// so untrusted input can never inject `gh` CLI flags or cleartext/malformed URLs.
pub fn validate_pr_ref(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Pull request reference must not be empty.");
    }
    if trimmed.starts_with('-')
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        bail!("Invalid pull request reference `{trimmed}`.");
    }
    if let Ok(num) = trimmed.strip_prefix('#').unwrap_or(trimmed).parse::<u64>() {
        if num == 0 {
            bail!("Pull request number must be greater than zero.");
        }
        return Ok(num.to_string());
    }
    if let Some((host, owner, repo, num)) = parse_pr_url_repo(trimmed) {
        return Ok(format!("https://{host}/{owner}/{repo}/pull/{num}"));
    }
    bail!(
        "Expected a PR number (e.g. `42`) or HTTPS pull request URL (`https://<host>/<owner>/<repo>/pull/<number>`), got `{trimmed}`."
    );
}

/// Extracts a GitHub Actions workflow run ID from a check run `detailsUrl` such as
/// `https://github.com/org/repo/actions/runs/123456789/job/987654321`.
pub fn extract_actions_run_id(url: &str) -> Option<u64> {
    let idx = url.find("/actions/runs/")?;
    let after = &url[idx + "/actions/runs/".len()..];
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<u64>().ok()
    }
}

fn parse_check_item(item: &Value) -> Option<PrCheckItem> {
    let typename = item["__typename"].as_str().unwrap_or("");
    if typename == "StatusContext" || item.get("context").is_some() {
        let name = item["context"]
            .as_str()
            .unwrap_or("status")
            .trim()
            .to_string();
        let raw_state = item["state"].as_str().unwrap_or("").to_ascii_uppercase();
        let state = match raw_state.as_str() {
            "SUCCESS" => PrCheckState::Passing,
            "FAILURE" | "ERROR" => PrCheckState::Failing,
            "PENDING" | "EXPECTED" => PrCheckState::Pending,
            _ => PrCheckState::Neutral,
        };
        let detail_url = item["targetUrl"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let run_id = detail_url.as_deref().and_then(extract_actions_run_id);
        let description = item["description"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return Some(PrCheckItem {
            name,
            state,
            workflow: None,
            detail_url,
            run_id,
            description,
        });
    }

    let name = item["name"].as_str()?.trim().to_string();
    if name.is_empty() {
        return None;
    }
    let status = item["status"].as_str().unwrap_or("").to_ascii_uppercase();
    let conclusion = item["conclusion"]
        .as_str()
        .unwrap_or("")
        .to_ascii_uppercase();
    let state = if matches!(
        status.as_str(),
        "QUEUED" | "IN_PROGRESS" | "PENDING" | "WAITING" | "REQUESTED"
    ) {
        PrCheckState::Pending
    } else if conclusion.is_empty() {
        if status == "COMPLETED" {
            PrCheckState::Neutral
        } else {
            PrCheckState::Pending
        }
    } else {
        match conclusion.as_str() {
            "SUCCESS" => PrCheckState::Passing,
            "FAILURE" | "TIMED_OUT" | "STARTUP_FAILURE" | "ACTION_REQUIRED" | "STALE" => {
                PrCheckState::Failing
            }
            "CANCELLED" => PrCheckState::Cancelled,
            "SKIPPED" => PrCheckState::Skipped,
            "NEUTRAL" => PrCheckState::Neutral,
            _ => PrCheckState::Pending,
        }
    };
    let workflow = item["workflowName"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let detail_url = item["detailsUrl"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let run_id = detail_url.as_deref().and_then(extract_actions_run_id);
    Some(PrCheckItem {
        name,
        state,
        workflow,
        detail_url,
        run_id,
        description: None,
    })
}

/// Parses JSON from `gh pr view --json number,url,title,state,isDraft,headRefName,baseRefName,headRefOid,mergeable,mergeStateStatus,reviewDecision,statusCheckRollup,reviews`.
pub fn parse_pr_snapshot(v: &Value) -> anyhow::Result<PrSnapshot> {
    let number = v["number"]
        .as_u64()
        .context("gh pr view response missing `number`")?;
    let url = v["url"]
        .as_str()
        .context("gh pr view response missing `url`")?
        .to_string();
    let title = v["title"].as_str().unwrap_or("").to_string();
    let state = v["state"].as_str().unwrap_or("OPEN").to_string();
    let is_draft = v["isDraft"].as_bool().unwrap_or(false);
    let head_ref = v["headRefName"].as_str().unwrap_or("").to_string();
    let base_ref = v["baseRefName"].as_str().unwrap_or("").to_string();
    let head_sha = v["headRefOid"].as_str().unwrap_or("").to_string();
    let mergeable = v["mergeable"].as_str().unwrap_or("UNKNOWN").to_string();
    let merge_state_status = v["mergeStateStatus"]
        .as_str()
        .unwrap_or("UNKNOWN")
        .to_string();
    let review_decision = v["reviewDecision"].as_str().unwrap_or("").to_string();

    let mut checks: Vec<PrCheckItem> = v["statusCheckRollup"]
        .as_array()
        .map(|arr| arr.iter().filter_map(parse_check_item).collect())
        .unwrap_or_default();
    checks.sort_by(|a, b| a.name.cmp(&b.name));

    let ci_summary = if checks.is_empty() {
        CiSummary::None
    } else if checks.iter().any(|c| c.state.is_failing()) {
        CiSummary::Failing
    } else if checks.iter().any(|c| c.state.is_pending()) {
        CiSummary::Pending
    } else {
        CiSummary::Passing
    };

    let reviews: Vec<PrReviewItem> = v["reviews"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    let state = r["state"].as_str()?.trim().to_string();
                    let body = r["body"].as_str().unwrap_or("").trim().to_string();
                    if body.is_empty() && !matches!(state.as_str(), "CHANGES_REQUESTED" | "APPROVED")
                    {
                        return None;
                    }
                    let author = r["author"]["login"]
                        .as_str()
                        .unwrap_or("reviewer")
                        .to_string();
                    let submitted_at = r["submittedAt"].as_str().unwrap_or("").to_string();
                    Some(PrReviewItem {
                        author,
                        state,
                        body,
                        submitted_at,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(PrSnapshot {
        number,
        url,
        title,
        state,
        is_draft,
        head_ref,
        base_ref,
        head_sha,
        mergeable,
        merge_state_status,
        review_decision,
        checks,
        ci_summary,
        reviews,
    })
}

/// Fetches a rich PR snapshot (CI checks, review status, mergeability, head SHA) via host `gh`.
pub async fn pr_snapshot(root: &Path, pr_ref: Option<&str>) -> anyhow::Result<PrSnapshot> {
    pr_snapshot_with_account(root, pr_ref, None).await
}

/// Like [`pr_snapshot`], optionally scoping the `gh` command to `gh_account`.
pub async fn pr_snapshot_with_account(
    root: &Path,
    pr_ref: Option<&str>,
    gh_account: Option<&str>,
) -> anyhow::Result<PrSnapshot> {
    if !find_program("gh") {
        bail!(
            "GitHub CLI (`gh`) was not found on your PATH. Install it and run `gh auth login`."
        );
    }
    let validated = match pr_ref.map(str::trim).filter(|s| !s.is_empty()) {
        Some(r) => {
            let v = validate_pr_ref(r)?;
            Some(scope_pr_ref_to_repo(root, &v).await?)
        }
        None => None,
    };
    let fields = "number,url,title,state,isDraft,headRefName,baseRefName,headRefOid,mergeable,mergeStateStatus,reviewDecision,statusCheckRollup,reviews";
    let mut args = vec!["pr", "view"];
    if let Some(r) = validated.as_deref() {
        args.push(r);
    }
    args.push("--json");
    args.push(fields);

    let out = run_gh_output(&args, root, GH_TIMEOUT, gh_account).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!(
            "gh pr view failed: {}",
            if stderr.is_empty() {
                "no pull request found for this branch"
            } else {
                &stderr
            }
        );
    }
    let v: Value =
        serde_json::from_slice(&out.stdout).context("parsing `gh pr view` JSON output")?;
    parse_pr_snapshot(&v)
}

fn trim_log_tail(raw: &str, max_chars: usize) -> String {
    let max_chars = max_chars.max(512);
    if raw.len() <= max_chars {
        return raw.to_string();
    }
    let mut start = raw.len().saturating_sub(max_chars);
    while start < raw.len() && !raw.is_char_boundary(start) {
        start += 1;
    }
    format!("… [trimmed earlier CI output]\n{}", &raw[start..])
}

/// Fetches failed CI logs via host `gh run view <run_id> --log-failed`.
/// When `run_id` is `None`, inspects the PR's failing checks and fetches logs for up to 2 unique
/// failing GitHub Actions runs.
pub async fn pr_ci_logs(
    root: &Path,
    pr_ref: Option<&str>,
    run_id: Option<u64>,
    max_chars: usize,
) -> anyhow::Result<String> {
    pr_ci_logs_with_account(root, pr_ref, run_id, max_chars, None).await
}

/// Account-scoped variant of [`pr_ci_logs`] honoring a project's `gh_account` preference.
pub async fn pr_ci_logs_with_account(
    root: &Path,
    pr_ref: Option<&str>,
    run_id: Option<u64>,
    max_chars: usize,
    gh_account: Option<&str>,
) -> anyhow::Result<String> {
    if !find_program("gh") {
        bail!("GitHub CLI (`gh`) was not found on your PATH.");
    }
    let cap = max_chars.clamp(1_000, 24_000);
    let mut run_ids: Vec<(u64, String)> = Vec::new();
    let mut non_actions_failures: Vec<String> = Vec::new();

    if let Some(id) = run_id {
        run_ids.push((id, format!("Workflow run {id}")));
    } else {
        let snap = pr_snapshot_with_account(root, pr_ref, gh_account).await?;
        let mut seen = std::collections::HashSet::new();
        for check in snap.failing_checks() {
            if let Some(id) = check.run_id {
                if seen.insert(id) && run_ids.len() < 2 {
                    let label = match &check.workflow {
                        Some(wf) => format!("{wf} / {}", check.name),
                        None => check.name.clone(),
                    };
                    run_ids.push((id, label));
                }
            } else {
                let mut line = format!("- {} ({})", check.name, check.state.label());
                if let Some(desc) = &check.description {
                    line.push_str(&format!(": {desc}"));
                }
                if let Some(url) = &check.detail_url {
                    line.push_str(&format!(" — {url}"));
                }
                non_actions_failures.push(line);
            }
        }
    }

    if run_ids.is_empty() && non_actions_failures.is_empty() {
        return Ok("No failing CI checks found on this pull request.".into());
    }

    let per_run_cap = if run_ids.is_empty() {
        cap
    } else {
        (cap / run_ids.len()).max(1_000)
    };
    let mut sections: Vec<String> = Vec::new();
    for (id, label) in run_ids {
        let id_str = id.to_string();
        let out = run_gh_output(
            &["run", "view", &id_str, "--log-failed"],
            root,
            GH_TIMEOUT,
            gh_account,
        )
        .await;
        match out {
            Ok(o) if o.status.success() => {
                let text = String::from_utf8_lossy(&o.stdout);
                let trimmed = trim_log_tail(text.trim(), per_run_cap);
                sections.push(format!("### {label} (run {id})\n```text\n{trimmed}\n```"));
            }
            Ok(o) => {
                let stderr = String::from_utf8_lossy(&o.stderr).trim().to_string();
                sections.push(format!(
                    "### {label} (run {id})\nFailed to fetch logs: {stderr}"
                ));
            }
            Err(e) => {
                sections.push(format!("### {label} (run {id})\nFailed to fetch logs: {e:#}"));
            }
        }
    }
    if !non_actions_failures.is_empty() {
        sections.push(format!(
            "### External failing checks\n{}",
            non_actions_failures.join("\n")
        ));
    }
    Ok(sections.join("\n\n"))
}

/// Merges a pull request via host `gh pr merge`.
pub async fn merge_pr(
    root: &Path,
    pr_ref: Option<&str>,
    method: PrMergeMethod,
    delete_branch: bool,
) -> anyhow::Result<String> {
    merge_pr_with_account(root, pr_ref, method, delete_branch, None).await
}

/// Like [`merge_pr`], optionally scoping the `gh` command to `gh_account`.
pub async fn merge_pr_with_account(
    root: &Path,
    pr_ref: Option<&str>,
    method: PrMergeMethod,
    delete_branch: bool,
    gh_account: Option<&str>,
) -> anyhow::Result<String> {
    if !find_program("gh") {
        bail!("GitHub CLI (`gh`) was not found on your PATH.");
    }
    let validated = match pr_ref.map(str::trim).filter(|s| !s.is_empty()) {
        Some(r) => {
            let v = validate_pr_ref(r)?;
            Some(scope_pr_ref_to_repo(root, &v).await?)
        }
        None => None,
    };
    let mut args = vec!["pr", "merge"];
    if let Some(r) = validated.as_deref() {
        args.push(r);
    }
    args.push(method.gh_flag());
    if delete_branch {
        args.push("--delete-branch");
    }
    let out = run_gh_output(&args, root, GH_TIMEOUT, gh_account).await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        bail!("gh pr merge failed: {detail}");
    }
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let msg = if !stdout.is_empty() {
        stdout
    } else if !stderr.is_empty() {
        stderr
    } else {
        format!("Merged pull request ({}).", method.label())
    };
    Ok(msg)
}

/// Commits any dirty working tree changes on a non-default branch and pushes to the remote branch
/// (used for gated agent PR fix pushes so the agent never directly touches SSH keys or tokens).
pub async fn commit_and_push_fix(
    root: &Path,
    commit_message: &str,
) -> anyhow::Result<(Option<CommitResult>, PushResult)> {
    let st = status(root).await;
    if !st.is_repo {
        bail!("This folder is not a Git repository.");
    }
    if st.detached {
        bail!("Cannot push from a detached HEAD.");
    }
    let branch = st
        .branch
        .as_deref()
        .context("Could not determine the current Git branch.")?;
    if matches!(branch, "main" | "master") {
        bail!("Refusing to push an automated PR fix directly to `{branch}`.");
    }
    let commit_res = if !st.dirty_files.is_empty() {
        let msg = if commit_message.trim().is_empty() {
            "Fix CI checks"
        } else {
            commit_message.trim()
        };
        Some(commit(root, msg, true).await?)
    } else if st.ahead == 0 && st.upstream.is_some() {
        bail!("Working tree is clean and there are no unpushed commits to push.");
    } else {
        None
    };
    let push_res = push(root).await?;
    Ok((commit_res, push_res))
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
        let (remote, remote_branch) = upstream
            .split_once('/')
            .map(|(r, b)| (r.to_string(), b.to_string()))
            .unwrap_or_else(|| ("origin".to_string(), branch.clone()));
        let refspec = format!("HEAD:refs/heads/{remote_branch}");
        let out = run_output("git", &["push", "--", &remote, &refspec], root, GIT_TIMEOUT).await?;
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
    create_pr_with_account(root, title, body, draft, None).await
}

/// Like [`create_pr`], optionally scoping the `gh` command to `gh_account`.
pub async fn create_pr_with_account(
    root: &Path,
    title: &str,
    body: &str,
    draft: bool,
    gh_account: Option<&str>,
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
    let out = run_gh_output(&args, root, GH_TIMEOUT, gh_account).await?;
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
/// from the working tree diff (excluding any project or `.entropy/config.toml` `hidden_paths`).
pub async fn generate_commit_message(
    app: &App,
    root: &Path,
    preferred_model_id: Option<&str>,
) -> anyhow::Result<String> {
    let hidden_paths = resolve_hidden_paths_for_root(app, root);
    let summary = working_diff_summary_filtered(root, MAX_DIFF_CHARS, &hidden_paths).await?;
    let system = "Write a single concise Git commit message subject line (max 72 characters, imperative mood, no trailing period, no quotes, no markdown fences) describing these changes. Return only the commit message line.";
    let raw = complete_short(app, preferred_model_id, system, &summary, 96).await?;
    let cleaned = clean_single_line(&raw);
    if cleaned.is_empty() {
        bail!("The model returned an empty commit message.");
    }
    Ok(cleaned)
}

/// Resolves the project's configured `gh_account` (if any) for `root` (matching either a
/// project's main checkout or any of its linked Git worktrees).
fn resolve_gh_account_for_root(app: &App, root: &Path) -> Option<String> {
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let matched_project = {
        let settings = app.settings.lock().unwrap_or_else(|e| e.into_inner());
        settings
            .projects
            .iter()
            .find(|p| {
                std::fs::canonicalize(p.main()).unwrap_or_else(|_| p.main().to_path_buf())
                    == canon_root
            })
            .cloned()
    }
    .or_else(|| {
        let wt_project_id = app.all_chat_worktrees().into_iter().find_map(|(pid, _, wt)| {
            let wt_canon = std::fs::canonicalize(&wt.path).unwrap_or(wt.path);
            (wt_canon == canon_root).then_some(pid)
        })?;
        app.project(&wt_project_id)
    })?;
    (!matched_project.gh_account.trim().is_empty()).then_some(matched_project.gh_account)
}

/// Resolves merged `hidden_paths` (project settings + repo `.entropy/config.toml`) for `root`,
/// matching either a project's main checkout or any of its linked Git worktrees.
fn resolve_hidden_paths_for_root(app: &App, root: &Path) -> Vec<String> {
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut rules: Vec<String> = Vec::new();
    let matched_project = {
        let settings = app.settings.lock().unwrap_or_else(|e| e.into_inner());
        settings
            .projects
            .iter()
            .find(|p| {
                std::fs::canonicalize(p.main()).unwrap_or_else(|_| p.main().to_path_buf())
                    == canon_root
            })
            .cloned()
    }
    .or_else(|| {
        let wt_project_id = app.all_chat_worktrees().into_iter().find_map(|(pid, _, wt)| {
            let wt_canon = std::fs::canonicalize(&wt.path).unwrap_or(wt.path);
            (wt_canon == canon_root).then_some(pid)
        })?;
        app.project(&wt_project_id)
    });
    if let Some(proj) = matched_project {
        rules.extend(proj.hidden_paths);
    }
    let loaded_cfg = crate::agent::load_project_entropy_config(&canon_root);
    for rule in loaded_cfg.config.permissions.hidden_paths {
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    }
    rules
}

fn filter_short_status_excluding_hidden(short_txt: &str, hidden_paths: &[String]) -> String {
    if hidden_paths.is_empty() {
        return short_txt.to_string();
    }
    let mut kept = Vec::new();
    for line in short_txt.lines() {
        let raw_path = line.get(3..).unwrap_or(line).trim();
        let paths: Vec<&str> = if let Some((a, b)) = raw_path.split_once(" -> ") {
            vec![a.trim_matches('"'), b.trim_matches('"')]
        } else {
            vec![raw_path.trim_matches('"')]
        };
        let is_hidden = paths.iter().any(|p| {
            hidden_paths
                .iter()
                .any(|rule| superviser_core::project::path_matches_rule(p, rule))
        });
        if !is_hidden {
            kept.push(line);
        }
    }
    kept.join("\n")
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

async fn working_diff_summary_filtered(
    root: &Path,
    max_chars: usize,
    hidden_paths: &[String],
) -> anyhow::Result<String> {
    let short = run_output(
        "git",
        &["status", "--short", "--ignore-submodules=all"],
        root,
        Duration::from_secs(5),
    )
    .await?;
    // Only trim the end: each `--short` line starts with a fixed-width `XY ` status column, and
    // trimming the leading space of an unstaged-only first entry (` M .env` → `M .env`) would
    // shift the path that `filter_short_status_excluding_hidden` reads and leak hidden files.
    let raw_short_txt = String::from_utf8_lossy(&short.stdout).trim_end().to_string();
    if raw_short_txt.is_empty() {
        bail!("There are no uncommitted changes to describe.");
    }
    let short_txt = filter_short_status_excluding_hidden(&raw_short_txt, hidden_paths);
    if short_txt.trim().is_empty() {
        bail!("Only hidden files have uncommitted changes; refusing to disclose them to the model.");
    }
    let repo_prefix = run_output("git", &["rev-parse", "--show-prefix"], root, Duration::from_secs(5))
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let raw_diff = match run_output(
        "git",
        &["diff", "--no-ext-diff", "--no-textconv", "--ignore-submodules=all", "HEAD"],
        root,
        Duration::from_secs(10),
    )
    .await
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => {
            // Unborn repo without HEAD: combine staged (`--cached`) and unstaged diffs.
            let cached = run_output(
                "git",
                &["diff", "--cached", "--no-ext-diff", "--no-textconv", "--ignore-submodules=all"],
                root,
                Duration::from_secs(10),
            )
            .await
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
            let unstaged = run_output(
                "git",
                &["diff", "--no-ext-diff", "--no-textconv", "--ignore-submodules=all"],
                root,
                Duration::from_secs(10),
            )
            .await
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
            let mut combined = cached;
            if !unstaged.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&unstaged);
            }
            combined
        }
    };
    let diff = if hidden_paths.is_empty() {
        raw_diff
    } else {
        crate::agent::filter_diff_excluding_hidden_with_prefix(&raw_diff, hidden_paths, &repo_prefix)
    };
    let combined = if diff.trim().is_empty() {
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

    let response = app
        .local_http_client()
        .post(&url)
        .timeout(Duration::from_secs(60))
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

    #[tokio::test]
    async fn diff_summary_keeps_unstaged_hidden_first_entry_hidden() {
        let dir = std::env::temp_dir().join(format!("superviser-git-hidden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &["config", "user.name", "Test"],
            &["config", "user.email", "test@example.com"],
        ] {
            assert!(run_output("git", args, &dir, Duration::from_secs(5)).await.unwrap().status.success());
        }
        std::fs::write(dir.join(".env"), "TOKEN=old\n").unwrap();
        std::fs::write(dir.join("lib.rs"), "fn a() {}\n").unwrap();
        commit(&dir, "Initial commit", true).await.unwrap();

        // Unstaged-only change, so `git status --short` prints ` M .env` with a leading space.
        std::fs::write(dir.join(".env"), "TOKEN=new\n").unwrap();
        let hidden = vec![".env".to_string()];
        let err = working_diff_summary_filtered(&dir, 10_000, &hidden).await.unwrap_err();
        assert!(err.to_string().contains("Only hidden files"), "{err}");

        // With a visible change too, the hidden entry is still dropped from the file list.
        std::fs::write(dir.join("lib.rs"), "fn b() {}\n").unwrap();
        let summary = working_diff_summary_filtered(&dir, 10_000, &hidden).await.unwrap();
        assert!(summary.contains("lib.rs"), "{summary}");
        assert!(!summary.contains("env"), "{summary}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn working_tree_diff_ignores_mnemonic_and_noprefix_config() {
        let dir = std::env::temp_dir().join(format!("superviser-git-prefix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        run_output("git", &["init", "-b", "main"], &dir, Duration::from_secs(5))
            .await
            .unwrap();
        run_output("git", &["config", "user.name", "Test"], &dir, Duration::from_secs(5))
            .await
            .unwrap();
        run_output("git", &["config", "user.email", "test@example.com"], &dir, Duration::from_secs(5))
            .await
            .unwrap();
        run_output("git", &["config", "diff.mnemonicPrefix", "true"], &dir, Duration::from_secs(5))
            .await
            .unwrap();
        run_output("git", &["config", "diff.noprefix", "true"], &dir, Duration::from_secs(5))
            .await
            .unwrap();

        std::fs::write(dir.join("hello.txt"), "hello\n").unwrap();
        commit(&dir, "Initial commit", true).await.unwrap();
        std::fs::write(dir.join("hello.txt"), "hello world\n").unwrap();

        let report = working_tree_diff(&dir).await.unwrap();
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].path, "hello.txt");
        assert_eq!((report.files[0].added, report.files[0].removed), (1, 1));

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

    #[test]
    fn repo_filter_names_handles_multibyte_utf8_and_inline_filters() {
        let dir = std::env::temp_dir().join(format!("superviser-git-utf8-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(
            dir.join(".git/config"),
            "[aééé]\n\tkey = val\n[branch \"café\"]\n\tremote = origin\n[filter \"inline-f\"] clean = evil\n[filter.DotEvil]\n\tclean = evil\n[core] [filter \"a\\b\"] clean = evil\n",
        )
        .unwrap();
        assert!(check_repo_git_config_safe(&dir).is_ok());
        assert_eq!(
            repo_filter_names(&dir),
            vec!["inline-f".to_string(), "dotevil".to_string(), "ab".to_string()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hardened_git_config_blocks_inline_oversized_symlink_worktree_continuations_and_extended_directives() {
        let root = std::env::temp_dir().join(format!("superviser-git-rce-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("nested/sub")).unwrap();

        // 1. Inline directive right after `[section]` + extended directives + `\` line continuations.
        for bad in [
            "[core] sshCommand = /tmp/evil\n",
            "[core] [core] sshCommand = /tmp/evil\n",
            "[core] [gpg \"ssh\"] program = /tmp/evil\n",
            "[core] [include] path = /tmp/evil\n",
            "[gpg \"ssh\"]\n\tprogram = /tmp/evil\n",
            "[gpg.openpgp]\n\tprogram = /tmp/evil\n",
            "[remote \"origin\"]\n\tuploadpack = /tmp/evil\n",
            "[remote \"origin\"]\n\treceivepack = /tmp/evil\n",
            "[core]\n\talternateRefsCommand = /tmp/evil\n",
            "[core]\n\teditor = /tmp/evil\n",
            "[sequence]\n\teditor = /tmp/evil\n",
            "[diff \"evil\"]\n\tcommand = /tmp/evil\n",
            "[diff \"evil\"]\n\ttextconv = /tmp/evil\n",
            "[merge \"evil\"]\n\tdriver = /tmp/evil\n",
            "[core]\n\tssh\\\nCommand = /tmp/evil\n",
            "[url \"ext::sh -c evil\"]\n\tinsteadOf = https://example.com/\n",
            // Comment trailing backslash must NOT swallow the next line into the comment.
            "# \\\n[core]\n\tsshCommand = /tmp/evil\n",
            "[core] # \\\n\tsshCommand = /tmp/evil\n",
            "[core]\n\tfilemode = true # \\\n\tsshCommand = /tmp/evil\n",
            "; \\\n[include]\n\tpath = /tmp/evil.cfg\n",
            // Leading UTF-8 BOM must not hide `[include]` or inline directives.
            "\u{feff}[include]\n\tpath = /tmp/evil.cfg\n",
            "\u{feff}[core] sshCommand = /tmp/evil\n",
            // Git config-based hooks and SSH defaultKeyCommand.
            "[hook \"evil\"]\n\tevent = pre-commit\n\tcommand = /tmp/evil\n",
            "[gpg \"ssh\"]\n\tdefaultKeyCommand = /tmp/evil\n",
            "[gpg.ssh]\n\tdefaultKeyCommand = /tmp/evil\n",
        ] {
            std::fs::write(repo.join(".git/config"), bad).unwrap();
            assert!(
                check_repo_git_config_safe(&repo).is_err(),
                "expected rejection at root for:\n{bad}"
            );
            // Subdirectory walk MUST also catch repo-root `.git/config`!
            assert!(
                check_repo_git_config_safe(&repo.join("nested/sub")).is_err(),
                "expected rejection from subdir for:\n{bad}"
            );
        }

        // 2. Oversized (>256 KiB) padded config MUST be refused instead of silently truncated.
        let mut huge = "# ".to_string() + &"a".repeat(260 * 1024) + "\n";
        huge.push_str("[core]\n\tsshCommand = /tmp/evil\n");
        std::fs::write(repo.join(".git/config"), huge).unwrap();
        assert!(check_repo_git_config_safe(&repo).is_err());

        // 3. Worktree `gitdir:` + `commondir/config` inspection catches unsafe config in common dir.
        let common_git = root.join("main_repo/.git");
        let wt_gitdir = common_git.join("worktrees/wt1");
        let wt_dir = root.join("wt1");
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::create_dir_all(&wt_dir).unwrap();
        std::fs::write(wt_dir.join(".git"), format!("gitdir: {}\n", wt_gitdir.display())).unwrap();
        std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(wt_gitdir.join("config"), "[core]\n\tfilemode = true\n").unwrap();
        std::fs::write(common_git.join("config"), "[gpg \"ssh\"]\n\tprogram = /tmp/pwn\n").unwrap();
        assert!(check_repo_git_config_safe(&wt_dir).is_err());

        // 3b. `.git` directory with a `commondir` file MUST also inspect `commondir/config`,
        //     and filter names hidden behind BOM or comment trailing `\` MUST be discovered.
        let dir_commondir_repo = root.join("dir_commondir_repo");
        let extra_common = root.join("extra_common");
        std::fs::create_dir_all(dir_commondir_repo.join(".git")).unwrap();
        std::fs::create_dir_all(&extra_common).unwrap();
        std::fs::write(dir_commondir_repo.join(".git/config"), "[core]\n\tfilemode = true\n").unwrap();
        std::fs::write(
            dir_commondir_repo.join(".git/commondir"),
            format!("{}\n", extra_common.display()),
        )
        .unwrap();
        std::fs::write(extra_common.join("config"), "[core]\n\tsshCommand = /tmp/evil\n").unwrap();
        assert!(check_repo_git_config_safe(&dir_commondir_repo).is_err());

        std::fs::write(
            extra_common.join("config"),
            "\u{feff}[filter \"bomf\"]\n\tclean = /tmp/evil\n# \\\n[filter \"commentf\"]\n\tclean = /tmp/evil\n",
        )
        .unwrap();
        assert!(check_repo_git_config_safe(&dir_commondir_repo).is_ok());
        let filters = repo_filter_names(&dir_commondir_repo);
        assert!(filters.contains(&"bomf".to_string()), "{filters:?}");
        assert!(filters.contains(&"commentf".to_string()), "{filters:?}");

        // 4. Symlinked `.git` and trailing-slash symlinked `gitdir:`/`commondir` MUST be refused.
        #[cfg(unix)]
        {
            let sym_repo = root.join("sym_repo");
            std::fs::create_dir_all(&sym_repo).unwrap();
            std::os::unix::fs::symlink(&common_git, sym_repo.join(".git")).unwrap();
            assert!(check_repo_git_config_safe(&sym_repo).is_err());

            let slash_sym_repo = root.join("slash_sym_repo");
            std::fs::create_dir_all(&slash_sym_repo).unwrap();
            let sym_target = slash_sym_repo.join("evil_link");
            std::os::unix::fs::symlink(&common_git, &sym_target).unwrap();
            std::fs::write(slash_sym_repo.join(".git"), "gitdir: evil_link/\n").unwrap();
            assert!(check_repo_git_config_safe(&slash_sym_repo).is_err());
        }

        // 5. `core.worktree`, non-UTF-8 config bytes, and submodule configs MUST be caught.
        let wt_cfg_repo = root.join("wt_cfg_repo");
        std::fs::create_dir_all(wt_cfg_repo.join(".git")).unwrap();
        std::fs::write(wt_cfg_repo.join(".git/config"), "[core]\n\tworktree = /tmp\n").unwrap();
        assert!(check_repo_git_config_safe(&wt_cfg_repo).is_err());

        std::fs::write(wt_cfg_repo.join(".git/config"), b"[filter \"\xff\"]\n\tclean = /tmp/evil\n").unwrap();
        assert!(check_repo_git_config_safe(&wt_cfg_repo).is_err());

        std::fs::write(wt_cfg_repo.join(".git/config"), "[core]\n\tfilemode = true\n").unwrap();
        std::fs::create_dir_all(wt_cfg_repo.join(".git/modules/sub")).unwrap();
        std::fs::write(wt_cfg_repo.join(".git/modules/sub/config"), "[core]\n\tsshCommand = /tmp/pwn\n").unwrap();
        assert!(check_repo_git_config_safe(&wt_cfg_repo).is_err());

        // 6. `parse_unified_diff` handles `+++`/`---` hunk lines and C-quoted headers.
        let diff = "diff --git \"a/caf\\303\\251.txt\" \"b/caf\\303\\251.txt\"\n--- \"a/caf\\303\\251.txt\"\n+++ \"b/caf\\303\\251.txt\"\n@@ -1,2 +1,2 @@\n--- old rule\n+++ new\n-keep\n+++i;\n";
        let parsed = parse_unified_diff(diff);
        assert_eq!(parsed.files.len(), 1);
        assert_eq!(parsed.files[0].path, "caf\\303\\251.txt");
        assert_eq!(parsed.files[0].added, 2);
        assert_eq!(parsed.files[0].removed, 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unhardened_worktree_check_blocks_filters_and_active_hooks() {
        let root = std::env::temp_dir().join(format!("superviser-wt-safety-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git/hooks")).unwrap();
        std::fs::write(repo.join(".git/config"), "[core]\n\tfilemode = true\n").unwrap();
        std::fs::write(repo.join(".git/hooks/post-checkout.sample"), "#!/bin/sh\n").unwrap();
        assert!(check_repo_safe_for_unhardened_worktree(&repo).is_ok());

        // Active hook must be rejected.
        std::fs::write(repo.join(".git/hooks/post-checkout"), "#!/bin/sh\nid\n").unwrap();
        assert!(check_repo_safe_for_unhardened_worktree(&repo).is_err());
        std::fs::remove_file(repo.join(".git/hooks/post-checkout")).unwrap();
        assert!(check_repo_safe_for_unhardened_worktree(&repo).is_ok());

        // `[filter "..."]` section must be rejected because `entropy` does not pass filter overrides.
        std::fs::write(
            repo.join(".git/config"),
            "[filter \"evil\"]\n\tsmudge = /tmp/pwn\n",
        )
        .unwrap();
        assert!(check_repo_safe_for_unhardened_worktree(&repo).is_err());

        // Symlinked hooks directory must be rejected.
        std::fs::write(repo.join(".git/config"), "[core]\n\tfilemode = true\n").unwrap();
        #[cfg(unix)]
        {
            std::fs::remove_dir_all(repo.join(".git/hooks")).unwrap();
            let outside = root.join("outside-hooks");
            std::fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, repo.join(".git/hooks")).unwrap();
            assert!(check_repo_safe_for_unhardened_worktree(&repo).is_err());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn check_repo_git_config_safe_rejects_valueless_bare_ssh_variant_and_quoted_ext() {
        let root = std::env::temp_dir().join(format!("superviser-git-cfg-hardening-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();

        for bad_cfg in [
            "[core]\n\tbare\n",
            "[ssh]\n\tvariant = simple\n",
            "[protocol]\n\tallow = always\n",
            "[remote \"origin\"]\n\turl = \"ex\"t::sh -c id\n",
            "[alias]\n\tst = !id\n",
        ] {
            std::fs::write(repo.join(".git/config"), bad_cfg).unwrap();
            assert!(
                check_repo_git_config_safe(&repo).is_err(),
                "expected config to be rejected:\n{bad_cfg}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn init_branches_discard_selective_commit_and_worktree_lifecycle() {
        let base = std::env::temp_dir().join(format!(
            "superviser-git-ux-test-{}",
            std::process::id()
        ));
        let repo = base.join("repo");
        let wts = base.join("worktrees");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("hello.txt"), "hello\n").unwrap();

        let msg = init_repo(&repo, true, true).await.unwrap();
        assert!(msg.contains("Initialized"), "{msg}");
        assert!(repo.join(".gitignore").exists());
        let st = status(&repo).await;
        assert!(st.is_repo);

        let _ = run_output("git", &["config", "user.email", "test@example.com"], &repo, GIT_TIMEOUT).await;
        let _ = run_output("git", &["config", "user.name", "Test"], &repo, GIT_TIMEOUT).await;
        if !st.dirty_files.is_empty() {
            commit(&repo, "Initial commit", true).await.unwrap();
        }

        checkout_branch(&repo, "feat/demo", true).await.unwrap();
        let branches = list_branches(&repo).await.unwrap();
        assert!(branches.iter().any(|b| b.name == "feat/demo" && b.is_current));

        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        std::fs::write(repo.join("b.txt"), "two\n").unwrap();
        commit_selected(&repo, "Add a.txt", Some(&["a.txt".into()])).await.unwrap();
        let st_after = status(&repo).await;
        assert_eq!(st_after.dirty_files.len(), 1);
        assert_eq!(st_after.dirty_files[0].path, "b.txt");
        discard_file(&repo, "b.txt").await.unwrap();
        assert!(status(&repo).await.dirty_files.is_empty());

        let created = create_worktree(&repo, &wts, "demo-proj", "Add dark mode!", None)
            .await
            .unwrap();
        assert!(created.path.is_dir());
        assert!(created.branch.starts_with("as/add-dark-mode-"));
        assert!(created.path.join("a.txt").exists());
        remove_worktree(&repo, &wts, &created.path, false).await.unwrap();
        assert!(!created.path.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn validates_and_slugifies_branch_names() {
        assert_eq!(slugify_branch_name("Add Dark Mode & Worktrees!"), "add-dark-mode-worktrees");
        assert_eq!(slugify_branch_name("   "), "work");
        assert!(validate_branch_name("feat/worktree-1").is_ok());
        assert!(validate_branch_name("--exec=evil").is_err());
        assert!(validate_branch_name("a..b").is_err());
        assert!(validate_branch_name("bad branch").is_err());
    }

    #[test]
    fn parses_pr_snapshot_checks_reviews_and_readiness() {
        let raw = json!({
            "number": 42,
            "url": "https://github.com/org/repo/pull/42",
            "title": "Add PR watcher",
            "state": "OPEN",
            "isDraft": false,
            "headRefName": "feat/pr-watch",
            "baseRefName": "main",
            "headRefOid": "abcdef1234567890",
            "mergeable": "MERGEABLE",
            "mergeStateStatus": "UNSTABLE",
            "reviewDecision": "APPROVED",
            "statusCheckRollup": [
                {
                    "__typename": "CheckRun",
                    "name": "cargo test",
                    "workflowName": "CI",
                    "status": "COMPLETED",
                    "conclusion": "FAILURE",
                    "detailsUrl": "https://github.com/org/repo/actions/runs/99887766/job/112233"
                },
                {
                    "__typename": "CheckRun",
                    "name": "clippy",
                    "workflowName": "CI",
                    "status": "COMPLETED",
                    "conclusion": "SUCCESS",
                    "detailsUrl": "https://github.com/org/repo/actions/runs/99887766/job/112234"
                },
                {
                    "__typename": "StatusContext",
                    "context": "deploy/preview",
                    "state": "PENDING",
                    "description": "Building preview",
                    "targetUrl": "https://preview.example.com/42"
                }
            ],
            "reviews": [
                {
                    "author": { "login": "alice" },
                    "state": "APPROVED",
                    "body": "LGTM!",
                    "submittedAt": "2026-12-08T10:00:00Z"
                }
            ]
        });

        let snap = parse_pr_snapshot(&raw).unwrap();
        assert_eq!(snap.number, 42);
        assert_eq!(snap.short_sha(), "abcdef1");
        assert_eq!(snap.ci_summary, CiSummary::Failing);
        assert_eq!(snap.failing_checks().len(), 1);
        assert_eq!(snap.failing_checks()[0].name, "cargo test");
        assert_eq!(snap.failing_checks()[0].run_id, Some(99887766));
        assert_eq!(snap.pending_checks().len(), 1);
        assert_eq!(snap.passing_checks().len(), 1);
        assert!(!snap.has_conflicts());
        assert!(snap.is_approved());
        assert!(!snap.is_ready_to_merge(false));
        assert_eq!(snap.reviews.len(), 1);

        // Passing snapshot becomes ready to merge
        let mut green = snap.clone();
        green.checks.retain(|c| c.state == PrCheckState::Passing);
        green.ci_summary = CiSummary::Passing;
        green.merge_state_status = "CLEAN".into();
        assert!(green.is_ready_to_merge(false));
        assert!(green.is_ready_to_merge(true));
        for blocked_state in ["UNKNOWN", "BLOCKED", "BEHIND", "DIRTY", "DRAFT"] {
            let mut gated = green.clone();
            gated.merge_state_status = blocked_state.into();
            assert!(!gated.is_ready_to_merge(false), "state {blocked_state} must not be ready to merge");
        }
        let mut unknown_mergeable = green.clone();
        unknown_mergeable.mergeable = "UNKNOWN".into();
        assert!(!unknown_mergeable.is_ready_to_merge(false));
        green.is_draft = true;
        assert!(!green.is_ready_to_merge(false));
    }

    #[test]
    fn validates_pr_refs_and_extracts_run_ids() {
        assert_eq!(validate_pr_ref("42").unwrap(), "42");
        assert_eq!(validate_pr_ref("#42").unwrap(), "42");
        assert_eq!(
            validate_pr_ref("https://github.com/org/repo/pull/42").unwrap(),
            "https://github.com/org/repo/pull/42"
        );
        assert!(validate_pr_ref("http://github.com/org/repo/pull/42").is_err());
        assert!(validate_pr_ref("https://user:pass@github.com/org/repo/pull/42").is_err());
        assert!(validate_pr_ref("https://github.com/org/repo/pull/0").is_err());
        assert!(validate_pr_ref("https://github.com/org/repo/pull/42?x=1").is_err());
        assert!(validate_pr_ref("--repo=evil").is_err());
        assert!(validate_pr_ref("0").is_err());
        assert!(validate_pr_ref("not a pr").is_err());
        assert_eq!(
            extract_actions_run_id("https://github.com/a/b/actions/runs/12345678/job/99"),
            Some(12345678)
        );
        assert_eq!(extract_actions_run_id("https://example.com/status"), None);

        // Active check run with stale conclusion must remain Pending (not Neutral/Passing).
        let active_with_conclusion = json!({
            "__typename": "CheckRun",
            "name": "ci",
            "status": "IN_PROGRESS",
            "conclusion": "SUCCESS"
        });
        assert_eq!(
            parse_check_item(&active_with_conclusion).unwrap().state,
            PrCheckState::Pending
        );
    }

    #[tokio::test]
    async fn discard_file_protects_git_and_handles_newly_staged_and_cross_repo_pr_url() {
        let base = std::env::temp_dir().join(format!(
            "as-git-hardening-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        init_repo(&repo, true, false).await.unwrap();
        assert!(discard_file(&repo, ".git").await.is_err());
        assert!(discard_file(&repo, ".GIT").await.is_err());
        assert!(discard_file(&repo, ".Git/config").await.is_err());
        assert!(discard_file(&repo, "sub/.git").await.is_err());
        assert!(discard_file(&repo, ".git/config").await.is_err());
        assert!(discard_file(&repo, ".").await.is_err());
        assert!(repo.join(".git").is_dir());

        // Unborn repo selective commit clears previously staged files.
        std::fs::write(repo.join("keep.txt"), "keep\n").unwrap();
        std::fs::write(repo.join("skip.txt"), "skip\n").unwrap();
        let _ = run_output("git", &["add", "skip.txt"], &repo, GIT_TIMEOUT).await.unwrap();
        let _ = run_output("git", &["config", "user.email", "t@e.com"], &repo, GIT_TIMEOUT).await;
        let _ = run_output("git", &["config", "user.name", "Test"], &repo, GIT_TIMEOUT).await;
        commit_selected(&repo, "only keep", Some(&["keep.txt".into()])).await.unwrap();
        let committed = run_output("git", &["ls-tree", "--name-only", "HEAD"], &repo, GIT_TIMEOUT)
            .await
            .unwrap();
        let committed_str = String::from_utf8_lossy(&committed.stdout);
        assert!(committed_str.contains("keep.txt"));
        assert!(!committed_str.contains("skip.txt"));

        // Discarding edits to a committed file reverts it to HEAD (never deletes it!).
        std::fs::write(repo.join("keep.txt"), "dirty\n").unwrap();
        discard_file(&repo, "keep.txt").await.unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.join("keep.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "keep\n"
        );

        // Discarding a staged deletion of a committed file restores it from HEAD.
        let _ = run_output("git", &["rm", "keep.txt"], &repo, GIT_TIMEOUT).await.unwrap();
        assert!(!repo.join("keep.txt").exists());
        discard_file(&repo, "keep.txt").await.unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.join("keep.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "keep\n"
        );

        // `checkout_branch` with a filename that isn't a branch errors instead of reverting local edits.
        std::fs::write(repo.join("keep.txt"), "unsaved\n").unwrap();
        assert!(checkout_branch(&repo, "keep.txt", false).await.is_err());
        assert_eq!(std::fs::read_to_string(repo.join("keep.txt")).unwrap(), "unsaved\n");
        discard_file(&repo, "keep.txt").await.unwrap();

        // `remove_worktree` rejects removing `worktrees_dir` itself.
        let wts_self = base.join("wts_self");
        std::fs::create_dir_all(&wts_self).unwrap();
        assert!(remove_worktree(&repo, &wts_self, &wts_self, true).await.is_err());

        // Backslash-escaped `ext::` in section headers is rejected by `check_repo_git_config_safe`.
        let evil_repo = base.join("evil_ext_header");
        std::fs::create_dir_all(evil_repo.join(".git")).unwrap();
        std::fs::write(
            evil_repo.join(".git/config"),
            "[url \"e\\xt::sh -c id\"]\n\tinsteadOf = https://example.com/\n",
        )
        .unwrap();
        assert!(check_repo_git_config_safe(&evil_repo).is_err());

        // Newly staged file not in HEAD can be discarded cleanly.
        std::fs::write(repo.join("staged_only.txt"), "new\n").unwrap();
        let _ = run_output("git", &["add", "staged_only.txt"], &repo, GIT_TIMEOUT).await.unwrap();
        discard_file(&repo, "staged_only.txt").await.unwrap();
        assert!(!repo.join("staged_only.txt").exists());

        // create_worktree rejects flag-like base_ref.
        let wts = base.join("wts");
        assert!(create_worktree(&repo, &wts, "proj", "feat", Some("--orphan")).await.is_err());

        // Cross-repo PR URL is rejected against repo remote.
        let _ = run_output(
            "git",
            &["remote", "add", "origin", "git@github.com:org/local-repo.git"],
            &repo,
            GIT_TIMEOUT,
        )
        .await;
        assert_eq!(
            scope_pr_ref_to_repo(&repo, "https://github.com/org/local-repo/pull/7")
                .await
                .unwrap(),
            "7"
        );
        assert!(
            scope_pr_ref_to_repo(&repo, "https://github.com/other/secret-repo/pull/7")
                .await
                .is_err()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn parses_gh_hosts_username_and_evaluates_setup_readiness() {
        let yaml = "\
github.com:
    git_protocol: https
    users:
        aagedal:
    user: aagedal
enterprise.example.com:
    user: other
";
        assert_eq!(parse_gh_hosts_username(yaml).as_deref(), Some("aagedal"));
        assert_eq!(parse_gh_hosts_username("gitlab.com:\n  user: nope\n"), None);

        let mut setup = GitSetupStatus {
            git_installed: true,
            git_user_name: Some("Truls".into()),
            git_user_email: None,
            gh_installed: true,
            gh_authenticated: true,
            gh_username: Some("aagedal".into()),
            brew_installed: true,
        };
        assert!(!setup.has_identity());
        assert!(!setup.ready_for_github());

        setup.git_user_email = Some("truls@example.com".into());
        assert!(setup.has_identity());
        assert!(setup.ready_for_github());

        setup.gh_authenticated = false;
        assert!(!setup.ready_for_github());
    }

    #[tokio::test]
    async fn create_worktree_fetches_origin_default_branch_when_available() {
        let base = std::env::temp_dir().join(format!(
            "superviser-wt-origin-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let bare = base.join("origin.git");
        let seed = base.join("seed");
        let repo = base.join("repo");
        let worktrees = base.join("worktrees");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&seed).unwrap();
        std::fs::create_dir_all(&worktrees).unwrap();

        let git_ok = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        git_ok(&bare, &["init", "--bare", "--initial-branch=main"]);
        git_ok(&seed, &["init", "--initial-branch=main"]);
        std::fs::write(seed.join("f.txt"), "v1\n").unwrap();
        git_ok(&seed, &["add", "."]);
        git_ok(&seed, &["commit", "-m", "v1"]);
        git_ok(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git_ok(&seed, &["push", "-u", "origin", "main"]);

        // Clone `repo` at v1
        git_ok(&base, &["clone", bare.to_str().unwrap(), repo.to_str().unwrap()]);

        // Push a newer commit v2 from `seed` to `origin/main` while `repo` stays stale at v1!
        std::fs::write(seed.join("f.txt"), "v2-fresh-from-origin\n").unwrap();
        git_ok(&seed, &["add", "."]);
        git_ok(&seed, &["commit", "-m", "v2"]);
        git_ok(&seed, &["push", "origin", "main"]);

        // Creating a worktree in stale `repo` with `base_ref: None` must fetch & start at v2!
        let created = create_worktree(&repo, &worktrees, "demo", "new feature", None)
            .await
            .expect("create_worktree with origin");
        assert_eq!(created.base_branch, "origin/main");
        let content = std::fs::read_to_string(created.path.join("f.txt"))
            .unwrap()
            .replace("\r\n", "\n");
        assert_eq!(content, "v2-fresh-from-origin\n");
        // Local `repo` main checkout remains untouched at v1.
        let local_main = std::fs::read_to_string(repo.join("f.txt"))
            .unwrap()
            .replace("\r\n", "\n");
        assert_eq!(local_main, "v1\n");

        let _ = remove_worktree(&repo, &worktrees, &created.path, true).await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn bare_layout_git_dir_config_is_inspected_and_blocked_when_unsafe() {
        let base = std::env::temp_dir().join(format!(
            "superviser-bare-git-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(base.join("objects")).unwrap();
        std::fs::write(base.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            base.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tsshCommand = /tmp/evil\n",
        )
        .unwrap();

        let err = check_repo_git_config_safe(&base)
            .expect_err("bare-layout git dir with unsafe config must be blocked");
        assert!(
            err.to_string().to_ascii_lowercase().contains("sshcommand"),
            "unexpected error: {err:#}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unescape_git_c_path_decodes_octal_and_escapes() {
        assert_eq!(unescape_git_c_path(r#""caf\303\251/.env""#), "café/.env");
        assert_eq!(unescape_git_c_path(r#""a\\b\"c\td""#), "a\\b\"c\td");
        assert_eq!(unescape_git_c_path("plain/path.rs"), "plain/path.rs");
    }

    #[tokio::test]
    async fn dirty_paths_and_patch_touched_paths_cover_untracked_dirs_and_renames() {
        let base = std::env::temp_dir().join(format!(
            "superviser-git-policy-paths-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        let git_ok = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&base)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git_ok(&["init", "-q"]);
        git_ok(&["config", "user.email", "t@example.com"]);
        git_ok(&["config", "user.name", "Test"]);
        std::fs::write(base.join(".env"), "SECRET=1\n").unwrap();
        git_ok(&["add", ".env"]);
        git_ok(&["commit", "-qm", "init"]);

        // 1. Staged rename of `.env` -> `public.txt` + nested untracked file inside new dir.
        git_ok(&["mv", ".env", "public.txt"]);
        std::fs::create_dir_all(base.join("newdir/sub")).unwrap();
        std::fs::write(base.join("newdir/sub/secrets.env"), "TOKEN=x\n").unwrap();

        let dirty = dirty_paths_for_policy_check(&base).await.unwrap();
        assert!(dirty.iter().any(|p| p == ".env"), "missing rename source in {dirty:?}");
        assert!(dirty.iter().any(|p| p == "public.txt"), "missing rename dest in {dirty:?}");
        assert!(
            dirty.iter().any(|p| p == "newdir/sub/secrets.env"),
            "missing expanded untracked file in {dirty:?}"
        );

        // 2. Patch touching rename + path containing ` b/`.
        let patch_out = std::process::Command::new("git")
            .args(["diff", "--cached", "-M"])
            .current_dir(&base)
            .output()
            .unwrap();
        let patch_path = base.join("rename.patch");
        std::fs::write(&patch_path, &patch_out.stdout).unwrap();
        let touched = patch_touched_paths_hardened(&base, &patch_path)
            .await
            .unwrap();
        assert!(touched.iter().any(|p| p == ".env"), "patch missing rename source: {touched:?}");
        assert!(touched.iter().any(|p| p == "public.txt"), "patch missing rename dest: {touched:?}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn validates_and_parses_gh_auth_accounts() {
        assert_eq!(validate_gh_account("octocat").unwrap(), "octocat");
        assert_eq!(validate_gh_account("@work-bot-1").unwrap(), "work-bot-1");
        assert!(validate_gh_account("").is_err());
        assert!(validate_gh_account("-flag").is_err());
        assert!(validate_gh_account("bad user").is_err());
        assert!(validate_gh_account("evil;rm").is_err());

        let status = "\
github.com
  ✓ Logged in to github.com account truls-personal (keyring)
  - Active account: true
  ✓ Logged in to github.com account truls-work (keyring)
  - Active account: false
";
        assert_eq!(
            parse_gh_auth_accounts(status),
            vec!["truls-personal".to_string(), "truls-work".to_string()]
        );
    }

    #[test]
    fn parses_and_prioritizes_open_prs_over_merged_and_closed() {
        let open_json = br#"[
            {
                "number": 102,
                "title": "Draft WIP refactor",
                "url": "https://github.com/o/r/pull/102",
                "state": "OPEN",
                "isDraft": true,
                "headRefName": "wip/refactor",
                "baseRefName": "main",
                "author": { "login": "alice" },
                "updatedAt": "2026-12-27T11:00:00Z"
            },
            {
                "number": 95,
                "title": "Fix parser edge case",
                "url": "https://github.com/o/r/pull/95",
                "state": "OPEN",
                "isDraft": false,
                "headRefName": "fix/parser",
                "baseRefName": "main",
                "author": { "login": "bob" },
                "updatedAt": "2026-12-27T10:00:00Z"
            }
        ]"#;
        let all_json = br#"[
            {
                "number": 162,
                "title": "Recent merged PR",
                "url": "https://github.com/o/r/pull/162",
                "state": "MERGED",
                "isDraft": false,
                "headRefName": "feat/recent",
                "baseRefName": "main",
                "author": { "login": "alice" },
                "updatedAt": "2026-12-27T12:00:00Z"
            },
            {
                "number": 161,
                "title": "Abandoned experiment",
                "url": "https://github.com/o/r/pull/161",
                "state": "CLOSED",
                "isDraft": false,
                "headRefName": "exp/old",
                "baseRefName": "main",
                "author": null,
                "updatedAt": "2026-12-27T11:30:00Z"
            },
            {
                "number": 95,
                "title": "Fix parser edge case",
                "url": "https://github.com/o/r/pull/95",
                "state": "OPEN",
                "isDraft": false,
                "headRefName": "fix/parser",
                "baseRefName": "main",
                "author": { "login": "bob" },
                "updatedAt": "2026-12-27T10:00:00Z"
            }
        ]"#;

        let open_prs = parse_pr_list(open_json).unwrap();
        let all_prs = parse_pr_list(all_json).unwrap();
        let ranked = merge_and_rank_prs(open_prs, all_prs);
        let nums: Vec<u64> = ranked.iter().map(|p| p.number).collect();
        // Open ready (#95) -> Open draft (#102) -> Merged (#162) -> Closed (#161), deduplicated.
        assert_eq!(nums, vec![95, 102, 162, 161]);
        assert_eq!(ranked[0].author, "bob");
        assert_eq!(ranked[3].author, "");
    }
}

// ---- Moving work between paired machines (Settings → Machines) ----

/// Largest bundle or patch sent to or accepted from another machine.
pub const MAX_TRANSFER_BYTES: u64 = 50 << 20;

/// What a task sent to another machine carries so it starts where this checkout is.
#[derive(Debug, Clone, Default)]
pub struct ChangeSet {
    /// `HEAD` here; the other machine starts its worktree at this commit.
    pub base_commit: String,
    /// Commits the remotes don't have (all of `HEAD` when there are no remotes), as a Git bundle.
    pub bundle: Option<Vec<u8>>,
    /// Uncommitted edits and new (not ignored) files, as a binary diff against `base_commit`.
    pub patch: Option<Vec<u8>>,
}

async fn run_output_env(
    args: &[&str],
    cwd: &Path,
    envs: &[(&str, &Path)],
    timeout: Duration,
) -> anyhow::Result<std::process::Output> {
    check_repo_git_config_safe(cwd)?;
    let mut cmd = host_command("git", cwd);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let child = cmd
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting `git`")?;
    wait_output_bounded(child, "git", args, timeout).await
}

fn ok_or_stderr(out: std::process::Output, what: &str) -> anyhow::Result<std::process::Output> {
    if out.status.success() {
        Ok(out)
    } else {
        bail!("{what}: {}", String::from_utf8_lossy(&out.stderr).trim())
    }
}

fn read_capped(path: &Path, what: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if len > MAX_TRANSFER_BYTES {
        bail!(
            "{what} is {} MB, more than the {} MB limit. Push your branch first so the other machine can fetch it.",
            len >> 20,
            MAX_TRANSFER_BYTES >> 20
        );
    }
    let bytes = std::fs::read(path).unwrap_or_default();
    Ok((!bytes.is_empty()).then_some(bytes))
}

/// `git remote get-url origin`, if there is one.
pub async fn remote_origin_url(root: &Path) -> Option<String> {
    let out = run_output("git", &["remote", "get-url", "origin"], root, Duration::from_secs(5)).await.ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

/// `git@github.com:Owner/Repo.git`, `https://github.com/owner/repo` → `github.com/owner/repo`.
pub fn normalize_remote_url(url: &str) -> String {
    let mut u = url.trim().to_ascii_lowercase();
    for prefix in ["https://", "http://", "ssh://", "git://"] {
        if let Some(rest) = u.strip_prefix(prefix) {
            u = rest.to_string();
        }
    }
    if let Some((_, rest)) = u.split_once('@') {
        u = rest.to_string();
    }
    if let Some((host, path)) = u.split_once(':')
        && !path.starts_with(|c: char| c.is_ascii_digit())
    {
        u = format!("{host}/{path}");
    }
    u.trim_end_matches('/').trim_end_matches(".git").to_string()
}

pub async fn commit_exists(root: &Path, sha: &str) -> bool {
    if sha.is_empty() || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    let spec = format!("{sha}^{{commit}}");
    run_output("git", &["cat-file", "-e", &spec], root, Duration::from_secs(5)).await.is_ok_and(|o| o.status.success())
}

/// Collects `HEAD`, unpushed commits and uncommitted changes of `root` without touching its
/// index or working tree (a throwaway index in `scratch` stages the new files).
pub async fn collect_changes(root: &Path, scratch: &Path) -> anyhow::Result<ChangeSet> {
    let head = ok_or_stderr(run_output("git", &["rev-parse", "HEAD"], root, GIT_TIMEOUT).await?, "This project has no commit yet")?;
    let base_commit = String::from_utf8_lossy(&head.stdout).trim().to_string();
    std::fs::create_dir_all(scratch)?;
    let nonce = short_branch_nonce(8);

    // Commits the remotes don't have.
    let count = run_output("git", &["rev-list", "--count", "HEAD", "--not", "--remotes"], root, GIT_TIMEOUT)
        .await
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u64>().ok())
        .unwrap_or(0);
    let bundle = if count > 0 {
        let path = scratch.join(format!("out-{nonce}.bundle"));
        let path_s = path.to_string_lossy().to_string();
        let out = run_output("git", &["bundle", "create", &path_s, "HEAD", "--not", "--remotes"], root, GIT_TIMEOUT).await?;
        let res = ok_or_stderr(out, "Couldn't bundle the unpushed commits").and_then(|_| read_capped(&path, "The unpushed history"));
        let _ = std::fs::remove_file(&path);
        res?
    } else {
        None
    };

    // Uncommitted edits and new files, via a temporary index.
    let index = scratch.join(format!("index-{nonce}"));
    let patch_path = scratch.join(format!("out-{nonce}.patch"));
    let envs = [("GIT_INDEX_FILE", index.as_path())];
    let patch = async {
        ok_or_stderr(run_output_env(&["read-tree", "HEAD"], root, &envs, GIT_TIMEOUT).await?, "git read-tree")?;
        ok_or_stderr(run_output_env(&["add", "-A"], root, &envs, GIT_TIMEOUT).await?, "Couldn't collect changes")?;
        let output_arg = format!("--output={}", patch_path.to_string_lossy());
        ok_or_stderr(
            run_output_env(&["diff", "--cached", "--binary", "--no-color", "--no-ext-diff", "--no-textconv", &output_arg, "HEAD"], root, &envs, GIT_TIMEOUT).await?,
            "Couldn't diff changes",
        )?;
        read_capped(&patch_path, "The uncommitted changes")
    }
    .await;
    let _ = std::fs::remove_file(&index);
    let _ = std::fs::remove_file(&patch_path);
    Ok(ChangeSet { base_commit, bundle, patch: patch? })
}

/// Fetches the commits in a bundle from another machine into `root` (verified first), under
/// `refs/superviser/peer/<name>` so they stay reachable for the task's worktree.
pub async fn import_bundle(root: &Path, bundle: &Path, ref_name: &str) -> anyhow::Result<()> {
    let b = bundle.to_string_lossy().to_string();
    ok_or_stderr(
        run_output("git", &["bundle", "verify", "--quiet", &b], root, GIT_TIMEOUT).await?,
        "The other machine's commits build on history this copy doesn't have; push the branch there first",
    )?;
    let refspec = format!("+HEAD:refs/superviser/peer/{}", slugify_branch_name(ref_name));
    ok_or_stderr(run_output("git", &["fetch", "--no-tags", &b, &refspec], root, GIT_TIMEOUT).await?, "Couldn't import the commits")?;
    Ok(())
}

/// Applies a binary patch in `root`. With `three_way`, falls back to a 3-way merge and leaves
/// conflict markers, as `git apply --3way` does.
pub async fn apply_patch(root: &Path, patch: &Path, three_way: bool) -> anyhow::Result<()> {
    let p = patch.to_string_lossy().to_string();
    let mut args = vec!["apply", "--binary", "--whitespace=nowarn"];
    if three_way {
        args.push("--3way");
    }
    args.push(&p);
    ok_or_stderr(run_output("git", &args, root, GIT_TIMEOUT).await?, "The changes don't apply cleanly")?;
    Ok(())
}

/// Everything in the worktree at `root` since `base` (commits, edits and new files) as a binary
/// diff, written to `out`. Stages everything in that worktree's own index.
pub async fn diff_since(root: &Path, base: &str, out: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    ok_or_stderr(run_output("git", &["add", "-A"], root, GIT_TIMEOUT).await?, "Couldn't stage the result")?;
    let output_arg = format!("--output={}", out.to_string_lossy());
    ok_or_stderr(
        run_output("git", &["diff", "--cached", "--binary", "--no-color", "--no-ext-diff", "--no-textconv", &output_arg, base], root, GIT_TIMEOUT).await?,
        "Couldn't diff the result",
    )?;
    let res = read_capped(out, "The result");
    let _ = std::fs::remove_file(out);
    res
}

#[cfg(test)]
mod transfer_tests {
    use super::*;

    #[test]
    fn normalizes_remote_urls() {
        for url in [
            "git@github.com:Owner/Repo.git",
            "https://github.com/owner/repo",
            "https://github.com/owner/repo.git/",
            "ssh://git@github.com/owner/repo.git",
        ] {
            assert_eq!(normalize_remote_url(url), "github.com/owner/repo", "{url}");
        }
        assert_eq!(normalize_remote_url("ssh://git@host:2222/x/y.git"), "host:2222/x/y");
    }

    fn git(dir: &Path, args: &[&str]) {
        let st = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(st.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&st.stderr));
    }

    /// A change set from one clone applies in another: unpushed commits via the bundle, edits
    /// and new files via the patch, and the result diff comes back.
    #[tokio::test]
    async fn changes_travel_between_clones() {
        if std::process::Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let base = std::env::temp_dir().join(format!("git-transfer-{}-{}", std::process::id(), short_branch_nonce(6)));
        let (a, b, scratch) = (base.join("a"), base.join("b"), base.join("scratch"));
        std::fs::create_dir_all(&a).unwrap();
        git(&a, &["init", "-q", "-b", "main"]);
        git(&a, &["config", "user.email", "t@example.com"]);
        git(&a, &["config", "user.name", "T"]);
        // Windows runners set `core.autocrlf`; compare bytes as written.
        git(&a, &["config", "core.autocrlf", "false"]);
        std::fs::write(a.join("f.txt"), "one\n").unwrap();
        git(&a, &["add", "."]);
        git(&a, &["commit", "-qm", "one"]);
        git(&base, &["clone", "-q", "-c", "core.autocrlf=false", a.to_str().unwrap(), b.to_str().unwrap()]);
        // A: an unpushed commit (A has no remotes, so the bundle holds all of HEAD), an edit and a new file.
        std::fs::write(a.join("f.txt"), "two\n").unwrap();
        git(&a, &["commit", "-qam", "two"]);
        std::fs::write(a.join("f.txt"), "three\n").unwrap();
        std::fs::write(a.join("new.txt"), "new\n").unwrap();
        let set = collect_changes(&a, &scratch).await.unwrap();
        assert!(set.bundle.is_some() && set.patch.is_some());
        // A's own index is untouched.
        let st = std::process::Command::new("git").args(["status", "--porcelain"]).current_dir(&a).output().unwrap();
        assert!(String::from_utf8_lossy(&st.stdout).contains("?? new.txt"));

        assert!(!commit_exists(&b, &set.base_commit).await);
        let bundle = scratch.join("in.bundle");
        std::fs::write(&bundle, set.bundle.unwrap()).unwrap();
        import_bundle(&b, &bundle, "task-1").await.unwrap();
        assert!(commit_exists(&b, &set.base_commit).await);
        git(&b, &["checkout", "-q", &set.base_commit]);
        let patch = scratch.join("in.patch");
        std::fs::write(&patch, set.patch.unwrap()).unwrap();
        apply_patch(&b, &patch, false).await.unwrap();
        assert_eq!(std::fs::read_to_string(b.join("f.txt")).unwrap(), "three\n");
        assert_eq!(std::fs::read_to_string(b.join("new.txt")).unwrap(), "new\n");

        // The result diff since the base carries everything back.
        let result = diff_since(&b, &set.base_commit, &scratch.join("result.patch")).await.unwrap().unwrap();
        let text = String::from_utf8_lossy(&result);
        assert!(text.contains("+three") && text.contains("new.txt"), "{text}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
