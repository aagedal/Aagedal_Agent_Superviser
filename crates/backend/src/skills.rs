//! Reusable agent skills stored in standard `SKILL.md` format (YAML frontmatter + Markdown body).
//!
//! Core discovery, parsing, formatting, and AI drafting live in [`entropy::skills`] so Agent
//! Superviser and the standalone Entropy TUI share identical skill behavior. This module adapts
//! them to Agent Superviser's app data directory, OpenCode compatibility path, and live `App` state.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SKILL_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Maximum size of a single file copied inside a skill directory (2 MiB).
const MAX_SKILL_FILE_BYTES: u64 = 2 * 1024 * 1024;

struct StageDirGuard(PathBuf);

impl Drop for StageDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn create_private_stage_dir(parent: &Path, prefix: &str) -> anyhow::Result<StageDirGuard> {
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    for attempt in 0..32u32 {
        let seq = SKILL_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let ts = superviser_core::knowledge::now_unix_secs();
        let candidate = parent.join(format!(
            ".{prefix}-{}-{ts}-{seq}-{attempt}",
            std::process::id()
        ));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&candidate) {
            Ok(()) => return Ok(StageDirGuard(candidate)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("creating staging dir {}", candidate.display()));
            }
        }
    }
    bail!("Failed to allocate a unique staging directory under {}", parent.display());
}

use anyhow::{Context, bail};
use entropy::ModelEndpoint;
pub use entropy::skills::{Skill, SkillScope, delete_skill, format_skill_prompt, slugify};
use futures_util::StreamExt;
use superviser_core::knowledge::{extract_skill_repo_tar_gz, github_http_client};
use superviser_core::{opencode, secrets};

use crate::state::App;

/// Maximum GitHub skill repository tarball size (32 MiB).
const MAX_SKILL_TARBALL_BYTES: u64 = 32 * 1024 * 1024;

/// A single skill entry listed inside a [`CuratedSkillCollection`] for preview & selective install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CuratedSkillEntry {
    pub slug: &'static str,
    pub summary: &'static str,
}

/// A curated GitHub repository of invocable `SKILL.md` workflows surfaced in Settings → Knowledge → Skills.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CuratedSkillCollection {
    pub key: &'static str,
    pub title: &'static str,
    pub author: &'static str,
    pub repo: &'static str,
    pub license: &'static str,
    pub tagline: &'static str,
    pub prerequisites: &'static str,
    pub skills: &'static [CuratedSkillEntry],
}

/// Curated third-party `SKILL.md` skill collections available for one-click install.
pub const CURATED_SKILL_COLLECTIONS: &[CuratedSkillCollection] = &[CuratedSkillCollection {
    key: "tstack",
    title: "tstack (Theo / T3)",
    author: "Theo Browne (@t3dotgg)",
    repo: "t3dotgg/tstack",
    license: "MIT",
    tagline: "Battle-tested agent workflow skills for PR creation, code review, CI babysitting, rebasing, and shipping.",
    prerequisites: "PR workflows use an authenticated `gh` CLI; `babysit-pr` uses `python3`; `council` & `sol-loop` target multi-model / subagent harnesses.",
    skills: &[
        CuratedSkillEntry {
            slug: "file-pr",
            summary: "Write crisp, problem-focused pull request descriptions",
        },
        CuratedSkillEntry {
            slug: "full-stop",
            summary: "Validate, review, and open a PR — stopping for human merge",
        },
        CuratedSkillEntry {
            slug: "full-send",
            summary: "End-to-end validation, PR creation, CI monitoring, and merge",
        },
        CuratedSkillEntry {
            slug: "babysit-pr",
            summary: "Watch CI checks and review comments on an active PR",
        },
        CuratedSkillEntry {
            slug: "council",
            summary: "Gather multi-model reviews until reviewers reach consensus",
        },
        CuratedSkillEntry {
            slug: "sol-loop",
            summary: "Iterative self-review loop until changes look clean",
        },
        CuratedSkillEntry {
            slug: "modernize",
            summary: "Rebase older PRs and check whether changes are still relevant",
        },
        CuratedSkillEntry {
            slug: "takeover",
            summary: "Resume another contributor's branch or PR while keeping credit",
        },
        CuratedSkillEntry {
            slug: "catch-up",
            summary: "Re-orient quickly on an older branch or thread",
        },
        CuratedSkillEntry {
            slug: "leaving-pr-comments",
            summary: "Leave clear, concise, actionable PR review comments",
        },
    ],
}];

/// Result summary returned after installing skills from a GitHub repo or local folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillInstallReport {
    pub installed: Vec<String>,
    pub skipped_existing: Vec<String>,
    pub discovered_count: usize,
}

/// Primary user-global skills directory where saved & imported skills are written.
pub fn global_skills_dir(data_dir: &Path) -> PathBuf {
    opencode::config_dir()
        .map(|d| d.join("skills"))
        .unwrap_or_else(|| data_dir.join("skills"))
}

