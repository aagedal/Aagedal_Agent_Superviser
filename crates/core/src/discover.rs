//! Finds models other apps already downloaded, so they don't have to be downloaded again.
//!
//! Files are used where they are: nothing is copied, moved or deleted. Each GGUF header or
//! MLX `config.json` is read, so found models go through the same rules as downloads (4-bit
//! or better, a chat model with enough context, memory fit at start).
//!
//! | Source | Layout |
//! |---|---|
//! | Hugging Face cache (Unsloth Studio, `hf`, newer llama.cpp) | `models--OWNER--REPO/snapshots/REV/…` |
//! | LM Studio | `models/PUBLISHER/REPO/…` |
//! | Ollama | `manifests/REGISTRY/NAMESPACE/MODEL/TAG` → `blobs/sha256-…` |
//! | llama.cpp (`-hf`, older versions) | flat `OWNER_REPO_FILE.gguf` |
//! | oMLX | MLX folders |

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use crate::catalog::{CatalogModel, MIN_CONTEXT, ModelFormat, display_name};
use crate::hub::{QuantGroup, RemoteFile};
use crate::installed::{self, InstalledModel, Source};
use crate::{basalt, gguf, mlx, quant};

/// Names of models that aren't chat models: speech, embeddings, decision models, image generation.
static NOT_CHAT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)asr|whisper|parakeet|canary|wav2vec|transcribe|miskal|embed|bge|rerank|tts|phonon|reverb|decision|clef|vocab|clip|siglip|diffusion|flux",
    )
    .unwrap()
});

/// GGUF architectures that are never chat models (ASR, decision/classifier models, etc.).
fn is_non_chat_arch(arch: &str) -> bool {
    let lower = arch.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "cohere_asr" | "cohere_asr_v2" | "clef" | "clef2" | "nemotron_decision" | "whisper"
    ) || lower.contains("asr")
        || lower.contains("decision")
}

