//! Models on disk: `models/<owner>/<repo>/<quant>/`, each with a `manifest.json` written once
//! every file is downloaded and verified.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::catalog::{CatalogModel, ModelFormat};
use crate::hub::{self, Hub};
use crate::paths::Paths;
use crate::quant;

const MANIFEST: &str = "manifest.json";

/// Who put a model on this machine. Only the app's own models may be deleted from here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    #[default]
    App,
    /// The shared Hugging Face cache: Unsloth Studio, `hf download`, newer llama.cpp.
    HuggingFace,
    LmStudio,
    Ollama,
    LlamaCpp,
    Omlx,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::App => "Agent Superviser",
            Source::HuggingFace => "Hugging Face cache",
            Source::LmStudio => "LM Studio",
            Source::Ollama => "Ollama",
            Source::LlamaCpp => "llama.cpp",
            Source::Omlx => "oMLX",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledModel {
    /// `owner/repo:QUANT` for Hub models (from any source), `ollama:name:tag` for Ollama.
    pub id: String,
    /// What harnesses call it: `qwen3.5-9b`.
    pub alias: String,
    pub model: CatalogModel,
    pub installed_at: String,
    #[serde(default)]
    pub source: Source,
    #[serde(skip)]
    pub dir: PathBuf,
}

impl InstalledModel {
    /// The path the runtime loads: the entry `.gguf` shard for GGUF models, the model
    /// directory containing `config.json` + `.safetensors` for MLX models, or whichever
    /// target representation a Splash model wraps.
    pub fn entry_path(&self) -> Option<PathBuf> {
        match self.model.format {
            ModelFormat::Gguf | ModelFormat::Moeshift => {
                self.model.quant.entry_file().map(|f| self.dir.join(quant::local_path(&f.path)))
            }
            ModelFormat::Basalt => {
                self.model.quant.entry_file().map(|f| self.dir.join(&f.path))
            }
            ModelFormat::Mlx => Some(self.dir.clone()),
            ModelFormat::Splash => self
                .model
                .quant
                .entry_file()
                .map(|f| self.dir.join(quant::local_path(&f.path)))
                .or_else(|| Some(self.dir.clone())),
        }
    }

    /// Local directory holding the paired DFlash 2 draft weights for a [`ModelFormat::Splash`] model.
    pub fn splash_draft_dir(&self) -> Option<PathBuf> {
        self.model.format.is_splash().then(|| self.dir.join("draft"))
    }

    /// Local directory holding the extracted SSD-streamed routed experts (`layer_NNN.bin` +
    /// `manifest.json`) for a [`ModelFormat::Moeshift`] model.
    pub fn moeshift_experts_dir(&self) -> Option<PathBuf> {
        self.model.format.is_moeshift().then(|| self.dir.join("experts"))
    }
}

pub fn model_id(model: &CatalogModel) -> String {
    if model.format.is_splash() {
        format!("{}:{}:splash", model.repo, model.quant.label)
    } else if model.format.is_moeshift() {
        format!("{}:{}:moeshift", model.repo, model.quant.label)
    } else if model.format.is_basalt() {
        format!("{}:{}:basalt", model.repo, model.quant.label)
    } else {
        format!("{}:{}", model.repo, model.quant.label)
    }
}

/// `unsloth/Qwen3.5-9B-GGUF` → `qwen3.5-9b`.
pub fn alias(repo: &str) -> String {
    let name = repo.rsplit('/').next().unwrap_or(repo);
    let name = name
        .strip_suffix("-GGUF")
        .or_else(|| name.strip_suffix("-gguf"))
        .or_else(|| name.strip_suffix("-MLX"))
        .or_else(|| name.strip_suffix("-mlx"))
        .or_else(|| name.strip_suffix("-Basalt"))
        .or_else(|| name.strip_suffix("-basalt"))
        .unwrap_or(name);
    let cleaned: String = name
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '+'))
        .collect();
    if cleaned.is_empty() { "model".into() } else { cleaned }
}

/// Format-aware alias: appends `-mlx` for MLX models, `-splash` for Splash models, `-moeshift`
/// for MoEShift models, and `-basalt` for Basalt models when not already present, preventing
/// alias collisions if multiple formats of a model are loaded side by side.
pub fn alias_for(repo: &str, format: ModelFormat) -> String {
    let base = alias(repo);
    match format {
        ModelFormat::Mlx if !base.contains("mlx") => format!("{base}-mlx"),
        ModelFormat::Splash if !base.contains("splash") => format!("{base}-splash"),
        ModelFormat::Moeshift if !base.contains("moeshift") => format!("{base}-moeshift"),
        ModelFormat::Basalt if !base.contains("basalt") => format!("{base}-basalt"),
        _ => base,
    }
}

fn local_file_dest(dir: &Path, model: &CatalogModel, rel_path: &str) -> PathBuf {
    match model.format {
        ModelFormat::Gguf | ModelFormat::Moeshift => dir.join(quant::local_path(rel_path)),
        ModelFormat::Mlx | ModelFormat::Basalt => dir.join(rel_path),
        ModelFormat::Splash => {
            if rel_path.to_ascii_lowercase().ends_with(".gguf") {
                dir.join(quant::local_path(rel_path))
            } else {
                dir.join(rel_path)
            }
        }
    }
}

pub fn model_dir(paths: &Paths, model: &CatalogModel) -> anyhow::Result<PathBuf> {
    validate_model(model)?;
    let root = paths.models();
    let mut dir = root.clone();
    for part in model.repo.split('/') {
        dir.push(sanitize(part));
    }
    let quant_folder = if model.format.is_splash() {
        format!("{}-splash", sanitize(&model.quant.label))
    } else if model.format.is_moeshift() {
        format!("{}-moeshift", sanitize(&model.quant.label))
    } else if model.format.is_basalt() {
        format!("{}-basalt", sanitize(&model.quant.label))
    } else {
        sanitize(&model.quant.label)
    };
    dir.push(quant_folder);
    anyhow::ensure!(dir.starts_with(&root) && dir != root, "unsafe model directory {}", dir.display());
    Ok(dir)
}

/// Checks that `model`'s repo, quant label and file paths cannot traverse out of its install folder.
pub fn validate_model(model: &CatalogModel) -> anyhow::Result<()> {
    let bad_segment = |s: &str| s.is_empty() || s == "." || s == ".." || s.contains('\\');
    anyhow::ensure!(!model.repo.is_empty() && !model.repo.split('/').any(bad_segment), "unsafe model repo {}", model.repo);
    anyhow::ensure!(!bad_segment(&model.quant.label) && !model.quant.label.contains('/'), "unsafe quant label {}", model.quant.label);
    for file in model.quant.files.iter().chain(&model.gguf_draft) {
        let p = Path::new(&file.path);
        anyhow::ensure!(
            !file.path.is_empty()
                && !file.path.contains('\\')
                && p.components().all(|c| matches!(c, std::path::Component::Normal(_))),
            "unsafe file path {}",
            file.path
        );
    }
    if let Some(draft) = &model.splash_draft {
        anyhow::ensure!(!draft.repo.is_empty() && !draft.repo.split('/').any(bad_segment), "unsafe draft repo {}", draft.repo);
        for file in &draft.files {
            let p = Path::new(&file.path);
            anyhow::ensure!(
                !file.path.is_empty()
                    && !file.path.contains('\\')
                    && p.components().all(|c| matches!(c, std::path::Component::Normal(_))),
                "unsafe draft file path {}",
                file.path
            );
        }
    }
    Ok(())
}

fn sanitize(part: &str) -> String {
    let cleaned: String = part.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." { "_".into() } else { cleaned }
}

