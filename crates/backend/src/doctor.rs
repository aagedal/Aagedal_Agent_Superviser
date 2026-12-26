//! Deterministic `/doctor` prompt, memory, and safety-setup auditor.
//!
//! Inspired by modern agent-harness best practices ("move oversight from inline prompt nagging
//! to deterministic environment rules"), `/doctor` inspects a project's instruction files
//! (`CLAUDE.md`, `AGENTS.md`, `.entropy/SYSTEM.md`), durable memory (`MEMORY.md`), custom
//! instructions, and sandbox/guard settings — producing concrete, zero-token-cost findings
//! tailored to local models' tight 32k–64k context windows.

use std::collections::HashSet;
use std::path::Path;

use anyhow::Context;
use superviser_core::project::{
    Approvals, Project, ProjectJudge, ProjectKind, SUGGESTED_PROGRAMS, matching_path_rule,
};

use crate::memory::{self, MAX_MEMORY_CHARS};
use crate::state::App;

const MAX_AUDIT_FILE_BYTES: u64 = 256 * 1024;
const DEFAULT_CONTEXT_WINDOW: u64 = 32_768;

/// Severity level for a single `/doctor` finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditSeverity {
    Warn,
    Tip,
    Good,
}

impl AuditSeverity {
    pub fn icon(self) -> &'static str {
        match self {
            Self::Warn => "⚠️",
            Self::Tip => "💡",
            Self::Good => "✅",
        }
    }
}

/// One actionable finding reported by `/doctor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditFinding {
    pub severity: AuditSeverity,
    pub category: &'static str,
    pub title: String,
    pub detail: String,
    pub suggestion: Option<String>,
}

/// Token & size summary of one instruction or memory source loaded into the prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditSourceSummary {
    pub label: String,
    pub approx_tokens: u64,
    pub chars: usize,
}

/// Complete `/doctor` audit report for one project.
#[derive(Debug, Clone)]
pub struct DoctorReport {
    pub project_name: String,
    pub context_window: u64,
    pub total_instruction_tokens: u64,
    pub sources: Vec<AuditSourceSummary>,
    pub findings: Vec<AuditFinding>,
}

impl DoctorReport {
    pub fn warn_count(&self) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity == AuditSeverity::Warn)
            .count()
    }

    pub fn tip_count(&self) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity == AuditSeverity::Tip)
            .count()
    }

    /// Formats the report as concise Markdown suitable for a chat status block.
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        let pct = if self.context_window > 0 {
            (self.total_instruction_tokens as f64 / self.context_window as f64) * 100.0
        } else {
            0.0
        };
        out.push_str(&format!(
            "### `/doctor` Setup & Prompt Audit — {}\n",
            self.project_name
        ));
        out.push_str(&format!(
            "Instruction & memory overhead: **~{} tokens** ({:.1}% of {}k context) · {} warning(s), {} tip(s)\n",
            self.total_instruction_tokens,
            pct,
            self.context_window / 1024,
            self.warn_count(),
            self.tip_count(),
        ));

        if !self.sources.is_empty() {
            let breakdown: Vec<String> = self
                .sources
                .iter()
                .map(|s| format!("`{}` (~{} tok)", s.label, s.approx_tokens))
                .collect();
            out.push_str(&format!("Sources: {}\n", breakdown.join(" · ")));
        }

        out.push('\n');
        for finding in &self.findings {
            out.push_str(&format!(
                "- {} **[{}]** {} — {}",
                finding.severity.icon(),
                finding.category,
                finding.title,
                finding.detail,
            ));
            if let Some(ref sug) = finding.suggestion {
                out.push_str(&format!(" *Action:* {sug}"));
            }
            out.push('\n');
        }
        out.trim_end().to_string()
    }
}

fn approx_tokens(text: &str) -> u64 {
    let chars = text.chars().count() as u64;
    chars.div_ceil(4)
}

