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
        .unwrap_or(name);
    let cleaned: String = name
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '+'))
        .collect();
    if cleaned.is_empty() { "model".into() } else { cleaned }
}

/// Format-aware alias: appends `-mlx` for MLX models and `-splash` for Splash models when not
/// already present, preventing alias collisions if multiple formats of a model are loaded side by side.
pub fn alias_for(repo: &str, format: ModelFormat) -> String {
    let base = alias(repo);
    match format {
        ModelFormat::Mlx if !base.contains("mlx") => format!("{base}-mlx"),
        ModelFormat::Splash if !base.contains("splash") => format!("{base}-splash"),
        ModelFormat::Moeshift if !base.contains("moeshift") => format!("{base}-moeshift"),
        _ => base,
    }
}

fn local_file_dest(dir: &Path, model: &CatalogModel, rel_path: &str) -> PathBuf {
    match model.format {
        ModelFormat::Gguf | ModelFormat::Moeshift => dir.join(quant::local_path(rel_path)),
        ModelFormat::Mlx => dir.join(rel_path),
        ModelFormat::Splash => {
            if rel_path.to_ascii_lowercase().ends_with(".gguf") {
                dir.join(quant::local_path(rel_path))
            } else {
                dir.join(rel_path)
            }
        }
    }
}

fn model_dir(paths: &Paths, model: &CatalogModel) -> anyhow::Result<PathBuf> {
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
    for file in &model.quant.files {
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
    let mut freed = 0u64;
    for root in [paths.models(), paths.judge_model(), paths.knowledge()] {
        if root.is_dir() {
            freed += cleanup_partials_in(&root, &root, max_age, 0);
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

fn cleanup_partials_in(dir: &Path, root: &Path, max_age: std::time::Duration, depth: usize) -> u64 {
    if depth > 16 {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let mut freed = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            freed += cleanup_partials_in(&path, root, max_age, depth + 1);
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

/// Downloads every file of `model`, verifying each, then writes the manifest.
pub async fn install(
    hub: &Hub,
    paths: &Paths,
    model: &CatalogModel,
    cancel: Arc<AtomicBool>,
    progress: impl FnMut(Progress),
) -> anyhow::Result<InstalledModel> {
    let dir = model_dir(paths, model)?;
    install_to(hub, &dir, model, cancel, progress).await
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
    mut progress: impl FnMut(Progress),
) -> anyhow::Result<InstalledModel> {
    validate_model(model)?;
    let dir = dir.to_path_buf();
    if let Some(free) = available_space(&dir) {
        check_space(&model.name, missing_bytes(&dir, model), free)?;
    }
    let total = model.total_download_size();
    let mut finished = 0u64;
    // When installing a Splash or MoEShift variant whose base weights already exist in the sibling
    // GGUF quant folder (`models/<owner>/<repo>/<quant>/`), hard-link verified files to avoid duplicate disk space.
    let sibling_base_dir = (model.format.is_splash() || model.format.is_moeshift())
        .then(|| dir.parent().map(|p| p.join(sanitize(&model.quant.label))))
        .flatten();
    for file in &model.quant.files {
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
        if let Some(sibling_dir) = &sibling_base_dir {
            let sibling_src = local_file_dest(sibling_dir, model, &file.path);
            if std::fs::metadata(&sibling_src).is_ok_and(|m| m.len() == file.size) {
                let verified = match &file.sha256 {
                    Some(expected) => verify_sha256(&sibling_src, expected, &cancel).await?,
                    None => true,
                };
                if verified {
                    if let Some(parent) = dest.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    if std::fs::hard_link(&sibling_src, &dest).is_ok() {
                        finished += file.size;
                        progress(Progress { done: finished, total });
                        continue;
                    }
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
        _ => std::fs::metadata(hub::part_path(&dest)).map_or(0, |m| m.len()),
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
    for primary in &model.model.quant.files {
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
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncReadExt;
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            anyhow::bail!("download cancelled");
        }
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()).eq_ignore_ascii_case(expected))
}

/// Room a download must leave, so it never fills the disk to the last byte.
const SPARE_DISK: u64 = 1 << 30;

/// Bytes of `model` still to download into `dir`: files not there yet (or hard-linkable from a
/// sibling Splash base quant folder), less what earlier attempts left in `.part` files.
fn missing_bytes(dir: &Path, model: &CatalogModel) -> u64 {
    let sibling_base_dir = (model.format.is_splash() || model.format.is_moeshift())
        .then(|| dir.parent().map(|p| p.join(sanitize(&model.quant.label))))
        .flatten();
    let primary = model
        .quant
        .files
        .iter()
        .fold(0u64, |acc, file| {
            let dest = local_file_dest(dir, model, &file.path);
            let have = match std::fs::metadata(&dest) {
                Ok(m) if m.len() == file.size => file.size,
                _ if sibling_base_dir.as_ref().is_some_and(|sib| {
                    std::fs::metadata(local_file_dest(sib, model, &file.path))
                        .is_ok_and(|m| m.len() == file.size)
                }) =>
                {
                    file.size
                }
                _ => std::fs::metadata(hub::part_path(&dest)).map_or(0, |m| m.len()),
            };
            acc.saturating_add(file.size.saturating_sub(have))
        });
    let draft = model.splash_draft.as_ref().map_or(0u64, |d| {
        let draft_dir = dir.join("draft");
        d.files.iter().fold(0u64, |acc, file| {
            let dest = draft_dir.join(&file.path);
            let have = match std::fs::metadata(&dest) {
                Ok(m) if m.len() == file.size => file.size,
                _ => std::fs::metadata(hub::part_path(&dest)).map_or(0, |m| m.len()),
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
        assert_eq!(model_id(moeshift_qwen4), "unsloth/Qwen4-35B-A3B-GGUF:UD-Q4_K_M:moeshift");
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
        // Zero max_age sweeps immediately and prunes empty incomplete dirs.
        let freed = cleanup_stale_partials(&paths, std::time::Duration::ZERO);
        assert_eq!(freed, 256);
        assert!(!stale_dir.exists());
        assert!(!paths.models().join("org").exists());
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
}
