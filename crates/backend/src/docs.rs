//! Backend runtime for local document reading (PDF, Word, PowerPoint, Excel, CSV with exact
//! page/slide/sheet citations), integrated presentation decks (`presentations/*.deck.json`),
//! pure-Rust 16:9 vector PDF export, and Markdown → DOCX export.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use anyhow::{Context, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use entropy::{ApprovalPolicy, OutputCallback, ToolProvider, encode_tool_image_result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use superviser_core::project::Project;
use superviser_docs::{
    DeckImage, DeckImageFit, DeckTheme, DocumentKind, PresentationDeck, SlideCanvasElement,
    SlideLayout, SlideRect, SlideSpec, detect_document_kind, export_deck_to_pdf_with_base,
    export_markdown_to_docx, extract_document_image, format_image_metadata, inspect_document,
    inspect_image_bytes, inspect_image_file, is_supported_document_file, is_supported_image_file,
    load_deck, read_document, save_deck, search_document, transcode_image_to_png,
};

use crate::events::{AppEvent, EventBus};
use crate::knowledge::KnowledgeCitation;

pub const TOOL_INSPECT_DOCUMENT: &str = "inspect_document";
pub const TOOL_READ_DOCUMENT: &str = "read_document";
pub const TOOL_READ_DOCUMENT_IMAGE: &str = "read_document_image";
pub const TOOL_SEARCH_DOCUMENT: &str = "search_document";
pub const TOOL_INSPECT_IMAGE: &str = "inspect_image";
pub const TOOL_CREATE_PRESENTATION: &str = "create_presentation";
pub const TOOL_UPDATE_PRESENTATION: &str = "update_presentation";
pub const TOOL_EXPORT_DOCX: &str = "export_docx";

const DEFAULT_READ_MAX_CHARS: usize = 16_000;
const MAX_READ_MAX_CHARS: usize = 48_000;
const EXCERPT_MAX_CHARS: usize = 420;

/// Summary of a readable rich document or spreadsheet inside a project folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectDocumentSummary {
    pub rel_path: String,
    pub filename: String,
    pub path: PathBuf,
    pub kind: DocumentKind,
    pub size_bytes: u64,
    pub modified_unix: u64,
}

/// Summary of an interactive presentation deck (`presentations/*.deck.json`) and its optional
/// paired 16:9 exported PDF (`presentations/*.pdf`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPresentationSummary {
    pub filename: String,
    pub path: PathBuf,
    pub pdf_path: Option<PathBuf>,
    pub title: String,
    pub subtitle: Option<String>,
    pub theme: DeckTheme,
    pub slide_count: usize,
    pub modified_unix: u64,
}

static DOCS_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn reject_if_symlink(path: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("Refusing to access symlinked path: {}", path.display())
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("inspecting {}", path.display())),
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub(crate) fn project_roots(project: &Project) -> Vec<PathBuf> {
    project.folders.iter().map(|f| f.path.clone()).collect()
}

pub(crate) fn check_project_read_path(project: &Project, path: &Path) -> anyhow::Result<()> {
    let roots = project_roots(project);
    if let Some(rule) = superviser_core::project::matching_path_rule_for_roots(
        path,
        &roots,
        &project.hidden_paths,
    ) {
        bail!(
            "Blocked by project {}: `{}` matches hidden path rule `{rule}` (no read/write).",
            project.name,
            path.display()
        );
    }
    Ok(())
}

pub(crate) fn check_project_write_path(project: &Project, path: &Path) -> anyhow::Result<()> {
    check_project_read_path(project, path)?;
    let roots = project_roots(project);
    if let Some(rule) = superviser_core::project::matching_path_rule_for_roots(
        path,
        &roots,
        &project.write_protected_paths,
    ) {
        bail!(
            "Blocked by project {}: `{}` matches write-protected path rule `{rule}` (read-only).",
            project.name,
            path.display()
        );
    }
    Ok(())
}

pub(crate) fn project_candidate_path(project: &Project, raw: &str) -> PathBuf {
    let path = Path::new(raw.trim());
    let vm_path = (project.isolation == superviser_core::sandbox::Isolation::LinuxVm)
        .then(|| {
            superviser_core::sandbox::container::host_path(
                project.main(),
                project.related(),
                path,
            )
        })
        .flatten();
    vm_path.unwrap_or_else(|| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            project.main().join(path)
        }
    })
}

/// Rejects symlinks anywhere from a project folder root down to `candidate` (including
/// symlinked parent segments inside the project), while allowing symlinks above the project
/// root (such as `/var` -> `/private/var` on macOS).
pub(crate) fn reject_symlinks_under_project(
    project: &Project,
    candidate: &Path,
) -> anyhow::Result<()> {
    let mut root_pairs: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new();
    for f in &project.folders {
        if let Ok(canon) = std::fs::canonicalize(&f.path) {
            root_pairs.push((f.path.clone(), normalize_lexical(&f.path), canon));
        }
    }

    let find_best_prefix = |target: &Path| -> Option<(PathBuf, PathBuf)> {
        let mut best: Option<(usize, PathBuf, PathBuf)> = None;
        for (raw_r, norm_r, canon_r) in &root_pairs {
            for prefix in [raw_r, norm_r, canon_r] {
                if let Ok(rel) = target.strip_prefix(prefix) {
                    let score = prefix.as_os_str().len();
                    if best.as_ref().is_none_or(|(b, _, _)| score > *b) {
                        best = Some((score, canon_r.clone(), rel.to_path_buf()));
                    }
                }
            }
        }
        best.map(|(_, canon_r, rel)| (canon_r, rel))
    };

    // Pass 1: inspect raw components before lexical `..` collapse so a symlinked directory
    // followed by `..` (e.g. `sym_dir/../file`) is detected and rejected immediately.
    if let Some((canon_root, rel)) = find_best_prefix(candidate) {
        let mut cur = canon_root.clone();
        for comp in rel.components() {
            match comp {
                std::path::Component::CurDir => {}
                std::path::Component::Normal(seg) => {
                    cur.push(seg);
                    reject_if_symlink(&cur)?;
                }
                std::path::Component::ParentDir => {
                    if cur == canon_root {
                        break;
                    }
                    cur.pop();
                }
                std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                    bail!("Refusing invalid path component in {}", candidate.display());
                }
            }
        }
    }

    // Pass 2: walk the lexically normalized path under the owning project root.
    let norm_cand = normalize_lexical(candidate);
    let Some((canon_root, norm_rel)) = find_best_prefix(&norm_cand) else {
        reject_if_symlink(candidate)?;
        bail!(
            "Path '{}' is outside this project's allowed folders.",
            candidate.display()
        );
    };
    let mut cur = canon_root;
    for comp in norm_rel.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(seg) => {
                cur.push(seg);
                reject_if_symlink(&cur)?;
            }
            _ => bail!("Refusing invalid path component in {}", candidate.display()),
        }
    }
    Ok(())
}

fn ensure_project_subdir(project_root: &Path, subdir: &str, create: bool) -> anyhow::Result<PathBuf> {
    let canon_root = std::fs::canonicalize(project_root)
        .with_context(|| format!("locating project root {}", project_root.display()))?;
    let dir = canon_root.join(subdir);
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!(
                    "Refusing to follow symlinked {} folder outside project.",
                    subdir
                );
            }
            if !meta.is_dir() {
                bail!("Expected directory at {}", dir.display());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if create {
                std::fs::create_dir_all(&dir)
                    .with_context(|| format!("creating {}", dir.display()))?;
            } else {
                return Err(e).with_context(|| format!("locating {} folder {}", subdir, dir.display()));
            }
        }
        Err(e) => return Err(e).with_context(|| format!("inspecting {}", dir.display())),
    }
    let canon_dir = std::fs::canonicalize(&dir)
        .with_context(|| format!("resolving {} folder {}", subdir, dir.display()))?;
    if !canon_dir.starts_with(&canon_root) {
        bail!("Refusing to access {} folder outside project root.", subdir);
    }
    Ok(canon_dir)
}

fn atomic_write_file_with(
    target: &Path,
    write_fn: impl FnOnce(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    reject_if_symlink(target)?;
    let parent = target
        .parent()
        .ok_or_else(|| anyhow::anyhow!("target path has no parent: {}", target.display()))?;
    let seq = DOCS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".superviser-docs-{}-{seq}.tmp", std::process::id()));
    let res = write_fn(&tmp);
    if let Err(err) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("finalizing {}", target.display()));
    }
    Ok(())
}

fn validate_project_deck_path(
    project_root: &Path,
    deck_path: &Path,
) -> anyhow::Result<(PathBuf, PathBuf, String)> {
    let canon_dir = ensure_project_subdir(project_root, "presentations", false)?;
    reject_if_symlink(deck_path)?;
    let canon_deck = std::fs::canonicalize(deck_path)
        .with_context(|| format!("locating presentation deck {}", deck_path.display()))?;
    if canon_deck.parent() != Some(canon_dir.as_path()) || !canon_deck.is_file() {
        bail!("Refusing to access deck outside the project's presentations/ folder.");
    }
    let filename = canon_deck
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let Some(stem) = filename.strip_suffix(".deck.json") else {
        bail!("Refusing to operate on non-deck file as a presentation.");
    };
    if stem.is_empty() {
        bail!("Invalid presentation deck filename.");
    }
    let stem = stem.to_string();
    Ok((canon_dir, canon_deck, stem))
}

fn rel_to_project_main(project: &Project, resolved_path: &Path) -> String {
    if let Ok(canon_main) = std::fs::canonicalize(project.main())
        && let Ok(rel) = resolved_path.strip_prefix(&canon_main)
    {
        return rel.to_string_lossy().to_string();
    }
    resolved_path
        .strip_prefix(project.main())
        .unwrap_or(resolved_path)
        .to_string_lossy()
        .to_string()
}

const MAX_LISTED_DOCUMENTS: usize = 80;
const MAX_SCANNED_DOCUMENTS: usize = 1_000;

/// Merges a project's configured `hidden_paths` and `write_protected_paths` with any repo-level
/// `.entropy/config.toml` rules at `project_root`.
fn merged_path_rules(project_root: &Path, project: Option<&Project>) -> (Vec<String>, Vec<String>) {
    let mut hidden: Vec<String> = project
        .map(|p| p.hidden_paths.clone())
        .unwrap_or_default();
    let mut write_protected: Vec<String> = project
        .map(|p| p.write_protected_paths.clone())
        .unwrap_or_default();
    let loaded = crate::agent::load_project_entropy_config(project_root);
    for rule in loaded.config.permissions.hidden_paths {
        if !hidden.contains(&rule) {
            hidden.push(rule);
        }
    }
    for rule in loaded.config.permissions.write_protected_paths {
        if !write_protected.contains(&rule) {
            write_protected.push(rule);
        }
    }
    (hidden, write_protected)
}