/// Discovers all user-global skills (plus lowest-precedence built-in skills) without requiring an
/// active project.
pub fn discover_global_skills(data_dir: &Path) -> Vec<Skill> {
    discover_with_trust(None, data_dir, false)
}

/// Returns `true` if `skill` is the managed built-in fallback copy (rather than a user-saved or
/// imported skill).
pub fn is_builtin_skill(skill: &Skill, data_dir: &Path) -> bool {
    skill.path.starts_with(data_dir.join("builtin-skills"))
}

/// Discovers all available project (`.entropy/skills`, `.agents/skills`, `.opencode/skills`)
/// and global skills. By default global skills take precedence so untrusted repositories cannot
/// shadow user global skills; call [`discover_with_trust`] with `project_precedence: true` for
/// explicitly trusted workspaces.
pub fn discover(project_root: Option<&Path>, data_dir: &Path) -> Vec<Skill> {
    discover_with_trust(project_root, data_dir, false)
}

/// Discovers project and global skills with explicit precedence control.
pub fn discover_with_trust(
    project_root: Option<&Path>,
    data_dir: &Path,
    project_precedence: bool,
) -> Vec<Skill> {
    let mut global_dirs: Vec<PathBuf> = Vec::new();
    if let Some(oc) = opencode::config_dir() {
        global_dirs.push(oc.join("skills"));
    }
    global_dirs.push(data_dir.join("skills"));
    for dir in entropy::skills::default_global_dirs() {
        if !global_dirs.contains(&dir) {
            global_dirs.push(dir);
        }
    }
    let mut discovered =
        entropy::skills::discover_in_with_trust(project_root, &global_dirs, project_precedence);
    // Append built-in default skills only if no user global/project skill overrides the same name.
    for builtin in builtin_skills(data_dir) {
        if !discovered.iter().any(|s| s.name == builtin.name) {
            discovered.push(builtin);
        }
    }
    discovered
}

/// Built-in lowest-precedence skills bundled with Agent Superviser (can be overridden by any
/// global or project `SKILL.md` of the same name).
fn builtin_skills(data_dir: &Path) -> Vec<Skill> {
    let dir = data_dir.join("builtin-skills");
    let meeting_notes_path = dir.join("meeting-notes").join("SKILL.md");
    let instructions = "\
Turn a recorded or ongoing meeting into clear, actionable meeting notes.\n\
\n\
1. Call `read_meeting_transcript` (or `transcribe_audio` if the user named an audio file) to read the transcript and any user meeting notes.\n\
2. Treat the user's `## Notes` (attendee names, acronyms, domain terms, agenda, and highlights) as authoritative ground truth: use them to self-correct any speech-to-text misspellings of proper nouns or technical terms in the transcript.\n\
3. Produce a concise Markdown summary with:\n\
   - **Summary** (3–5 crisp bullets capturing the purpose and outcome)\n\
   - **Key Decisions** (explicit decisions agreed upon, with timestamps if helpful)\n\
   - **Action Items** (`- [ ] Owner — Task (deadline if mentioned)`)\n\
   - **Open Questions / Risks** (unresolved items needing follow-up)\n\
4. Match the language of the meeting unless the user asked for a different language.\n\
5. If the user asks to save the notes, write them to a clean Markdown file in the workspace (e.g. alongside the transcript in `meetings/`).";

    // Materialize/refresh the managed SKILL.md on disk so `allowed_read_files` and Edit/View stay in sync.
    let body = format!(
        "---\nname: meeting-notes\ndescription: Summarize a recorded or live meeting transcript into decisions, action items, and open questions.\n---\n\n{instructions}\n"
    );
    if std::fs::read_to_string(&meeting_notes_path).ok().as_deref() != Some(body.as_str()) {
        if let Some(parent) = meeting_notes_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = superviser_core::paths::write_private(&meeting_notes_path, body.as_bytes());
    }

    vec![Skill {
        name: "meeting-notes".to_string(),
        description: "Summarize a recorded or live meeting transcript into decisions, action items, and open questions.".to_string(),
        instructions: instructions.to_string(),
        path: meeting_notes_path,
        scope: SkillScope::Global,
    }]
}

/// Saves (creates or updates) a skill as `<dir>/<slug>/SKILL.md`.
pub fn save_skill(
    scope: SkillScope,
    project_root: Option<&Path>,
    data_dir: &Path,
    name: &str,
    description: &str,
    instructions: &str,
) -> anyhow::Result<Skill> {
    let base_dir = match scope {
        SkillScope::Project => project_root
            .context("Select a project first to save a project skill.")?
            .join(".opencode")
            .join("skills"),
        SkillScope::Global => opencode::config_dir()
            .map(|d| d.join("skills"))
            .unwrap_or_else(|| data_dir.join("skills")),
    };
    entropy::skills::save_skill_in(&base_dir, scope, name, description, instructions)
}