/// Every complete model, newest first.
pub fn list(paths: &Paths) -> Vec<InstalledModel> {
    let mut found = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut stack = vec![(paths.models(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 16 {
            continue;
        }
        if let Ok(real) = std::fs::canonicalize(&dir)
            && !visited.insert(real)
        {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let path = entry.path();
            if ft.is_dir() {
                stack.push((path, depth + 1));
            } else if ft.is_file() && path.file_name().is_some_and(|n| n == MANIFEST) {
                match read_manifest(&path) {
                    Ok(model) => found.push(model),
                    Err(e) => tracing::warn!("skipping {}: {e:#}", path.display()),
                }
            }
        }
    }
    found.sort_by(|a, b| b.installed_at.cmp(&a.installed_at));
    found
}

fn read_manifest(path: &Path) -> anyhow::Result<InstalledModel> {
    let mut model: InstalledModel = serde_json::from_str(&std::fs::read_to_string(path)?)?;
    model.dir = path.parent().unwrap().to_path_buf();
    Ok(model)
}

pub fn find(paths: &Paths, id: &str) -> Option<InstalledModel> {
    list(paths).into_iter().find(|m| m.id == id)
}

pub fn remove(paths: &Paths, id: &str) -> anyhow::Result<()> {
    let model = find(paths, id).with_context(|| format!("{id} is not installed"))?;
    // Only ever delete inside the canonical models directory (never via symlink escape).
    let canon_root = std::fs::canonicalize(paths.models())?;
    let canon_dir = std::fs::canonicalize(&model.dir)?;
    anyhow::ensure!(
        canon_dir.starts_with(&canon_root) && canon_dir != canon_root,
        "refusing to delete {}",
        model.dir.display()
    );
    std::fs::remove_dir_all(&canon_dir)?;
    prune_empty_ancestors(canon_dir.parent(), &canon_root);
    Ok(())
}

/// Removes empty ancestor folders up to (but never including) `stop_at`.
fn prune_empty_ancestors(mut dir: Option<&Path>, stop_at: &Path) {
    while let Some(cur) = dir {
        if cur == stop_at || !cur.starts_with(stop_at) {
            break;
        }
        if std::fs::remove_dir(cur).is_err() {
            break;
        }
        dir = cur.parent();
    }
}

/// Removes stale `.part` download files older than `max_age` (and any empty directories left
/// behind) under `paths.models()` and `paths.judge_model()`. Returns bytes freed.
pub fn cleanup_stale_partials(paths: &Paths, max_age: std::time::Duration) -> u64 {
    cleanup_stale_partials_keeping(paths, max_age, &[])
}

/// Like [`cleanup_stale_partials`], keeping partial files under `keep` (paused downloads).
pub fn cleanup_stale_partials_keeping(
    paths: &Paths,
    max_age: std::time::Duration,
    keep: &[PathBuf],
) -> u64 {
    let mut freed = 0u64;
    for root in [paths.models(), paths.judge_model(), paths.knowledge()] {
        if root.is_dir() && !keep.iter().any(|k| root.starts_with(k)) {
            freed += cleanup_partials_in(&root, &root, max_age, 0, keep);
        }
    }
    // Also clean up abandoned updater/bootstrap temp directories in `paths.cache`.
    if let Ok(entries) = std::fs::read_dir(&paths.cache) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else { continue };
            if !(name_str.starts_with("llama-update-")
                || name_str.starts_with("splash-update-")
                || name_str.starts_with("moeshift-update-")
                || name_str.starts_with("basalt-update-")
                || name_str.starts_with("entropy-update-")
                || name_str.starts_with("uv-bootstrap-"))
            {
                continue;
            }
            let Ok(ft) = entry.file_type() else { continue };
            if !ft.is_dir() {
                continue;
            }
            let stale = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age >= max_age);
            if stale {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    freed
}

fn cleanup_partials_in(
    dir: &Path,
    root: &Path,
    max_age: std::time::Duration,
    depth: usize,
    keep: &[PathBuf],
) -> u64 {
    if depth > 16 || keep.iter().any(|k| dir.starts_with(k)) {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let mut freed = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            freed += cleanup_partials_in(&path, root, max_age, depth + 1, keep);
        } else if ft.is_file() && path.extension().is_some_and(|e| e == "segments") {
            // A parallel download's range list: goes with its `.part` file.
            if !path.with_extension("").exists() {
                let _ = std::fs::remove_file(&path);
            }
        } else if ft.is_file() && path.extension().is_some_and(|e| e == "part") {
            let stale = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age >= max_age);
            if stale {
                let len = entry.metadata().map_or(0, |m| m.len());
                if std::fs::remove_file(&path).is_ok() {
                    freed += len;
                    let _ = std::fs::remove_file(crate::hub_segments::segments_path(&path));
                }
            }
        }
    }
    if dir != root && !dir.join(MANIFEST).is_file() {
        let _ = std::fs::remove_dir(dir);
    }
    freed
}

/// Download progress over all of a model's files.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Progress {
    pub done: u64,
    pub total: u64,
}

/// Normalizes a model display name for fuzzy matching across hyphen/space/underscore differences
/// (e.g. `"Qwen4 35B-A3B"` and `"Qwen4 35B A3B"` both normalize to `"qwen4 35b a3b"`).
pub fn normalized_model_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_space = true;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// How an already-installed local model can be reused when setting up a catalog entry.
#[derive(Debug, Clone)]
pub enum LocalGgufReuse<'a> {
    /// Every primary shard of `target` already exists locally with matching byte length and can be
    /// linked directly instead of downloading the primary weights again.
    ExactShards { source: &'a InstalledModel },
    /// A compatible local GGUF of the same MoE model/architecture (for example a different quant
    /// such as `UD-Q4_K_XL` or `Q4_K_M`, or a different revision/publisher) that MoEShift can
    /// reuse directly without downloading anything from Hugging Face.
    CompatibleMoeshift { source: &'a InstalledModel },
}

impl<'a> LocalGgufReuse<'a> {
    pub fn source(&self) -> &'a InstalledModel {
        match self {
            Self::ExactShards { source } | Self::CompatibleMoeshift { source } => source,
        }
    }

    pub fn is_exact(&self) -> bool {
        matches!(self, Self::ExactShards { .. })
    }
}

fn is_gguf_backed(format: ModelFormat) -> bool {
    matches!(format, ModelFormat::Gguf | ModelFormat::Splash | ModelFormat::Moeshift)
}

fn resolve_installed_file_path(model: &InstalledModel, rel_path: &str) -> Option<PathBuf> {
    let direct = model.dir.join(rel_path);
    if direct.is_file() {
        return Some(direct);
    }
    let mapped = model.dir.join(quant::local_path(rel_path));
    if mapped.is_file() {
        return Some(mapped);
    }
    None
}

fn file_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn find_matching_file_in_model(
    candidate: &InstalledModel,
    target_model: &CatalogModel,
    target_file: &hub::RemoteFile,
) -> Option<PathBuf> {
    if !is_gguf_backed(candidate.model.format) {
        return None;
    }
    let target_local = quant::local_path(&target_file.path);
    let target_name = file_basename(&target_local).to_ascii_lowercase();
    let target_shard = quant::shard(&target_local);
    let same_repo = !candidate.model.repo.is_empty()
        && candidate.model.repo.eq_ignore_ascii_case(&target_model.repo);
    let same_arch = !target_model.arch.is_empty()
        && candidate.model.arch.eq_ignore_ascii_case(&target_model.arch);
    let same_quant = candidate
        .model
        .quant
        .label
        .eq_ignore_ascii_case(&target_model.quant.label);
    let same_model_hint = same_quant
        && (same_repo
            || (same_arch
                && normalized_model_name(&candidate.model.name)
                    == normalized_model_name(&target_model.name)));

    for cand_file in &candidate.model.quant.files {
        let Some(cand_path) = resolve_installed_file_path(candidate, &cand_file.path) else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&cand_path) else {
            continue;
        };
        if !meta.is_file() || meta.len() != target_file.size {
            continue;
        }
        let cand_local = quant::local_path(&cand_file.path);
        let cand_name = file_basename(&cand_local).to_ascii_lowercase();
        let name_matches = cand_name == target_name
            || (cand_name.ends_with(&target_name) && cand_name.len() > target_name.len()
                && cand_name.as_bytes()[cand_name.len() - target_name.len() - 1] == b'_');
        let shard_matches = same_model_hint
            && ((target_shard.is_some() && quant::shard(&cand_local) == target_shard)
                || (target_model.quant.files.len() == 1
                    && candidate.model.quant.files.len() == 1));
        if name_matches || shard_matches {
            return Some(cand_path);
        }
    }
    None
}