fn check_read_path_with_rules(
    project_root: &Path,
    project: Option<&Project>,
    path: &Path,
    hidden_paths: &[String],
) -> anyhow::Result<()> {
    if hidden_paths.is_empty() {
        return Ok(());
    }
    let roots = project
        .map(project_roots)
        .unwrap_or_else(|| vec![project_root.to_path_buf()]);
    if let Some(rule) =
        superviser_core::project::matching_path_rule_for_roots(path, &roots, hidden_paths)
    {
        bail!(
            "Blocked: `{}` matches hidden path rule `{rule}` (no read/write).",
            path.display()
        );
    }
    Ok(())
}

fn check_write_path_with_rules(
    project_root: &Path,
    project: Option<&Project>,
    path: &Path,
    hidden_paths: &[String],
    write_protected_paths: &[String],
) -> anyhow::Result<()> {
    check_read_path_with_rules(project_root, project, path, hidden_paths)?;
    if write_protected_paths.is_empty() {
        return Ok(());
    }
    let roots = project
        .map(project_roots)
        .unwrap_or_else(|| vec![project_root.to_path_buf()]);
    if let Some(rule) = superviser_core::project::matching_path_rule_for_roots(
        path,
        &roots,
        write_protected_paths,
    ) {
        bail!(
            "Blocked: `{}` matches write-protected path rule `{rule}` (read-only).",
            path.display()
        );
    }
    Ok(())
}

fn validate_deck_slide_images_with_rules(
    project_root: &Path,
    project: Option<&Project>,
    deck: &PresentationDeck,
    hidden_paths: &[String],
) -> anyhow::Result<()> {
    if let Some(proj) = project {
        validate_deck_slide_images(proj, deck)?;
    }
    if hidden_paths.is_empty() {
        return Ok(());
    }
    let canon_root = std::fs::canonicalize(project_root)
        .with_context(|| format!("locating project root {}", project_root.display()))?;
    for (idx, slide) in deck.slides.iter().enumerate() {
        for img_path in slide.image_paths() {
            let joined = canon_root.join(img_path.trim());
            check_read_path_with_rules(&canon_root, project, &joined, hidden_paths).with_context(
                || format!("Slide {} image '{}' blocked by hidden path rule", idx + 1, img_path),
            )?;
        }
    }
    Ok(())
}

/// Lists readable documents (PDF, DOCX, PPTX, XLSX/ODS, CSV) in `project_root` (up to depth 2,
/// skipping build caches, `.git`, `meetings/`, `presentations/`, and any `hidden_paths`), newest first.
pub fn list_project_documents(project_root: &Path) -> Vec<ProjectDocumentSummary> {
    list_project_documents_inner(project_root, None)
}

/// Lists readable documents for `project`, excluding both project and `.entropy/config.toml` `hidden_paths`.
pub fn list_project_documents_for_project(project: &Project) -> Vec<ProjectDocumentSummary> {
    list_project_documents_inner(project.main(), Some(project))
}

fn list_project_documents_inner(
    project_root: &Path,
    project: Option<&Project>,
) -> Vec<ProjectDocumentSummary> {
    let Ok(canon_root) = std::fs::canonicalize(project_root) else {
        return Vec::new();
    };
    let (hidden_paths, _) = merged_path_rules(&canon_root, project);
    let mut out = Vec::new();
    collect_documents(&canon_root, &canon_root, project, &hidden_paths, 0, &mut out);
    out.sort_by(|a, b| {
        b.modified_unix
            .cmp(&a.modified_unix)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    out.truncate(MAX_LISTED_DOCUMENTS);
    out
}

fn collect_documents(
    canon_root: &Path,
    dir: &Path,
    project: Option<&Project>,
    hidden_paths: &[String],
    depth: usize,
    out: &mut Vec<ProjectDocumentSummary>,
) {
    if depth > 2 || out.len() >= MAX_SCANNED_DOCUMENTS {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_SCANNED_DOCUMENTS {
            break;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.')
            || matches!(
                name_str.as_ref(),
                "target" | "node_modules" | "dist" | "build" | ".git" | "meetings" | "presentations"
            )
        {
            continue;
        }
        if check_read_path_with_rules(canon_root, project, &path, hidden_paths).is_err() {
            continue;
        }
        if ft.is_dir() {
            collect_documents(canon_root, &path, project, hidden_paths, depth + 1, out);
        } else if ft.is_file()
            && let Some(kind) = detect_document_kind(&path)
        {
            let Ok(canon_path) = std::fs::canonicalize(&path) else {
                continue;
            };
            if !canon_path.starts_with(canon_root) {
                continue;
            }
            if check_read_path_with_rules(canon_root, project, &canon_path, hidden_paths).is_err() {
                continue;
            }
            let rel_path = canon_path
                .strip_prefix(canon_root)
                .unwrap_or(&canon_path)
                .to_string_lossy()
                .to_string();
            let filename = name_str.to_string();
            let meta = std::fs::metadata(&canon_path).ok();
            let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let modified_unix = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            out.push(ProjectDocumentSummary {
                rel_path,
                filename,
                path: canon_path,
                kind,
                size_bytes,
                modified_unix,
            });
        }
    }
}

/// Lists saved presentation decks (`<project_root>/presentations/*.deck.json`), newest first.
pub fn list_project_presentations(project_root: &Path) -> Vec<ProjectPresentationSummary> {
    list_project_presentations_inner(project_root, None)
}

/// Lists saved presentation decks for `project`, excluding any matching `hidden_paths`.
pub fn list_project_presentations_for_project(project: &Project) -> Vec<ProjectPresentationSummary> {
    list_project_presentations_inner(project.main(), Some(project))
}

fn list_project_presentations_inner(
    project_root: &Path,
    project: Option<&Project>,
) -> Vec<ProjectPresentationSummary> {
    let Ok(canon_dir) = ensure_project_subdir(project_root, "presentations", false) else {
        return Vec::new();
    };
    let (hidden_paths, _) = merged_path_rules(project_root, project);
    let Ok(entries) = std::fs::read_dir(&canon_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let Ok(canon_path) = std::fs::canonicalize(&path) else {
            continue;
        };
        if canon_path.parent() != Some(canon_dir.as_path()) {
            continue;
        }
        if check_read_path_with_rules(project_root, project, &canon_path, &hidden_paths).is_err() {
            continue;
        }
        let filename = canon_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let Some(stem) = filename.strip_suffix(".deck.json") else {
            continue;
        };
        let Ok(deck) = load_deck(&canon_path) else {
            continue;
        };
        let pdf_candidate = canon_dir.join(format!("{stem}.pdf"));
        let pdf_path = std::fs::symlink_metadata(&pdf_candidate)
            .ok()
            .filter(|m| !m.file_type().is_symlink() && m.is_file())
            .map(|_| pdf_candidate);
        let modified_unix = std::fs::metadata(&canon_path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        out.push(ProjectPresentationSummary {
            filename,
            path: canon_path,
            pdf_path,
            title: deck.title,
            subtitle: deck.subtitle,
            theme: deck.theme,
            slide_count: deck.slides.len(),
            modified_unix,
        });
    }
    out.sort_by(|a, b| {
        b.modified_unix
            .cmp(&a.modified_unix)
            .then_with(|| a.filename.cmp(&b.filename))
    });
    out
}

/// Exports (or refreshes) the 16:9 vector PDF for a saved presentation deck inside
/// `<project_root>/presentations/`.
pub fn export_project_presentation_pdf(
    project_root: &Path,
    deck_path: &Path,
) -> anyhow::Result<PathBuf> {
    export_project_presentation_pdf_inner(project_root, None, deck_path)
}

/// Exports the 16:9 vector PDF for `project`, enforcing `hidden_paths`, `write_protected_paths`,
/// and slide-image containment.
pub fn export_project_presentation_pdf_for_project(
    project: &Project,
    deck_path: &Path,
) -> anyhow::Result<PathBuf> {
    export_project_presentation_pdf_inner(project.main(), Some(project), deck_path)
}

fn export_project_presentation_pdf_inner(
    project_root: &Path,
    project: Option<&Project>,
    deck_path: &Path,
) -> anyhow::Result<PathBuf> {
    let (canon_dir, canon_deck, stem) = validate_project_deck_path(project_root, deck_path)?;
    let (hidden_paths, write_protected_paths) = merged_path_rules(project_root, project);
    check_read_path_with_rules(project_root, project, &canon_deck, &hidden_paths)?;
    let deck = load_deck(&canon_deck)?;
    validate_deck_slide_images_with_rules(project_root, project, &deck, &hidden_paths)?;
    let pdf_path = canon_dir.join(format!("{stem}.pdf"));
    check_write_path_with_rules(
        project_root,
        project,
        &pdf_path,
        &hidden_paths,
        &write_protected_paths,
    )?;
    atomic_write_file_with(&pdf_path, |tmp| {
        export_deck_to_pdf_with_base(tmp, &deck, Some(project_root))
    })?;
    Ok(pdf_path)
}

/// Exports the 16:9 vector PDF directly from an in-memory [`PresentationDeck`] snapshot for a
/// validated deck path inside `<project_root>/presentations/` (avoiding races with async deck saves).
pub fn export_project_presentation_pdf_from_deck(
    project_root: &Path,
    deck_path: &Path,
    deck: &PresentationDeck,
) -> anyhow::Result<PathBuf> {
    export_project_presentation_pdf_from_deck_inner(project_root, None, deck_path, deck)
}

/// Exports the 16:9 vector PDF from an in-memory [`PresentationDeck`] for `project`, enforcing
/// `hidden_paths`, `write_protected_paths`, and slide-image containment.
pub fn export_project_presentation_pdf_from_deck_for_project(
    project: &Project,
    deck_path: &Path,
    deck: &PresentationDeck,
) -> anyhow::Result<PathBuf> {
    export_project_presentation_pdf_from_deck_inner(project.main(), Some(project), deck_path, deck)
}

fn export_project_presentation_pdf_from_deck_inner(
    project_root: &Path,
    project: Option<&Project>,
    deck_path: &Path,
    deck: &PresentationDeck,
) -> anyhow::Result<PathBuf> {
    let (canon_dir, canon_deck, stem) = validate_project_deck_path(project_root, deck_path)?;
    let (hidden_paths, write_protected_paths) = merged_path_rules(project_root, project);
    check_read_path_with_rules(project_root, project, &canon_deck, &hidden_paths)?;
    validate_deck_slide_images_with_rules(project_root, project, deck, &hidden_paths)?;
    let pdf_path = canon_dir.join(format!("{stem}.pdf"));
    check_write_path_with_rules(
        project_root,
        project,
        &pdf_path,
        &hidden_paths,
        &write_protected_paths,
    )?;
    atomic_write_file_with(&pdf_path, |tmp| {
        export_deck_to_pdf_with_base(tmp, deck, Some(project_root))
    })?;
    Ok(pdf_path)
}

/// Safely deletes a saved presentation deck inside `<project_root>/presentations/` and its
/// sibling `.pdf` export (if present).
pub fn delete_project_presentation(project_root: &Path, deck_path: &Path) -> anyhow::Result<bool> {
    delete_project_presentation_inner(project_root, None, deck_path)
}

/// Safely deletes a saved presentation deck for `project`, enforcing `hidden_paths` and
/// `write_protected_paths`.
pub fn delete_project_presentation_for_project(
    project: &Project,
    deck_path: &Path,
) -> anyhow::Result<bool> {
    delete_project_presentation_inner(project.main(), Some(project), deck_path)
}

fn delete_project_presentation_inner(
    project_root: &Path,
    project: Option<&Project>,
    deck_path: &Path,
) -> anyhow::Result<bool> {
    let (canon_dir, canon_deck, stem) = validate_project_deck_path(project_root, deck_path)?;
    let (hidden_paths, write_protected_paths) = merged_path_rules(project_root, project);
    check_write_path_with_rules(
        project_root,
        project,
        &canon_deck,
        &hidden_paths,
        &write_protected_paths,
    )?;
    let pdf_candidate = canon_dir.join(format!("{stem}.pdf"));
    check_write_path_with_rules(
        project_root,
        project,
        &pdf_candidate,
        &hidden_paths,
        &write_protected_paths,
    )?;

    std::fs::remove_file(&canon_deck)
        .with_context(|| format!("deleting presentation {}", canon_deck.display()))?;
    let mut deleted_pdf = false;
    match std::fs::symlink_metadata(&pdf_candidate) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
            match std::fs::remove_file(&pdf_candidate) {
                Ok(()) => deleted_pdf = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("deleting presentation PDF {}", pdf_candidate.display()));
                }
            }
        }
        _ => {}
    }
    Ok(deleted_pdf)
}