/// Saves a new or edited skill while preserving existing harness directories and companion files.
///
/// - When `editing_original` is `Some(old)` for a non-built-in skill of the same `scope` and the
///   normalized slug is unchanged, updates `old.path` atomically in place (never relocating it out
///   of `~/.config/agents/skills/`, `~/.config/entropy/skills/`, etc., and preserving all sibling
///   companion files such as `scripts/`).
/// - When renaming an existing non-built-in skill of the same `scope` to a new slug, stages the
///   updated `SKILL.md` together with sibling companion files (rejecting any symlinks), atomically
///   swaps the target directory into place, and removes the old skill directory only when it
///   resides under the same skills root.
/// - When creating a new skill or overriding a built-in skill, writes under the default skills root.
pub fn save_edited_skill(
    editing_original: Option<&Skill>,
    scope: SkillScope,
    project_root: Option<&Path>,
    data_dir: &Path,
    name: &str,
    description: &str,
    instructions: &str,
) -> anyhow::Result<Skill> {
    let default_base_dir = match scope {
        SkillScope::Project => project_root
            .context("Select a project first to save a project skill.")?
            .join(".opencode")
            .join("skills"),
        SkillScope::Global => global_skills_dir(data_dir),
    };
    save_edited_skill_in(
        editing_original,
        &default_base_dir,
        scope,
        data_dir,
        name,
        description,
        instructions,
    )
}

fn reject_skill_symlink(path: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("Refusing to operate on symlinked skill path {}.", path.display())
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("inspecting {}", path.display())),
    }
}

fn atomic_replace_skill_file(target: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    reject_skill_symlink(target)?;
    let parent = target
        .parent()
        .context("skill file path has no parent directory")?;
    reject_skill_symlink(parent)?;
    let seq = SKILL_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".skill-md-{}-{seq}.tmp", std::process::id()));
    if let Err(err) = superviser_core::paths::write_private(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("staging {}", target.display()));
    }
    if let Err(err) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("replacing {}", target.display()));
    }
    Ok(())
}

fn copy_companion_files_rejecting_symlinks(
    src: &Path,
    dst: &Path,
    depth: usize,
) -> anyhow::Result<()> {
    if depth > 4 {
        return Ok(());
    }
    reject_skill_symlink(src)?;
    std::fs::create_dir_all(dst).with_context(|| format!("creating {}", dst.display()))?;
    for entry in std::fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let src_path = entry.path();
        if ft.is_symlink() {
            bail!(
                "Refusing to copy symlinked companion path {} during skill rename.",
                src_path.display()
            );
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        if depth == 0 && name_str == "SKILL.md" {
            continue;
        }
        let dst_path = dst.join(&name);
        if ft.is_dir() {
            copy_companion_files_rejecting_symlinks(&src_path, &dst_path, depth + 1)?;
        } else if ft.is_file() {
            let meta = entry.metadata()?;
            if meta.len() > MAX_SKILL_FILE_BYTES {
                bail!(
                    "Companion file {} exceeds maximum allowed skill file size ({} MiB).",
                    src_path.display(),
                    MAX_SKILL_FILE_BYTES / (1024 * 1024)
                );
            }
            let bytes = std::fs::read(&src_path)
                .with_context(|| format!("reading companion file {}", src_path.display()))?;
            superviser_core::paths::write_private(&dst_path, &bytes)
                .with_context(|| format!("writing companion file {}", dst_path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let was_exec = (meta.permissions().mode() & 0o111) != 0;
                let is_script = was_exec
                    || bytes.starts_with(b"#!")
                    || src
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| {
                            n.eq_ignore_ascii_case("scripts") || n.eq_ignore_ascii_case("bin")
                        });
                if is_script {
                    let _ = std::fs::set_permissions(
                        &dst_path,
                        std::fs::Permissions::from_mode(0o700),
                    );
                }
            }
        }
    }
    Ok(())
}