fn read_regular_text_bounded(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_AUDIT_FILE_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn count_emphatic_prompt_lines(text: &str) -> usize {
    const EMPHATIC_MARKERS: &[&str] = &[
        "IMPORTANT",
        "CRITICAL",
        "MUST NOT",
        "DO NOT",
        "NEVER ",
        "ALWAYS ",
        "STRICTLY ",
        "FORBIDDEN",
        "MANDATORY",
    ];
    text.lines()
        .filter(|line| {
            let t = line.trim();
            if t.len() < 8 || t.starts_with("```") {
                return false;
            }
            if EMPHATIC_MARKERS.iter().any(|m| t.contains(m)) {
                return true;
            }
            // Also flag shouting lines with multiple all-caps words (>= 3 uppercase words of len >= 4).
            let caps_words = t
                .split_whitespace()
                .filter(|w| {
                    let clean = w.trim_matches(|c: char| !c.is_ascii_alphanumeric());
                    clean.len() >= 4
                        && clean.chars().all(|c| c.is_ascii_uppercase())
                        && !matches!(clean, "HTTP" | "HTTPS" | "JSON" | "YAML" | "TOML" | "HTML" | "CSS" | "SQL" | "UTF" | "UUID" | "PATH" | "HOME" | "HEAD" | "TODO" | "FIXME" | "NOTE" | "README" | "CLAUDE" | "AGENTS" | "MEMORY" | "CODEOWNERS")
                })
                .count();
            caps_words >= 3
        })
        .count()
}

fn contains_prohibition_phrase(lower_line: &str) -> bool {
    const PHRASES: &[&str] = &[
        "never ",
        "do not ",
        "don't ",
        "must not ",
        "forbidden",
        "avoid running",
        "not allowed",
        "prohibit",
        "refrain from",
        "never touch",
        "don't touch",
        "do not touch",
        "do not edit",
        "don't edit",
        "do not modify",
        "don't modify",
        "never modify",
    ];
    PHRASES.iter().any(|p| lower_line.contains(p))
}

fn has_word_boundary(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut from = 0;
    while let Some(pos) = haystack[from..].find(needle) {
        let start = from + pos;
        let end = start + needle.len();
        let before_ok = start == 0
            || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_' || bytes[start - 1] == b'-');
        let after_ok = end == bytes.len()
            || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-');
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

/// Inputs for the pure deterministic project audit (separated for clean unit testing).
pub struct AuditInputs<'a> {
    pub project: &'a Project,
    pub main_root: &'a Path,
    pub context_window: u64,
    pub global_custom_prompt: &'a str,
    pub global_memory: Option<&'a str>,
    pub project_memory: Option<&'a str>,
    pub repo_instruction_files: Vec<(String, String)>,
    pub env_files_present: Vec<String>,
    pub detected_check_cmd: Option<String>,
    pub global_judge_on: bool,
    pub judge_installed: bool,
    pub judge_fits: bool,
    pub config_warnings: Vec<String>,
}

/// Pure deterministic audit engine backing [`audit_project`].
pub fn audit_project_inputs(inputs: AuditInputs<'_>) -> DoctorReport {
    let project = inputs.project;
    let context_window = inputs.context_window.max(8_192);
    let mut sources: Vec<AuditSourceSummary> = Vec::new();
    let mut all_instruction_texts: Vec<(String, String)> = Vec::new();

    for (label, text) in inputs.repo_instruction_files {
        let tok = approx_tokens(&text);
        sources.push(AuditSourceSummary {
            label: label.clone(),
            approx_tokens: tok,
            chars: text.chars().count(),
        });
        all_instruction_texts.push((label, text));
    }
    if !inputs.global_custom_prompt.trim().is_empty() {
        let text = inputs.global_custom_prompt.trim().to_string();
        sources.push(AuditSourceSummary {
            label: "Global custom prompt".into(),
            approx_tokens: approx_tokens(&text),
            chars: text.chars().count(),
        });
        all_instruction_texts.push(("Global custom prompt".into(), text));
    }
    if !project.custom_system_prompt.trim().is_empty() {
        let text = project.custom_system_prompt.trim().to_string();
        sources.push(AuditSourceSummary {
            label: "Project custom prompt".into(),
            approx_tokens: approx_tokens(&text),
            chars: text.chars().count(),
        });
        all_instruction_texts.push(("Project custom prompt".into(), text));
    }
    if project.include_global_memory
        && let Some(mem) = inputs.global_memory.map(str::trim).filter(|s| !s.is_empty())
    {
        sources.push(AuditSourceSummary {
            label: "Global MEMORY.md".into(),
            approx_tokens: approx_tokens(mem),
            chars: mem.chars().count(),
        });
    }
    if let Some(mem) = inputs.project_memory.map(str::trim).filter(|s| !s.is_empty()) {
        sources.push(AuditSourceSummary {
            label: ".entropy/MEMORY.md".into(),
            approx_tokens: approx_tokens(mem),
            chars: mem.chars().count(),
        });
    }

    let total_instruction_tokens: u64 = sources.iter().map(|s| s.approx_tokens).sum();
    let mut findings: Vec<AuditFinding> = Vec::new();

    // 1. Context budget pressure
    let budget_pct = (total_instruction_tokens as f64 / context_window as f64) * 100.0;
    if budget_pct >= 15.0 || total_instruction_tokens >= 4_000 {
        findings.push(AuditFinding {
            severity: AuditSeverity::Warn,
            category: "Context",
            title: format!("Heavy prompt overhead (~{total_instruction_tokens} tokens, {budget_pct:.1}% of context)"),
            detail: "Large instruction files eat KV-cache space and degrade smaller local models faster than frontier models.".into(),
            suggestion: Some("Trim `CLAUDE.md`/`AGENTS.md` down to non-discoverable repo quirks and exact build/test commands.".into()),
        });
    } else if budget_pct >= 8.0 || total_instruction_tokens >= 2_000 {
        findings.push(AuditFinding {
            severity: AuditSeverity::Tip,
            category: "Context",
            title: format!("Moderate prompt overhead (~{total_instruction_tokens} tokens, {budget_pct:.1}% of context)"),
            detail: "Keeping instructions lean improves local-model recall and prompt-cache latency.".into(),
            suggestion: Some("Remove generic style guides or folder trees the model can discover on its own.".into()),
        });
    } else {
        findings.push(AuditFinding {
            severity: AuditSeverity::Good,
            category: "Context",
            title: format!("Lean prompt overhead (~{total_instruction_tokens} tokens)"),
            detail: "Plenty of context window remains free for code and tool outputs.".into(),
            suggestion: None,
        });
    }

    // 2. Emphatic / ALL-CAPS scolding lines
    let mut emphatic_sources: Vec<String> = Vec::new();
    let mut total_emphatic = 0usize;
    for (label, text) in &all_instruction_texts {
        let n = count_emphatic_prompt_lines(text);
        if n > 0 {
            total_emphatic += n;
            emphatic_sources.push(format!("`{label}` ({n})"));
        }
    }
    if total_emphatic >= 3 {
        findings.push(AuditFinding {
            severity: AuditSeverity::Warn,
            category: "Prompts",
            title: format!("{total_emphatic} emphatic/all-caps directive lines detected"),
            detail: format!("Found in {}. Heavy `IMPORTANT`/`NEVER`/`MUST` nagging tends to push models into erratic tool calls.", emphatic_sources.join(", ")),
            suggestion: Some("Replace soft prompt warnings with deterministic sandbox/guard rules below, and keep prompt prose calm and factual.".into()),
        });
    }

    // 3. Migrate prompt rules -> deterministic Project controls
    let mut prompt_banned_programs: Vec<&str> = Vec::new();
    let mut prompt_mentions_secret_ban = false;
    let mut prompt_mentions_test_lock = false;
    let mut prompt_mentions_done_check = false;

    let combined_lines: Vec<String> = all_instruction_texts
        .iter()
        .flat_map(|(_, text)| text.lines().map(str::to_string))
        .chain(
            inputs
                .project_memory
                .into_iter()
                .flat_map(|m| m.lines().map(str::to_string)),
        )
        .collect();

    for line in &combined_lines {
        let lower = line.to_ascii_lowercase();
        let prohibits = contains_prohibition_phrase(&lower);
        if prohibits {
            for &prog in SUGGESTED_PROGRAMS {
                if has_word_boundary(&lower, prog)
                    && !project.blocked_programs.iter().any(|p| p.eq_ignore_ascii_case(prog))
                    && !prompt_banned_programs.contains(&prog)
                {
                    prompt_banned_programs.push(prog);
                }
            }
            if lower.contains(".env")
                || lower.contains(".pem")
                || lower.contains(".key")
                || lower.contains("secrets/")
            {
                prompt_mentions_secret_ban = true;
            }
            if lower.contains("tests/")
                || lower.contains("test files")
                || lower.contains("existing tests")
                || lower.contains("codeowners")
                || lower.contains(".github/workflows")
                || lower.contains("cargo.lock")
                || lower.contains("package-lock.json")
            {
                prompt_mentions_test_lock = true;
            }
        }
        if (lower.contains("before finishing")
            || lower.contains("before completing")
            || lower.contains("always run")
            || lower.contains("must pass"))
            && (lower.contains("cargo test")
                || lower.contains("cargo check")
                || lower.contains("npm test")
                || lower.contains("pytest")
                || lower.contains("go test")
                || lower.contains("lint"))
        {
            prompt_mentions_done_check = true;
        }
    }

    if !prompt_banned_programs.is_empty() {
        findings.push(AuditFinding {
            severity: AuditSeverity::Tip,
            category: "Migrate rule",
            title: format!(
                "Prompt forbids {} — enforce deterministically instead",
                prompt_banned_programs.join(", ")
            ),
            detail: "Prompt prohibitions can be ignored during long sessions; blocked programs are enforced by both Seatbelt and the guard.".into(),
            suggestion: Some(format!(
                "Add `{}` to Settings → Projects → Capabilities → Command blocklist.",
                prompt_banned_programs.join(", ")
            )),
        });
    }

    if prompt_mentions_secret_ban && project.hidden_paths.is_empty() {
        findings.push(AuditFinding {
            severity: AuditSeverity::Warn,
            category: "Migrate rule",
            title: "Prompt forbids reading secret files, but Hidden paths is empty".into(),
            detail: "Move `.env` / secret-file bans out of prompts into kernel- and guard-enforced Hidden paths.".into(),
            suggestion: Some("Add `.env, .env.*, *.pem, secrets/` in Settings → Projects → Safety → Hidden paths.".into()),
        });
    }

    if prompt_mentions_test_lock && project.write_protected_paths.is_empty() {
        findings.push(AuditFinding {
            severity: AuditSeverity::Tip,
            category: "Migrate rule",
            title: "Prompt forbids modifying tests/CI files, but Write-protected paths is empty".into(),
            detail: "Locking test or CI paths read-only prevents autonomous agents from weakening checks.".into(),
            suggestion: Some("Add `tests/, .github/workflows/, CODEOWNERS` in Settings → Projects → Safety → Write-protected paths.".into()),
        });
    }

    // 4. Unprotected `.env*` files on disk
    let exposed_envs: Vec<String> = inputs
        .env_files_present
        .into_iter()
        .filter(|rel| matching_path_rule(rel, &project.hidden_paths).is_none())
        .collect();
    if !exposed_envs.is_empty() {
        findings.push(AuditFinding {
            severity: AuditSeverity::Warn,
            category: "Secrets",
            title: format!("Unprotected env file(s) in workspace: {}", exposed_envs.join(", ")),
            detail: "These files are currently readable inside the sandbox and by file tools.".into(),
            suggestion: Some("Add `.env, .env.*` to Settings → Projects → Safety → Hidden paths.".into()),
        });
    } else if !project.hidden_paths.is_empty() {
        findings.push(AuditFinding {
            severity: AuditSeverity::Good,
            category: "Secrets",
            title: format!("{} hidden path rule(s) active", project.hidden_paths.len()),
            detail: format!("Enforced in Seatbelt, Guard, and Entropy: `{}`.", project.hidden_paths.join(", ")),
            suggestion: None,
        });
    }

    // 5. Write-protected paths status
    if !project.write_protected_paths.is_empty() {
        findings.push(AuditFinding {
            severity: AuditSeverity::Good,
            category: "Boundaries",
            title: format!("{} write-protected path rule(s) active", project.write_protected_paths.len()),
            detail: format!("Read-only in Seatbelt, Guard, and Entropy: `{}`.", project.write_protected_paths.join(", ")),
            suggestion: None,
        });
    }

    // 6. Done check (blocking Stop gate)
    if project.done_check_command.trim().is_empty() {
        if project.kind == ProjectKind::Develop {
            let sev = if prompt_mentions_done_check {
                AuditSeverity::Warn
            } else {
                AuditSeverity::Tip
            };
            let suggested = inputs
                .detected_check_cmd
                .as_deref()
                .unwrap_or("cargo test");
            findings.push(AuditFinding {
                severity: sev,
                category: "Verification",
                title: "No deterministic Done check (Stop gate) configured".into(),
                detail: if prompt_mentions_done_check {
                    "Your instructions tell the agent to run checks before finishing, but nothing enforces it automatically.".into()
                } else {
                    "A blocking Stop gate runs tests/lints before the agent can finish a turn and feeds failures back automatically.".into()
                },
                suggestion: Some(format!(
                    "Set Done check to `{suggested}` in Settings → Projects → Capabilities."
                )),
            });
        }
    } else {
        findings.push(AuditFinding {
            severity: AuditSeverity::Good,
            category: "Verification",
            title: format!("Done check (Stop gate) active: `{}`", project.done_check_command),
            detail: "Runs deterministically in the sandbox before turns finish.".into(),
            suggestion: None,
        });
    }

    // 7. Auto mode + d3-mini classifier pairing
    let judge_active_for_project = match project.judge {
        ProjectJudge::On => inputs.judge_installed && inputs.judge_fits,
        ProjectJudge::Off => false,
        ProjectJudge::Default => {
            (inputs.global_judge_on || project.approvals == Approvals::Never)
                && inputs.judge_installed
                && inputs.judge_fits
        }
    };
    match project.approvals {
        Approvals::Never => {
            if judge_active_for_project {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Good,
                    category: "Approvals",
                    title: "Auto (guarded) + d3-mini classifier active".into(),
                    detail: "Routine commands run without click fatigue while suspicious/destructive calls are screened by d3-mini.".into(),
                    suggestion: None,
                });
            } else if inputs.judge_fits && !inputs.judge_installed {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Tip,
                    category: "Approvals",
                    title: "Auto (guarded) running without d3-mini decision judge".into(),
                    detail: "Downloading d3-mini automatically backs Auto mode with a local safety classifier for destructive/WARN calls.".into(),
                    suggestion: Some("Download d3-mini in Settings → Safety (or Project → Safety).".into()),
                });
            }
        }
        Approvals::Commands | Approvals::Everything => {
            if inputs.judge_installed && inputs.judge_fits {
                findings.push(AuditFinding {
                    severity: AuditSeverity::Tip,
                    category: "Approvals",
                    title: "Manual command approvals enabled on a sandboxed project".into(),
                    detail: "Since d3-mini is installed and fits in memory, Auto (guarded) pairs with it automatically to avoid approval fatigue.".into(),
                    suggestion: Some("Switch Approvals to `Auto (guarded)` in Settings → Projects → Capabilities (or the chat header).".into()),
                });
            }
        }
    }

    // 8. Memory hygiene (duplicates & budget)
    let global_notes = if project.include_global_memory {
        inputs
            .global_memory
            .map(memory::parse_memory_notes)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let project_notes = inputs
        .project_memory
        .map(memory::parse_memory_notes)
        .unwrap_or_default();
    let mut seen: HashSet<String> = HashSet::new();
    let mut dup_count = 0usize;
    for note in global_notes.iter().chain(project_notes.iter()) {
        let norm: String = note
            .to_ascii_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !seen.insert(norm) {
            dup_count += 1;
        }
    }
    if dup_count > 0 {
        findings.push(AuditFinding {
            severity: AuditSeverity::Tip,
            category: "Memory",
            title: format!("{dup_count} duplicate memory note(s) across global & project MEMORY.md"),
            detail: "Duplicate notes waste prompt tokens without adding new context.".into(),
            suggestion: Some("Prune redundant bullets in Settings → Memory or Project → Memory.".into()),
        });
    }
    if let Some(pmem) = inputs.project_memory
        && pmem.chars().count() >= (MAX_MEMORY_CHARS * 4) / 5
    {
        findings.push(AuditFinding {
            severity: AuditSeverity::Tip,
            category: "Memory",
            title: format!(
                "Project MEMORY.md is {}% full ({}/{} chars)",
                (pmem.chars().count() * 100) / MAX_MEMORY_CHARS,
                pmem.chars().count(),
                MAX_MEMORY_CHARS
            ),
            detail: "Older or verbose `/learn` entries will soon hit the truncation cap.".into(),
            suggestion: Some("Review and compact `.entropy/MEMORY.md` in Project → Memory.".into()),
        });
    }

    // 9. `.entropy/config.toml` & global config schema/typo warnings (Entropy v0.17.1+ / v0.19.0)
    for warning in inputs.config_warnings {
        let trimmed = warning.trim();
        if !trimmed.is_empty() {
            findings.push(AuditFinding {
                severity: AuditSeverity::Warn,
                category: "Config",
                title: "Entropy config warning".into(),
                detail: trimmed.to_string(),
                suggestion: Some(
                    "Check `.entropy/config.toml` or `~/.config/entropy/config.toml` for typos or invalid keys."
                        .into(),
                ),
            });
        }
    }

    // Ensure `main_root` is referenced cleanly for future checks.
    let _ = inputs.main_root;

    DoctorReport {
        project_name: project.name.clone(),
        context_window,
        total_instruction_tokens,
        sources,
        findings,
    }
}