/// Host-side Entropy [`ToolProvider`] exposing strictly project-sandboxed document reading tools
/// (`inspect_document`, `read_document`, `search_document`), interactive presentation creation
/// (`create_presentation`), and Word export (`export_docx`).
///
/// Deterministically records every page/slide/sheet read via `read_document` as a
/// [`KnowledgeCitation`] with `local_file: Some(...)` so chat replies render clickable
/// page-numbered source cards.
pub struct DocsToolProvider {
    project: Project,
    bus: EventBus,
    read_only: bool,
    recorded: Arc<Mutex<Vec<KnowledgeCitation>>>,
    ref_counter: Arc<AtomicU32>,
}

impl DocsToolProvider {
    pub fn new(
        project: Project,
        bus: EventBus,
        read_only: bool,
        ref_counter: Arc<AtomicU32>,
    ) -> Self {
        Self {
            project,
            bus,
            read_only,
            recorded: Arc::new(Mutex::new(Vec::new())),
            ref_counter,
        }
    }

    pub fn take_recorded_citations(&self) -> Vec<KnowledgeCitation> {
        std::mem::take(&mut *self.recorded.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn prompt_guidance(&self) -> String {
        let write_guidance = if self.read_only {
            ""
        } else {
            "\n- You may also pass `save_as` to `read_document_image` to extract an embedded document figure into `presentations/assets/<slug>.<ext>` for reuse in a slide deck.\n\
             - Use `create_presentation` when asked to make a brand-new slide deck or presentation. Pick a fitting visual style (`dark`, `light`, `slate`, `forest`, `editorial`, `swiss`, `terminal`, or `warm`) and mix crisp `title`, `bullets`, `two_column`, `visual` (native KPIs, charts, and tables), `image` (or attach `image: { path, alt, caption, fit }` to `title`, `bullets`, `two_column`, or `visual` slides using relative project image paths), and `quote` layouts—keep slides scannable (3–5 short bullets, never walls of text) and populate each slide's `citations` field when grounded in project documents. It automatically saves an interactive in-app GPUI presentation AND exports a 16:9 vector PDF with style-matched typography and embedded images.\n\
             - Use `update_presentation` for incremental edits to an existing `presentations/*.deck.json` deck—such as inserting an image (`action: \"add_image\"`), adding a new slide (`\"add_slide\"`), updating a single slide's title/bullets/notes/image (`\"update_slide\"`), removing/reordering slides (`\"remove_slide\"`, `\"move_slide\"`), or switching theme (`\"set_theme\"`)—without rewriting the entire deck. Open Presentation Mode reloads automatically in place.\n\
             - Use `export_docx` when the user specifically wants a Word `.docx` document generated from Markdown."
        };
        format!(
            "\n\n## Documents, Images, Metadata & Presentations\n\
             - Use `{TOOL_INSPECT_DOCUMENT}`, `{TOOL_SEARCH_DOCUMENT}`, and `{TOOL_READ_DOCUMENT}` to read PDF (`.pdf`), Word (`.docx`), PowerPoint (`.pptx`), Excel/ODS (`.xlsx`, `.xls`, `.ods`), and CSV files inside this workspace.\n\
             - Always call `{TOOL_INSPECT_DOCUMENT}` or `{TOOL_SEARCH_DOCUMENT}` before reading large multi-page PDFs or multi-sheet spreadsheets so you only read the relevant pages/sheets.\n\
             - When `{TOOL_INSPECT_DOCUMENT}` or `{TOOL_READ_DOCUMENT}` reports embedded images on a page, slide, or sheet (including scanned PDF pages), call `{TOOL_READ_DOCUMENT_IMAGE}` to inspect the image visually along with its technical/EXIF/IPTC metadata.\n\
             - Use `{TOOL_INSPECT_IMAGE}` on any local image file (PNG, JPEG, WebP, GIF, BMP, TIFF, AVIF, JPEG XL) to read technical metadata (resolution, DPI, color space, ICC profile, bit depth, alpha, chroma subsampling, encoding) plus embedded EXIF, IPTC, and XMP metadata.\n\
             - Every page, slide, or sheet returned by `{TOOL_READ_DOCUMENT}` carries a citation tag `[N]` and exact page/slide/sheet number (for example `[1]` for `report.pdf, p. 12`). When summarizing or answering questions from documents, ALWAYS include inline citations with both the tag and page/slide number (e.g. `...as shown in the Q4 revenue breakdown (report.pdf, p. 12) [1]`) so the user can double-check every claim.{write_guidance}"
        )
    }

    fn record_unit_citation(
        &self,
        resolved_path: &Path,
        filename: &str,
        kind: DocumentKind,
        unit: &superviser_docs::DocumentUnit,
    ) -> KnowledgeCitation {
        let rel_path = rel_to_project_main(&self.project, resolved_path);
        let section_key = unit
            .title
            .as_deref()
            .filter(|t| !t.eq_ignore_ascii_case(&unit.label))
            .map(|t| format!("{} · {t}", unit.label))
            .unwrap_or_else(|| unit.label.clone());

        let mut recorded = self.recorded.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = recorded
            .iter()
            .find(|c| c.book == "document" && c.path == rel_path && c.section.as_deref() == Some(&section_key))
        {
            return existing.clone();
        }
        let ref_id = self.ref_counter.fetch_add(1, Ordering::Relaxed);
        let excerpt: String = unit
            .text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(EXCERPT_MAX_CHARS)
            .collect();

        let citation = KnowledgeCitation {
            ref_id,
            book: "document".to_string(),
            library_title: format!("{} · {}", kind.label(), unit.label),
            release_date: None,
            path: rel_path,
            article_title: format!("{filename} ({})", unit.short_cite),
            section: Some(section_key),
            excerpt,
            local_file: Some(resolved_path.to_path_buf()),
        };
        recorded.push(citation.clone());
        citation
    }
}

impl ToolProvider for DocsToolProvider {
    fn definitions(&self) -> Vec<Value> {
        let mut defs = vec![
            json!({
                "type": "function",
                "function": {
                    "name": TOOL_INSPECT_DOCUMENT,
                    "description": "Inspect a local document (PDF, DOCX, PPTX, XLSX/ODS, CSV) inside this project and return its metadata, total page/slide/sheet count, and per-page outline without dumping the full text.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "Relative or absolute path to a document inside this project's allowed folders."
                            }
                        },
                        "required": ["path"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": TOOL_SEARCH_DOCUMENT,
                    "description": "Search every page, slide, or sheet of a local document (PDF, DOCX, PPTX, XLSX/ODS, CSV) for a keyword or phrase and return matching snippets with exact 1-based page/slide/sheet numbers.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "Relative or absolute path to the document inside this project."
                            },
                            "query": {
                                "type": "string",
                                "description": "Case-insensitive keyword or phrase to locate."
                            },
                            "max_hits": {
                                "type": "integer",
                                "description": "Maximum number of matching pages/slides/sheets to return (default 10)."
                            }
                        },
                        "required": ["path", "query"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": TOOL_READ_DOCUMENT,
                    "description": "Read specific pages, slides, or worksheets from a local document (PDF, DOCX, PPTX, XLSX/ODS, CSV). Returns text explicitly tagged with exact 1-based page/slide/sheet numbers, [N] citation tags, and any embedded image inventory.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "Relative or absolute path to the document inside this project."
                            },
                            "pages": {
                                "type": "string",
                                "description": "Optional selector: page/slide range like '1-5' or '2,4,9', a worksheet name like 'Revenue', or 'all'. Omit to read from the beginning up to max_chars."
                            },
                            "max_chars": {
                                "type": "integer",
                                "description": "Optional character cap (default 16000, max 48000)."
                            }
                        },
                        "required": ["path"]
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": TOOL_INSPECT_IMAGE,
                    "description": "Inspect a local image file (PNG, JPEG, WebP, GIF, BMP, TIFF, AVIF, JPEG XL) inside this project and return its technical metadata (resolution, aspect ratio, DPI, color space, ICC profile, bit depth, alpha, chroma subsampling, encoding) plus embedded EXIF, IPTC, XMP, and text metadata.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "Relative or absolute path to an image file inside this project's allowed folders."
                            }
                        },
                        "required": ["path"]
                    }
                }
            }),
        ];

        {
            let mut props = serde_json::Map::new();
            props.insert(
                "path".to_string(),
                json!({
                    "type": "string",
                    "description": "Relative or absolute path to a PDF, DOCX, PPTX, or XLSX document inside this project."
                }),
            );
            props.insert(
                "page".to_string(),
                json!({
                    "type": "integer",
                    "minimum": 1,
                    "description": "1-based page, slide, or worksheet unit number containing the image."
                }),
            );
            props.insert(
                "image_index".to_string(),
                json!({
                    "type": "integer",
                    "minimum": 1,
                    "description": "1-based image index on that page/slide/sheet (default 1)."
                }),
            );
            props.insert(
                "include_metadata".to_string(),
                json!({
                    "type": "boolean",
                    "description": "When true (default), also include technical, EXIF, IPTC, and XMP metadata for the extracted image."
                }),
            );
            if !self.read_only {
                props.insert(
                    "save_as".to_string(),
                    json!({
                        "type": "string",
                        "description": "Optional filename slug to save the extracted image to presentations/assets/<slug>.<ext> so it can be embedded in a presentation."
                    }),
                );
            }
            defs.push(json!({
                "type": "function",
                "function": {
                    "name": TOOL_READ_DOCUMENT_IMAGE,
                    "description": "Extract and visually inspect an embedded image from a specific page, slide, or worksheet of a PDF, DOCX, PPTX, or XLSX document. Returns the image directly to vision-capable models along with its technical/EXIF/IPTC metadata.",
                    "parameters": {
                        "type": "object",
                        "properties": props,
                        "required": ["path", "page"]
                    }
                }
            }));
        }

        if !self.read_only {
            let kpi_schema = json!({
                "type": "object",
                "properties": {
                    "label": { "type": "string" },
                    "value": { "type": "string" },
                    "detail": { "type": "string" },
                    "tone": { "type": "string", "enum": ["good", "warn", "bad", "accent"] }
                },
                "required": ["label", "value"]
            });
            let chart_schema = json!({
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["bar", "hbar", "line", "area", "pie", "donut"] },
                    "title": { "type": "string" },
                    "subtitle": { "type": "string" },
                    "unit": { "type": "string" },
                    "items": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": { "type": "string" },
                                "value": { "type": "number" },
                                "display": { "type": "string" }
                            },
                            "required": ["label", "value"]
                        }
                    }
                }
            });
            let slide_schema = json!({
                "type": "object",
                "properties": {
                    "layout": {
                        "type": "string",
                        "enum": ["title", "section", "bullets", "two_column", "visual", "quote", "image"]
                    },
                    "kicker": { "type": "string" },
                    "title": { "type": "string" },
                    "subtitle": { "type": "string" },
                    "bullets": { "type": "array", "items": { "type": "string" } },
                    "left_title": { "type": "string" },
                    "left_bullets": { "type": "array", "items": { "type": "string" } },
                    "right_title": { "type": "string" },
                    "right_bullets": { "type": "array", "items": { "type": "string" } },
                    "quote": { "type": "string" },
                    "quote_author": { "type": "string" },
                    "kpis": { "type": "array", "items": kpi_schema },
                    "charts": { "type": "array", "items": chart_schema },
                    "table": {
                        "type": "object",
                        "properties": {
                            "title": { "type": "string" },
                            "columns": { "type": "array", "items": { "type": "string" } },
                            "rows": { "type": "array", "items": { "type": "array" } }
                        }
                    },
                    "image": {
                        "type": "object",
                        "description": "Optional image embedded on the slide (displayed in image, two_column, visual, bullets, or title layouts).",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "Relative path to an image inside the project workspace (e.g. 'assets/diagram.png' or 'presentations/assets/fig1.png')."
                            },
                            "alt": { "type": "string" },
                            "caption": { "type": "string" },
                            "fit": { "type": "string", "enum": ["contain", "cover"] }
                        },
                        "required": ["path"]
                    },
                    "callout": { "type": "string" },
                    "speaker_notes": { "type": "string" },
                    "citations": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional document page/slide citations (e.g. 'Report.pdf, p. 4')."
                    }
                },
                "required": ["title"]
            });
            defs.push(json!({
                "type": "function",
                "function": {
                    "name": TOOL_CREATE_PRESENTATION,
                    "description": "Create or update an interactive native GPUI slide deck saved in presentations/<slug>.deck.json (with optional automatic 16:9 vector PDF export). Supports title, section, bullets, two_column, visual (KPI cards, charts, tables), image (embedded project images with optional captions), and quote slides, plus per-slide speaker_notes and source citations.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "title": { "type": "string", "description": "Deck title." },
                            "subtitle": { "type": "string", "description": "Optional deck subtitle." },
                            "author": { "type": "string", "description": "Optional author or team name." },
                            "date": { "type": "string", "description": "Optional presentation date." },
                            "theme": {
                                "type": "string",
                                "enum": ["dark", "light", "slate", "forest", "editorial", "swiss", "terminal", "warm"],
                                "description": "Visual & typographic style (default: 'dark'). Choices: 'dark' (Studio Dark sans), 'light' (Studio Light sans), 'slate' (Executive Slate navy + left rail), 'forest' (Botanical serif+sans), 'editorial' (Editorial Serif warm ivory), 'swiss' (Swiss Grid high-contrast grotesque), 'terminal' (Blueprint Mono technical dark), 'warm' (Sandstone executive serif+sans)."
                            },
                            "filename": {
                                "type": "string",
                                "description": "Optional filename slug (without extension). Defaults to a slug of title."
                            },
                            "export_pdf": {
                                "type": "boolean",
                                "description": "When true (default), also exports a 16:9 vector PDF alongside the .deck.json file."
                            },
                            "slides": {
                                "type": "array",
                                "description": "Ordered list of slides.",
                                "items": slide_schema.clone()
                            }
                        },
                        "required": ["title", "slides"]
                    }
                }
            }));

            defs.push(json!({
                "type": "function",
                "function": {
                    "name": TOOL_UPDATE_PRESENTATION,
                    "description": "Surgically update an existing presentation deck (presentations/<slug>.deck.json) without rewriting the whole deck: insert an image onto a slide or as a new slide, add/update/remove/move a slide, change theme, or update metadata. Automatically re-exports the paired 16:9 PDF and live-reloads any open Presentation Mode window.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "Deck path or filename slug (e.g. 'presentations/q4-review.deck.json' or 'q4-review'). Optional when the project has only one presentation."
                            },
                            "action": {
                                "type": "string",
                                "enum": ["add_image", "add_slide", "update_slide", "remove_slide", "move_slide", "set_theme", "set_meta"],
                                "description": "Edit operation to apply."
                            },
                            "slide_number": {
                                "type": "integer",
                                "description": "1-based target slide number (for update_slide, remove_slide, or add_image onto an existing slide)."
                            },
                            "at_index": {
                                "type": "integer",
                                "description": "Optional 1-based insertion index (for add_slide or add_image with new_slide: true; defaults to appending at the end)."
                            },
                            "from_slide": {
                                "type": "integer",
                                "description": "1-based source slide number (for move_slide)."
                            },
                            "to_slide": {
                                "type": "integer",
                                "description": "1-based destination slide number (for move_slide)."
                            },
                            "new_slide": {
                                "type": "boolean",
                                "description": "For add_image: when true (or when slide_number is omitted), appends/inserts a dedicated image slide."
                            },
                            "replace_image": {
                                "type": "boolean",
                                "description": "For add_image on an existing slide: when true, replaces the slide's primary image instead of adding an overlay image."
                            },
                            "image_path": {
                                "type": "string",
                                "description": "For add_image: project-relative image path (e.g. 'assets/chart.png')."
                            },
                            "caption": {
                                "type": "string",
                                "description": "Optional image caption (for add_image)."
                            },
                            "alt": {
                                "type": "string",
                                "description": "Optional image alt text (for add_image)."
                            },
                            "fit": {
                                "type": "string",
                                "enum": ["contain", "cover"],
                                "description": "Optional image fit mode (for add_image, default 'contain')."
                            },
                            "slide": slide_schema,
                            "title": { "type": "string", "description": "Deck title (set_meta) or slide title (add_image with new_slide)." },
                            "subtitle": { "type": "string", "description": "Deck subtitle (set_meta)." },
                            "author": { "type": "string", "description": "Deck author (set_meta)." },
                            "date": { "type": "string", "description": "Deck date (set_meta)." },
                            "theme": {
                                "type": "string",
                                "enum": ["dark", "light", "slate", "forest", "editorial", "swiss", "terminal", "warm"],
                                "description": "Target theme (for set_theme)."
                            },
                            "export_pdf": {
                                "type": "boolean",
                                "description": "When true (default), re-exports the paired 16:9 vector PDF."
                            }
                        },
                        "required": ["action"]
                    }
                }
            }));

            defs.push(json!({
                "type": "function",
                "function": {
                    "name": TOOL_EXPORT_DOCX,
                    "description": "Export Markdown content into a formatted Word (.docx) file saved under documents/<slug>.docx inside the project workspace.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "filename": {
                                "type": "string",
                                "description": "Output filename (e.g. 'q4-summary.docx' or 'q4-summary'). Saved inside documents/."
                            },
                            "title": {
                                "type": "string",
                                "description": "Optional document title."
                            },
                            "markdown": {
                                "type": "string",
                                "description": "Markdown document body (headings, bold/code runs, bullet/numbered lists, tables)."
                            }
                        },
                        "required": ["filename", "markdown"]
                    }
                }
            }));
        }

        defs
    }

    fn handles(&self, name: &str) -> bool {
        match name {
            TOOL_INSPECT_DOCUMENT
            | TOOL_READ_DOCUMENT
            | TOOL_READ_DOCUMENT_IMAGE
            | TOOL_SEARCH_DOCUMENT
            | TOOL_INSPECT_IMAGE => true,
            TOOL_CREATE_PRESENTATION | TOOL_UPDATE_PRESENTATION | TOOL_EXPORT_DOCX => {
                !self.read_only
            }
            _ => false,
        }
    }

    fn needs_approval(&self, name: &str, policy: ApprovalPolicy) -> bool {
        matches!(
            name,
            TOOL_CREATE_PRESENTATION | TOOL_UPDATE_PRESENTATION | TOOL_EXPORT_DOCX
        ) && policy == ApprovalPolicy::Everything
    }

    fn replay_policy(&self, name: &str) -> entropy::ReplayPolicy {
        match name {
            TOOL_INSPECT_DOCUMENT
            | TOOL_READ_DOCUMENT
            | TOOL_READ_DOCUMENT_IMAGE
            | TOOL_SEARCH_DOCUMENT
            | TOOL_INSPECT_IMAGE => entropy::ReplayPolicy::Safe,
            _ => entropy::ReplayPolicy::Unsafe,
        }
    }

    fn needs_approval_for_args(
        &self,
        name: &str,
        arguments: &str,
        policy: ApprovalPolicy,
    ) -> bool {
        if name == TOOL_READ_DOCUMENT_IMAGE && policy == ApprovalPolicy::Everything {
            let wants_save = serde_json::from_str::<Value>(arguments)
                .ok()
                .and_then(|v| v.get("save_as").and_then(|s| s.as_str()).map(str::to_string))
                .is_some_and(|s| !s.trim().is_empty());
            return wants_save && !self.read_only;
        }
        self.needs_approval(name, policy)
    }

    fn run(
        &self,
        name: &str,
        arguments: &str,
        _cancel: tokio::sync::watch::Receiver<bool>,
        _on_output: Option<OutputCallback>,
    ) -> Pin<Box<dyn Future<Output = String> + Send>> {
        let name = name.to_string();
        let parsed_args: anyhow::Result<Value> = if arguments.trim().is_empty() {
            Ok(json!({}))
        } else {
            serde_json::from_str(arguments).context("parsing tool arguments JSON")
        };
        let project = self.project.clone();
        let bus = self.bus.clone();
        let recorded = self.recorded.clone();
        let ref_counter = self.ref_counter.clone();
        let read_only = self.read_only;

        Box::pin(async move {
            let args = match parsed_args {
                Ok(v) => v,
                Err(err) => return format!("error: {err:#}"),
            };
            let helper = DocsToolProvider {
                project,
                bus,
                read_only,
                recorded,
                ref_counter,
            };
            let res = tokio::task::spawn_blocking(move || match name.as_str() {
                TOOL_INSPECT_DOCUMENT => exec_inspect(&helper, &args),
                TOOL_SEARCH_DOCUMENT => exec_search(&helper, &args),
                TOOL_READ_DOCUMENT => exec_read(&helper, &args),
                TOOL_READ_DOCUMENT_IMAGE => exec_read_document_image(&helper, &args),
                TOOL_INSPECT_IMAGE => exec_inspect_image(&helper, &args),
                TOOL_CREATE_PRESENTATION if !helper.read_only => {
                    exec_create_presentation(&helper, &args)
                }
                TOOL_UPDATE_PRESENTATION if !helper.read_only => {
                    exec_update_presentation(&helper, &args)
                }
                TOOL_EXPORT_DOCX if !helper.read_only => exec_export_docx(&helper, &args),
                other => Err(anyhow::anyhow!("unknown document tool: {other}")),
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("document worker panicked: {e}")));

            match res {
                Ok(out) => out,
                Err(err) => format!("error: {err:#}"),
            }
        })
    }
}