fn is_compatible_moeshift_source(target: &CatalogModel, candidate: &InstalledModel) -> bool {
    if !target.format.is_moeshift() || !matches!(candidate.model.format, ModelFormat::Gguf | ModelFormat::Splash) {
        return false;
    }
    if target.arch.is_empty() || !candidate.model.arch.eq_ignore_ascii_case(&target.arch) {
        return false;
    }
    if candidate.entry_path().is_none_or(|p| !p.is_file()) {
        return false;
    }
    let same_repo = !candidate.model.repo.is_empty()
        && candidate.model.repo.eq_ignore_ascii_case(&target.repo);
    let same_name = normalized_model_name(&candidate.model.name) == normalized_model_name(&target.name);
    let same_alias = !candidate.alias.is_empty()
        && normalized_model_name(&candidate.alias) == normalized_model_name(&alias(&target.repo));
    same_repo || same_name || same_alias
}

/// Finds an already-installed local GGUF (app-managed GGUF/Splash/MoEShift, or discovered from
/// Hugging Face cache, LM Studio, llama.cpp, or Ollama) that can be reused for `target` without
/// re-downloading the primary weights.
pub fn find_reusable_local_gguf<'a>(
    target: &CatalogModel,
    installed: &'a [InstalledModel],
) -> Option<LocalGgufReuse<'a>> {
    if !is_gguf_backed(target.format) || target.quant.files.is_empty() {
        return None;
    }
    let target_id = model_id(target);
    let candidates: Vec<&InstalledModel> = installed
        .iter()
        .filter(|m| {
            is_gguf_backed(m.model.format)
                && !(target.format.is_moeshift() && m.model.format.is_moeshift())
                && m.id != target_id
                && m.entry_path().is_some_and(|p| p.is_file())
        })
        .collect();

    // Pass 1: exact shard match (same file sizes and shard identities across all formats/sources).
    let exact = candidates
        .iter()
        .copied()
        .filter(|m| {
            target
                .quant
                .files
                .iter()
                .all(|f| find_matching_file_in_model(m, target, f).is_some())
        })
        .min_by_key(|m| {
            (
                u8::from(m.source != Source::App),
                match m.model.format {
                    ModelFormat::Gguf => 0u8,
                    ModelFormat::Splash => 1,
                    ModelFormat::Moeshift => 2,
                    ModelFormat::Mlx => 3,
                    ModelFormat::Basalt => 4,
                },
            )
        });
    if let Some(source) = exact {
        return Some(LocalGgufReuse::ExactShards { source });
    }

    // Pass 2: for MoEShift, allow reusing any compatible local GGUF of the same model/arch
    // (for example a different quant like UD-Q4_K_XL / Q4_K_M or an earlier Hugging Face commit).
    if target.format.is_moeshift() {
        let compatible = candidates
            .into_iter()
            .filter(|m| is_compatible_moeshift_source(target, m))
            .min_by_key(|m| {
                (
                    u8::from(!m.model.quant.label.eq_ignore_ascii_case(&target.quant.label)),
                    u8::from(m.source != Source::App),
                    u8::from(quant::bits(&m.model.quant.label) != Some(4)),
                    match m.model.format {
                        ModelFormat::Gguf => 0u8,
                        ModelFormat::Splash => 1,
                        _ => 2,
                    },
                )
            });
        if let Some(source) = compatible {
            return Some(LocalGgufReuse::CompatibleMoeshift { source });
        }
    }

    None
}

fn sibling_gguf_dirs(dir: &Path, model: &CatalogModel) -> Vec<PathBuf> {
    if !is_gguf_backed(model.format) {
        return Vec::new();
    }
    let Some(parent) = dir.parent() else {
        return Vec::new();
    };
    let base = sanitize(&model.quant.label);
    [
        parent.join(&base),
        parent.join(format!("{base}-splash")),
        parent.join(format!("{base}-moeshift")),
    ]
    .into_iter()
    .filter(|candidate| candidate != dir && candidate.is_dir())
    .collect()
}

fn find_local_file_match(
    dir: &Path,
    model: &CatalogModel,
    file: &hub::RemoteFile,
    existing: &[InstalledModel],
) -> Option<PathBuf> {
    for sib in sibling_gguf_dirs(dir, model) {
        let sib_src = local_file_dest(&sib, model, &file.path);
        if std::fs::metadata(&sib_src).is_ok_and(|m| m.is_file() && m.len() == file.size) {
            return Some(sib_src);
        }
    }
    if is_gguf_backed(model.format) {
        for inst in existing {
            if inst.dir == dir {
                continue;
            }
            if let Some(found) = find_matching_file_in_model(inst, model, file) {
                return Some(found);
            }
        }
    }
    None
}

fn hard_link_resolving_symlink(src: &Path, dest: &Path) -> std::io::Result<()> {
    let real_src = std::fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
    std::fs::hard_link(&real_src, dest)
}

/// Downloads every file of `model`, verifying each, then writes the manifest.
pub async fn install(
    hub: &Hub,
    paths: &Paths,
    model: &CatalogModel,
    cancel: Arc<AtomicBool>,
    progress: impl FnMut(Progress),
) -> anyhow::Result<InstalledModel> {
    install_with_existing(hub, paths, model, &[], cancel, progress).await
}

/// Like [`install`], also checking `existing` installed models (including external LM Studio,
/// Hugging Face cache, llama.cpp, and sibling Splash/MoEShift/GGUF installs) for verified shards
/// that can be hard-linked without re-downloading.
pub async fn install_with_existing(
    hub: &Hub,
    paths: &Paths,
    model: &CatalogModel,
    existing: &[InstalledModel],
    cancel: Arc<AtomicBool>,
    progress: impl FnMut(Progress),
) -> anyhow::Result<InstalledModel> {
    let dir = model_dir(paths, model)?;
    install_to_with_existing(hub, &dir, model, existing, cancel, progress).await
}

/// Creates a local [`ModelFormat::Moeshift`] installation by reusing the already-downloaded GGUF
/// shards of `source` (from Agent Superviser GGUF/Splash, LM Studio, Hugging Face cache,
/// llama.cpp, or Ollama) without downloading anything from Hugging Face.
///
/// Validates GGUF headers and routed MoE expert tensors before linking. Uses zero-copy hard links
/// on the same filesystem (resolving HF cache symlinks to their underlying blobs) and falls back
/// to a symlink on Unix when `source` resides on another volume.
pub fn install_moeshift_from_local(
    paths: &Paths,
    target: &CatalogModel,
    source: &InstalledModel,
) -> anyhow::Result<InstalledModel> {
    install_moeshift_from_local_with_free_space(paths, target, source, None)
}