/// Where each app keeps its models. Only directories that exist are kept.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Locations {
    pub hf_hub: Vec<PathBuf>,
    pub lmstudio: Vec<PathBuf>,
    pub ollama: Vec<PathBuf>,
    pub llamacpp: Vec<PathBuf>,
    pub omlx: Vec<PathBuf>,
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn existing(paths: Vec<Option<PathBuf>>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for path in paths.into_iter().flatten() {
        if path.is_dir() && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

fn read_json(path: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

impl Locations {
    /// The default locations on this OS, honouring each tool's environment variables.
    pub fn detect() -> Self {
        let Some(base) = directories::BaseDirs::new() else { return Self::default() };
        let home = base.home_dir().to_path_buf();
        let xdg_cache = env_path("XDG_CACHE_HOME").unwrap_or_else(|| home.join(".cache"));

        let hf_home = env_path("HF_HOME").unwrap_or_else(|| xdg_cache.join("huggingface"));
        let hf_hub = existing(vec![env_path("HF_HUB_CACHE"), env_path("HUGGINGFACE_HUB_CACHE"), Some(hf_home.join("hub"))]);

        // LM Studio can move its home; `~/.lmstudio-home-pointer` holds the path.
        let lms_home = std::fs::read_to_string(home.join(".lmstudio-home-pointer"))
            .ok()
            .and_then(|p| {
                let trimmed = p.trim();
                (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
            })
            .unwrap_or_else(|| home.join(".lmstudio"));
        let lms_custom = read_json(&lms_home.join("settings.json"))
            .and_then(|s| s.get("downloadsFolder").and_then(|v| v.as_str()).map(PathBuf::from));
        let lmstudio = existing(vec![lms_custom, Some(lms_home.join("models")), Some(xdg_cache.join("lm-studio").join("models"))]);

        let ollama = existing(vec![
            env_path("OLLAMA_MODELS"),
            Some(home.join(".ollama").join("models")),
            cfg!(target_os = "linux").then(|| PathBuf::from("/usr/share/ollama/.ollama/models")),
        ]);

        let llamacpp = existing(vec![
            env_path("LLAMA_CACHE"),
            cfg!(target_os = "macos").then(|| home.join("Library").join("Caches").join("llama.cpp")),
            cfg!(target_os = "linux").then(|| xdg_cache.join("llama.cpp")),
            cfg!(windows).then(|| base.data_local_dir().join("llama.cpp")),
        ]);

        let omlx_settings = read_json(&home.join(".omlx").join("settings.json"));
        let mut omlx: Vec<Option<PathBuf>> = omlx_settings
            .as_ref()
            .and_then(|s| s.pointer("/model/model_dirs"))
            .and_then(|v| v.as_array())
            .map(|dirs| dirs.iter().filter_map(|d| d.as_str().map(|d| Some(PathBuf::from(d)))).collect())
            .unwrap_or_default();
        omlx.push(Some(home.join(".omlx").join("models")));

        Self { hf_hub, lmstudio, ollama, llamacpp, omlx: existing(omlx) }
    }
}

/// A file or folder we found but won't offer, and why.
#[derive(Debug, Clone, Serialize)]
pub struct Skipped {
    pub source: Source,
    pub name: String,
    pub path: PathBuf,
    pub reason: String,
}

/// An MLX model directory found on disk. Validated MLX models are also added to
/// [`Discovery::models`] with [`ModelFormat::Mlx`] so they can be loaded and run.
#[derive(Debug, Clone, Serialize)]
pub struct MlxModel {
    pub source: Source,
    pub name: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Discovery {
    pub models: Vec<InstalledModel>,
    pub skipped: Vec<Skipped>,
    pub mlx: Vec<MlxModel>,
}

/// One model's files, before its header is read.
struct Candidate {
    source: Source,
    repo: Option<String>,
    name: String,
    /// Set when the id isn't `repo:LABEL`.
    id: Option<String>,
    dir: PathBuf,
    /// Relative to `dir`.
    files: Vec<String>,
    revision: String,
}

pub fn scan(locations: &Locations) -> Discovery {
    let mut discovery = Discovery::default();
    let mut candidates = Vec::new();
    let mut basalt_candidates = Vec::new();
    for root in &locations.hf_hub {
        scan_hf_cache(root, &mut candidates, &mut basalt_candidates, &mut discovery);
    }
    for root in &locations.lmstudio {
        scan_publisher_tree(Source::LmStudio, root, &mut candidates, &mut basalt_candidates, &mut discovery);
    }
    for root in &locations.ollama {
        scan_ollama(root, &mut candidates);
    }
    for root in &locations.llamacpp {
        for (files, _) in gguf_groups(root, 1, Source::LlamaCpp, &mut discovery) {
            let stem = group_stem(&files[0]);
            candidates.push(Candidate {
                source: Source::LlamaCpp,
                repo: None,
                id: Some(format!("llamacpp:{stem}")),
                name: stem,
                dir: root.clone(),
                files,
                revision: String::new(),
            });
        }
    }
    for root in &locations.omlx {
        for dir in subdirs(root).into_iter().flat_map(|d| std::iter::once(d.clone()).chain(subdirs(&d))) {
            if is_mlx_dir(&dir) {
                let name = dir.strip_prefix(root).unwrap_or(&dir).display().to_string();
                discovery.mlx.push(MlxModel { source: Source::Omlx, name, path: dir });
            }
        }
    }

    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 6))
        .unwrap_or(2);
    let gguf_results: Vec<_> =
        if candidates.len() <= 1 || workers == 1 {
            candidates
                .into_iter()
                .map(|c| {
                    let (source, name, path) = (c.source, c.name.clone(), c.dir.join(&c.files[0]));
                    (source, name, path, evaluate(c))
                })
                .collect()
        } else {
            let chunk_size = candidates.len().div_ceil(workers);
            let mut results = Vec::with_capacity(candidates.len());
            std::thread::scope(|s| {
                let mut handles = Vec::new();
                let mut iter = candidates.into_iter();
                loop {
                    let batch: Vec<Candidate> = iter.by_ref().take(chunk_size).collect();
                    if batch.is_empty() {
                        break;
                    }
                    handles.push(s.spawn(move || {
                        batch
                            .into_iter()
                            .map(|c| {
                                let (source, name, path) = (c.source, c.name.clone(), c.dir.join(&c.files[0]));
                                (source, name, path, evaluate(c))
                            })
                            .collect::<Vec<_>>()
                    }));
                }
                for h in handles {
                    if let Ok(mut part) = h.join() {
                        results.append(&mut part);
                    }
                }
            });
            results
        };
    for (source, name, path, res) in gguf_results {
        match res {
            Ok(model) if !discovery.models.iter().any(|m| m.id == model.id) => discovery.models.push(model),
            Ok(_) => {}
            Err(reason) => discovery.skipped.push(Skipped { source, name, path, reason }),
        }
    }
    let mlx_candidates = discovery.mlx.clone();
    let mlx_results: Vec<_> =
        if mlx_candidates.len() <= 1 || workers == 1 {
            mlx_candidates
                .into_iter()
                .map(|m| {
                    let res = evaluate_mlx(&m);
                    (m, res)
                })
                .collect()
        } else {
            let chunk_size = mlx_candidates.len().div_ceil(workers);
            let mut results = Vec::with_capacity(mlx_candidates.len());
            std::thread::scope(|s| {
                let mut handles = Vec::new();
                let mut iter = mlx_candidates.into_iter();
                loop {
                    let batch: Vec<MlxModel> = iter.by_ref().take(chunk_size).collect();
                    if batch.is_empty() {
                        break;
                    }
                    handles.push(s.spawn(move || {
                        batch
                            .into_iter()
                            .map(|m| {
                                let res = evaluate_mlx(&m);
                                (m, res)
                            })
                            .collect::<Vec<_>>()
                    }));
                }
                for h in handles {
                    if let Ok(mut part) = h.join() {
                        results.append(&mut part);
                    }
                }
            });
            results
        };
    for (mlx_candidate, res) in mlx_results {
        match res {
            Ok(model) if !discovery.models.iter().any(|m| m.id == model.id) => discovery.models.push(model),
            Ok(_) => {}
            Err(reason) => discovery.skipped.push(Skipped {
                source: mlx_candidate.source,
                name: mlx_candidate.name,
                path: mlx_candidate.path,
                reason,
            }),
        }
    }
    for c in basalt_candidates {
        let (source, name, path) = (c.source, c.name.clone(), c.dir.join(&c.files[0]));
        match evaluate_basalt(c) {
            Ok(model) if !discovery.models.iter().any(|m| m.id == model.id) => discovery.models.push(model),
            Ok(_) => {}
            Err(reason) => discovery.skipped.push(Skipped { source, name, path, reason }),
        }
    }
    discovery.models.sort_by_key(|m| m.model.name.to_lowercase());
    discovery
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    dirs
}

fn is_gguf(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gguf"))
}

/// The file stem without quant-independent shard suffix: what shards of one model share.
fn group_stem(rel: &str) -> String {
    let file = rel.rsplit('/').next().unwrap_or(rel);
    let stem = file.strip_suffix(".gguf").or_else(|| file.strip_suffix(".GGUF")).unwrap_or(file);
    match quant::shard(file) {
        Some(_) => stem.rsplitn(4, '-').nth(3).unwrap_or(stem).to_string(),
        None => stem.to_string(),
    }
}

/// GGUF models under `dir` (to `depth` levels), shards grouped, with whether each is
/// complete. Incomplete groups are reported as skipped and left out.
fn gguf_groups(dir: &Path, depth: usize, source: Source, discovery: &mut Discovery) -> Vec<(Vec<String>, PathBuf)> {
    let mut files = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0)];
    while let Some((current, level)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            // `is_file` follows symlinks (the Hugging Face cache) and is false when one dangles.
            if path.is_dir() && level + 1 < depth {
                stack.push((path, level + 1));
            } else if path.is_file() && is_gguf(&path) {
                let rel = path.strip_prefix(dir).unwrap().to_string_lossy().replace('\\', "/");
                if !quant::is_auxiliary(&rel) {
                    files.push(rel);
                }
            }
        }
    }
    let mut groups: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for rel in files {
        let parent = rel.rsplit_once('/').map_or("", |(p, _)| p).to_string();
        groups.entry((parent, group_stem(&rel))).or_default().push(rel);
    }
    let mut out = Vec::new();
    for ((_, stem), mut files) in groups {
        files.sort();
        let shards: Vec<(u32, u32)> = files.iter().filter_map(|f| quant::shard(f)).collect();
        if let Some(&(_, total)) = shards.first() {
            let indices: HashSet<u32> = shards.iter().map(|s| s.0).collect();
            let invalid_total = total == 0 || shards.iter().any(|&(_, t)| t != total);
            if invalid_total || (1..=total).any(|i| !indices.contains(&i)) {
                let reason = format!("incomplete download ({} of {total} parts)", indices.len());
                discovery.skipped.push(Skipped { source, name: stem, path: dir.join(&files[0]), reason });
                continue;
            }
        }
        out.push((files, dir.to_path_buf()));
    }
    out
}