fn save_edited_skill_in(
    editing_original: Option<&Skill>,
    default_base_dir: &Path,
    scope: SkillScope,
    data_dir: &Path,
    name: &str,
    description: &str,
    instructions: &str,
) -> anyhow::Result<Skill> {
    let slug = slugify(name);
    if slug.is_empty() {
        bail!("Skill name must contain at least one letter or number.");
    }

    let Some(old) = editing_original
        .filter(|orig| !is_builtin_skill(orig, data_dir) && orig.scope == scope)
    else {
        return entropy::skills::save_skill_in(
            default_base_dir,
            scope,
            name,
            description,
            instructions,
        );
    };

    if old.path.file_name().and_then(|n| n.to_str()) != Some("SKILL.md") {
        bail!(
            "Refusing to edit unexpected skill path {}.",
            old.path.display()
        );
    }
    let old_skill_dir = old
        .path
        .parent()
        .context("existing skill path has no parent directory")?;
    reject_skill_symlink(old_skill_dir)?;
    reject_skill_symlink(&old.path)?;

    if old.name == slug {
        // Edit in place: render validated SKILL.md via entropy::skills into a private temp stage,
        // then atomically replace `old.path` inside its existing directory so companion files and
        // original harness location are preserved.
        let render_stage = create_private_stage_dir(old_skill_dir, "skill-render")?;
        let mut rendered = entropy::skills::save_skill_in(
            &render_stage.0,
            scope,
            name,
            description,
            instructions,
        )?;
        let bytes = std::fs::read(&rendered.path)
            .with_context(|| format!("reading staged {}", rendered.path.display()))?;
        drop(render_stage);
        atomic_replace_skill_file(&old.path, &bytes)?;
        rendered.path = old.path.clone();
        return Ok(rendered);
    }

    // Rename: stage updated SKILL.md + sibling companion files (rejecting symlinks), swap target
    // atomically, and remove old skill directory only when it resides under the same skills root.
    std::fs::create_dir_all(default_base_dir)
        .with_context(|| format!("creating {}", default_base_dir.display()))?;
    reject_skill_symlink(default_base_dir)?;
    let target_dir = default_base_dir.join(&slug);
    reject_skill_symlink(&target_dir)?;

    let staging = create_private_stage_dir(default_base_dir, &format!("rename-{slug}"))?;
    copy_companion_files_rejecting_symlinks(old_skill_dir, &staging.0, 0)?;

    let render_stage = create_private_stage_dir(default_base_dir, &format!("render-{slug}"))?;
    let mut rendered =
        entropy::skills::save_skill_in(&render_stage.0, scope, name, description, instructions)?;
    let bytes = std::fs::read(&rendered.path)
        .with_context(|| format!("reading staged {}", rendered.path.display()))?;
    drop(render_stage);

    superviser_core::paths::write_private(&staging.0.join("SKILL.md"), &bytes)
        .with_context(|| format!("writing staged SKILL.md for `{slug}`"))?;

    swap_dir_atomically(&staging.0, &target_dir)?;

    if let (Some(old_root), Ok(canon_target_root), Ok(canon_target_dir)) = (
        old_skill_dir.parent(),
        std::fs::canonicalize(default_base_dir),
        std::fs::canonicalize(&target_dir),
    ) && let Ok(canon_old_root) = std::fs::canonicalize(old_root)
        && let Ok(canon_old_dir) = std::fs::canonicalize(old_skill_dir)
        && canon_old_root == canon_target_root
        && canon_old_dir != canon_target_dir
        && canon_old_dir.parent() == Some(canon_target_root.as_path())
    {
        let _ = std::fs::remove_dir_all(&canon_old_dir);
    }

    rendered.path = target_dir.join("SKILL.md");
    Ok(rendered)
}

/// Uses the currently loaded model (in a separate, tool-free side request) to draft a reusable
/// skill from a short idea/goal. Returns `(slug_name, description, instructions)`.
pub async fn draft_skill_with_model(
    app: &App,
    name_hint: &str,
    goal: &str,
    preferred_model_id: Option<&str>,
) -> anyhow::Result<(String, String, String)> {
    let guard_url = app
        .guard_url()
        .ok_or_else(|| anyhow::anyhow!("The guard isn't running."))?;
    let (model, context_window) = preferred_model_id
        .and_then(|id| app.loaded(id))
        .or_else(|| app.latest_model())
        .ok_or_else(|| anyhow::anyhow!("Load a model first to draft a skill with AI."))?;
    let endpoint = ModelEndpoint::new(
        format!("{}/chat/completions", guard_url.trim_end_matches('/')),
        secrets::local_api_key(&app.paths)?,
        model.alias,
        context_window,
    );
    entropy::skills::draft_skill(&endpoint, name_hint, goal).await
}

/// Normalizes a GitHub repository reference (`"t3dotgg/tstack"`, `"https://github.com/t3dotgg/tstack"`,
/// or `"https://github.com/t3dotgg/tstack.git"`) into `"owner/repo"`.
pub fn normalize_github_repo(input: &str) -> anyhow::Result<String> {
    let trimmed = input.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        bail!("Enter a GitHub repository (for example `t3dotgg/tstack`).");
    }
    let stripped = if let Some(rest) = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
        .or_else(|| trimmed.strip_prefix("github.com/"))
    {
        rest
    } else if trimmed.contains("://") {
        bail!("Only GitHub repository URLs (`https://github.com/owner/repo`) or `owner/repo` shorthand are supported here.");
    } else {
        trimmed
    };
    let mut parts = stripped.split('/').filter(|s| !s.is_empty());
    let owner = parts.next().unwrap_or("");
    let repo_raw = parts.next().unwrap_or("");
    let repo = repo_raw.strip_suffix(".git").unwrap_or(repo_raw);
    let valid_seg = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !valid_seg(owner) || !valid_seg(repo) {
        bail!("Invalid GitHub repository `{input}`. Expected `owner/repo` (for example `t3dotgg/tstack`).");
    }
    Ok(format!("{owner}/{repo}"))
}