fn install_moeshift_from_local_with_free_space(
    paths: &Paths,
    target: &CatalogModel,
    source: &InstalledModel,
    free_override: Option<Option<u64>>,
) -> anyhow::Result<InstalledModel> {
    anyhow::ensure!(target.format.is_moeshift(), "target model must use MoEShift format");
    anyhow::ensure!(
        !source.model.format.is_moeshift(),
        "source model {} is already a MoEShift installation",
        source.model.name
    );
    let source_entry = source
        .entry_path()
        .filter(|p| p.is_file())
        .with_context(|| format!("{} has no local GGUF file on disk", source.model.name))?;
    let inspected = crate::moeshift::inspect_gguf_experts(&source_entry)
        .with_context(|| format!("{} is not a MoEShift-compatible MoE GGUF", source.model.name))?;

    let exact_catalog_shards = target.quant.files.len() == inspected.shard_paths.len()
        && target
            .quant
            .files
            .iter()
            .all(|f| find_matching_file_in_model(source, target, f).is_some());

    let mut total_size = 0u64;
    let mut linked_specs: Vec<(PathBuf, hub::RemoteFile)> =
        Vec::with_capacity(inspected.shard_paths.len());
    if exact_catalog_shards {
        for f in &target.quant.files {
            let src = find_matching_file_in_model(source, target, f)
                .with_context(|| format!("missing matching shard for {}", f.path))?;
            total_size = total_size.saturating_add(f.size);
            linked_specs.push((src, f.clone()));
        }
    } else {
        for shard in &inspected.shard_paths {
            let size = std::fs::metadata(shard)
                .with_context(|| format!("reading metadata for {}", shard.display()))?
                .len();
            let raw_name = shard
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| !n.is_empty() && !n.contains('/') && !n.contains('\\'))
                .context("local GGUF shard has invalid filename")?;
            let rel_name = if inspected.shard_paths.len() == 1
                && !raw_name.to_ascii_lowercase().ends_with(".gguf")
            {
                format!("{raw_name}.gguf")
            } else {
                raw_name.to_string()
            };
            total_size = total_size.saturating_add(size);
            linked_specs.push((
                shard.clone(),
                hub::RemoteFile {
                    path: rel_name,
                    size,
                    sha256: None,
                },
            ));
        }
    }

    let quant_label = if exact_catalog_shards {
        target.quant.label.clone()
    } else {
        source.model.quant.label.clone()
    };
    let repo = if !source.model.repo.is_empty() {
        source.model.repo.clone()
    } else {
        target.repo.clone()
    };
    let moeshift_resident_bytes = if exact_catalog_shards && target.moeshift_resident_bytes > 0 {
        target.moeshift_resident_bytes
    } else {
        let non_expert = total_size
            .saturating_sub(inspected.total_expert_bytes)
            .saturating_sub(source.model.lazy_bytes);
        // ~1.15 GB for MoEShift Metal prefill/decode expert cache slots & runtime buffers.
        let estimated = non_expert.saturating_add(1_150_000_000);
        let floor = target.moeshift_resident_bytes.min(total_size);
        estimated.max(floor)
    };

    let moeshift_model = CatalogModel {
        repo,
        revision: if !source.model.revision.is_empty() {
            source.model.revision.clone()
        } else {
            target.revision.clone()
        },
        name: target.name.clone(),
        description: target.description.clone(),
        format: ModelFormat::Moeshift,
        capability: target.capability,
        active_params: target.active_params,
        arch: inspected.arch,
        context_length: source.model.context_length.or(target.context_length),
        kv_bytes_per_token: source.model.kv_bytes_per_token.or(target.kv_bytes_per_token),
        kv_fixed_bytes: if source.model.kv_fixed_bytes > 0 {
            source.model.kv_fixed_bytes
        } else {
            target.kv_fixed_bytes
        },
        sampling: source.model.sampling.or(target.sampling),
        reasoning_budget: source.model.reasoning_budget.or(target.reasoning_budget),
        spec_draft_n_max: None,
        lazy_bytes: if source.model.lazy_bytes > 0 {
            source.model.lazy_bytes
        } else if exact_catalog_shards {
            target.lazy_bytes
        } else {
            0
        },
        splash_draft: None,
        gguf_draft: None,
        splash_resident_bytes: 0,
        moeshift_resident_bytes,
        moeshift_experts_bytes: inspected.total_expert_bytes,
        basalt_vram_core_bytes: 0,
        basalt_experts_bytes: 0,
        basalt_has_vision: false,
        is_moe: true,
        quant: crate::hub::QuantGroup {
            label: quant_label,
            files: linked_specs.iter().map(|(_, rf)| rf.clone()).collect(),
            size: total_size,
        },
    };

    let dir = model_dir(paths, &moeshift_model)?;
    anyhow::ensure!(
        dir != source.dir,
        "MoEShift target directory {} would overwrite source installation",
        dir.display()
    );
    let experts_missing = if dir.join("experts").join("manifest.json").is_file() {
        0
    } else {
        inspected.total_expert_bytes
    };
    let free = free_override.unwrap_or_else(|| available_space(&dir));
    if let Some(free) = free {
        check_space(&moeshift_model.name, experts_missing, free)?;
    }

    let dir_existed = dir.exists();
    std::fs::create_dir_all(&dir)?;

    struct LinkRollback {
        dir: PathBuf,
        dir_existed: bool,
        created_files: Vec<PathBuf>,
        committed: bool,
    }
    impl Drop for LinkRollback {
        fn drop(&mut self) {
            if self.committed {
                return;
            }
            for f in self.created_files.drain(..) {
                let _ = std::fs::remove_file(&f);
            }
            if !self.dir_existed {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }
    }

    let mut rollback = LinkRollback {
        dir: dir.clone(),
        dir_existed,
        created_files: Vec::new(),
        committed: false,
    };

    for (src, rf) in &linked_specs {
        let dest = local_file_dest(&dir, &moeshift_model, &rf.path);
        anyhow::ensure!(dest.starts_with(&dir) && !rf.path.contains(".."), "unsafe file path {}", rf.path);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let real_src = std::fs::canonicalize(src)
            .with_context(|| format!("resolving local GGUF {}", src.display()))?;
        if dest.exists() || dest.symlink_metadata().is_ok() {
            let same_target = std::fs::canonicalize(&dest).ok().is_some_and(|d| d == real_src)
                || same_file_inode(&dest, &real_src);
            if same_target {
                continue;
            }
            let _ = std::fs::remove_file(&dest);
        }
        if let Err(link_err) = std::fs::hard_link(&real_src, &dest) {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&real_src, &dest).with_context(|| {
                    format!(
                        "linking local GGUF {} -> {} (hard link failed: {link_err})",
                        real_src.display(),
                        dest.display()
                    )
                })?;
            }
            #[cfg(not(unix))]
            {
                return Err(link_err).with_context(|| {
                    format!("hard-linking {} -> {}", real_src.display(), dest.display())
                });
            }
        }
        rollback.created_files.push(dest);
    }

    let installed = InstalledModel {
        id: model_id(&moeshift_model),
        alias: alias_for(&moeshift_model.repo, ModelFormat::Moeshift),
        model: moeshift_model,
        installed_at: time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)?,
        source: Source::App,
        dir: dir.clone(),
    };
    crate::paths::write_private(
        &dir.join(MANIFEST),
        serde_json::to_string_pretty(&installed)?.as_bytes(),
    )?;
    rollback.committed = true;
    Ok(installed)
}

fn same_file_inode(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::metadata(a), std::fs::metadata(b)) {
            (Ok(ma), Ok(mb)) => ma.dev() == mb.dev() && ma.ino() == mb.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        false
    }
}

/// The judge's model: kept in its own folder, so it isn't listed with the chat models.
pub fn judge_dir(paths: &Paths, model: &CatalogModel) -> PathBuf {
    paths.judge_model().join(sanitize(&model_id(model)))
}

/// The judge's model, if this version of it is downloaded.
pub fn find_judge(paths: &Paths, model: &CatalogModel) -> Option<InstalledModel> {
    read_manifest(&judge_dir(paths, model).join(MANIFEST)).ok().filter(|m| m.model.revision == model.revision)
}