fn resolve_project_doc(project: &Project, args: &Value) -> anyhow::Result<PathBuf> {
    let raw = args
        .get("path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Missing required `path` argument."))?;
    let candidate = project_candidate_path(project, raw);
    reject_symlinks_under_project(project, &candidate)?;
    check_project_read_path(project, &candidate)?;
    let resolved = project.find(raw).ok_or_else(|| {
        anyhow::anyhow!("Document '{raw}' was not found inside this project's allowed folders.")
    })?;
    check_project_read_path(project, &resolved)?;
    if !resolved.is_file() {
        bail!("'{}' is not a file.", resolved.display());
    }
    if !is_supported_document_file(&resolved) {
        bail!(
            "'{}' is not a supported document format (supported: pdf, docx, pptx, xlsx, xls, xlsb, ods, csv, tsv).",
            resolved.display()
        );
    }
    Ok(resolved)
}

fn resolve_project_image(project: &Project, args: &Value) -> anyhow::Result<PathBuf> {
    let raw = args
        .get("path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Missing required `path` argument."))?;
    let candidate = project_candidate_path(project, raw);
    reject_symlinks_under_project(project, &candidate)?;
    check_project_read_path(project, &candidate)?;
    let resolved = project.find(raw).ok_or_else(|| {
        anyhow::anyhow!("Image '{raw}' was not found inside this project's allowed folders.")
    })?;
    check_project_read_path(project, &resolved)?;
    if !resolved.is_file() {
        bail!("'{}' is not a file.", resolved.display());
    }
    if !is_supported_image_file(&resolved) {
        bail!(
            "'{}' is not a supported image format (supported: png, jpg, jpeg, webp, gif, bmp, tif, tiff, avif, jxl).",
            resolved.display()
        );
    }
    Ok(resolved)
}