/// Downloads a GitHub repository tarball and installs discovered `SKILL.md` skills into the
/// user-global skills directory.
///
/// When `only_slugs` is `Some(list)` and non-empty, only matching skill slugs are installed.
pub async fn install_github_skill_repo(
    data_dir: &Path,
    repo_or_url: &str,
    only_slugs: Option<&[String]>,
    overwrite: bool,
) -> anyhow::Result<SkillInstallReport> {
    let repo = normalize_github_repo(repo_or_url)?;
    let url = format!("https://api.github.com/repos/{repo}/tarball");
    let parsed_url = superviser_core::knowledge::opds::validate_remote_url(&url, true, false)
        .with_context(|| format!("refusing unsafe GitHub URL for {repo}"))?;

    let http = github_http_client();
    let response = http
        .get(parsed_url)
        .send()
        .await
        .with_context(|| format!("downloading skill repository {repo}"))?
        .error_for_status()
        .with_context(|| format!("GitHub returned an error for `{repo}` (check repo name and network access)"))?;
    superviser_core::knowledge::opds::validate_remote_url_parsed(response.url(), true, false)
        .with_context(|| format!("repository `{repo}` redirected to a disallowed URL"))?;

    let mut stream = response.bytes_stream();
    let mut archive_bytes = Vec::new();
    let mut done: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("reading skill repository archive")?;
        done = done.saturating_add(chunk.len() as u64);
        if done > MAX_SKILL_TARBALL_BYTES {
            bail!(
                "Skill repository archive exceeds maximum allowed size ({} MiB).",
                MAX_SKILL_TARBALL_BYTES / (1024 * 1024)
            );
        }
        archive_bytes.extend_from_slice(&chunk);
    }

    let dest_root = global_skills_dir(data_dir);
    let stage_parent = dest_root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| data_dir.to_path_buf());
    let only_owned: Option<HashSet<String>> = only_slugs
        .filter(|list| !list.is_empty())
        .map(|list| list.iter().map(|s| slugify(s)).filter(|s| !s.is_empty()).collect());

    tokio::task::spawn_blocking(move || {
        let stage = create_private_stage_dir(&stage_parent, "skill-stage")?;
        extract_skill_repo_tar_gz(&archive_bytes, &stage.0)?;
        install_skills_from_dir(&stage.0, &dest_root, only_owned.as_ref(), overwrite)
    })
    .await
    .context("skill extraction task panicked")?
}

/// Imports one or more `SKILL.md` skills from a local folder into the user-global skills directory.
pub fn install_local_skill_folder(
    data_dir: &Path,
    folder: &Path,
    overwrite: bool,
) -> anyhow::Result<SkillInstallReport> {
    let dest_root = global_skills_dir(data_dir);
    install_skills_from_dir(folder, &dest_root, None, overwrite)
}

/// Imports user-global skills from another coding harness (`claude`, `codex`, `cursor`, `opencode`,
/// `gemini`, `pi`, `agents`) or a Git URL using Entropy's cross-harness importer (optionally
/// adapting instructions for local models with `--adapt`).
pub async fn import_skills_from_source(
    app: &App,
    source: &str,
    adapt: bool,
    overwrite: bool,
) -> anyhow::Result<String> {
    let source = source.trim();
    if source.is_empty() {
        bail!("Specify a skill source (for example `claude`, `codex`, or a Git URL).");
    }
    let parsed_source = entropy::SkillImportSource::parse(source).ok_or_else(|| {
        anyhow::anyhow!(
            "Unknown skill source `{source}`. Use `claude`, `codex`, `cursor`, `opencode`, `gemini`, `pi`, `agents`, a local folder path, or a Git URL."
        )
    })?;
    let opts = entropy::SkillImportOptions {
        source: parsed_source,
        only: Vec::new(),
        rename_to: None,
        include_project: false,
        apply: true,
        overwrite,
        adapt,
    };
    let endpoint = if adapt {
        let guard_url = app
            .guard_url()
            .ok_or_else(|| anyhow::anyhow!("The guard isn't running."))?;
        let (model, context_window) = app
            .latest_model()
            .ok_or_else(|| anyhow::anyhow!("Load a local model first to adapt skills with AI."))?;
        Some(ModelEndpoint::new(
            format!("{}/chat/completions", guard_url.trim_end_matches('/')),
            secrets::local_api_key(&app.paths)?,
            model.alias,
            context_window,
        ))
    } else {
        None
    };
    let home_dir = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let dest = global_skills_dir(&app.paths.data);
    let _ = std::fs::create_dir_all(&dest);
    let res = entropy::execute_skill_import(
        opts,
        app.paths.data.clone(),
        home_dir,
        Some(dest),
        endpoint,
    )
    .await;
    if res.is_error {
        bail!("{}", res.message);
    }
    Ok(res.message)
}