/// [`install`] into `dir`.
pub async fn install_to(
    hub: &Hub,
    dir: &Path,
    model: &CatalogModel,
    cancel: Arc<AtomicBool>,
    progress: impl FnMut(Progress),
) -> anyhow::Result<InstalledModel> {
    install_to_with_existing(hub, dir, model, &[], cancel, progress).await
}

/// [`install_with_existing`] into `dir`.
pub async fn install_to_with_existing(
    hub: &Hub,
    dir: &Path,
    model: &CatalogModel,
    existing: &[InstalledModel],
    cancel: Arc<AtomicBool>,
    mut progress: impl FnMut(Progress),
) -> anyhow::Result<InstalledModel> {
    validate_model(model)?;
    let dir = dir.to_path_buf();
    if let Some(free) = available_space(&dir) {
        check_space(&model.name, missing_bytes_with_existing(&dir, model, existing), free)?;
    }
    let total = model.total_download_size();
    let mut finished = 0u64;
    // The companion draft (if any) comes from the same repo and revision and is saved the same way.
    for file in model.quant.files.iter().chain(&model.gguf_draft) {
        let dest = local_file_dest(&dir, model, &file.path);
        anyhow::ensure!(dest.starts_with(&dir) && !file.path.contains(".."), "unsafe file path {}", file.path);
        if std::fs::metadata(&dest).is_ok_and(|m| m.len() == file.size) {
            if let Some(expected) = &file.sha256 {
                if verify_sha256(&dest, expected, &cancel).await? {
                    finished += file.size;
                    progress(Progress { done: finished, total });
                    continue;
                }
                let _ = tokio::fs::remove_file(&dest).await;
                if let Some(free) = available_space(&dir) {
                    check_space(&model.name, file.size, free)?;
                }
            } else {
                finished += file.size;
                progress(Progress { done: finished, total });
                continue;
            }
        }
        // Reuse verified local GGUF shards from sibling GGUF/Splash/MoEShift folders or discovered
        // external caches (LM Studio, Hugging Face cache, llama.cpp) via hard link.
        if let Some(local_src) = find_local_file_match(&dir, model, file, existing) {
            let verified = match &file.sha256 {
                Some(expected) => verify_sha256(&local_src, expected, &cancel).await?,
                None => true,
            };
            if verified {
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                if dest.exists() || dest.symlink_metadata().is_ok() {
                    let _ = std::fs::remove_file(&dest);
                }
                if hard_link_resolving_symlink(&local_src, &dest).is_ok() {
                    finished += file.size;
                    progress(Progress { done: finished, total });
                    continue;
                }
                // Hard link failed (e.g. EXDEV across volumes); verify disk space before downloading.
                if let Some(free) = available_space(&dir) {
                    check_space(&model.name, file.size, free)?;
                }
            }
        }
        hub.download(&model.repo, &model.revision, file, &dest, &cancel, |done| {
            progress(Progress { done: finished + done, total })
        })
        .await?;
        finished += file.size;
    }
    if let Some(draft) = &model.splash_draft {
        let draft_dir = dir.join("draft");
        for file in &draft.files {
            let dest = draft_dir.join(&file.path);
            anyhow::ensure!(dest.starts_with(&draft_dir) && !file.path.contains(".."), "unsafe draft file path {}", file.path);
            if std::fs::metadata(&dest).is_ok_and(|m| m.len() == file.size) {
                if let Some(expected) = &file.sha256 {
                    if verify_sha256(&dest, expected, &cancel).await? {
                        finished += file.size;
                        progress(Progress { done: finished, total });
                        continue;
                    }
                    let _ = tokio::fs::remove_file(&dest).await;
                if let Some(free) = available_space(&dir) {
                    check_space(&model.name, file.size, free)?;
                }
                } else {
                    finished += file.size;
                    progress(Progress { done: finished, total });
                    continue;
                }
            }
            hub.download(&draft.repo, &draft.revision, file, &dest, &cancel, |done| {
                progress(Progress { done: finished + done, total })
            })
            .await?;
            finished += file.size;
        }
    }
    let installed = InstalledModel {
        id: model_id(model),
        alias: alias_for(&model.repo, model.format),
        model: model.clone(),
        installed_at: time::OffsetDateTime::now_utc().format(&time::format_description::well_known::Rfc3339)?,
        source: Source::App,
        dir: dir.clone(),
    };
    crate::paths::write_private(&dir.join(MANIFEST), serde_json::to_string_pretty(&installed)?.as_bytes())?;
    progress(Progress { done: total, total });
    Ok(installed)
}

fn validate_rel_path(path: &str) -> anyhow::Result<()> {
    let p = Path::new(path);
    anyhow::ensure!(
        !path.is_empty()
            && !path.contains('\\')
            && p.components().all(|c| matches!(c, std::path::Component::Normal(_))),
        "unsafe file path {path}"
    );
    Ok(())
}

/// Downloads an optional companion file (e.g. `mmproj-BF16.gguf` or
/// `engram/Qwen4-35B-A3B-engram-Q8_0.gguf_file`) into an app-managed model's folder, checking
/// disk space and SHA-256. Refuses to mutate models owned by external caches.
pub async fn install_companion_file(
    hub: &Hub,
    paths: &Paths,
    model: &InstalledModel,
    file: &hub::RemoteFile,
    cancel: Arc<AtomicBool>,
    mut progress: impl FnMut(Progress),
) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        model.source == Source::App,
        "companion files can only be downloaded into models managed by Agent Superviser"
    );
    anyhow::ensure!(!model.model.repo.is_empty(), "model has no Hugging Face repository");
    anyhow::ensure!(!model.model.revision.is_empty(), "model has no pinned Hugging Face revision");
    validate_rel_path(&file.path)?;

    let canon_root = std::fs::canonicalize(paths.models())?;
    let canon_dir = std::fs::canonicalize(&model.dir)?;
    anyhow::ensure!(
        canon_dir.starts_with(&canon_root) && canon_dir != canon_root,
        "refusing to write outside managed models directory: {}",
        model.dir.display()
    );

    let dest = canon_dir.join(&file.path);
    anyhow::ensure!(dest.starts_with(&canon_dir), "unsafe companion path {}", file.path);

    let have = match std::fs::metadata(&dest) {
        Ok(m) if m.len() == file.size => file.size,
        _ => hub::partial_bytes(&dest, file.size),
    };
    let missing = file.size.saturating_sub(have);
    if let Some(free) = available_space(&canon_dir) {
        check_space(&file.path, missing, free)?;
    }

    if std::fs::metadata(&dest).is_ok_and(|m| m.len() == file.size) {
        if let Some(expected) = &file.sha256 {
            if verify_sha256(&dest, expected, &cancel).await? {
                progress(Progress { done: file.size, total: file.size });
                return Ok(dest);
            }
            let _ = tokio::fs::remove_file(&dest).await;
        } else {
            progress(Progress { done: file.size, total: file.size });
            return Ok(dest);
        }
    }

    let total = file.size;
    hub.download(&model.model.repo, &model.model.revision, file, &dest, &cancel, |done| {
        progress(Progress { done, total })
    })
    .await?;
    progress(Progress { done: total, total });
    Ok(dest)
}