fn validate_deck_slide_images(project: &Project, deck: &PresentationDeck) -> anyhow::Result<()> {
    let project_root = project.main();
    let canon_root = std::fs::canonicalize(project_root)
        .with_context(|| format!("locating project root {}", project_root.display()))?;
    for (idx, slide) in deck.slides.iter().enumerate() {
        for img_path in slide.image_paths() {
            let rel = Path::new(img_path.trim());
            let joined = canon_root.join(rel);
            reject_symlinks_under_project(project, &joined).with_context(|| {
                format!("Slide {} image '{}' failed symlink validation", idx + 1, img_path)
            })?;
            check_project_read_path(project, &joined)?;
            let meta = std::fs::symlink_metadata(&joined).with_context(|| {
                format!(
                    "Slide {} image '{}' was not found inside the project workspace.",
                    idx + 1,
                    img_path
                )
            })?;
            if meta.file_type().is_symlink() {
                bail!(
                    "Slide {} image '{}' refuses symlinked path.",
                    idx + 1,
                    img_path
                );
            }
            if !meta.is_file() {
                bail!(
                    "Slide {} image '{}' is not a regular file.",
                    idx + 1,
                    img_path
                );
            }
            let canon = std::fs::canonicalize(&joined)
                .with_context(|| format!("resolving slide {} image '{}'", idx + 1, img_path))?;
            if !canon.starts_with(&canon_root) {
                bail!(
                    "Slide {} image '{}' escapes the project workspace.",
                    idx + 1,
                    img_path
                );
            }
            check_project_read_path(project, &canon)?;
            if !is_supported_image_file(&canon) {
                bail!(
                    "Slide {} image '{}' is not a supported image format (png, jpg, jpeg, webp, gif, bmp, tif, tiff, avif, jxl).",
                    idx + 1,
                    img_path
                );
            }
        }
    }
    Ok(())
}

fn exec_inspect(provider: &DocsToolProvider, args: &Value) -> anyhow::Result<String> {
    let path = resolve_project_doc(&provider.project, args)?;
    let summary = inspect_document(&path)?;
    let rel = rel_to_project_main(&provider.project, &path);

    let mut out = format!(
        "Document: `{rel}`\n\
         Format: {}\n\
         Count: {} {}\n\
         Total characters: {}\n",
        summary.kind.label(),
        summary.unit_count,
        summary.unit_kind.plural(),
        summary.total_chars,
    );
    if summary.total_images > 0 {
        out.push_str(&format!("Embedded images: {}\n", summary.total_images));
    }
    if let Some(t) = &summary.title {
        out.push_str(&format!("Title: {t}\n"));
    }
    out.push_str("\nOutline:\n");
    for item in summary.outline.iter().take(60) {
        let img_suffix = if item.image_count > 0 {
            format!(
                ", {} image{}",
                item.image_count,
                if item.image_count == 1 { "" } else { "s" }
            )
        } else {
            String::new()
        };
        out.push_str(&format!(
            "- **{}** ({}, {} chars{img_suffix}): {} — {}\n",
            item.label, item.short_cite, item.char_count, item.title, item.preview
        ));
    }
    if summary.outline.len() > 60 {
        out.push_str(&format!(
            "- _… {} more {} omitted; use `search_document` or `read_document` with a page range._\n",
            summary.outline.len() - 60,
            summary.unit_kind.plural()
        ));
    }
    Ok(out)
}

fn exec_search(provider: &DocsToolProvider, args: &Value) -> anyhow::Result<String> {
    let path = resolve_project_doc(&provider.project, args)?;
    let query = args
        .get("query")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("search_document requires a non-empty `query`."))?;
    let max_hits = args
        .get("max_hits")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(10);

    let (summary, hits) = search_document(&path, query, max_hits)?;
    if hits.is_empty() {
        return Ok(format!(
            "No matches for '{query}' across {} {} of `{}`.",
            summary.unit_count,
            summary.unit_kind.plural(),
            summary.filename
        ));
    }

    let mut out = format!(
        "Found matches for '{query}' in `{}` ({} {} total):\n\n",
        summary.filename,
        summary.unit_count,
        summary.unit_kind.plural()
    );
    for hit in &hits {
        let title_suffix = hit
            .title
            .as_deref()
            .map(|t| format!(" — {t}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "- **{} ({}){}** ({} match{}): {}\n",
            hit.label,
            hit.short_cite,
            title_suffix,
            hit.match_count,
            if hit.match_count == 1 { "" } else { "es" },
            hit.snippet
        ));
    }
    out.push_str("\nCall `read_document` with the relevant page/slide numbers to quote and cite verbatim.");
    Ok(out)
}

fn exec_read(provider: &DocsToolProvider, args: &Value) -> anyhow::Result<String> {
    let path = resolve_project_doc(&provider.project, args)?;
    let selector = args.get("pages").and_then(|v| v.as_str());
    let max_chars = args
        .get("max_chars")
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).clamp(1_000, MAX_READ_MAX_CHARS))
        .unwrap_or(DEFAULT_READ_MAX_CHARS);

    let res = read_document(&path, selector, max_chars)?;
    let rel = rel_to_project_main(&provider.project, &path);

    let mut out = format!(
        "Document: `{rel}` ({}, {} {})\n\n",
        res.summary.kind.label(),
        res.summary.unit_count,
        res.summary.unit_kind.plural()
    );

    for unit in &res.units {
        let cite = provider.record_unit_citation(
            &path,
            &res.summary.filename,
            res.summary.kind,
            unit,
        );
        out.push_str(&format!(
            "=== [{}] {} ({}, {}) ===\n",
            cite.ref_id, unit.label, res.summary.filename, unit.short_cite
        ));
        out.push_str(&unit.text);
        out.push('\n');
        if let Some(notes) = &unit.notes
            && !notes.trim().is_empty()
        {
            out.push_str("\n[Speaker Notes / Footnotes]\n");
            out.push_str(notes.trim());
            out.push('\n');
        }
        if !unit.images.is_empty() {
            out.push_str("\n[Embedded Images]\n");
            for img in &unit.images {
                let dims = match (img.width, img.height) {
                    (Some(w), Some(h)) => format!(", {w}x{h}"),
                    _ => String::new(),
                };
                let alt = img
                    .alt
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|a| format!(" — alt: \"{a}\""))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "- image_index={}: `{}` ({}{dims}){alt}\n",
                    img.index, img.name, img.mime_type
                ));
            }
            out.push_str(&format!(
                "Call `{TOOL_READ_DOCUMENT_IMAGE}` with `path: \"{rel}\"`, `page: {}`, and `image_index` to inspect an image visually.\n",
                unit.index
            ));
        }
        out.push('\n');
    }

    if res.truncated {
        out.push_str(
            "[Output truncated to fit context budget; pass `pages` with a specific range to read further pages/slides.]\n",
        );
    }
    Ok(out)
}

fn exec_inspect_image(provider: &DocsToolProvider, args: &Value) -> anyhow::Result<String> {
    let path = resolve_project_image(&provider.project, args)?;
    let meta = inspect_image_file(&path)?;
    let rel = rel_to_project_main(&provider.project, &path);
    Ok(format_image_metadata(&rel, &meta))
}