/// Runs a `/doctor` prompt, memory, and safety-setup audit for `project_id`.
pub fn audit_project(
    app: &App,
    project_id: &str,
    chat_id: Option<&str>,
    context_window: Option<u64>,
) -> anyhow::Result<DoctorReport> {
    let project = app
        .project(project_id)
        .with_context(|| format!("unknown project {project_id}"))?;
    let main_root = app
        .effective_chat_root(project_id, chat_id)
        .unwrap_or_else(|| project.main().to_path_buf());

    let loaded_cfg = crate::agent::load_project_entropy_config(&main_root);
    let mut combined_hidden = project.hidden_paths.clone();
    for rule in &loaded_cfg.config.permissions.hidden_paths {
        if !combined_hidden.contains(rule) {
            combined_hidden.push(rule.clone());
        }
    }

    let mut repo_instruction_files: Vec<(String, String)> = Vec::new();
    for rel in [
        "CLAUDE.md",
        "AGENTS.md",
        ".entropy/SYSTEM.md",
        ".entropy/APPEND_SYSTEM.md",
    ] {
        if matching_path_rule(rel, &combined_hidden).is_some() {
            continue;
        }
        if let Some(text) = read_regular_text_bounded(&main_root.join(rel)) {
            repo_instruction_files.push((rel.to_string(), text));
        }
    }

    let mut env_files_present: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&main_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let lower = name.to_ascii_lowercase();
            let is_example = lower.ends_with(".example")
                || lower.ends_with(".sample")
                || lower.ends_with(".template");
            if (lower == ".env" || lower.starts_with(".env.")) && !is_example {
                env_files_present.push(name);
            }
        }
    }
    env_files_present.sort();

    let (global_custom_prompt, global_judge_on) = {
        let s = app.settings.lock().unwrap_or_else(|e| e.into_inner());
        (s.custom_system_prompt.clone(), s.judge)
    };
    let global_memory = memory::load_global_memory(&app.paths.data);
    let project_memory = if matching_path_rule(".entropy/MEMORY.md", &combined_hidden).is_some() {
        None
    } else {
        memory::load_memory_file(&memory::project_memory_path(&main_root))
    };
    let detected_check_cmd = crate::agent::detected_post_edit_check(&main_root);

    Ok(audit_project_inputs(AuditInputs {
        project: &project,
        main_root: &main_root,
        context_window: context_window.unwrap_or(DEFAULT_CONTEXT_WINDOW),
        global_custom_prompt: &global_custom_prompt,
        global_memory: global_memory.as_deref(),
        project_memory: project_memory.as_deref(),
        repo_instruction_files,
        env_files_present,
        detected_check_cmd,
        global_judge_on,
        judge_installed: app.judge_installed().is_some(),
        judge_fits: app.judge_fits(),
        config_warnings: loaded_cfg.warnings,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn flags_emphatic_bloat_migratable_rules_and_exposed_env() {
        let mut proj = Project::new(PathBuf::from("/tmp/demo"));
        proj.approvals = Approvals::Commands;
        let claude_md = "\
IMPORTANT: NEVER run docker or ssh commands!
CRITICAL: DO NOT modify tests/ or existing tests!
ALWAYS run cargo test before finishing!
NEVER read .env or secrets/ files!
";
        let report = audit_project_inputs(AuditInputs {
            project: &proj,
            main_root: Path::new("/tmp/demo"),
            context_window: 32_768,
            global_custom_prompt: "",
            global_memory: Some("# Global Memory\n\n- Use cargo test\n"),
            project_memory: Some("# Project Memory\n\n- Use cargo test\n"),
            repo_instruction_files: vec![("CLAUDE.md".into(), claude_md.into())],
            env_files_present: vec![".env".into(), ".env.local".into()],
            detected_check_cmd: Some("cargo check".into()),
            global_judge_on: false,
            judge_installed: true,
            judge_fits: true,
            config_warnings: vec![
                "unknown config key `imag_auto_resize` (did you mean `image_auto_resize`?)".into(),
            ],
        });

        let md = report.to_markdown();
        assert!(md.contains("emphatic/all-caps"), "{md}");
        assert!(md.contains("docker"), "{md}");
        assert!(md.contains("ssh"), "{md}");
        assert!(md.contains("Unprotected env file(s)"), "{md}");
        assert!(md.contains("Write-protected paths is empty"), "{md}");
        assert!(md.contains("Done check (Stop gate)"), "{md}");
        assert!(md.contains("duplicate memory note"), "{md}");
        assert!(md.contains("Auto (guarded)"), "{md}");
        assert!(md.contains("imag_auto_resize"), "{md}");
    }

    #[test]
    fn clean_hardened_project_reports_zero_warnings() {
        let mut proj = Project::new(PathBuf::from("/tmp/clean"));
        proj.approvals = Approvals::Never;
        proj.hidden_paths = vec![".env".into(), ".env.*".into()];
        proj.write_protected_paths = vec!["tests/".into()];
        proj.done_check_command = "cargo test".into();
        let report = audit_project_inputs(AuditInputs {
            project: &proj,
            main_root: Path::new("/tmp/clean"),
            context_window: 65_536,
            global_custom_prompt: "",
            global_memory: None,
            project_memory: Some("# Project Memory\n\n- Staging API lives at internal.example\n"),
            repo_instruction_files: vec![("AGENTS.md".into(), "Run `cargo test` for workspace tests.\n".into())],
            env_files_present: vec![".env".into()],
            detected_check_cmd: Some("cargo check".into()),
            global_judge_on: false,
            judge_installed: true,
            judge_fits: true,
            config_warnings: Vec::new(),
        });
        assert_eq!(report.warn_count(), 0, "unexpected warnings:\n{}", report.to_markdown());
        let md = report.to_markdown();
        assert!(md.contains("Auto (guarded) + d3-mini classifier active"), "{md}");
        assert!(md.contains("Done check (Stop gate) active"), "{md}");
    }
}