fn is_mlx_dir(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else { return false };
    let mut has_config = false;
    let mut has_weights = false;
    for entry in entries.flatten() {
        // `is_file` follows symlinks (the Hugging Face cache) and is false when one dangles.
        if !entry.path().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "config.json" {
            has_config = true;
        } else if name.to_ascii_lowercase().ends_with(".safetensors") {
            has_weights = true;
        }
        if has_config && has_weights {
            return true;
        }
    }
    false
}

fn looks_mlx(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.starts_with("mlx-community/") || lower.contains("mlx")
}

fn basalt_groups(dir: &Path, depth: usize) -> Vec<(Vec<String>, PathBuf)> {
    let mut files = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0)];
    while let Some((current, level)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && level + 1 < depth {
                stack.push((path, level + 1));
            } else if path.is_file()
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
                && basalt::is_basalt_file(name)
                && let Ok(rel) = path.strip_prefix(dir)
            {
                files.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for rel in files {
        if let Some(stem) = basalt::basalt_pack_stem(&rel) {
            grouped.entry(stem).or_default().push(rel);
        }
    }
    let mut out = Vec::new();
    for (_stem, mut group) in grouped {
        group.sort();
        if group.iter().any(|p| basalt::is_basalt_entry_file(p)) {
            out.push((group, dir.to_path_buf()));
        }
    }
    out
}

fn scan_hf_cache(
    root: &Path,
    candidates: &mut Vec<Candidate>,
    basalt_candidates: &mut Vec<Candidate>,
    discovery: &mut Discovery,
) {
    for repo_dir in subdirs(root) {
        let Some(name) = repo_dir.file_name().and_then(|n| n.to_str()) else { continue };
        let Some(encoded) = name.strip_prefix("models--") else { continue };
        let repo = encoded.replacen("--", "/", 1);
        // Newest snapshot first, so each quant comes from the latest revision that has it.
        let mut snapshots = subdirs(&repo_dir.join("snapshots"));
        snapshots.sort_by_key(|s| std::cmp::Reverse(std::fs::metadata(s).and_then(|m| m.modified()).ok()));
        let mut seen = HashSet::new();
        let mut seen_basalt = HashSet::new();
        let mut any_gguf = false;
        let mut any_basalt = false;
        for snapshot in &snapshots {
            for (files, dir) in gguf_groups(snapshot, 3, Source::HuggingFace, discovery) {
                any_gguf = true;
                if !seen.insert(group_stem(&files[0])) {
                    continue;
                }
                let revision = snapshot.file_name().unwrap().to_string_lossy().into_owned();
                candidates.push(Candidate { source: Source::HuggingFace, repo: Some(repo.clone()), name: display_name(&repo), id: None, dir, files, revision });
            }
            for (files, dir) in basalt_groups(snapshot, 2) {
                any_basalt = true;
                let Some(stem) = basalt::basalt_pack_stem(&files[0]) else { continue };
                if !seen_basalt.insert(stem) {
                    continue;
                }
                let revision = snapshot.file_name().unwrap().to_string_lossy().into_owned();
                basalt_candidates.push(Candidate {
                    source: Source::HuggingFace,
                    repo: Some(repo.clone()),
                    name: display_name(&repo),
                    id: None,
                    dir,
                    files,
                    revision,
                });
            }
        }
        if !any_gguf
            && !any_basalt
            && looks_mlx(&repo)
            && let Some(snapshot) = snapshots.iter().find(|s| is_mlx_dir(s))
        {
            discovery.mlx.push(MlxModel { source: Source::HuggingFace, name: repo, path: snapshot.clone() });
        }
    }
}

/// LM Studio's `PUBLISHER/REPO/…` layout.
fn scan_publisher_tree(
    source: Source,
    root: &Path,
    candidates: &mut Vec<Candidate>,
    basalt_candidates: &mut Vec<Candidate>,
    discovery: &mut Discovery,
) {
    for publisher in subdirs(root) {
        for repo_dir in subdirs(&publisher) {
            let repo = format!(
                "{}/{}",
                publisher.file_name().unwrap().to_string_lossy(),
                repo_dir.file_name().unwrap().to_string_lossy()
            );
            let groups = gguf_groups(&repo_dir, 2, source, discovery);
            let b_groups = basalt_groups(&repo_dir, 2);
            if groups.is_empty() && b_groups.is_empty() && is_mlx_dir(&repo_dir) {
                discovery.mlx.push(MlxModel { source, name: repo.clone(), path: repo_dir.clone() });
            }
            for (files, dir) in groups {
                candidates.push(Candidate { source, repo: Some(repo.clone()), name: display_name(&repo), id: None, dir, files, revision: String::new() });
            }
            for (files, dir) in b_groups {
                basalt_candidates.push(Candidate { source, repo: Some(repo.clone()), name: display_name(&repo), id: None, dir, files, revision: String::new() });
            }
        }
    }
}

/// Ollama: each manifest names its model layer, a GGUF blob.
fn scan_ollama(root: &Path, candidates: &mut Vec<Candidate>) {
    let manifests = root.join("manifests");
    let mut visited = std::collections::HashSet::new();
    let mut stack = vec![(manifests.clone(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > 8 {
            continue;
        }
        if let Ok(real) = std::fs::canonicalize(&dir)
            && !visited.insert(real)
        {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push((path, depth + 1));
                continue;
            }
            let Ok(rel) = path.strip_prefix(&manifests) else { continue };
            let parts: Vec<String> = rel.iter().map(|p| p.to_string_lossy().into_owned()).collect();
            let [registry, namespace, model, tag] = parts.as_slice() else { continue };
            let Some(manifest) = read_json(&path) else { continue };
            let Some(digest) = manifest["layers"].as_array().and_then(|layers| {
                layers
                    .iter()
                    .find(|l| l["mediaType"] == "application/vnd.ollama.image.model")
                    .and_then(|l| l["digest"].as_str())
            }) else {
                continue;
            };
            let blob = digest.replace(':', "-");
            if blob.is_empty() || blob == "." || blob == ".." || blob.contains('/') || blob.contains('\\') {
                continue;
            }
            let name = match (registry.as_str(), namespace.as_str()) {
                ("registry.ollama.ai", "library") => format!("{model}:{tag}"),
                ("registry.ollama.ai", _) => format!("{namespace}/{model}:{tag}"),
                _ => format!("{registry}/{namespace}/{model}:{tag}"),
            };
            let repo = matches!(registry.as_str(), "hf.co" | "huggingface.co").then(|| format!("{namespace}/{model}"));
            candidates.push(Candidate {
                source: Source::Ollama,
                repo,
                id: Some(format!("ollama:{name}")),
                name,
                dir: root.join("blobs"),
                files: vec![blob],
                revision: String::new(),
            });
        }
    }
}

/// Reads the header and applies the same rules as for downloads.
fn evaluate(candidate: Candidate) -> Result<InstalledModel, String> {
    if NOT_CHAT.is_match(&candidate.name) || candidate.repo.as_deref().is_some_and(|r| NOT_CHAT.is_match(r)) {
        return Err("not a chat model".into());
    }
    let entry = candidate.files.iter().find(|f| quant::is_entry_file(f)).ok_or("no first part")?.clone();
    let info = gguf::read_file(&candidate.dir.join(&entry)).map_err(|e| format!("unreadable GGUF header: {e}"))?;
    if let Some(kind) = info.kind.as_deref().filter(|k| *k != "model") {
        return Err(format!("a {kind} file, not a model"));
    }
    if is_non_chat_arch(&info.arch) {
        return Err("not a chat model".into());
    }
    let filename = entry.rsplit('/').next().unwrap_or(&entry);
    if info.draft_kind(filename).is_some() {
        return Err("a speculative-decoding draft, not a model on its own".into());
    }
    if info.ints.contains_key("pooling_type") {
        return Err("an embedding model, not a chat model".into());
    }
    // Unsloth's own layout of looped models (Inkling 2): mainline llama.cpp gives gibberish.
    // Dory 2.0 (`dory2`) natively declares `dory2.num_loops` and is not an Unsloth-only layout.
    if info.arch != "dory2" && info.ints.contains_key("num_loops") {
        return Err("made for Unsloth's llama.cpp build; download it in the app instead".into());
    }
    let label = quant::label(&entry)
        .or_else(|| info.file_type.and_then(quant::label_for_file_type).map(str::to_string))
        .ok_or("unknown quantization")?;
    if !quant::allowed(&label) {
        return Err(format!("{label} is below 4-bit"));
    }
    let context_length = info.context_length();
    if let Some(context) = context_length.filter(|c| *c < MIN_CONTEXT) {
        return Err(format!("{}k context is too short for coding agents", context / 1024));
    }

    let mut files = Vec::new();
    for rel in &candidate.files {
        let size = std::fs::metadata(candidate.dir.join(rel)).map_err(|e| e.to_string())?.len();
        files.push(RemoteFile { path: rel.clone(), size, sha256: None });
    }
    let size = files.iter().fold(0u64, |acc, f| acc.saturating_add(f.size));
    let lazy_bytes = if info.has_lazy_ple_arch() && files.len() > 1 {
        files
            .last()
            .filter(|last| {
                last.size >= gguf::LAZY_PLE_MIN_BYTES
                    && gguf::read_ple_only_shard(&candidate.dir.join(&last.path))
            })
            .map_or(0, |last| last.size)
    } else {
        0
    };
    let installed_at = std::fs::metadata(candidate.dir.join(&entry))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| time::OffsetDateTime::from(t).format(&time::format_description::well_known::Rfc3339).ok())
        .unwrap_or_default();
    let repo = candidate.repo.unwrap_or_default();
    let alias = if repo.is_empty() {
        candidate.name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' { c } else { '-' }).collect()
    } else {
        installed::alias(&repo)
    };
    Ok(InstalledModel {
        id: candidate.id.unwrap_or_else(|| format!("{repo}:{label}")),
        alias,
        model: CatalogModel {
            repo,
            revision: candidate.revision,
            name: candidate.name,
            description: String::new(),
            format: ModelFormat::Gguf,
            capability: None,
            active_params: None,
            arch: info.arch.clone(),
            context_length,
            kv_bytes_per_token: info.kv_bytes_per_token(),
            kv_fixed_bytes: info.kv_cache().map_or(0, |kv| kv.fixed),
            sampling: None,
            reasoning_budget: None,
            spec_draft_n_max: None,
            lazy_bytes,
            splash_draft: None,
            gguf_draft: None,
            splash_resident_bytes: 0,
            moeshift_resident_bytes: 0,
            moeshift_experts_bytes: 0,
            basalt_vram_core_bytes: 0,
            basalt_experts_bytes: 0,
            basalt_has_vision: false,
            is_moe: info.is_moe(),
            quant: QuantGroup { label, files, size },
        },
        installed_at,
        source: candidate.source,
        dir: candidate.dir,
    })
}

/// Evaluates an MLX model directory (`config.json` + `.safetensors`) using the same quality
/// and context rules as GGUF models.
fn evaluate_mlx(candidate: &MlxModel) -> Result<InstalledModel, String> {
    if NOT_CHAT.is_match(&candidate.name) {
        return Err("not a chat model".into());
    }
    let info = mlx::evaluate_local_dir(&candidate.path, &candidate.name)?;
    if let Some(context) = info.config.context_length.filter(|c| *c < MIN_CONTEXT) {
        return Err(format!("{}k context is too short for coding agents", context / 1024));
    }
    let installed_at = std::fs::metadata(candidate.path.join("config.json"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| time::OffsetDateTime::from(t).format(&time::format_description::well_known::Rfc3339).ok())
        .unwrap_or_default();
    let repo = candidate.name.clone();
    let name = display_name(&candidate.name);
    let label = info.config.quant_label;
    let id = match candidate.source {
        Source::Omlx => format!("omlx:{}:{label}", candidate.name),
        _ => format!("{repo}:{label}"),
    };
    let alias = installed::alias_for(&repo, ModelFormat::Mlx);
    Ok(InstalledModel {
        id,
        alias,
        model: CatalogModel {
            repo,
            revision: String::new(),
            name,
            description: String::new(),
            format: ModelFormat::Mlx,
            capability: None,
            active_params: None,
            arch: info.config.arch,
            context_length: info.config.context_length,
            kv_bytes_per_token: info.config.kv.map(|kv| kv.per_token),
            kv_fixed_bytes: info.config.kv.map_or(0, |kv| kv.fixed),
            sampling: None,
            reasoning_budget: None,
            spec_draft_n_max: None,
            lazy_bytes: 0,
            splash_draft: None,
            gguf_draft: None,
            splash_resident_bytes: 0,
            moeshift_resident_bytes: 0,
            moeshift_experts_bytes: 0,
            basalt_vram_core_bytes: 0,
            basalt_experts_bytes: 0,
            basalt_has_vision: false,
            is_moe: false,
            quant: QuantGroup { label, files: info.files, size: info.size },
        },
        installed_at,
        source: candidate.source,
        dir: candidate.path.clone(),
    })
}

/// Evaluates a discovered `.basalt` pack (`BASALTMF` v2/v3) using the same quality and context
/// rules as GGUF and MLX models.
fn evaluate_basalt(candidate: Candidate) -> Result<InstalledModel, String> {
    if NOT_CHAT.is_match(&candidate.name) {
        return Err("not a chat model".into());
    }
    let entry = candidate
        .files
        .iter()
        .find(|f| basalt::is_basalt_entry_file(f))
        .ok_or_else(|| "missing part 1 .basalt file".to_string())?
        .clone();
    if !basalt::is_basalt_quant_allowed(&entry) {
        return Err("sub-4-bit Basalt pack is below quality policy".into());
    }
    let info = basalt::read_local_file(&candidate.dir.join(&entry))
        .map_err(|e| format!("could not read .basalt header: {e}"))?;
    if is_non_chat_arch(&info.arch) {
        return Err(format!("not a chat model ({})", info.arch));
    }
    if let Some(context) = info.context_length.filter(|c| *c < MIN_CONTEXT) {
        return Err(format!("{}k context is too short for coding agents", context / 1024));
    }
    let expected_parts = 1usize + usize::from(info.header.extra_parts);
    if candidate.files.len() < expected_parts {
        return Err(format!(
            "incomplete multi-part .basalt pack ({} of {expected_parts} parts present)",
            candidate.files.len()
        ));
    }
    let mut files = Vec::with_capacity(candidate.files.len());
    let mut size = 0u64;
    for rel in &candidate.files {
        let len = std::fs::metadata(candidate.dir.join(rel))
            .map_err(|e| format!("missing part {rel}: {e}"))?
            .len();
        size = size.saturating_add(len);
        files.push(RemoteFile { path: rel.clone(), size: len, sha256: None });
    }
    let label = basalt::basalt_quant_label(&entry);
    let installed_at = std::fs::metadata(candidate.dir.join(&entry))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| {
            time::OffsetDateTime::from(t)
                .format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_default();
    let repo = candidate.repo.unwrap_or_default();
    let alias = installed::alias_for(
        if repo.is_empty() { &candidate.name } else { &repo },
        ModelFormat::Basalt,
    );
    let id = candidate
        .id
        .unwrap_or_else(|| format!("{repo}:{label}:basalt"));
    Ok(InstalledModel {
        id,
        alias,
        model: CatalogModel {
            repo,
            revision: candidate.revision,
            name: info.name.unwrap_or(candidate.name),
            description: String::new(),
            format: ModelFormat::Basalt,
            capability: None,
            active_params: None,
            arch: info.arch,
            context_length: info.context_length,
            kv_bytes_per_token: info.kv.map(|k| k.per_token),
            kv_fixed_bytes: info.kv.map_or(0, |k| k.fixed),
            sampling: info.sampling,
            reasoning_budget: None,
            spec_draft_n_max: None,
            lazy_bytes: info.lazy_bytes,
            splash_draft: None,
            gguf_draft: None,
            splash_resident_bytes: 0,
            moeshift_resident_bytes: 0,
            moeshift_experts_bytes: 0,
            basalt_vram_core_bytes: info.vram_core_bytes,
            basalt_experts_bytes: info.experts_bytes,
            basalt_has_vision: info.has_vision,
            is_moe: info.experts_bytes > 0,
            quant: QuantGroup { label, files, size },
        },
        installed_at,
        source: candidate.source,
        dir: candidate.dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gguf::tests::header_with;

    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("superviser-discover-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn file(&self, rel: &str, contents: &[u8]) -> PathBuf {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A chat model header: 32 layers, 8 KV heads, `context` tokens, `file_type`.
    fn model(context: u64, file_type: u64) -> Vec<u8> {
        header_with(
            "qwen3",
            &[("general.file_type", file_type)],
            &[("block_count", 32), ("embedding_length", 4096), ("attention.head_count", 32), ("attention.head_count_kv", 8), ("context_length", context)],
            &[],
        )
    }

    fn names(discovery: &Discovery) -> Vec<String> {
        discovery.models.iter().map(|m| m.id.clone()).collect()
    }

    fn reasons(discovery: &Discovery) -> Vec<String> {
        discovery.skipped.iter().map(|s| format!("{}: {}", s.name, s.reason)).collect()
    }

    #[test]
    fn hugging_face_cache() {
        let tree = Tree::new("hf");
        let snap = "models--unsloth--Qwen3.8-27B-GGUF/snapshots/4af5";
        tree.file(&format!("{snap}/Qwen3.8-27B-UD-Q4_K_XL.gguf"), &model(262_144, 15));
        tree.file(&format!("{snap}/mmproj-F16.gguf"), &model(262_144, 1));
        tree.file(&format!("{snap}/Qwen3.8-27B-Q2_K.gguf"), &model(262_144, 10));
        tree.file(&format!("{snap}/mtp-Qwen3.8-27B.gguf"), &model(262_144, 7));
        tree.file("models--unsloth--Big-GGUF/snapshots/a/Q4_K_M/Big-Q4_K_M-00001-of-00002.gguf", &model(131_072, 15));
        tree.file("models--unsloth--bge-small-en-v1.5-GGUF/snapshots/b/bge-small-en-v1.5-f16.gguf", &model(512, 1));
        let cohere_asr = header_with("cohere_asr_v2", &[("general.file_type", 7)], &[("block_count", 8), ("context_length", 65_536)], &[]);
        tree.file("models--custom--audio-model-GGUF/snapshots/e/audio-Q8_0.gguf", &cohere_asr);
        tree.file("models--ggml-org--Clef-2-GGUF/snapshots/f/Clef-2-Q8_0.gguf", &model(65_536, 7));
        let looped = header_with("inkling2", &[], &[("block_count", 48), ("context_length", 1_048_576), ("num_loops", 3)], &[]);
        tree.file("models--unsloth--Inkling-2-Mini-GGUF/snapshots/d/Inkling-2-Mini-UD-Q4_K_M.gguf", &looped);
        let dory2 = header_with(
            "dory2",
            &[("general.file_type", 32)],
            &[("block_count", 52), ("context_length", 262_144), ("num_loops", 4)],
            &[],
        );
        tree.file(
            "models--nvidia--NVIDIA-Nemotron-Labs-Dory2.0-4B-GGUF/snapshots/g/NVIDIA-Nemotron-Labs-Dory2.0-4B-BF16.gguf",
            &dory2,
        );
        tree.file("models--mlx-community--Qwen3.5-2B-4bit/snapshots/c/config.json", b"{}");
        tree.file("models--mlx-community--Qwen3.5-2B-4bit/snapshots/c/model.safetensors", b"");

        let found = scan(&Locations { hf_hub: vec![tree.0.clone()], ..Default::default() });
        assert_eq!(
            names(&found),
            [
                "nvidia/NVIDIA-Nemotron-Labs-Dory2.0-4B-GGUF:BF16",
                "unsloth/Qwen3.8-27B-GGUF:UD-Q4_K_XL",
            ]
        );
        let model = found
            .models
            .iter()
            .find(|m| m.alias == "qwen3.8-27b")
            .expect("Qwen3.8 discovered");
        assert_eq!(model.source, Source::HuggingFace);
        assert_eq!(model.alias, "qwen3.8-27b");
        assert_eq!(model.model.kv_bytes_per_token, Some(32 * 8 * 256 * 2));
        assert_eq!(model.entry_path().unwrap(), tree.0.join(snap).join("Qwen3.8-27B-UD-Q4_K_XL.gguf"));
        let reasons = reasons(&found);
        assert!(reasons.iter().any(|r| r.contains("Q2_K is below 4-bit")), "{reasons:?}");
        assert!(reasons.iter().any(|r| r.contains("incomplete download (1 of 2 parts)")), "{reasons:?}");
        assert!(reasons.iter().any(|r| r.contains("not a chat model")), "{reasons:?}");
        assert!(reasons.iter().any(|r| r.contains("draft")), "{reasons:?}");
        assert!(reasons.iter().any(|r| r.contains("Unsloth's llama.cpp build")), "{reasons:?}");
        assert_eq!(found.mlx.len(), 1);
    }

    #[test]
    fn lm_studio_and_llama_cpp() {
        let lms = Tree::new("lms");
        lms.file("lmstudio-community/Qwen3-8B-GGUF/Qwen3-8B-Q4_K_M.gguf", &model(40_960, 15));
        lms.file("mlx-community/Qwen3-8B-4bit/config.json", b"{}");
        lms.file("mlx-community/Qwen3-8B-4bit/model.safetensors", b"");
        let cpp = Tree::new("llamacpp");
        cpp.file("unsloth_Qwen3.5-9B-GGUF_Qwen3.5-9B-Q8_0.gguf", &model(262_144, 7));
        cpp.file("ggml-org_tiny_tiny-Q8_0.gguf", &model(8192, 7));

        let found = scan(&Locations { lmstudio: vec![lms.0.clone()], llamacpp: vec![cpp.0.clone()], ..Default::default() });
        assert_eq!(names(&found), ["lmstudio-community/Qwen3-8B-GGUF:Q4_K_M", "llamacpp:unsloth_Qwen3.5-9B-GGUF_Qwen3.5-9B-Q8_0"]);
        assert!(reasons(&found).iter().any(|r| r.contains("8k context is too short")));
        assert_eq!(found.mlx.len(), 1);
    }

    #[test]
    fn ollama_blobs() {
        let tree = Tree::new("ollama");
        let manifest = |digest: &str| {
            serde_json::json!({"layers": [
                {"mediaType": "application/vnd.ollama.image.model", "digest": digest, "size": 1},
                {"mediaType": "application/vnd.ollama.image.template", "digest": "sha256:t", "size": 1},
            ]})
            .to_string()
        };
        tree.file("manifests/registry.ollama.ai/library/qwen3/8b", manifest("sha256:aaa").as_bytes());
        tree.file("manifests/hf.co/unsloth/Qwen3.5-9B-GGUF/Q4_K_M", manifest("sha256:bbb").as_bytes());
        tree.file("manifests/registry.ollama.ai/library/tiny/q2", manifest("sha256:ccc").as_bytes());
        tree.file("blobs/sha256-aaa", &model(40_960, 15));
        tree.file("blobs/sha256-bbb", &model(262_144, 15));
        tree.file("blobs/sha256-ccc", &model(40_960, 10));

        let found = scan(&Locations { ollama: vec![tree.0.clone()], ..Default::default() });
        let mut ids = names(&found);
        ids.sort();
        assert_eq!(ids, ["ollama:hf.co/unsloth/Qwen3.5-9B-GGUF:Q4_K_M", "ollama:qwen3:8b"]);
        let qwen = found.models.iter().find(|m| m.id == "ollama:qwen3:8b").unwrap();
        assert_eq!(qwen.model.quant.label, "Q4_K_M");
        assert_eq!(qwen.alias, "qwen3-8b");
        assert_eq!(qwen.entry_path().unwrap(), tree.0.join("blobs/sha256-aaa"));
        let hf = found.models.iter().find(|m| m.id.starts_with("ollama:hf.co")).unwrap();
        assert_eq!(hf.model.repo, "unsloth/Qwen3.5-9B-GGUF");
        assert!(reasons(&found).iter().any(|r| r.contains("Q2_K is below 4-bit")));
    }

    #[test]
    fn missing_locations_find_nothing() {
        let found = scan(&Locations { hf_hub: vec!["/nonexistent".into()], ..Default::default() });
        assert!(found.models.is_empty() && found.skipped.is_empty());
    }

    #[test]
    fn evaluates_discovered_mlx_models_from_omlx_and_hf() {
        let omlx = Tree::new("omlx");
        let valid_cfg = serde_json::json!({
            "model_type": "qwen3",
            "hidden_size": 4096,
            "num_hidden_layers": 32,
            "num_attention_heads": 32,
            "num_key_value_heads": 8,
            "max_position_embeddings": 131072,
            "quantization": { "bits": 4, "group_size": 64 }
        })
        .to_string();
        let low_bit_cfg = serde_json::json!({
            "model_type": "qwen3",
            "hidden_size": 4096,
            "num_hidden_layers": 32,
            "num_attention_heads": 32,
            "num_key_value_heads": 8,
            "max_position_embeddings": 131072,
            "quantization": { "bits": 3, "group_size": 64 }
        })
        .to_string();

        omlx.file("Qwen3-8B-4bit/config.json", valid_cfg.as_bytes());
        omlx.file("Qwen3-8B-4bit/model.safetensors", &[0u8; 32]);
        omlx.file("Qwen3-8B-3bit/config.json", low_bit_cfg.as_bytes());
        omlx.file("Qwen3-8B-3bit/model.safetensors", &[0u8; 32]);

        let found = scan(&Locations { omlx: vec![omlx.0.clone()], ..Default::default() });
        assert_eq!(found.models.len(), 1);
        let m = &found.models[0];
        assert_eq!(m.model.format, ModelFormat::Mlx);
        assert_eq!(m.source, Source::Omlx);
        assert_eq!(m.model.quant.label, "MLX-4bit");
        assert_eq!(m.alias, "qwen3-8b-4bit-mlx");
        assert_eq!(m.entry_path().unwrap(), omlx.0.join("Qwen3-8B-4bit"));
        assert!(reasons(&found).iter().any(|r| r.contains("below 4-bit")), "{:?}", reasons(&found));

        // Dangling HF cache symlinks in a broken snapshot must not satisfy `is_mlx_dir`.
        #[cfg(unix)]
        {
            let broken = omlx.0.join("broken-snapshot");
            std::fs::create_dir_all(&broken).unwrap();
            std::os::unix::fs::symlink("/nonexistent/config.json", broken.join("config.json")).unwrap();
            std::os::unix::fs::symlink("/nonexistent/model.safetensors", broken.join("model.safetensors")).unwrap();
            assert!(!is_mlx_dir(&broken));
        }
    }
}