fn exec_read_document_image(provider: &DocsToolProvider, args: &Value) -> anyhow::Result<String> {
    let path = resolve_project_doc(&provider.project, args)?;
    let page = args
        .get("page")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .filter(|&n| n >= 1)
        .ok_or_else(|| anyhow::anyhow!("read_document_image requires a 1-based integer `page`."))?;
    let image_index = args
        .get("image_index")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .filter(|&n| n >= 1)
        .unwrap_or(1);
    let include_metadata = args
        .get("include_metadata")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let save_as = args
        .get("save_as")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let extracted = extract_document_image(&path, page, image_index)?;
    let rel = rel_to_project_main(&provider.project, &path);

    let mut saved_rel = None;
    if let Some(raw_slug) = save_as {
        if provider.read_only {
            bail!("Cannot save extracted image in read-only mode.");
        }
        let stem = strip_image_extension(raw_slug);
        let slug = slugify_name(stem);
        let ext = match extracted.info.mime_type.as_str() {
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            "image/bmp" => "bmp",
            "image/tiff" => "tiff",
            "image/avif" => "avif",
            "image/jxl" => "jxl",
            _ => "png",
        };
        let planned_dest = provider
            .project
            .main()
            .join("presentations")
            .join("assets")
            .join(format!("{slug}.{ext}"));
        check_project_write_path(&provider.project, &planned_dest)?;
        let pres_dir = ensure_project_subdir(provider.project.main(), "presentations", true)?;
        let assets_dir = ensure_project_subdir(&pres_dir, "assets", true)?;
        let dest = assets_dir.join(format!("{slug}.{ext}"));
        check_project_write_path(&provider.project, &dest)?;
        atomic_write_file_with(&dest, |tmp| {
            std::fs::write(tmp, &extracted.bytes)
                .with_context(|| format!("writing extracted image {}", dest.display()))
        })?;
        saved_rel = Some(format!("presentations/assets/{slug}.{ext}"));
        provider.bus.emit(AppEvent::Docs);
    }

    let mut note = format!(
        "\nSource: `{rel}` ({}, image #{})",
        extracted.unit_short_cite, extracted.info.index
    );
    if let Some(alt) = extracted.info.alt.as_deref().filter(|s| !s.trim().is_empty()) {
        note.push_str(&format!("\nDocument alt text: {alt}"));
    }
    if let Some(saved) = &saved_rel {
        note.push_str(&format!("\nSaved to: `{saved}` (ready to embed via `create_presentation` slide `image.path`)."));
    }
    if include_metadata
        && let Ok(meta) = inspect_image_bytes(&extracted.bytes)
    {
        note.push_str("\n\n");
        note.push_str(&format_image_metadata(&extracted.info.name, &meta));
    }

    let wire_supported = matches!(
        extracted.info.mime_type.as_str(),
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    );
    let wire_payload: Option<(String, Vec<u8>)> =
        if wire_supported && extracted.bytes.len() <= entropy::attachments::MAX_IMAGE_BYTES {
            Some((extracted.info.mime_type.clone(), extracted.bytes.clone()))
        } else if !wire_supported {
            transcode_image_to_png(&extracted.bytes)
                .ok()
                .filter(|b| b.len() <= entropy::attachments::MAX_IMAGE_BYTES)
                .map(|b| ("image/png".to_string(), b))
        } else {
            None
        };

    if let Some((wire_mime, wire_bytes)) = wire_payload {
        let shown = format!(
            "{} ({} · #{})",
            extracted.info.name, extracted.unit_short_cite, extracted.info.index
        );
        let b64 = BASE64.encode(&wire_bytes);
        let mut encoded =
            encode_tool_image_result(&shown, &wire_mime, wire_bytes.len(), &b64);
        entropy::attachments::append_tool_result_note(&mut encoded, &note);
        Ok(encoded)
    } else {
        Ok(format!(
            "[Image: {} ({}, {} bytes — format/size not inline-encoded for vision wire)]{}",
            extracted.info.name,
            extracted.info.mime_type,
            extracted.bytes.len(),
            note
        ))
    }
}

fn exec_create_presentation(provider: &DocsToolProvider, args: &Value) -> anyhow::Result<String> {
    let deck: PresentationDeck = serde_json::from_value(args.clone())
        .context("parsing presentation deck specification")?;
    superviser_docs::validate_deck(&deck)?;
    validate_deck_slide_images(&provider.project, &deck)?;
    let export_pdf = args
        .get("export_pdf")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let slug_src = args
        .get("filename")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&deck.title);
    let slug = slugify_name(slug_src);

    let planned_deck = provider
        .project
        .main()
        .join("presentations")
        .join(format!("{slug}.deck.json"));
    check_project_write_path(&provider.project, &planned_deck)?;
    if export_pdf {
        let planned_pdf = provider
            .project
            .main()
            .join("presentations")
            .join(format!("{slug}.pdf"));
        check_project_write_path(&provider.project, &planned_pdf)?;
    }

    let pres_dir = ensure_project_subdir(provider.project.main(), "presentations", true)?;
    let deck_path = pres_dir.join(format!("{slug}.deck.json"));
    check_project_write_path(&provider.project, &deck_path)?;
    atomic_write_file_with(&deck_path, |tmp| save_deck(tmp, &deck))?;

    let mut pdf_rel = None;
    if export_pdf {
        let pdf_path = pres_dir.join(format!("{slug}.pdf"));
        check_project_write_path(&provider.project, &pdf_path)?;
        atomic_write_file_with(&pdf_path, |tmp| {
            export_deck_to_pdf_with_base(tmp, &deck, Some(provider.project.main()))
        })?;
        pdf_rel = Some(format!("presentations/{slug}.pdf"));
    }

    provider.bus.emit(AppEvent::Docs);

    let mut out = format!(
        "Created presentation **{}** ({} slides, theme: {}).\n\
         - Interactive deck: `presentations/{slug}.deck.json`\n",
        deck.title,
        deck.slides.len(),
        deck.theme.label()
    );
    if let Some(pdf) = pdf_rel {
        out.push_str(&format!("- 16:9 Vector PDF: `{pdf}`\n"));
    }
    out.push_str(
        "\nThe user can launch this deck directly in full-screen Presentation Mode from the Desk drawer or click the deck card in chat.",
    );
    Ok(out)
}

fn resolve_presentation_deck_path(
    project: &Project,
    raw_path: Option<&str>,
) -> anyhow::Result<PathBuf> {
    let raw = raw_path.map(str::trim).filter(|s| !s.is_empty());
    let candidate = if let Some(spec) = raw {
        let p = Path::new(spec);
        if p.is_absolute() || spec.ends_with(".deck.json") {
            let direct = project_candidate_path(project, spec);
            if direct.is_file() {
                direct
            } else {
                project
                    .main()
                    .join("presentations")
                    .join(Path::new(spec).file_name().unwrap_or_default())
            }
        } else {
            let slug = slugify_name(spec);
            let by_slug = project
                .main()
                .join("presentations")
                .join(format!("{slug}.deck.json"));
            if by_slug.is_file() {
                by_slug
            } else {
                project_candidate_path(project, spec)
            }
        }
    } else {
        let decks = list_project_presentations_for_project(project);
        match decks.len() {
            0 => bail!("No presentations exist in `presentations/` yet. Use `create_presentation` first."),
            1 => decks[0].path.clone(),
            _ => {
                let names: Vec<String> = decks
                    .iter()
                    .map(|d| format!("`presentations/{}`", d.filename))
                    .collect();
                bail!(
                    "Multiple presentations exist ({}). Pass `path` to pick one.",
                    names.join(", ")
                );
            }
        }
    };

    reject_symlinks_under_project(project, &candidate)?;
    check_project_write_path(project, &candidate)?;
    if !candidate.is_file() {
        bail!(
            "Presentation deck `{}` not found.",
            rel_to_project_main(project, &candidate)
        );
    }
    Ok(candidate)
}

fn parse_one_based_slide_index(val: Option<&Value>, len: usize, field: &str) -> anyhow::Result<usize> {
    let n = val
        .and_then(|v| v.as_u64())
        .ok_or_else(|| anyhow::anyhow!("Missing required 1-based `{field}`."))?;
    if n == 0 || (n as usize) > len {
        bail!("`{field}` ({n}) is out of range for a {len}-slide presentation.");
    }
    Ok((n as usize) - 1)
}

fn next_canvas_image_element_id(slide: &SlideSpec) -> String {
    let mut seq = slide.elements.len() + 1;
    loop {
        let cand = format!("img-{seq}");
        if !slide.elements.iter().any(|e| e.id() == cand) {
            return cand;
        }
        seq += 1;
    }
}

fn merge_slide_patch(target: &mut SlideSpec, patch: &Value) -> anyhow::Result<()> {
    let Some(obj) = patch.as_object() else {
        bail!("`slide` must be a JSON object.");
    };
    if let Some(v) = obj.get("layout") {
        target.layout = serde_json::from_value(v.clone()).context("invalid slide `layout`")?;
    }
    if let Some(v) = obj.get("kicker") {
        target.kicker = serde_json::from_value(v.clone()).context("invalid slide `kicker`")?;
    }
    if let Some(v) = obj.get("title") {
        target.title = serde_json::from_value(v.clone()).context("invalid slide `title`")?;
    }
    if let Some(v) = obj.get("subtitle") {
        target.subtitle = serde_json::from_value(v.clone()).context("invalid slide `subtitle`")?;
    }
    if let Some(v) = obj.get("bullets") {
        target.bullets = serde_json::from_value(v.clone()).context("invalid slide `bullets`")?;
    }
    if let Some(v) = obj.get("left_title") {
        target.left_title =
            serde_json::from_value(v.clone()).context("invalid slide `left_title`")?;
    }
    if let Some(v) = obj.get("left_bullets") {
        target.left_bullets =
            serde_json::from_value(v.clone()).context("invalid slide `left_bullets`")?;
    }
    if let Some(v) = obj.get("right_title") {
        target.right_title =
            serde_json::from_value(v.clone()).context("invalid slide `right_title`")?;
    }
    if let Some(v) = obj.get("right_bullets") {
        target.right_bullets =
            serde_json::from_value(v.clone()).context("invalid slide `right_bullets`")?;
    }
    if let Some(v) = obj.get("quote") {
        target.quote = serde_json::from_value(v.clone()).context("invalid slide `quote`")?;
    }
    if let Some(v) = obj.get("quote_author") {
        target.quote_author =
            serde_json::from_value(v.clone()).context("invalid slide `quote_author`")?;
    }
    if let Some(v) = obj.get("kpis") {
        target.kpis = serde_json::from_value(v.clone()).context("invalid slide `kpis`")?;
    }
    if let Some(v) = obj.get("charts") {
        target.charts = serde_json::from_value(v.clone()).context("invalid slide `charts`")?;
    }
    if let Some(v) = obj.get("table") {
        target.table = serde_json::from_value(v.clone()).context("invalid slide `table`")?;
    }
    if let Some(v) = obj.get("image") {
        target.image = serde_json::from_value(v.clone()).context("invalid slide `image`")?;
    }
    if let Some(v) = obj.get("callout") {
        target.callout = serde_json::from_value(v.clone()).context("invalid slide `callout`")?;
    }
    if let Some(v) = obj.get("speaker_notes") {
        target.speaker_notes =
            serde_json::from_value(v.clone()).context("invalid slide `speaker_notes`")?;
    }
    if let Some(v) = obj.get("citations") {
        target.citations =
            serde_json::from_value(v.clone()).context("invalid slide `citations`")?;
    }
    Ok(())
}