/// Deletes a companion file (vision projector or Engram table) inside an app-managed model's
/// folder without touching the primary model shards or manifest. Returns `true` if deleted.
pub fn remove_companion_file(paths: &Paths, model: &InstalledModel, target: &Path) -> anyhow::Result<bool> {
    anyhow::ensure!(
        model.source == Source::App,
        "cannot remove companion files from an externally managed model"
    );
    let canon_root = std::fs::canonicalize(paths.models())?;
    let canon_dir = std::fs::canonicalize(&model.dir)?;
    anyhow::ensure!(
        canon_dir.starts_with(&canon_root) && canon_dir != canon_root,
        "refusing to modify {}",
        model.dir.display()
    );
    let Ok(canon_target) = std::fs::canonicalize(target) else {
        return Ok(false);
    };
    anyhow::ensure!(
        canon_target.starts_with(&canon_dir) && canon_target != canon_dir,
        "refusing to delete file outside model folder: {}",
        target.display()
    );
    anyhow::ensure!(
        canon_target.file_name().is_none_or(|n| n != MANIFEST),
        "refusing to delete model manifest"
    );
    for primary in model.model.quant.files.iter().chain(&model.model.gguf_draft) {
        let primary_path = local_file_dest(&canon_dir, &model.model, &primary.path);
        if let Ok(canon_primary) = std::fs::canonicalize(&primary_path) {
            anyhow::ensure!(canon_primary != canon_target, "refusing to delete primary model weight");
        }
    }
    if let Some(draft) = &model.model.splash_draft {
        let draft_dir = canon_dir.join("draft");
        for file in &draft.files {
            let draft_path = draft_dir.join(&file.path);
            if let Ok(canon_draft) = std::fs::canonicalize(&draft_path) {
                anyhow::ensure!(canon_draft != canon_target, "refusing to delete Splash draft weight");
            }
        }
    }
    if model.model.format.is_moeshift() {
        let experts_dir = canon_dir.join("experts");
        if let Ok(canon_experts) = std::fs::canonicalize(&experts_dir) {
            anyhow::ensure!(
                !canon_target.starts_with(&canon_experts),
                "refusing to delete MoEShift prepared expert file"
            );
        }
    }
    std::fs::remove_file(&canon_target)?;
    prune_empty_ancestors(canon_target.parent(), &canon_dir);
    Ok(true)
}

async fn verify_sha256(path: &Path, expected: &str, cancel: &Arc<AtomicBool>) -> anyhow::Result<bool> {
    let actual = crate::managed::sha256_file_cancellable(path, cancel).await?;
    Ok(actual.eq_ignore_ascii_case(expected))
}

/// Room a download must leave, so it never fills the disk to the last byte.
const SPARE_DISK: u64 = 1 << 30;

/// Bytes of `model` still to download into `dir`: files not there yet (or hard-linkable from a
/// sibling GGUF/Splash/MoEShift folder or existing local model), less `.part` files.
#[cfg(test)]
fn missing_bytes(dir: &Path, model: &CatalogModel) -> u64 {
    missing_bytes_with_existing(dir, model, &[])
}

fn missing_bytes_with_existing(dir: &Path, model: &CatalogModel, existing: &[InstalledModel]) -> u64 {
    let primary = model
        .quant
        .files
        .iter()
        .chain(&model.gguf_draft)
        .fold(0u64, |acc, file| {
            let dest = local_file_dest(dir, model, &file.path);
            let have = match std::fs::metadata(&dest) {
                Ok(m) if m.len() == file.size => file.size,
                _ if find_local_file_match(dir, model, file, existing).is_some() => file.size,
                _ => hub::partial_bytes(&dest, file.size),
            };
            acc.saturating_add(file.size.saturating_sub(have))
        });
    let draft = model.splash_draft.as_ref().map_or(0u64, |d| {
        let draft_dir = dir.join("draft");
        d.files.iter().fold(0u64, |acc, file| {
            let dest = draft_dir.join(&file.path);
            let have = match std::fs::metadata(&dest) {
                Ok(m) if m.len() == file.size => file.size,
                _ => hub::partial_bytes(&dest, file.size),
            };
            acc.saturating_add(file.size.saturating_sub(have))
        })
    });
    let experts = if model.format.is_moeshift() && !dir.join("experts").join("manifest.json").is_file() {
        model.moeshift_experts_bytes
    } else {
        0
    };
    primary.saturating_add(draft).saturating_add(experts)
}

/// Refuses a download that wouldn't fit, before it starts rather than when the disk is full.
fn check_space(name: &str, missing: u64, free: u64) -> anyhow::Result<()> {
    let needed = missing.saturating_add(SPARE_DISK);
    if missing > 0 && needed > free {
        let gb = |bytes: u64| bytes as f64 / 1e9;
        anyhow::bail!("Not enough disk space for {name}: it needs {:.1} GB more, and {:.1} GB is free", gb(needed), gb(free));
    }
    Ok(())
}