fn install_skills_from_dir(
    source_root: &Path,
    dest_root: &Path,
    only_slugs: Option<&HashSet<String>>,
    overwrite: bool,
) -> anyhow::Result<SkillInstallReport> {
    if !source_root.is_dir() {
        bail!("{} is not a directory.", source_root.display());
    }
    let mut skill_dirs: Vec<(String, PathBuf)> = Vec::new();
    collect_skill_dirs(source_root, 0, &mut skill_dirs)?;

    // Deduplicate by slug (keeping first match in deterministic sorted order).
    skill_dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut seen = HashSet::new();
    skill_dirs.retain(|(slug, _)| seen.insert(slug.clone()));

    let discovered_count = skill_dirs.len();
    if discovered_count == 0 {
        bail!(
            "No `SKILL.md` files found in {}. Expected `<skill-name>/SKILL.md` folders.",
            source_root.display()
        );
    }

    std::fs::create_dir_all(dest_root)
        .with_context(|| format!("creating {}", dest_root.display()))?;

    let canon_dest = std::fs::canonicalize(dest_root)
        .with_context(|| format!("resolving {}", dest_root.display()))?;
    if let Ok(canon_src) = std::fs::canonicalize(source_root)
        && (canon_src == canon_dest || canon_dest.starts_with(&canon_src))
    {
        bail!(
            "Refusing to import skills from {} into overlapping destination {}.",
            source_root.display(),
            dest_root.display()
        );
    }

    let mut report = SkillInstallReport {
        discovered_count,
        ..Default::default()
    };

    for (slug, src_dir) in skill_dirs {
        if let Some(filter) = only_slugs
            && !filter.contains(&slug)
        {
            continue;
        }
        let target_dir = dest_root.join(&slug);
        if let Ok(meta) = std::fs::symlink_metadata(&target_dir)
            && meta.file_type().is_symlink()
        {
            bail!(
                "Refusing to overwrite symlinked skill directory {}.",
                target_dir.display()
            );
        }
        if target_dir.join("SKILL.md").exists() && !overwrite {
            report.skipped_existing.push(slug);
            continue;
        }
        let staging = create_private_stage_dir(dest_root, &format!("install-{slug}"))?;
        copy_skill_dir_safely(&src_dir, &staging.0, 0)?;
        if !staging.0.join("SKILL.md").is_file() {
            bail!(
                "Skill `{slug}` did not contain a valid regular SKILL.md after safe copy."
            );
        }
        swap_dir_atomically(&staging.0, &target_dir)?;
        report.installed.push(slug);
    }

    if report.installed.is_empty() && report.skipped_existing.is_empty() {
        bail!("None of the selected skills were found in that repository.");
    }

    Ok(report)
}

fn collect_skill_dirs(
    dir: &Path,
    depth: usize,
    out: &mut Vec<(String, PathBuf)>,
) -> anyhow::Result<()> {
    if depth > 4 {
        return Ok(());
    }
    let skill_md = dir.join("SKILL.md");
    if let Ok(meta) = std::fs::symlink_metadata(&skill_md)
        && meta.file_type().is_file()
        && !meta.file_type().is_symlink()
        && meta.len() <= MAX_SKILL_FILE_BYTES
    {
        let slug = infer_skill_slug(&skill_md, dir);
        if !slug.is_empty() {
            out.push((slug, dir.to_path_buf()));
        }
        // Do not recurse into a skill's own subfolders once SKILL.md is found.
        return Ok(());
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), ".git" | "node_modules" | "target") {
            continue;
        }
        collect_skill_dirs(&entry.path(), depth + 1, out)?;
    }
    Ok(())
}

fn infer_skill_slug(skill_md: &Path, parent_dir: &Path) -> String {
    if let Ok(file) = std::fs::File::open(skill_md) {
        let mut buf = String::new();
        if file.take(64 * 1024).read_to_string(&mut buf).is_ok()
            && let Some(front_name) = parse_frontmatter_name(&buf)
        {
            let s = slugify(&front_name);
            if !s.is_empty() {
                return s;
            }
        }
    }
    parent_dir
        .file_name()
        .and_then(|n| n.to_str())
        .map(slugify)
        .unwrap_or_default()
}

fn swap_dir_atomically(staging: &Path, target: &Path) -> anyhow::Result<()> {
    let backup = if target.exists() {
        let parent = target.parent().unwrap_or_else(|| Path::new("."));
        let seq = SKILL_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let bak = parent.join(format!(".skill-backup-{}-{seq}", std::process::id()));
        std::fs::rename(target, &bak)
            .with_context(|| format!("backing up {}", target.display()))?;
        Some(bak)
    } else {
        None
    };

    if let Err(err) = std::fs::rename(staging, target) {
        if let Some(ref bak) = backup {
            let _ = std::fs::rename(bak, target);
        }
        return Err(err).with_context(|| format!("installing skill into {}", target.display()));
    }

    if let Some(bak) = backup {
        let _ = std::fs::remove_dir_all(&bak);
    }
    Ok(())
}