fn exec_update_presentation(provider: &DocsToolProvider, args: &Value) -> anyhow::Result<String> {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Missing required `action` argument."))?;

    let deck_path = resolve_presentation_deck_path(
        &provider.project,
        args.get("path").and_then(|v| v.as_str()),
    )?;
    let mut deck = load_deck(&deck_path)?;

    let summary = match action {
        "add_image" => {
            let img_path = args
                .get("image_path")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("`add_image` requires a non-empty `image_path`."))?
                .to_string();
            let caption = args
                .get("caption")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let alt = args
                .get("alt")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let fit: DeckImageFit = args
                .get("fit")
                .map(|v| serde_json::from_value(v.clone()))
                .transpose()
                .context("invalid `fit` value")?
                .unwrap_or_default();
            let deck_image = DeckImage {
                path: img_path.clone(),
                alt,
                caption: caption.clone(),
                fit,
                rect: None,
            };
            let new_slide = args
                .get("new_slide")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || args.get("slide_number").is_none();

            if new_slide {
                let title = args
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| caption.clone())
                    .unwrap_or_else(|| {
                        Path::new(&img_path)
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .map(|s| s.replace(['-', '_'], " "))
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| "Visual".to_string())
                    });
                let slide = SlideSpec {
                    layout: SlideLayout::Image,
                    title,
                    image: Some(deck_image),
                    ..Default::default()
                };
                let insert_idx = args
                    .get("at_index")
                    .and_then(|v| v.as_u64())
                    .map(|n| (n as usize).saturating_sub(1).min(deck.slides.len()))
                    .unwrap_or(deck.slides.len());
                deck.slides.insert(insert_idx, slide);
                format!(
                    "Inserted new image slide #{} with `{img_path}`.",
                    insert_idx + 1
                )
            } else {
                let idx = parse_one_based_slide_index(
                    args.get("slide_number"),
                    deck.slides.len(),
                    "slide_number",
                )?;
                let replace = args
                    .get("replace_image")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let slide = &mut deck.slides[idx];
                if slide.image.is_none() || replace {
                    slide.image = Some(deck_image);
                    format!("Placed `{img_path}` on slide #{}.", idx + 1)
                } else {
                    if slide.elements.len() >= superviser_docs::MAX_SLIDE_CANVAS_ELEMENTS {
                        bail!("Slide #{} already has the maximum number of overlay elements.", idx + 1);
                    }
                    let id = next_canvas_image_element_id(slide);
                    let offset = (slide.elements.len() as f32 * 0.03).min(0.15);
                    slide.elements.push(SlideCanvasElement::Image {
                        id,
                        image: deck_image,
                        rect: SlideRect::new(0.54 + offset * 0.4, 0.24 + offset * 0.4, 0.38, 0.46),
                    });
                    format!("Added `{img_path}` as an overlay image on slide #{}.", idx + 1)
                }
            }
        }
        "add_slide" => {
            let slide_val = args
                .get("slide")
                .ok_or_else(|| anyhow::anyhow!("`add_slide` requires a `slide` object."))?;
            let slide: SlideSpec =
                serde_json::from_value(slide_val.clone()).context("parsing `slide` object")?;
            let insert_idx = args
                .get("at_index")
                .and_then(|v| v.as_u64())
                .map(|n| (n as usize).saturating_sub(1).min(deck.slides.len()))
                .unwrap_or(deck.slides.len());
            let title = slide.title.clone();
            deck.slides.insert(insert_idx, slide);
            format!("Inserted slide #{} (\"{}\").", insert_idx + 1, title)
        }
        "update_slide" => {
            let idx = parse_one_based_slide_index(
                args.get("slide_number"),
                deck.slides.len(),
                "slide_number",
            )?;
            let patch = args.get("slide").unwrap_or(args);
            merge_slide_patch(&mut deck.slides[idx], patch)?;
            format!(
                "Updated slide #{} (\"{}\").",
                idx + 1,
                deck.slides[idx].title
            )
        }
        "remove_slide" => {
            if deck.slides.len() <= 1 {
                bail!("Cannot remove the only remaining slide in the presentation.");
            }
            let idx = parse_one_based_slide_index(
                args.get("slide_number"),
                deck.slides.len(),
                "slide_number",
            )?;
            let removed = deck.slides.remove(idx);
            format!("Removed slide #{} (\"{}\").", idx + 1, removed.title)
        }
        "move_slide" => {
            let from = parse_one_based_slide_index(
                args.get("from_slide"),
                deck.slides.len(),
                "from_slide",
            )?;
            let to = parse_one_based_slide_index(
                args.get("to_slide"),
                deck.slides.len(),
                "to_slide",
            )?;
            let slide = deck.slides.remove(from);
            let title = slide.title.clone();
            deck.slides.insert(to, slide);
            format!("Moved slide \"{title}\" from #{} to #{}.", from + 1, to + 1)
        }
        "set_theme" => {
            let theme_val = args
                .get("theme")
                .ok_or_else(|| anyhow::anyhow!("`set_theme` requires a `theme` value."))?;
            let theme: DeckTheme =
                serde_json::from_value(theme_val.clone()).context("invalid `theme` value")?;
            deck.theme = theme;
            format!("Changed presentation theme to {}.", theme.label())
        }
        "set_meta" => {
            if let Some(t) = args.get("title").and_then(|v| v.as_str()) {
                deck.title = t.trim().to_string();
            }
            if let Some(s) = args.get("subtitle") {
                deck.subtitle = serde_json::from_value(s.clone()).context("invalid `subtitle`")?;
            }
            if let Some(a) = args.get("author") {
                deck.author = serde_json::from_value(a.clone()).context("invalid `author`")?;
            }
            if let Some(d) = args.get("date") {
                deck.date = serde_json::from_value(d.clone()).context("invalid `date`")?;
            }
            format!("Updated presentation metadata for **{}**.", deck.title)
        }
        other => bail!("Unknown `update_presentation` action: `{other}`."),
    };

    superviser_docs::validate_deck(&deck)?;
    validate_deck_slide_images(&provider.project, &deck)?;
    atomic_write_file_with(&deck_path, |tmp| save_deck(tmp, &deck))?;

    let export_pdf = args
        .get("export_pdf")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let mut pdf_note = String::new();
    if export_pdf {
        let stem = deck_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|s| s.strip_suffix(".deck.json"))
            .unwrap_or("presentation");
        let pdf_path = deck_path
            .parent()
            .unwrap_or_else(|| provider.project.main())
            .join(format!("{stem}.pdf"));
        check_project_write_path(&provider.project, &pdf_path)?;
        atomic_write_file_with(&pdf_path, |tmp| {
            export_deck_to_pdf_with_base(tmp, &deck, Some(provider.project.main()))
        })?;
        pdf_note = format!("\n- Updated PDF: `{}`", rel_to_project_main(&provider.project, &pdf_path));
    }

    provider.bus.emit(AppEvent::Docs);

    let deck_rel = rel_to_project_main(&provider.project, &deck_path);
    Ok(format!(
        "{summary}\n- Deck: `{deck_rel}` ({} slides, theme: {}){pdf_note}",
        deck.slides.len(),
        deck.theme.label()
    ))
}

fn exec_export_docx(provider: &DocsToolProvider, args: &Value) -> anyhow::Result<String> {
    let raw_name = args
        .get("filename")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("export_docx requires a non-empty `filename`."))?;
    let markdown = args
        .get("markdown")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("export_docx requires non-empty `markdown`."))?;
    let title = args.get("title").and_then(|v| v.as_str());

    let stem = if raw_name.len() > 5
        && raw_name.as_bytes()[raw_name.len() - 5..].eq_ignore_ascii_case(b".docx")
    {
        &raw_name[..raw_name.len() - 5]
    } else {
        raw_name
    };
    let slug = slugify_name(stem);
    let planned_docx = provider
        .project
        .main()
        .join("documents")
        .join(format!("{slug}.docx"));
    check_project_write_path(&provider.project, &planned_docx)?;
    let docs_dir = ensure_project_subdir(provider.project.main(), "documents", true)?;
    let out_path = docs_dir.join(format!("{slug}.docx"));
    check_project_write_path(&provider.project, &out_path)?;
    atomic_write_file_with(&out_path, |tmp| export_markdown_to_docx(tmp, title, markdown))?;
    provider.bus.emit(AppEvent::Docs);

    Ok(format!("Exported Word document to `documents/{slug}.docx`."))
}

fn strip_image_extension(raw: &str) -> &str {
    for ext in [
        ".jpeg", ".tiff", ".webp", ".avif", ".png", ".jpg", ".gif", ".bmp", ".tif", ".jxl",
    ] {
        if raw.len() > ext.len()
            && raw.as_bytes()[raw.len() - ext.len()..].eq_ignore_ascii_case(ext.as_bytes())
        {
            return &raw[..raw.len() - ext.len()];
        }
    }
    raw
}