/// Bytes free at `dir` (or the nearest folder above it that exists) for files the user asked
/// for: on macOS this counts the purgeable space the system frees on demand, as Finder does,
/// which `statvfs` leaves out. `None` where we can't tell.
pub(crate) fn available_space(dir: &Path) -> Option<u64> {
    let existing = dir.ancestors().find(|d| d.is_dir())?;
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSNumber, NSString, NSURL, NSURLVolumeAvailableCapacityForImportantUsageKey};
        let url = NSURL::fileURLWithPath(&NSString::from_str(existing.to_str()?));
        let mut value = None;
        // SAFETY: the key is a Foundation constant, and the value it names is an NSNumber.
        unsafe { url.getResourceValue_forKey_error(&mut value, NSURLVolumeAvailableCapacityForImportantUsageKey) }.ok()?;
        let number = value?.downcast::<NSNumber>().ok()?;
        u64::try_from(number.longLongValue()).ok()
    }
    #[cfg(not(target_os = "macos"))]
    {
        let target = std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
        let disks = sysinfo::Disks::new_with_refreshed_list().ok()?;
        disks
            .iter()
            .filter(|d| target.starts_with(d.mount_point()))
            .max_by_key(|d| d.mount_point().as_os_str().len())
            .map(|d| d.available_space())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_disk_space_for_what_is_left() {
        let tmp = std::env::temp_dir().join(format!("superviser-space-{}", std::process::id()));
        let model = crate::catalog::Catalog::bundled().models.remove(0);
        let file = &model.quant.files[0];
        assert_eq!(missing_bytes(&tmp, &model), model.quant.size);
        let dest = tmp.join(quant::local_path(&file.path));
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(hub::part_path(&dest), vec![0u8; 1000]).unwrap();
        assert_eq!(missing_bytes(&tmp, &model), model.quant.size - 1000);
        std::fs::remove_dir_all(&tmp).unwrap();

        assert!(check_space("m", 10 << 30, 12 << 30).is_ok());
        let err = check_space("m", 10 << 30, 10 << 30).unwrap_err().to_string();
        assert_eq!(err, "Not enough disk space for m: it needs 11.8 GB more, and 10.7 GB is free");
        assert!(check_space("m", 0, 0).is_ok());
        #[cfg(target_os = "macos")]
        assert!(available_space(&std::env::temp_dir().join("not/there/yet")).is_some_and(|b| b > 0));
    }

    #[test]
    fn aliases() {
        assert_eq!(alias("unsloth/Qwen3.5-9B-GGUF"), "qwen3.5-9b");
        assert_eq!(alias("unsloth/gpt-oss-20b-GGUF"), "gpt-oss-20b");
        assert_eq!(alias_for("unsloth/Qwen4-35B-A3B-GGUF", ModelFormat::Gguf), "qwen4-35b-a3b");
        assert_eq!(alias_for("unsloth/Qwen4-35B-A3B-GGUF", ModelFormat::Splash), "qwen4-35b-a3b-splash");
        assert_eq!(alias_for("unsloth/Qwen4-35B-A3B-GGUF", ModelFormat::Moeshift), "qwen4-35b-a3b-moeshift");
        assert_eq!(alias_for("mlx-community/Qwen3.8-27B-4bit", ModelFormat::Mlx), "qwen3.8-27b-4bit-mlx");

        let catalog = crate::catalog::Catalog::bundled();
        let moeshift_qwen4 = catalog
            .models
            .iter()
            .find(|m| m.name == "Qwen4 35B-A3B" && m.format == ModelFormat::Moeshift)
            .expect("Qwen4 MoEShift catalog entry");
        assert_eq!(model_id(moeshift_qwen4), "unsloth/Qwen4-35B-A3B-GGUF:UD-Q4_K_XL:moeshift");
        let tmp = std::env::temp_dir().join(format!("superviser-moeshift-space-{}", std::process::id()));
        assert_eq!(
            missing_bytes(&tmp, moeshift_qwen4),
            moeshift_qwen4.quant.size + moeshift_qwen4.moeshift_experts_bytes
        );

        let catalog = crate::catalog::Catalog::bundled();
        let gguf = catalog
            .models
            .iter()
            .find(|m| m.name == "Qwen4 35B-A3B" && m.format == ModelFormat::Gguf)
            .unwrap();
        let splash = catalog
            .models
            .iter()
            .find(|m| m.name == "Qwen4 35B-A3B" && m.format == ModelFormat::Splash)
            .unwrap();
        assert_ne!(model_id(gguf), model_id(splash));
        let paths = Paths::at("/tmp/superviser-splash-dir-test");
        assert_ne!(model_dir(&paths, gguf).unwrap(), model_dir(&paths, splash).unwrap());
    }

    #[test]
    fn lists_and_removes_manifests() {
        let tmp = std::env::temp_dir().join(format!("superviser-installed-{}", std::process::id()));
        let paths = Paths::at(&tmp);
        let model = crate::catalog::Catalog::bundled().models.remove(0);
        let dir = model_dir(&paths, &model).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let installed = InstalledModel {
            id: model_id(&model),
            alias: alias(&model.repo),
            model,
            installed_at: "2026-11-17T00:00:00Z".into(),
            source: Source::App,
            dir: dir.clone(),
        };
        std::fs::write(dir.join(MANIFEST), serde_json::to_string(&installed).unwrap()).unwrap();
        let listed = list(&paths);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].dir, dir);
        remove(&paths, &installed.id).unwrap();
        assert!(list(&paths).is_empty());
        assert!(!dir.parent().unwrap().exists(), "empty owner/repo parent dir should be pruned");
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn cleans_up_stale_partial_downloads() {
        let tmp = std::env::temp_dir().join(format!("superviser-partials-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let paths = Paths::at(&tmp);
        let stale_dir = paths.models().join("org").join("repo").join("Q4_K_M");
        std::fs::create_dir_all(&stale_dir).unwrap();
        std::fs::write(stale_dir.join("model.gguf.part"), vec![0u8; 256]).unwrap();
        std::fs::write(stale_dir.join("model.gguf.part.segments"), b"{}").unwrap();
        // Zero max_age sweeps immediately and prunes empty incomplete dirs.
        let freed = cleanup_stale_partials(&paths, std::time::Duration::ZERO);
        assert_eq!(freed, 256);
        assert!(!stale_dir.exists());
        assert!(!paths.models().join("org").exists());

        // Paused downloads keep their partial files.
        let paused = paths.models().join("org").join("paused").join("Q8_0");
        let other = paths.models().join("org").join("other").join("Q8_0");
        for dir in [&paused, &other] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("model.gguf.part"), vec![0u8; 64]).unwrap();
        }
        let freed = cleanup_stale_partials_keeping(
            &paths,
            std::time::Duration::ZERO,
            std::slice::from_ref(&paused),
        );
        assert_eq!(freed, 64);
        assert!(paused.join("model.gguf.part").exists());
        assert!(!other.exists());
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn rejects_traversal_in_model_metadata() {
        let paths = Paths::at("/tmp/superviser-models-test");
        let mut bad_repo = crate::catalog::Catalog::bundled().models.remove(0);
        bad_repo.repo = "../escape/repo".into();
        assert!(model_dir(&paths, &bad_repo).is_err());

        let mut bad_quant = crate::catalog::Catalog::bundled().models.remove(0);
        bad_quant.quant.label = "..".into();
        assert!(model_dir(&paths, &bad_quant).is_err());

        let mut bad_file = crate::catalog::Catalog::bundled().models.remove(0);
        bad_file.quant.files[0].path = "../pwn.gguf".into();
        assert!(validate_model(&bad_file).is_err());
    }

    #[test]
    fn removes_companion_files_safely_without_touching_primary_weights() {
        let tmp = std::env::temp_dir().join(format!("superviser-companion-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let paths = Paths::at(&tmp);
        let model = crate::catalog::Catalog::bundled().models.remove(0);
        let dir = model_dir(&paths, &model).unwrap();
        std::fs::create_dir_all(dir.join("engram")).unwrap();
        let primary = local_file_dest(&dir, &model, &model.quant.files[0].path);
        if let Some(parent) = primary.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&primary, b"primary").unwrap();
        let companion = dir.join("engram").join("engram-Q8_0.gguf_file");
        std::fs::write(&companion, b"engram").unwrap();
        let installed = InstalledModel {
            id: model_id(&model),
            alias: alias(&model.repo),
            model,
            installed_at: "2026-12-04T00:00:00Z".into(),
            source: Source::App,
            dir: dir.clone(),
        };
        std::fs::write(dir.join(MANIFEST), serde_json::to_string(&installed).unwrap()).unwrap();

        // Refuses to delete primary model weights or manifest.
        assert!(remove_companion_file(&paths, &installed, &primary).is_err());
        assert!(remove_companion_file(&paths, &installed, &dir.join(MANIFEST)).is_err());

        // Deletes companion file and prunes the now-empty `engram/` folder.
        assert!(remove_companion_file(&paths, &installed, &companion).unwrap());
        assert!(!companion.exists());
        assert!(!dir.join("engram").exists());
        assert!(primary.exists());

        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn cleanup_stale_partials_prunes_entropy_update_dirs() {
        let tmp = std::env::temp_dir().join(format!("superviser-partials-entropy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let paths = Paths::at(&tmp);
        let stale_entropy = paths.cache.join("entropy-update-deadbeef");
        std::fs::create_dir_all(&stale_entropy).unwrap();
        std::fs::write(stale_entropy.join("archive.tar.gz"), b"partial").unwrap();

        cleanup_stale_partials(&paths, std::time::Duration::ZERO);
        assert!(!stale_entropy.exists(), "stale entropy-update-* dir should be pruned");
        let _ = std::fs::remove_dir_all(tmp);
    }

    fn write_minimal_qwen4_moe_gguf(path: &Path) -> u64 {
        fn push_str(out: &mut Vec<u8>, s: &str) {
            out.extend_from_slice(&(s.len() as u64).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        let mut buf = Vec::new();
        buf.extend_from_slice(b"GGUF");
        buf.extend_from_slice(&3u32.to_le_bytes());
        let tensor_names = [
            "blk.0.ffn_gate_exps.weight",
            "blk.0.ffn_up_exps.weight",
            "blk.0.ffn_down_exps.weight",
        ];
        buf.extend_from_slice(&(tensor_names.len() as u64).to_le_bytes());
        buf.extend_from_slice(&3u64.to_le_bytes());
        push_str(&mut buf, "general.architecture");
        buf.extend_from_slice(&8u32.to_le_bytes());
        push_str(&mut buf, "qwen4exp");
        push_str(&mut buf, "qwen4exp.expert_count");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());
        push_str(&mut buf, "qwen4exp.expert_used_count");
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());
        let mut rel = 0u64;
        for name in tensor_names {
            push_str(&mut buf, name);
            buf.extend_from_slice(&3u32.to_le_bytes());
            buf.extend_from_slice(&8u64.to_le_bytes());
            buf.extend_from_slice(&4u64.to_le_bytes());
            buf.extend_from_slice(&2u64.to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes()); // F32 (256 bytes each)
            buf.extend_from_slice(&rel.to_le_bytes());
            rel += 256;
        }
        let rem = buf.len() % 32;
        if rem != 0 {
            buf.resize(buf.len() + (32 - rem), 0);
        }
        buf.resize(buf.len() + 3 * 256, 0x42);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, &buf).unwrap();
        buf.len() as u64
    }

    #[test]
    fn reuses_qwen4_gguf_from_splash_external_and_other_quants_for_moeshift() {
        let tmp = std::env::temp_dir().join(format!("superviser-moeshift-reuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let paths = Paths::at(&tmp);

        let catalog = crate::catalog::Catalog::bundled();
        let mut moeshift_target = catalog
            .models
            .iter()
            .find(|m| m.name == "Qwen4 35B-A3B" && m.format == ModelFormat::Moeshift)
            .unwrap()
            .clone();

        // Build a synthetic single-file target matching a local GGUF in LM Studio (flat dir)
        // and also test a Hugging Face cache symlink + a different quant (UD-Q4_K_M).
        let lm_dir = tmp.join("lmstudio/unsloth/Qwen4-35B-A3B-GGUF");
        let lm_file = lm_dir.join("Qwen4-35B-A3B-UD-Q4_K_XL.gguf");
        let size = write_minimal_qwen4_moe_gguf(&lm_file);

        moeshift_target.quant.label = "UD-Q4_K_XL".into();
        moeshift_target.quant.files = vec![hub::RemoteFile {
            path: "UD-Q4_K_XL/Qwen4-35B-A3B-UD-Q4_K_XL.gguf".into(),
            size,
            sha256: None,
        }];
        moeshift_target.quant.size = size;

        let lm_installed = InstalledModel {
            id: "unsloth/Qwen4-35B-A3B-GGUF:UD-Q4_K_XL".into(),
            alias: "qwen4-35b-a3b".into(),
            model: CatalogModel {
                format: ModelFormat::Gguf,
                name: "Qwen4 35B A3B".into(), // discovered name without hyphen
                quant: crate::hub::QuantGroup {
                    label: "UD-Q4_K_XL".into(),
                    files: vec![hub::RemoteFile {
                        path: "Qwen4-35B-A3B-UD-Q4_K_XL.gguf".into(), // flat LM Studio layout
                        size,
                        sha256: None,
                    }],
                    size,
                },
                ..moeshift_target.clone()
            },
            installed_at: "2026-12-01T00:00:00Z".into(),
            source: Source::LmStudio,
            dir: lm_dir.clone(),
        };

        // 1. Exact shard reuse from external LM Studio flat layout.
        let reuse = find_reusable_local_gguf(&moeshift_target, std::slice::from_ref(&lm_installed))
            .expect("should reuse LM Studio GGUF");
        assert!(reuse.is_exact());
        assert_eq!(reuse.source().id, lm_installed.id);

        let target_dir = model_dir(&paths, &moeshift_target).unwrap();
        assert_eq!(
            missing_bytes_with_existing(&target_dir, &moeshift_target, std::slice::from_ref(&lm_installed)),
            moeshift_target.moeshift_experts_bytes
        );

        // 2. Different quant (UD-Q4_K_M) from Hugging Face cache via symlink.
        let hf_blob = tmp.join("hf_cache/blobs/blob_q4m");
        let q4m_size = write_minimal_qwen4_moe_gguf(&hf_blob);
        let hf_snap = tmp.join("hf_cache/snapshots/rev1");
        std::fs::create_dir_all(hf_snap.join("UD-Q4_K_M")).unwrap();
        let hf_link = hf_snap.join("UD-Q4_K_M/Qwen4-35B-A3B-UD-Q4_K_M.gguf");
        #[cfg(unix)]
        std::os::unix::fs::symlink("../../../blobs/blob_q4m", &hf_link).unwrap();
        #[cfg(not(unix))]
        std::fs::copy(&hf_blob, &hf_link).unwrap();

        let q4m_installed = InstalledModel {
            id: "unsloth/Qwen4-35B-A3B-GGUF:UD-Q4_K_M".into(),
            alias: "qwen4-35b-a3b".into(),
            model: CatalogModel {
                format: ModelFormat::Gguf,
                name: "Qwen4 35B A3B".into(),
                quant: crate::hub::QuantGroup {
                    label: "UD-Q4_K_M".into(),
                    files: vec![hub::RemoteFile {
                        path: "UD-Q4_K_M/Qwen4-35B-A3B-UD-Q4_K_M.gguf".into(),
                        size: q4m_size,
                        sha256: None,
                    }],
                    size: q4m_size,
                },
                ..moeshift_target.clone()
            },
            installed_at: "2026-12-02T00:00:00Z".into(),
            source: Source::HuggingFace,
            dir: hf_snap.clone(),
        };

        let compat = find_reusable_local_gguf(&moeshift_target, std::slice::from_ref(&q4m_installed))
            .expect("should reuse compatible UD-Q4_K_M GGUF for MoEShift");
        assert!(!compat.is_exact());
        assert_eq!(compat.source().model.quant.label, "UD-Q4_K_M");

        // 3. `install_moeshift_from_local` hard-links the resolved HF blob and writes manifest.
        let installed_ms = install_moeshift_from_local_with_free_space(
            &paths,
            &moeshift_target,
            &q4m_installed,
            Some(Some(100 << 30)),
        )
        .expect("should set up MoEShift from local UD-Q4_K_M GGUF");
        assert_eq!(installed_ms.model.format, ModelFormat::Moeshift);
        assert_eq!(installed_ms.model.quant.label, "UD-Q4_K_M");
        assert_eq!(installed_ms.model.moeshift_experts_bytes, 3 * 256);
        let linked_entry = installed_ms.entry_path().expect("entry path");
        assert!(linked_entry.is_file());
        // Must not be a broken relative symlink when source came from HF cache.
        assert!(!linked_entry.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::metadata(&linked_entry).unwrap().len(), q4m_size);

        // 4. Sibling Splash folder is also reused for MoEShift exact matching.
        let splash_dir = tmp.join("models/unsloth/Qwen4-35B-A3B-GGUF/UD-Q4_K_XL-splash");
        let splash_entry = splash_dir.join("UD-Q4_K_XL/Qwen4-35B-A3B-UD-Q4_K_XL.gguf");
        let splash_size = write_minimal_qwen4_moe_gguf(&splash_entry);
        let splash_installed = InstalledModel {
            id: "unsloth/Qwen4-35B-A3B-GGUF:UD-Q4_K_XL:splash".into(),
            alias: "qwen4-35b-a3b-splash".into(),
            model: CatalogModel {
                format: ModelFormat::Splash,
                quant: crate::hub::QuantGroup {
                    label: "UD-Q4_K_XL".into(),
                    files: vec![hub::RemoteFile {
                        path: "UD-Q4_K_XL/Qwen4-35B-A3B-UD-Q4_K_XL.gguf".into(),
                        size: splash_size,
                        sha256: None,
                    }],
                    size: splash_size,
                },
                ..moeshift_target.clone()
            },
            installed_at: "2026-12-03T00:00:00Z".into(),
            source: Source::App,
            dir: splash_dir.clone(),
        };
        let splash_reuse =
            find_reusable_local_gguf(&moeshift_target, std::slice::from_ref(&splash_installed))
                .expect("should reuse Splash GGUF shards");
        assert!(splash_reuse.is_exact());

        // 5. A MoEShift model must not be reused as a source for itself (prevents self-overwrite).
        assert!(
            find_reusable_local_gguf(&moeshift_target, std::slice::from_ref(&installed_ms))
                .is_none()
        );
        assert!(
            install_moeshift_from_local_with_free_space(
                &paths,
                &moeshift_target,
                &installed_ms,
                Some(Some(100 << 30)),
            )
            .is_err()
        );

        let _ = std::fs::remove_dir_all(tmp);
    }
}