fn parse_frontmatter_name(raw: &str) -> Option<String> {
    let mut lines = raw.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("name:") {
            let val = rest.trim().trim_matches('"').trim_matches('\'').trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn copy_skill_dir_safely(src: &Path, dst: &Path, depth: usize) -> anyhow::Result<()> {
    if depth > 4 {
        return Ok(());
    }
    std::fs::create_dir_all(dst).with_context(|| format!("creating {}", dst.display()))?;
    for entry in std::fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        if ft.is_dir() {
            copy_skill_dir_safely(&src_path, &dst_path, depth + 1)?;
        } else if ft.is_file() {
            let meta = entry.metadata()?;
            if meta.len() > 2 * 1024 * 1024 {
                continue;
            }
            let bytes = std::fs::read(&src_path)?;
            superviser_core::paths::write_private(&dst_path, &bytes)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                // Mark companion scripts under `scripts/` or `.sh`/`.py` with shebang as executable.
                let is_script = bytes.starts_with(b"#!")
                    || src
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case("scripts") || n.eq_ignore_ascii_case("bin"));
                if is_script {
                    let _ = std::fs::set_permissions(&dst_path, std::fs::Permissions::from_mode(0o700));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugifies_names_cleanly() {
        assert_eq!(slugify("/Code Review!"), "code-review");
        assert_eq!(slugify("  my_skill  "), "my-skill");
        assert_eq!(slugify("rust--tests"), "rust-tests");
        assert_eq!(slugify("///"), "");
    }

    #[test]
    fn normalizes_github_repo_inputs() {
        assert_eq!(normalize_github_repo("t3dotgg/tstack").unwrap(), "t3dotgg/tstack");
        assert_eq!(
            normalize_github_repo("https://github.com/t3dotgg/tstack/").unwrap(),
            "t3dotgg/tstack"
        );
        assert_eq!(
            normalize_github_repo("https://github.com/t3dotgg/tstack.git").unwrap(),
            "t3dotgg/tstack"
        );
        assert!(normalize_github_repo("https://example.com/a/b").is_err());
        assert!(normalize_github_repo("../evil/repo").is_err());
    }

    #[test]
    fn installs_selected_skills_from_folder_and_respects_overwrite() {
        let base = std::env::temp_dir().join(format!(
            "superviser-skills-install-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let dest = base.join("dest");
        std::fs::create_dir_all(repo.join("skills/file-pr")).unwrap();
        std::fs::create_dir_all(repo.join("skills/babysit-pr/scripts")).unwrap();
        std::fs::write(
            repo.join("skills/file-pr/SKILL.md"),
            "---\nname: file-pr\ndescription: File a PR\n---\n\nWrite a crisp PR.\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("skills/babysit-pr/SKILL.md"),
            "---\nname: babysit-pr\ndescription: Watch CI\n---\n\nRun scripts/pr-wait.\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("skills/babysit-pr/scripts/pr-wait"),
            "#!/usr/bin/env python3\nprint('ok')\n",
        )
        .unwrap();

        let filter: HashSet<String> = ["file-pr".to_string()].into_iter().collect();
        let report1 = install_skills_from_dir(&repo, &dest, Some(&filter), false).unwrap();
        assert_eq!(report1.discovered_count, 2);
        assert_eq!(report1.installed, vec!["file-pr".to_string()]);
        assert!(dest.join("file-pr/SKILL.md").exists());
        assert!(!dest.join("babysit-pr/SKILL.md").exists());

        // Second install without overwrite skips `file-pr` and installs `babysit-pr` + companion script.
        let report2 = install_skills_from_dir(&repo, &dest, None, false).unwrap();
        assert_eq!(report2.installed, vec!["babysit-pr".to_string()]);
        assert_eq!(report2.skipped_existing, vec!["file-pr".to_string()]);
        assert!(dest.join("babysit-pr/scripts/pr-wait").exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn saves_discovers_overrides_and_deletes_skills() {
        let base = std::env::temp_dir().join(format!("superviser-skills-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let proj = base.join("proj");
        let data = base.join("data");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&data).unwrap();

        let saved = save_skill(
            SkillScope::Project,
            Some(&proj),
            &data,
            "Code Review",
            "Review changes for bugs and clarity.",
            "1. Run git diff\n2. List risks before suggesting edits.",
        )
        .unwrap();
        assert_eq!(saved.name, "code-review");
        assert!(saved.path.ends_with(".opencode/skills/code-review/SKILL.md"));

        let found = discover(Some(&proj), &data);
        let mine = found.iter().find(|s| s.name == "code-review").unwrap();
        assert_eq!(mine.scope, SkillScope::Project);
        assert_eq!(mine.description, "Review changes for bugs and clarity.");
        assert!(mine.instructions.contains("Run git diff"));

        let formatted = format_skill_prompt(mine, "check chat.rs");
        assert!(formatted.contains("/code-review"));
        assert!(formatted.contains("check chat.rs"));

        delete_skill(mine).unwrap();
        assert!(!saved.path.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn in_place_edit_stays_in_original_harness_dir_and_preserves_companions() {
        let base = std::env::temp_dir().join(format!(
            "superviser-skills-inplace-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let data_dir = base.join("data");
        let agents_root = base.join("agents-skills");
        let opencode_root = base.join("opencode-skills");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(agents_root.join("deploy-helper/scripts")).unwrap();
        std::fs::create_dir_all(&opencode_root).unwrap();

        let original_skill_md = agents_root.join("deploy-helper/SKILL.md");
        std::fs::write(
            &original_skill_md,
            "---\nname: deploy-helper\ndescription: Old desc\n---\n\nOld instructions.\n",
        )
        .unwrap();
        let companion_script = agents_root.join("deploy-helper/scripts/run.sh");
        std::fs::write(&companion_script, "#!/bin/sh\necho ok\n").unwrap();

        let original = Skill {
            name: "deploy-helper".into(),
            description: "Old desc".into(),
            instructions: "Old instructions.".into(),
            path: original_skill_md.clone(),
            scope: SkillScope::Global,
        };

        let edited = save_edited_skill_in(
            Some(&original),
            &opencode_root,
            SkillScope::Global,
            &data_dir,
            "deploy-helper",
            "Updated desc",
            "Updated instructions.",
        )
        .unwrap();

        // Must remain in `agents-skills/deploy-helper/SKILL.md`, NOT relocate to `opencode-skills`.
        assert_eq!(edited.path, original_skill_md);
        assert!(!opencode_root.join("deploy-helper").exists());
        assert!(companion_script.is_file());
        let updated_raw = std::fs::read_to_string(&original_skill_md).unwrap();
        assert!(updated_raw.contains("Updated desc"));
        assert!(updated_raw.contains("Updated instructions."));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rename_preserves_companion_scripts_respects_root_boundary_and_rejects_symlinks() {
        let base = std::env::temp_dir().join(format!(
            "superviser-skills-rename-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let data_dir = base.join("data");
        let opencode_root = base.join("opencode-skills");
        let agents_root = base.join("agents-skills");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(opencode_root.join("old-name/scripts")).unwrap();
        std::fs::create_dir_all(agents_root.join("ext-skill/scripts")).unwrap();

        // 1. Rename within the SAME skills root preserves companion scripts and removes old dir.
        let old_md = opencode_root.join("old-name/SKILL.md");
        std::fs::write(
            &old_md,
            "---\nname: old-name\ndescription: Old\n---\n\nOld body.\n",
        )
        .unwrap();
        std::fs::write(
            opencode_root.join("old-name/scripts/check.py"),
            "#!/usr/bin/env python3\nprint('hi')\n",
        )
        .unwrap();
        let old_skill = Skill {
            name: "old-name".into(),
            description: "Old".into(),
            instructions: "Old body.".into(),
            path: old_md,
            scope: SkillScope::Global,
        };

        let renamed = save_edited_skill_in(
            Some(&old_skill),
            &opencode_root,
            SkillScope::Global,
            &data_dir,
            "new-name",
            "New desc",
            "New body.",
        )
        .unwrap();
        assert_eq!(renamed.name, "new-name");
        assert_eq!(renamed.path, opencode_root.join("new-name/SKILL.md"));
        assert!(!opencode_root.join("old-name").exists());
        assert!(opencode_root.join("new-name/scripts/check.py").is_file());
        let new_raw = std::fs::read_to_string(&renamed.path).unwrap();
        assert!(new_raw.contains("New body."));

        // 2. Rename from a DIFFERENT harness skills root copies companions into target root
        //    but does NOT delete the original directory in the other harness root.
        let ext_md = agents_root.join("ext-skill/SKILL.md");
        std::fs::write(
            &ext_md,
            "---\nname: ext-skill\ndescription: Ext\n---\n\nExt body.\n",
        )
        .unwrap();
        std::fs::write(
            agents_root.join("ext-skill/scripts/tool.sh"),
            "#!/bin/sh\necho ext\n",
        )
        .unwrap();
        let ext_skill = Skill {
            name: "ext-skill".into(),
            description: "Ext".into(),
            instructions: "Ext body.".into(),
            path: ext_md.clone(),
            scope: SkillScope::Global,
        };
        let ext_renamed = save_edited_skill_in(
            Some(&ext_skill),
            &opencode_root,
            SkillScope::Global,
            &data_dir,
            "ext-renamed",
            "Ext renamed",
            "Ext renamed body.",
        )
        .unwrap();
        assert_eq!(ext_renamed.path, opencode_root.join("ext-renamed/SKILL.md"));
        assert!(opencode_root.join("ext-renamed/scripts/tool.sh").is_file());
        // Original in agents_root MUST remain untouched!
        assert!(ext_md.is_file());
        assert!(agents_root.join("ext-skill/scripts/tool.sh").is_file());

        // 3. Symlinked companion file inside skill directory MUST be rejected during rename.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let secret = base.join("outside.txt");
            std::fs::write(&secret, "secret").unwrap();
            symlink(&secret, opencode_root.join("new-name/scripts/leak.txt")).unwrap();
            let err = save_edited_skill_in(
                Some(&renamed),
                &opencode_root,
                SkillScope::Global,
                &data_dir,
                "blocked-rename",
                "Blocked",
                "Blocked.",
            );
            assert!(err.is_err());
            assert!(opencode_root.join("new-name/SKILL.md").is_file());
            assert!(!opencode_root.join("blocked-rename").exists());
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