fn slugify_name(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "document".to_string()
    } else {
        trimmed.chars().take(56).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docs_tool_provider_creates_presentation_and_records_pdf_citations() {
        let dir =
            std::env::temp_dir().join(format!("superviser-backend-docs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let project = Project::new(dir.clone());
        let counter = Arc::new(AtomicU32::new(1));
        let provider = DocsToolProvider::new(project, EventBus::new(), false, counter);

        assert!(provider.handles(TOOL_INSPECT_DOCUMENT));
        assert!(provider.handles(TOOL_READ_DOCUMENT));
        assert!(provider.handles(TOOL_READ_DOCUMENT_IMAGE));
        assert!(provider.handles(TOOL_SEARCH_DOCUMENT));
        assert!(provider.handles(TOOL_INSPECT_IMAGE));
        assert!(provider.handles(TOOL_CREATE_PRESENTATION));
        assert!(provider.handles(TOOL_EXPORT_DOCX));
        assert!(!provider.needs_approval(TOOL_READ_DOCUMENT, ApprovalPolicy::Everything));
        assert!(!provider.needs_approval(TOOL_INSPECT_IMAGE, ApprovalPolicy::Everything));
        assert!(!provider.needs_approval_for_args(
            TOOL_READ_DOCUMENT_IMAGE,
            r#"{"path":"doc.pdf","page":1}"#,
            ApprovalPolicy::Everything
        ));
        assert!(provider.needs_approval_for_args(
            TOOL_READ_DOCUMENT_IMAGE,
            r#"{"path":"doc.pdf","page":1,"save_as":"fig1"}"#,
            ApprovalPolicy::Everything
        ));
        assert!(provider.needs_approval(TOOL_CREATE_PRESENTATION, ApprovalPolicy::Everything));
        assert!(provider.needs_approval(TOOL_EXPORT_DOCX, ApprovalPolicy::Everything));
        assert!(!provider.needs_approval(TOOL_CREATE_PRESENTATION, ApprovalPolicy::Commands));

        let create_args = json!({
            "title": "Product Strategy 2026",
            "theme": "dark",
            "export_pdf": true,
            "slides": [
                { "layout": "title", "title": "Product Strategy 2026", "subtitle": "Q4 Plan" },
                { "layout": "bullets", "title": "Priorities", "bullets": ["Local speech", "Page citations", "GPUI slides"] }
            ]
        });
        let msg = exec_create_presentation(&provider, &create_args).unwrap();
        assert!(msg.contains("presentations/product-strategy-2026.deck.json"));
        assert!(msg.contains("presentations/product-strategy-2026.pdf"));

        let decks = list_project_presentations(&dir);
        assert_eq!(decks.len(), 1);
        assert_eq!(decks[0].slide_count, 2);
        assert!(decks[0].pdf_path.is_some());

        // Read page 2 of the generated PDF and verify deterministic citation recording!
        let read_args = json!({ "path": "presentations/product-strategy-2026.pdf", "pages": "2" });
        let read_out = exec_read(&provider, &read_args).unwrap();
        assert!(read_out.contains("=== [1] Page 2"));
        assert!(read_out.contains("Page citations"));

        let cites = provider.take_recorded_citations();
        assert_eq!(cites.len(), 1);
        assert_eq!(cites[0].ref_id, 1);
        assert_eq!(cites[0].article_title, "product-strategy-2026.pdf (p. 2)");
        assert!(cites[0].local_file.is_some());

        // Delete presentation safely removes both .deck.json and .pdf
        let deleted_pdf = delete_project_presentation(&dir, &decks[0].path).unwrap();
        assert!(deleted_pdf);
        assert!(list_project_presentations(&dir).is_empty());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn docs_helpers_block_symlink_escapes() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "superviser-backend-docs-sym-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let proj = base.join("project");
        let outside = base.join("outside");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let secret_csv = outside.join("secret.csv");
        std::fs::write(&secret_csv, "k,v\na,1\n").unwrap();
        symlink(&secret_csv, proj.join("leak.csv")).unwrap();
        assert!(list_project_documents(&proj).is_empty());

        symlink(&outside, proj.join("presentations")).unwrap();
        let project = Project::new(proj.clone());
        let provider = DocsToolProvider::new(project, EventBus::new(), false, Arc::new(AtomicU32::new(1)));
        let args = json!({
            "title": "Escape",
            "slides": [{ "layout": "title", "title": "Escape" }]
        });
        assert!(exec_create_presentation(&provider, &args).is_err());
        assert!(list_project_presentations(&proj).is_empty());

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn docs_tools_enforce_hidden_and_write_protected_paths() {
        let base = std::env::temp_dir().join(format!(
            "superviser-backend-docs-policy-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("secrets")).unwrap();
        std::fs::create_dir_all(base.join("public")).unwrap();
        std::fs::write(base.join("secrets/ledger.csv"), "a,b\n1,2\n").unwrap();
        std::fs::write(base.join("public/ok.csv"), "a,b\n1,2\n").unwrap();
        // Minimal 1x1 PNG header bytes (just enough to exist as a file for path checks)
        std::fs::write(base.join("secrets/pic.png"), [0x89, b'P', b'N', b'G']).unwrap();

        let mut project = Project::new(base.clone());
        project.hidden_paths = vec!["secrets/".into()];
        project.write_protected_paths = vec!["presentations/".into(), "documents/".into()];
        let provider =
            DocsToolProvider::new(project, EventBus::new(), false, Arc::new(AtomicU32::new(1)));

        // Reading hidden CSV and inspecting hidden image MUST be blocked.
        let err_doc = resolve_project_doc(&provider.project, &json!({ "path": "secrets/ledger.csv" }))
            .unwrap_err()
            .to_string();
        assert!(err_doc.contains("hidden path rule"), "got: {err_doc}");
        assert!(resolve_project_doc(&provider.project, &json!({ "path": "public/ok.csv" })).is_ok());

        let err_img =
            resolve_project_image(&provider.project, &json!({ "path": "secrets/pic.png" }))
                .unwrap_err()
                .to_string();
        assert!(err_img.contains("hidden path rule"), "got: {err_img}");

        // Embedding a hidden image in a slide deck MUST be rejected by validate_deck_slide_images.
        let deck_with_hidden_img: PresentationDeck = serde_json::from_value(json!({
            "title": "Hidden Img Deck",
            "slides": [{
                "layout": "image",
                "title": "Secret",
                "image": { "path": "secrets/pic.png" }
            }]
        }))
        .unwrap();
        let err_slide = validate_deck_slide_images(&provider.project, &deck_with_hidden_img)
            .unwrap_err()
            .to_string();
        assert!(err_slide.contains("hidden path rule"), "got: {err_slide}");

        // Writing presentations/ or documents/ when write-protected MUST be blocked before creating dirs.
        let pres_err = exec_create_presentation(
            &provider,
            &json!({
                "title": "Blocked Deck",
                "slides": [{ "layout": "title", "title": "Blocked" }]
            }),
        )
        .unwrap_err()
        .to_string();
        assert!(pres_err.contains("write-protected"), "got: {pres_err}");
        assert!(!base.join("presentations").exists());

        let docx_err = exec_export_docx(
            &provider,
            &json!({
                "filename": "report.docx",
                "markdown": "# Report\n\nBody"
            }),
        )
        .unwrap_err()
        .to_string();
        assert!(docx_err.contains("write-protected"), "got: {docx_err}");
        assert!(!base.join("documents").exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn docs_resolve_rejects_symlinks_and_symlinked_parent_segments() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "superviser-backend-docs-parent-sym-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let proj = base.join("project");
        std::fs::create_dir_all(proj.join("secrets")).unwrap();
        std::fs::write(proj.join("secrets/data.csv"), "a,b\n1,2\n").unwrap();
        std::fs::write(proj.join("secrets/pic.png"), [0x89, b'P', b'N', b'G']).unwrap();

        // Direct file symlink inside project pointing to hidden file.
        symlink(proj.join("secrets/data.csv"), proj.join("alias.csv")).unwrap();
        // Symlinked parent directory inside project pointing to hidden dir.
        symlink(proj.join("secrets"), proj.join("public_link")).unwrap();

        let project = Project::new(proj.clone());
        assert!(resolve_project_doc(&project, &json!({ "path": "alias.csv" })).is_err());
        assert!(resolve_project_doc(&project, &json!({ "path": "public_link/data.csv" })).is_err());
        assert!(resolve_project_image(&project, &json!({ "path": "public_link/pic.png" })).is_err());

        let deck_with_sym_parent: PresentationDeck = serde_json::from_value(json!({
            "title": "Sym Parent Deck",
            "slides": [{
                "layout": "image",
                "title": "Sym",
                "image": { "path": "public_link/pic.png" }
            }]
        }))
        .unwrap();
        assert!(validate_deck_slide_images(&project, &deck_with_sym_parent).is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn update_presentation_surgically_adds_images_and_edits_slides() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-backend-update-pres-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        // Minimal valid 1x1 PNG
        let png_1x1: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
            0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
            0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        std::fs::write(dir.join("assets/chart.png"), png_1x1).unwrap();
        std::fs::write(dir.join("assets/extra.png"), png_1x1).unwrap();

        let project = Project::new(dir.clone());
        let provider = DocsToolProvider::new(
            project,
            EventBus::new(),
            false,
            Arc::new(AtomicU32::new(1)),
        );
        assert!(provider.handles(TOOL_UPDATE_PRESENTATION));

        // 1. Create a starter 2-slide deck
        exec_create_presentation(
            &provider,
            &json!({
                "title": "Q4 Review",
                "theme": "dark",
                "export_pdf": false,
                "slides": [
                    { "layout": "title", "title": "Q4 Review" },
                    { "layout": "bullets", "title": "Highlights", "bullets": ["Shipped v1"] }
                ]
            }),
        )
        .unwrap();

        // 2. Add image onto existing slide #2 (omitting `path` auto-resolves the single deck)
        let res = exec_update_presentation(
            &provider,
            &json!({
                "action": "add_image",
                "slide_number": 2,
                "image_path": "assets/chart.png",
                "caption": "Q4 growth",
                "export_pdf": false
            }),
        )
        .unwrap();
        assert!(res.contains("slide #2"));

        // 3. Adding a second image to slide #2 without replace_image appends an overlay element
        exec_update_presentation(
            &provider,
            &json!({
                "action": "add_image",
                "slide_number": 2,
                "image_path": "assets/extra.png",
                "export_pdf": false
            }),
        )
        .unwrap();

        // 4. Add a dedicated image slide at the end
        exec_update_presentation(
            &provider,
            &json!({
                "action": "add_image",
                "image_path": "assets/chart.png",
                "title": "Full Chart",
                "new_slide": true,
                "export_pdf": false
            }),
        )
        .unwrap();

        // 5. Surgically update slide #2 title without wiping bullets or image
        exec_update_presentation(
            &provider,
            &json!({
                "action": "update_slide",
                "slide_number": 2,
                "slide": { "title": "Key Highlights" },
                "export_pdf": false
            }),
        )
        .unwrap();

        // 6. Switch theme
        exec_update_presentation(
            &provider,
            &json!({
                "action": "set_theme",
                "theme": "editorial",
                "export_pdf": false
            }),
        )
        .unwrap();

        let loaded = load_deck(&dir.join("presentations/q4-review.deck.json")).unwrap();
        assert_eq!(loaded.theme, DeckTheme::Editorial);
        assert_eq!(loaded.slides.len(), 3);
        assert_eq!(loaded.slides[1].title, "Key Highlights");
        assert_eq!(loaded.slides[1].bullets, vec!["Shipped v1"]);
        assert_eq!(
            loaded.slides[1].image.as_ref().map(|i| i.path.as_str()),
            Some("assets/chart.png")
        );
        assert_eq!(loaded.slides[1].elements.len(), 1);
        assert_eq!(loaded.slides[2].layout, SlideLayout::Image);
        assert_eq!(loaded.slides[2].title, "Full Chart");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
