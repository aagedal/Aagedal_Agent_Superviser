//! Sandboxed, agent-built interactive workspace apps (`.superviser/apps/<slug>/`).
//!
//! Inspired by Pi Roam's agent-authored workspace tools, adapted to Agent Superviser's local-first,
//! zero-trust sandbox model:
//! - Each app lives in `<project_root>/.superviser/apps/<slug>/` with `app.json`, an HTML entry
//!   file (default `index.html`), and an optional shared `state.json`.
//! - Rendered inside Agent Superviser's embedded `wry` WebView over `aspreview://` with strict CSP,
//!   canonical root containment, `hidden_paths` enforcement, and a scoped `window.superviserApp`
//!   state bridge that can ONLY read/write that single app's `state.json`.
//! - Exposed to the built-in Entropy harness via [`ProjectAppToolProvider`] so the agent can create
//!   interactive tools (checklists, Kanban boards, trackers, calculators, viewers) and share live
//!   structured JSON state with the user.

use std::future::Future;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use entropy::{ApprovalPolicy, OutputCallback, ToolProvider};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use superviser_core::project::{Project, path_matches_rule};

use crate::events::{AppEvent, EventBus};

pub const APPS_REL_DIR: &str = ".superviser/apps";
pub const APP_MANIFEST_FILE: &str = "app.json";
pub const APP_STATE_FILE: &str = "state.json";
pub const DEFAULT_APP_ENTRY: &str = "index.html";

pub const MAX_APP_HTML_BYTES: usize = 2 * 1024 * 1024; // 2 MiB
pub const MAX_APP_STATE_BYTES: usize = 1024 * 1024; // 1 MiB
pub const MAX_APPS_PER_PROJECT: usize = 64;
const MAX_SLUG_LEN: usize = 64;
const MAX_NAME_CHARS: usize = 100;
const MAX_DESCRIPTION_CHARS: usize = 400;

pub const TOOL_PROJECT_APP_LIST: &str = "project_app_list";
pub const TOOL_PROJECT_APP_CREATE: &str = "project_app_create";
pub const TOOL_PROJECT_APP_STATE_READ: &str = "project_app_state_read";
pub const TOOL_PROJECT_APP_STATE_WRITE: &str = "project_app_state_write";

static APP_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Which side initiated a shared `state.json` update for a Project App.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectAppStateSource {
    Agent,
    WebView,
}

/// Event emitted over [`EventBus`] when Project Apps or their shared state change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProjectAppEvent {
    /// A project app was created or updated. When `open` is `true`, the UI opens it in Preview.
    Created {
        project_id: String,
        slug: String,
        open: bool,
    },
    /// The list of apps for a project changed (e.g. deleted).
    Changed { project_id: String },
    /// Shared `state.json` for a project app was updated.
    StateUpdated {
        project_id: String,
        slug: String,
        source: ProjectAppStateSource,
    },
}

fn default_entry() -> String {
    DEFAULT_APP_ENTRY.to_string()
}

/// On-disk manifest stored at `.superviser/apps/<slug>/app.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectAppManifest {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_entry")]
    pub entry: String,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    /// Monotonic revision bumped on every `state.json` write for optimistic concurrency control.
    #[serde(default)]
    pub state_rev: u64,
    /// Optional JSON Schema object validating `state.json` writes so agents or UI scripts cannot
    /// accidentally corrupt the app's structured state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_schema: Option<Value>,
}

/// Snapshot of an app's shared `state.json` together with its optimistic revision and schema flag.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectAppStateSnapshot {
    pub rev: u64,
    pub state: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_schema: Option<Value>,
}

/// Discovered interactive workspace app under `<project_root>/.superviser/apps/<slug>/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectApp {
    pub slug: String,
    pub name: String,
    pub description: String,
    /// Entry file path relative to the app folder (e.g. `index.html`).
    pub entry: String,
    /// Entry file path relative to the project root (e.g. `.superviser/apps/checklist/index.html`).
    pub rel_entry_path: String,
    /// Whether `state.json` currently exists for this app.
    pub has_state: bool,
    /// Current optimistic revision counter for `state.json`.
    #[serde(default)]
    pub state_rev: u64,
    /// Whether `app.json` defines a `state_schema` validating `state.json` writes.
    #[serde(default)]
    pub has_schema: bool,
    pub updated_at: u64,
}

/// Request payload for creating or updating a workspace app.
#[derive(Debug, Clone)]
pub struct CreateProjectAppRequest {
    pub slug: String,
    pub name: String,
    pub description: String,
    pub entry: Option<String>,
    pub html: String,
    pub initial_state: Option<Value>,
    pub state_schema: Option<Value>,
    pub overwrite_state: bool,
}

/// Validates a Project App slug: lowercase ASCII `[a-z0-9][a-z0-9_-]{0,63}`.
pub fn validate_app_slug(raw: &str) -> anyhow::Result<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("App slug cannot be empty.");
    }
    if trimmed.len() > MAX_SLUG_LEN {
        bail!("App slug must be at most {MAX_SLUG_LEN} characters.");
    }
    let bytes = trimmed.as_bytes();
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        bail!("App slug must start with a lowercase letter or digit (a-z, 0-9).");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
    {
        bail!("App slug may only contain lowercase letters, digits, hyphens, and underscores.");
    }
    Ok(trimmed)
}

/// Derives a valid lowercase slug from a human-friendly app name.
pub fn slugify_app_name(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            out.push(lower);
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= MAX_SLUG_LEN {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    validate_app_slug(&trimmed).ok().map(str::to_string)
}

/// Validates an app entry relative path (must stay inside the app directory and end in `.html`,
/// `.htm`, or `.svg`).
pub fn validate_app_entry(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim().replace('\\', "/");
    let clean = trimmed.trim_start_matches("./");
    if clean.is_empty() || clean.starts_with('/') || clean.chars().any(char::is_control) {
        bail!("App entry must be a relative path inside the app directory.");
    }
    let path = Path::new(clean);
    if path.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        bail!("App entry path cannot contain parent traversal or root prefixes.");
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "html" | "htm" | "svg") {
        bail!("App entry must be an .html, .htm, or .svg file.");
    }
    Ok(clean.to_string())
}

/// Extracts the validated app slug when `rel_path` points inside `.superviser/apps/<slug>/...`.
pub fn extract_app_slug_from_rel_path(rel_path: &str) -> Option<String> {
    let norm = rel_path.trim().replace('\\', "/");
    let stripped = norm.trim_start_matches("./").trim_start_matches('/');
    let rest = stripped.strip_prefix(".superviser/apps/")?;
    let (slug, tail) = rest.split_once('/')?;
    if tail.is_empty() {
        return None;
    }
    validate_app_slug(slug).ok().map(str::to_string)
}

fn check_rel_not_hidden(hidden_paths: &[String], rel_path: &str) -> anyhow::Result<()> {
    if let Some(rule) = hidden_paths
        .iter()
        .find(|r| path_matches_rule(rel_path, r))
    {
        bail!("Path `{rel_path}` is blocked by project hidden path rule `{rule}`.");
    }
    Ok(())
}

fn check_rel_writable(
    hidden_paths: &[String],
    write_protected_paths: &[String],
    rel_path: &str,
) -> anyhow::Result<()> {
    check_rel_not_hidden(hidden_paths, rel_path)?;
    if let Some(rule) = write_protected_paths
        .iter()
        .find(|r| path_matches_rule(rel_path, r))
    {
        bail!("Path `{rel_path}` is blocked by project write-protected path rule `{rule}`.");
    }
    Ok(())
}

/// Rejects symlinks anywhere from `root` down to `rel_path` (checking each existing segment).
fn reject_symlinks_under_root(root: &Path, rel_path: &str) -> anyhow::Result<()> {
    let mut cur = root.to_path_buf();
    for comp in Path::new(rel_path).components() {
        match comp {
            Component::Normal(seg) => {
                cur.push(seg);
                match std::fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        bail!(
                            "Refusing to access symlinked workspace app path: {}",
                            cur.display()
                        );
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(e) => return Err(e).with_context(|| format!("inspecting {}", cur.display())),
                }
            }
            Component::CurDir => {}
            _ => bail!("Invalid workspace app relative path: {rel_path}"),
        }
    }
    Ok(())
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing parent directory for {}", path.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("creating directory {}", parent.display()))?;
    let seq = APP_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".tmp-{}-{seq}", std::process::id()));
    std::fs::write(&tmp, bytes).with_context(|| format!("writing temp file {}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replacing {}", path.display()));
    }
    Ok(())
}

fn read_capped_string(path: &Path, max_bytes: usize) -> anyhow::Result<String> {
    let file =
        std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("Expected regular file at {}", path.display());
    }
    if meta.len() as usize > max_bytes {
        bail!(
            "File {} exceeds maximum allowed size of {} bytes.",
            path.display(),
            max_bytes
        );
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    file.take((max_bytes as u64) + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("reading {}", path.display()))?;
    if buf.len() > max_bytes {
        bail!(
            "File {} exceeds maximum allowed size of {} bytes.",
            path.display(),
            max_bytes
        );
    }
    String::from_utf8(buf).with_context(|| format!("{} is not valid UTF-8", path.display()))
}

fn load_app_from_dir(
    canonical_root: &Path,
    hidden_paths: &[String],
    slug: &str,
) -> Option<ProjectApp> {
    let slug = validate_app_slug(slug).ok()?;
    let rel_dir = format!("{APPS_REL_DIR}/{slug}");
    if check_rel_not_hidden(hidden_paths, &rel_dir).is_err() {
        return None;
    }
    if reject_symlinks_under_root(canonical_root, &rel_dir).is_err() {
        return None;
    }
    let app_dir = canonical_root.join(&rel_dir);
    let canon_dir = std::fs::canonicalize(&app_dir).ok()?;
    if !canon_dir.starts_with(canonical_root) || !canon_dir.is_dir() {
        return None;
    }

    let manifest_rel = format!("{rel_dir}/{APP_MANIFEST_FILE}");
    let manifest: Option<ProjectAppManifest> = if check_rel_not_hidden(hidden_paths, &manifest_rel)
        .is_ok()
        && reject_symlinks_under_root(canonical_root, &manifest_rel).is_ok()
    {
        let mpath = canon_dir.join(APP_MANIFEST_FILE);
        read_capped_string(&mpath, 64 * 1024)
            .ok()
            .and_then(|raw| serde_json::from_str::<ProjectAppManifest>(&raw).ok())
    } else {
        None
    };

    let entry = manifest
        .as_ref()
        .and_then(|m| validate_app_entry(&m.entry).ok())
        .unwrap_or_else(|| DEFAULT_APP_ENTRY.to_string());
    let rel_entry_path = format!("{rel_dir}/{entry}");
    if check_rel_not_hidden(hidden_paths, &rel_entry_path).is_err() {
        return None;
    }
    if reject_symlinks_under_root(canonical_root, &rel_entry_path).is_err() {
        return None;
    }
    let canon_entry = std::fs::canonicalize(canon_dir.join(&entry)).ok()?;
    if !canon_entry.starts_with(&canon_dir) || !canon_entry.is_file() {
        return None;
    }

    let state_rel = format!("{rel_dir}/{APP_STATE_FILE}");
    let has_state = check_rel_not_hidden(hidden_paths, &state_rel).is_ok()
        && reject_symlinks_under_root(canonical_root, &state_rel).is_ok()
        && canon_dir.join(APP_STATE_FILE).is_file();

    let fs_mtime = std::fs::metadata(&canon_entry)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let (name, description, updated_at, state_rev, has_schema) = match manifest {
        Some(m) => {
            let name = if m.name.trim().is_empty() {
                humanize_slug(slug)
            } else {
                m.name.trim().to_string()
            };
            (
                name,
                m.description.trim().to_string(),
                m.updated_at.max(fs_mtime),
                m.state_rev,
                m.state_schema.is_some(),
            )
        }
        None => (humanize_slug(slug), String::new(), fs_mtime, 0, false),
    };

    Some(ProjectApp {
        slug: slug.to_string(),
        name,
        description,
        entry,
        rel_entry_path,
        has_state,
        state_rev,
        has_schema,
        updated_at,
    })
}

fn humanize_slug(slug: &str) -> String {
    slug.split(['-', '_'])
        .filter(|s| !s.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Discovers all valid interactive workspace apps under `<root>/.superviser/apps/`.
pub fn list_project_apps(root: &Path, hidden_paths: &[String]) -> Vec<ProjectApp> {
    let Ok(canonical_root) = std::fs::canonicalize(root) else {
        return Vec::new();
    };
    if check_rel_not_hidden(hidden_paths, APPS_REL_DIR).is_err()
        || reject_symlinks_under_root(&canonical_root, APPS_REL_DIR).is_err()
    {
        return Vec::new();
    }
    let apps_dir = canonical_root.join(APPS_REL_DIR);
    let Ok(canon_apps_dir) = std::fs::canonicalize(&apps_dir) else {
        return Vec::new();
    };
    if !canon_apps_dir.starts_with(&canonical_root) || !canon_apps_dir.is_dir() {
        return Vec::new();
    }

    let Ok(entries) = std::fs::read_dir(&canon_apps_dir) else {
        return Vec::new();
    };
    let mut apps = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if let Some(app) = load_app_from_dir(&canonical_root, hidden_paths, &name) {
            apps.push(app);
            if apps.len() >= MAX_APPS_PER_PROJECT {
                break;
            }
        }
    }
    apps.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    apps
}

/// Loads metadata for one specific Project App by slug.
pub fn get_project_app(
    root: &Path,
    hidden_paths: &[String],
    slug: &str,
) -> anyhow::Result<ProjectApp> {
    let slug = validate_app_slug(slug)?;
    let canonical_root = std::fs::canonicalize(root)
        .with_context(|| format!("resolving project root {}", root.display()))?;
    load_app_from_dir(&canonical_root, hidden_paths, slug)
        .ok_or_else(|| anyhow::anyhow!("Workspace app `{slug}` was not found."))
}

/// Resolves and validates the canonical directory for an existing Project App.
fn resolve_existing_app_dir(
    root: &Path,
    hidden_paths: &[String],
    slug: &str,
) -> anyhow::Result<(PathBuf, PathBuf, String)> {
    let slug = validate_app_slug(slug)?;
    let canonical_root = std::fs::canonicalize(root)
        .with_context(|| format!("resolving project root {}", root.display()))?;
    let rel_dir = format!("{APPS_REL_DIR}/{slug}");
    check_rel_not_hidden(hidden_paths, &rel_dir)?;
    reject_symlinks_under_root(&canonical_root, &rel_dir)?;
    let app_dir = canonical_root.join(&rel_dir);
    let canon_dir = std::fs::canonicalize(&app_dir)
        .with_context(|| format!("workspace app `{slug}` does not exist"))?;
    if !canon_dir.starts_with(&canonical_root) || !canon_dir.is_dir() {
        bail!("Workspace app `{slug}` escapes project root.");
    }
    Ok((canonical_root, canon_dir, rel_dir))
}

const MAX_SCHEMA_DEPTH: usize = 32;
const MAX_SCHEMA_ERRORS: usize = 16;

fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                "integer"
            } else {
                "number"
            }
        }
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn value_matches_schema_type(v: &Value, expected: &str) -> bool {
    match expected {
        "null" => v.is_null(),
        "boolean" => v.is_boolean(),
        "integer" => v.as_i64().is_some() || v.as_u64().is_some(),
        "number" => v.is_number(),
        "string" => v.is_string(),
        "array" => v.is_array(),
        "object" => v.is_object(),
        _ => true,
    }
}

fn validate_schema_node(
    value: &Value,
    schema: &Value,
    path: &str,
    depth: usize,
    errors: &mut Vec<String>,
) {
    if errors.len() >= MAX_SCHEMA_ERRORS {
        return;
    }
    if depth > MAX_SCHEMA_DEPTH {
        errors.push(format!("{path}: schema recursion depth exceeded"));
        return;
    }
    let Some(obj) = schema.as_object() else {
        return;
    };

    if let Some(ty) = obj.get("type") {
        let matched = match ty {
            Value::String(s) => value_matches_schema_type(value, s),
            Value::Array(arr) => arr
                .iter()
                .filter_map(Value::as_str)
                .any(|s| value_matches_schema_type(value, s)),
            _ => true,
        };
        if !matched {
            errors.push(format!(
                "{path}: expected type {ty}, got {}",
                json_type_name(value)
            ));
            return;
        }
    }

    if let Some(Value::Array(allowed)) = obj.get("enum")
        && !allowed.iter().any(|candidate| candidate == value)
    {
        errors.push(format!("{path}: value is not one of the allowed enum values"));
    }

    if let Some(s) = value.as_str() {
        let char_len = s.chars().count();
        if let Some(min) = obj.get("minLength").and_then(Value::as_u64)
            && (char_len as u64) < min
        {
            errors.push(format!("{path}: string length {char_len} is less than minLength {min}"));
        }
        if let Some(max) = obj.get("maxLength").and_then(Value::as_u64)
            && (char_len as u64) > max
        {
            errors.push(format!("{path}: string length {char_len} exceeds maxLength {max}"));
        }
    }

    if let Some(n) = value.as_f64() {
        if let Some(min) = obj.get("minimum").and_then(Value::as_f64)
            && n < min
        {
            errors.push(format!("{path}: value {n} is less than minimum {min}"));
        }
        if let Some(max) = obj.get("maximum").and_then(Value::as_f64)
            && n > max
        {
            errors.push(format!("{path}: value {n} exceeds maximum {max}"));
        }
    }

    if let Some(arr) = value.as_array() {
        if let Some(min) = obj.get("minItems").and_then(Value::as_u64)
            && (arr.len() as u64) < min
        {
            errors.push(format!("{path}: array length {} is less than minItems {min}", arr.len()));
        }
        if let Some(max) = obj.get("maxItems").and_then(Value::as_u64)
            && (arr.len() as u64) > max
        {
            errors.push(format!("{path}: array length {} exceeds maxItems {max}", arr.len()));
        }
        if let Some(item_schema) = obj.get("items") {
            for (idx, elem) in arr.iter().enumerate() {
                if errors.len() >= MAX_SCHEMA_ERRORS {
                    break;
                }
                validate_schema_node(
                    elem,
                    item_schema,
                    &format!("{path}[{idx}]"),
                    depth + 1,
                    errors,
                );
            }
        }
    }

    if let Some(map) = value.as_object() {
        if let Some(Value::Array(required)) = obj.get("required") {
            for req_key in required.iter().filter_map(Value::as_str) {
                if !map.contains_key(req_key) {
                    errors.push(format!("{path}: missing required property `{req_key}`"));
                }
            }
        }
        let props = obj.get("properties").and_then(Value::as_object);
        let additional = obj.get("additionalProperties");
        for (k, v) in map {
            if errors.len() >= MAX_SCHEMA_ERRORS {
                break;
            }
            let child_path = format!("{path}.{k}");
            if let Some(prop_schema) = props.and_then(|p| p.get(k)) {
                validate_schema_node(v, prop_schema, &child_path, depth + 1, errors);
            } else if let Some(add) = additional {
                match add {
                    Value::Bool(false) => {
                        errors.push(format!("{child_path}: additional property is not allowed"));
                    }
                    Value::Object(_) => {
                        validate_schema_node(v, add, &child_path, depth + 1, errors);
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Validates a JSON value against a lightweight JSON Schema subset (`type`, `required`,
/// `properties`, `additionalProperties`, `items`, `enum`, `minimum`/`maximum`,
/// `minLength`/`maxLength`, `minItems`/`maxItems`).
pub fn validate_json_against_schema(value: &Value, schema: &Value) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    validate_schema_node(value, schema, "$", 0, &mut errors);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn load_manifest_if_present(
    canonical_root: &Path,
    canon_dir: &Path,
    rel_dir: &str,
    hidden_paths: &[String],
) -> Option<ProjectAppManifest> {
    let manifest_rel = format!("{rel_dir}/{APP_MANIFEST_FILE}");
    if check_rel_not_hidden(hidden_paths, &manifest_rel).is_err()
        || reject_symlinks_under_root(canonical_root, &manifest_rel).is_err()
    {
        return None;
    }
    read_capped_string(&canon_dir.join(APP_MANIFEST_FILE), 64 * 1024)
        .ok()
        .and_then(|raw| serde_json::from_str::<ProjectAppManifest>(&raw).ok())
}

/// Reads the shared JSON state for `.superviser/apps/<slug>/state.json` along with its current
/// optimistic revision (`rev`) and optional `state_schema`.
pub fn read_project_app_state_with_rev(
    root: &Path,
    hidden_paths: &[String],
    slug: &str,
) -> anyhow::Result<ProjectAppStateSnapshot> {
    let (canonical_root, canon_dir, rel_dir) =
        resolve_existing_app_dir(root, hidden_paths, slug)?;
    let state_rel = format!("{rel_dir}/{APP_STATE_FILE}");
    check_rel_not_hidden(hidden_paths, &state_rel)?;
    reject_symlinks_under_root(&canonical_root, &state_rel)?;
    let manifest = load_manifest_if_present(&canonical_root, &canon_dir, &rel_dir, hidden_paths);
    let rev = manifest.as_ref().map(|m| m.state_rev).unwrap_or(0);
    let state_schema = manifest.and_then(|m| m.state_schema);
    let state_path = canon_dir.join(APP_STATE_FILE);
    let state = if !state_path.exists() {
        json!({})
    } else {
        let canon_state = std::fs::canonicalize(&state_path)?;
        if !canon_state.starts_with(&canon_dir) || !canon_state.is_file() {
            bail!("App state path escapes app directory.");
        }
        let raw = read_capped_string(&canon_state, MAX_APP_STATE_BYTES)?;
        serde_json::from_str(&raw).with_context(|| format!("parsing {state_rel} as JSON"))?
    };
    Ok(ProjectAppStateSnapshot {
        rev,
        state,
        state_schema,
    })
}

/// Reads the shared JSON state for `.superviser/apps/<slug>/state.json`.
/// Returns an empty JSON object (`{}`) if `state.json` does not exist yet.
pub fn read_project_app_state(
    root: &Path,
    hidden_paths: &[String],
    slug: &str,
) -> anyhow::Result<Value> {
    Ok(read_project_app_state_with_rev(root, hidden_paths, slug)?.state)
}

/// Atomically writes shared JSON state for `.superviser/apps/<slug>/state.json`, validating against
/// any `state_schema` defined in `app.json` and enforcing optimistic concurrency when
/// `expected_rev` is provided. Returns the new monotonic revision number.
pub fn write_project_app_state_checked(
    root: &Path,
    hidden_paths: &[String],
    write_protected_paths: &[String],
    slug: &str,
    value: &Value,
    expected_rev: Option<u64>,
) -> anyhow::Result<u64> {
    let (canonical_root, canon_dir, rel_dir) =
        resolve_existing_app_dir(root, hidden_paths, slug)?;
    let state_rel = format!("{rel_dir}/{APP_STATE_FILE}");
    check_rel_writable(hidden_paths, write_protected_paths, &state_rel)?;
    reject_symlinks_under_root(&canonical_root, &state_rel)?;

    let manifest_rel = format!("{rel_dir}/{APP_MANIFEST_FILE}");
    let existing_manifest =
        load_manifest_if_present(&canonical_root, &canon_dir, &rel_dir, hidden_paths);
    let current_rev = existing_manifest.as_ref().map(|m| m.state_rev).unwrap_or(0);
    if let Some(exp) = expected_rev
        && exp != current_rev
    {
        bail!(
            "State revision conflict for workspace app `{slug}`: expected rev {exp}, current rev is {current_rev}. Re-read state before writing."
        );
    }
    if let Some(schema) = existing_manifest
        .as_ref()
        .and_then(|m| m.state_schema.as_ref())
        && let Err(errs) = validate_json_against_schema(value, schema)
    {
        bail!(
            "State for workspace app `{slug}` failed schema validation: {}",
            errs.join("; ")
        );
    }

    let serialized =
        serde_json::to_vec_pretty(value).context("serializing project app state JSON")?;
    if serialized.len() > MAX_APP_STATE_BYTES {
        bail!(
            "App state JSON ({} bytes) exceeds maximum allowed size of {} bytes.",
            serialized.len(),
            MAX_APP_STATE_BYTES
        );
    }
    let state_path = canon_dir.join(APP_STATE_FILE);
    atomic_write_bytes(&state_path, &serialized)?;

    let new_rev = current_rev.saturating_add(1);
    if let Some(mut manifest) = existing_manifest
        && check_rel_writable(hidden_paths, write_protected_paths, &manifest_rel).is_ok()
        && reject_symlinks_under_root(&canonical_root, &manifest_rel).is_ok()
    {
        manifest.state_rev = new_rev;
        manifest.updated_at = now_unix_secs();
        if let Ok(bytes) = serde_json::to_vec_pretty(&manifest) {
            let _ = atomic_write_bytes(&canon_dir.join(APP_MANIFEST_FILE), &bytes);
        }
    }
    Ok(new_rev)
}

/// Atomically writes shared JSON state for `.superviser/apps/<slug>/state.json`.
pub fn write_project_app_state(
    root: &Path,
    hidden_paths: &[String],
    write_protected_paths: &[String],
    slug: &str,
    value: &Value,
) -> anyhow::Result<()> {
    write_project_app_state_checked(
        root,
        hidden_paths,
        write_protected_paths,
        slug,
        value,
        None,
    )?;
    Ok(())
}

/// Creates or updates a sandboxed interactive workspace app in `.superviser/apps/<slug>/`.
pub fn create_project_app(
    root: &Path,
    hidden_paths: &[String],
    write_protected_paths: &[String],
    req: CreateProjectAppRequest,
) -> anyhow::Result<ProjectApp> {
    let slug = validate_app_slug(&req.slug)?.to_string();
    let name: String = req.name.trim().chars().take(MAX_NAME_CHARS).collect();
    if name.is_empty() {
        bail!("App name cannot be empty.");
    }
    let description: String = req
        .description
        .trim()
        .chars()
        .take(MAX_DESCRIPTION_CHARS)
        .collect();
    let entry = validate_app_entry(req.entry.as_deref().unwrap_or(DEFAULT_APP_ENTRY))?;
    if req.html.len() > MAX_APP_HTML_BYTES {
        bail!(
            "App HTML ({} bytes) exceeds maximum allowed size of {} bytes.",
            req.html.len(),
            MAX_APP_HTML_BYTES
        );
    }

    let canonical_root = std::fs::canonicalize(root)
        .with_context(|| format!("resolving project root {}", root.display()))?;
    let rel_dir = format!("{APPS_REL_DIR}/{slug}");
    let rel_manifest = format!("{rel_dir}/{APP_MANIFEST_FILE}");
    let rel_entry = format!("{rel_dir}/{entry}");
    let rel_state = format!("{rel_dir}/{APP_STATE_FILE}");

    check_rel_writable(hidden_paths, write_protected_paths, APPS_REL_DIR)?;
    check_rel_writable(hidden_paths, write_protected_paths, &rel_dir)?;
    check_rel_writable(hidden_paths, write_protected_paths, &rel_manifest)?;
    check_rel_writable(hidden_paths, write_protected_paths, &rel_entry)?;
    reject_symlinks_under_root(&canonical_root, &rel_entry)?;
    reject_symlinks_under_root(&canonical_root, &rel_manifest)?;

    let app_dir = canonical_root.join(&rel_dir);
    let already_exists = app_dir.exists();
    if !already_exists && list_project_apps(&canonical_root, hidden_paths).len() >= MAX_APPS_PER_PROJECT {
        bail!("Project already has the maximum of {MAX_APPS_PER_PROJECT} workspace apps.");
    }
    std::fs::create_dir_all(&app_dir)
        .with_context(|| format!("creating workspace app directory {}", app_dir.display()))?;
    let canon_dir = std::fs::canonicalize(&app_dir)?;
    if !canon_dir.starts_with(&canonical_root) {
        bail!("Workspace app directory escapes project root.");
    }

    let now = now_unix_secs();
    let existing_manifest = read_capped_string(&canon_dir.join(APP_MANIFEST_FILE), 64 * 1024)
        .ok()
        .and_then(|s| serde_json::from_str::<ProjectAppManifest>(&s).ok());
    let existing_created = existing_manifest
        .as_ref()
        .map(|m| m.created_at)
        .filter(|&ts| ts > 0);
    let existing_rev = existing_manifest.as_ref().map(|m| m.state_rev).unwrap_or(0);
    let effective_schema = match req.state_schema {
        Some(schema) => {
            if !schema.is_object() {
                bail!("`state_schema` must be a JSON Schema object.");
            }
            Some(schema)
        }
        None => existing_manifest.and_then(|m| m.state_schema),
    };

    let state_path = canon_dir.join(APP_STATE_FILE);
    let will_write_state = req
        .initial_state
        .as_ref()
        .is_some_and(|_| req.overwrite_state || !state_path.exists());
    if will_write_state
        && let (Some(state_val), Some(schema)) =
            (req.initial_state.as_ref(), effective_schema.as_ref())
        && let Err(errs) = validate_json_against_schema(state_val, schema)
    {
        bail!(
            "Initial state for workspace app `{slug}` failed schema validation: {}",
            errs.join("; ")
        );
    }
    let pending_state_bytes = if will_write_state
        && let Some(ref state_val) = req.initial_state
    {
        check_rel_writable(hidden_paths, write_protected_paths, &rel_state)?;
        reject_symlinks_under_root(&canonical_root, &rel_state)?;
        let state_bytes = serde_json::to_vec_pretty(state_val)?;
        if state_bytes.len() > MAX_APP_STATE_BYTES {
            bail!("Initial app state exceeds maximum allowed size of {MAX_APP_STATE_BYTES} bytes.");
        }
        Some(state_bytes)
    } else {
        None
    };

    let next_rev = if will_write_state {
        existing_rev.saturating_add(1)
    } else {
        existing_rev
    };
    let manifest = ProjectAppManifest {
        name,
        description,
        entry: entry.clone(),
        created_at: existing_created.unwrap_or(now),
        updated_at: now,
        state_rev: next_rev,
        state_schema: effective_schema,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    atomic_write_bytes(&canon_dir.join(APP_MANIFEST_FILE), &manifest_bytes)?;
    atomic_write_bytes(&canon_dir.join(&entry), req.html.as_bytes())?;

    if let Some(state_bytes) = pending_state_bytes {
        atomic_write_bytes(&state_path, &state_bytes)?;
    }

    get_project_app(&canonical_root, hidden_paths, &slug)
}

/// Deletes a workspace app directory `.superviser/apps/<slug>/` safely.
pub fn delete_project_app(
    root: &Path,
    hidden_paths: &[String],
    write_protected_paths: &[String],
    slug: &str,
) -> anyhow::Result<()> {
    let (canonical_root, canon_dir, rel_dir) =
        resolve_existing_app_dir(root, hidden_paths, slug)?;
    check_rel_writable(hidden_paths, write_protected_paths, &rel_dir)?;
    let expected_parent = std::fs::canonicalize(canonical_root.join(APPS_REL_DIR))?;
    if canon_dir.parent() != Some(expected_parent.as_path()) {
        bail!("Refusing to delete unexpected directory outside {APPS_REL_DIR}.");
    }
    std::fs::remove_dir_all(&canon_dir)
        .with_context(|| format!("deleting workspace app `{slug}`"))?;
    Ok(())
}

/// Entropy [`ToolProvider`] exposing sandboxed interactive workspace app tools to the built-in
/// agent while honoring project `hidden_paths`, `write_protected_paths`, `Approvals`, and Plan mode.
pub struct ProjectAppToolProvider {
    project: Project,
    bus: EventBus,
    read_only: bool,
}

impl ProjectAppToolProvider {
    pub fn new(project: Project, bus: EventBus, read_only: bool) -> Self {
        Self {
            project,
            bus,
            read_only,
        }
    }

    pub fn prompt_guidance(&self) -> String {
        if self.read_only {
            "\n\n## Workspace Apps\n\
             Inspect existing sandboxed interactive apps in `.superviser/apps/` with `project_app_list` and read their shared user state with `project_app_state_read`."
                .to_string()
        } else {
            "\n\n## Workspace Apps\n\
             When the user asks for an interactive workspace tool, tracker, checklist, Kanban board, calculator, or mini-app, create a self-contained HTML/CSS/JS app with `project_app_create` (stored in `.superviser/apps/<slug>/` and opened live in the sandboxed Preview panel).\n\
             Inside app scripts, use `await window.superviserApp.getState()` and `await window.superviserApp.setState(obj)` to persist JSON state shared with you, and `window.addEventListener('superviser-app-state', handler)` to refresh when you call `project_app_state_write`. Call `project_app_state_read` to inspect edits the user made in the app."
                .to_string()
        }
    }
}

impl ToolProvider for ProjectAppToolProvider {
    fn definitions(&self) -> Vec<Value> {
        let mut defs = vec![
            json!({
                "type": "function",
                "function": {
                    "name": TOOL_PROJECT_APP_LIST,
                    "description": "List sandboxed interactive workspace apps stored in `.superviser/apps/` for this project, including their slugs, titles, descriptions, and whether they have shared `state.json` data.",
                    "parameters": {
                        "type": "object",
                        "properties": {},
                        "required": []
                    }
                }
            }),
            json!({
                "type": "function",
                "function": {
                    "name": TOOL_PROJECT_APP_STATE_READ,
                    "description": "Read the shared JSON state (`.superviser/apps/<slug>/state.json`) of an interactive workspace app so you can see changes the user made in the UI.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "slug": {
                                "type": "string",
                                "description": "App slug under `.superviser/apps/<slug>/`."
                            }
                        },
                        "required": ["slug"]
                    }
                }
            }),
        ];

        if !self.read_only {
            defs.push(json!({
                "type": "function",
                "function": {
                    "name": TOOL_PROJECT_APP_CREATE,
                    "description": "Create or update a sandboxed interactive HTML/CSS/JS workspace app in `.superviser/apps/<slug>/` and open it live in the Preview panel. The app runs with `window.superviserApp.getState()` / `setState(obj)` backed by shared `state.json`.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "slug": {
                                "type": "string",
                                "description": "Lowercase identifier (a-z, 0-9, -, _), e.g. 'release-checklist'. Derived from `name` if omitted."
                            },
                            "name": {
                                "type": "string",
                                "description": "Human-friendly app title shown in the Preview panel."
                            },
                            "description": {
                                "type": "string",
                                "description": "Short 1-line description of what the app does."
                            },
                            "html": {
                                "type": "string",
                                "description": "Complete self-contained HTML document (inline CSS & JS recommended; external CDNs are blocked by sandbox CSP)."
                            },
                            "initial_state": {
                                "type": "object",
                                "description": "Optional initial JSON object written to `state.json` (by default only written if `state.json` does not already exist)."
                            },
                            "state_schema": {
                                "type": "object",
                                "description": "Optional JSON Schema object (`type`, `required`, `properties`, `items`, `enum`, etc.) enforced on every `state.json` write so neither the UI nor an agent can corrupt app state."
                            },
                            "overwrite_state": {
                                "type": "boolean",
                                "description": "When true, replaces any existing `state.json` with `initial_state` (default false)."
                            },
                            "open": {
                                "type": "boolean",
                                "description": "When true (default), opens the app immediately in the Preview panel."
                            }
                        },
                        "required": ["name", "html"]
                    }
                }
            }));

            defs.push(json!({
                "type": "function",
                "function": {
                    "name": TOOL_PROJECT_APP_STATE_WRITE,
                    "description": "Update an interactive workspace app's shared `state.json` and notify the live Preview WebView to refresh.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "slug": {
                                "type": "string",
                                "description": "App slug under `.superviser/apps/<slug>/`."
                            },
                            "state": {
                                "type": "object",
                                "description": "JSON object to write or shallow-merge into `state.json`."
                            },
                            "merge": {
                                "type": "boolean",
                                "description": "When true (default), merges top-level keys into existing `state.json`; when false, replaces the entire state."
                            },
                            "expected_rev": {
                                "type": "integer",
                                "description": "Optional optimistic revision from `project_app_state_read`. When provided, the write fails with a conflict error if the user modified state in the Preview panel in the meantime."
                            }
                        },
                        "required": ["slug", "state"]
                    }
                }
            }));
        }

        defs
    }

    fn handles(&self, name: &str) -> bool {
        match name {
            TOOL_PROJECT_APP_LIST | TOOL_PROJECT_APP_STATE_READ => true,
            TOOL_PROJECT_APP_CREATE | TOOL_PROJECT_APP_STATE_WRITE => !self.read_only,
            _ => false,
        }
    }

    fn needs_approval(&self, name: &str, policy: ApprovalPolicy) -> bool {
        matches!(name, TOOL_PROJECT_APP_CREATE | TOOL_PROJECT_APP_STATE_WRITE)
            && policy == ApprovalPolicy::Everything
    }

    fn replay_policy(&self, name: &str) -> entropy::ReplayPolicy {
        match name {
            TOOL_PROJECT_APP_LIST | TOOL_PROJECT_APP_STATE_READ => entropy::ReplayPolicy::Safe,
            _ => entropy::ReplayPolicy::Unsafe,
        }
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
        let read_only = self.read_only;

        Box::pin(async move {
            let args = match parsed_args {
                Ok(v) => v,
                Err(e) => return format!("Error: {e:#}"),
            };
            tokio::task::spawn_blocking(move || {
                let res = match name.as_str() {
                    TOOL_PROJECT_APP_LIST => exec_list(&project),
                    TOOL_PROJECT_APP_STATE_READ => exec_state_read(&project, &args),
                    TOOL_PROJECT_APP_CREATE if !read_only => exec_create(&project, &bus, &args),
                    TOOL_PROJECT_APP_STATE_WRITE if !read_only => {
                        exec_state_write(&project, &bus, &args)
                    }
                    _ => Err(anyhow::anyhow!("Tool `{name}` is not available in this mode.")),
                };
                match res {
                    Ok(out) => out,
                    Err(e) => format!("Error: {e:#}"),
                }
            })
            .await
            .unwrap_or_else(|e| format!("Error: workspace app task failed: {e}"))
        })
    }
}

fn exec_list(project: &Project) -> anyhow::Result<String> {
    let apps = list_project_apps(project.main(), &project.hidden_paths);
    if apps.is_empty() {
        return Ok("No workspace apps found in `.superviser/apps/`.".to_string());
    }
    let mut out = format!("Workspace apps ({}):\n", apps.len());
    for app in apps {
        let state_badge = if app.has_state { " [shared state]" } else { "" };
        if app.description.is_empty() {
            out.push_str(&format!(
                "- `{}` — **{}** (`{}`){state_badge}\n",
                app.slug, app.name, app.rel_entry_path
            ));
        } else {
            out.push_str(&format!(
                "- `{}` — **{}** (`{}`){state_badge}: {}\n",
                app.slug, app.name, app.rel_entry_path, app.description
            ));
        }
    }
    Ok(out)
}

fn exec_state_read(project: &Project, args: &Value) -> anyhow::Result<String> {
    let slug = args
        .get("slug")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("`slug` is required."))?;
    let snap = read_project_app_state_with_rev(project.main(), &project.hidden_paths, slug)?;
    let pretty = serde_json::to_string_pretty(&snap.state)?;
    let schema_note = if snap.state_schema.is_some() {
        " [schema-validated]"
    } else {
        ""
    };
    Ok(format!(
        "State for workspace app `{slug}` (rev {}){schema_note}:\n```json\n{pretty}\n```",
        snap.rev
    ))
}

fn exec_create(project: &Project, bus: &EventBus, args: &Value) -> anyhow::Result<String> {
    let name = args
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("`name` is required."))?
        .to_string();
    let slug = match args
        .get("slug")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => validate_app_slug(raw)?.to_string(),
        None => slugify_app_name(&name)
            .ok_or_else(|| anyhow::anyhow!("Could not derive a valid slug from `{name}`; pass `slug` explicitly."))?,
    };
    let description = args
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let html = args
        .get("html")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("`html` is required."))?
        .to_string();
    let initial_state = args.get("initial_state").cloned().filter(|v| !v.is_null());
    let state_schema = args.get("state_schema").cloned().filter(|v| !v.is_null());
    let overwrite_state = args
        .get("overwrite_state")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let open = args.get("open").and_then(|v| v.as_bool()).unwrap_or(true);

    let app = create_project_app(
        project.main(),
        &project.hidden_paths,
        &project.write_protected_paths,
        CreateProjectAppRequest {
            slug: slug.clone(),
            name,
            description,
            entry: None,
            html,
            initial_state,
            state_schema,
            overwrite_state,
        },
    )?;

    bus.emit(AppEvent::ProjectApp(ProjectAppEvent::Created {
        project_id: project.id.clone(),
        slug: app.slug.clone(),
        open,
    }));

    Ok(format!(
        "Saved workspace app **{}** (`{}`) at `{}`{}.",
        app.name,
        app.slug,
        app.rel_entry_path,
        if open {
            " and opened it in the Preview panel"
        } else {
            ""
        }
    ))
}

fn exec_state_write(project: &Project, bus: &EventBus, args: &Value) -> anyhow::Result<String> {
    let slug = args
        .get("slug")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("`slug` is required."))?;
    let slug = validate_app_slug(slug)?.to_string();
    let incoming = args
        .get("state")
        .ok_or_else(|| anyhow::anyhow!("`state` is required."))?;
    let merge = args.get("merge").and_then(|v| v.as_bool()).unwrap_or(true);
    let expected_rev = args.get("expected_rev").and_then(|v| v.as_u64());

    let next = if merge {
        let mut current = read_project_app_state(project.main(), &project.hidden_paths, &slug)?;
        match (&mut current, incoming) {
            (Value::Object(cur_map), Value::Object(inc_map)) => {
                for (k, v) in inc_map {
                    cur_map.insert(k.clone(), v.clone());
                }
                current
            }
            _ => incoming.clone(),
        }
    } else {
        incoming.clone()
    };

    let new_rev = write_project_app_state_checked(
        project.main(),
        &project.hidden_paths,
        &project.write_protected_paths,
        &slug,
        &next,
        expected_rev,
    )?;

    bus.emit(AppEvent::ProjectApp(ProjectAppEvent::StateUpdated {
        project_id: project.id.clone(),
        slug: slug.clone(),
        source: ProjectAppStateSource::Agent,
    }));

    Ok(format!(
        "Updated shared state for workspace app `{slug}` (rev {new_rev}) and notified the Preview panel."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_project_dir(label: &str) -> PathBuf {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "superviser-project-apps-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validates_slugs_and_entries() {
        assert!(validate_app_slug("release-checklist").is_ok());
        assert!(validate_app_slug("api_tester_2").is_ok());
        assert!(validate_app_slug("").is_err());
        assert!(validate_app_slug("Release").is_err());
        assert!(validate_app_slug("../escape").is_err());
        assert!(validate_app_slug(".hidden").is_err());
        assert!(validate_app_slug("a/b").is_err());

        assert_eq!(slugify_app_name("Release Checklist v2!").as_deref(), Some("release-checklist-v2"));
        assert_eq!(
            extract_app_slug_from_rel_path(".superviser/apps/kanban/index.html").as_deref(),
            Some("kanban")
        );
        assert_eq!(extract_app_slug_from_rel_path("index.html"), None);
        assert_eq!(extract_app_slug_from_rel_path(".superviser/apps/../evil/index.html"), None);

        assert!(validate_app_entry("index.html").is_ok());
        assert!(validate_app_entry("ui/app.html").is_ok());
        assert!(validate_app_entry("../evil.html").is_err());
        assert!(validate_app_entry("script.js").is_err());
    }

    #[test]
    fn create_list_state_roundtrip_and_delete() {
        let dir = temp_project_dir("roundtrip");
        let app = create_project_app(
            &dir,
            &[],
            &[],
            CreateProjectAppRequest {
                slug: "release-checklist".into(),
                name: "Release Checklist".into(),
                description: "Track release items".into(),
                entry: None,
                html: "<!doctype html><h1>Checklist</h1>".into(),
                initial_state: Some(json!({"items": [{"title": "Tag release", "done": false}]})),
                state_schema: None,
                overwrite_state: false,
            },
        )
        .unwrap();

        assert_eq!(app.slug, "release-checklist");
        assert_eq!(app.rel_entry_path, ".superviser/apps/release-checklist/index.html");
        assert!(app.has_state);

        let listed = list_project_apps(&dir, &[]);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "Release Checklist");

        let state = read_project_app_state(&dir, &[], "release-checklist").unwrap();
        assert_eq!(state["items"][0]["done"], json!(false));

        // Updating HTML without overwrite_state preserves live user state.
        create_project_app(
            &dir,
            &[],
            &[],
            CreateProjectAppRequest {
                slug: "release-checklist".into(),
                name: "Release Checklist v2".into(),
                description: "Updated UI".into(),
                entry: None,
                html: "<!doctype html><h1>Checklist v2</h1>".into(),
                initial_state: Some(json!({"items": []})),
                state_schema: None,
                overwrite_state: false,
            },
        )
        .unwrap();
        let preserved = read_project_app_state(&dir, &[], "release-checklist").unwrap();
        assert_eq!(preserved["items"].as_array().unwrap().len(), 1);

        // Explicit state write updates disk atomically.
        write_project_app_state(
            &dir,
            &[],
            &[],
            "release-checklist",
            &json!({"items": [{"title": "Tag release", "done": true}]}),
        )
        .unwrap();
        let updated = read_project_app_state(&dir, &[], "release-checklist").unwrap();
        assert_eq!(updated["items"][0]["done"], json!(true));

        delete_project_app(&dir, &[], &[], "release-checklist").unwrap();
        assert!(list_project_apps(&dir, &[]).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_hidden_paths_and_write_protection() {
        let dir = temp_project_dir("privacy");
        let hidden = vec![".superviser/".to_string()];
        let err = create_project_app(
            &dir,
            &hidden,
            &[],
            CreateProjectAppRequest {
                slug: "board".into(),
                name: "Board".into(),
                description: String::new(),
                entry: None,
                html: "<h1>Hi</h1>".into(),
                initial_state: None,
                state_schema: None,
                overwrite_state: false,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("hidden path rule"));

        let created = create_project_app(
            &dir,
            &[],
            &[],
            CreateProjectAppRequest {
                slug: "board".into(),
                name: "Board".into(),
                description: String::new(),
                entry: None,
                html: "<h1>Hi</h1>".into(),
                initial_state: None,
                state_schema: None,
                overwrite_state: false,
            },
        )
        .unwrap();
        assert_eq!(created.slug, "board");

        let protected = vec![".superviser/apps/board/state.json".to_string()];
        let err = write_project_app_state(&dir, &[], &protected, "board", &json!({"a": 1}))
            .unwrap_err();
        assert!(err.to_string().contains("write-protected"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape_in_state_json() {
        let dir = temp_project_dir("symlink");
        let outside = temp_project_dir("outside");
        let secret = outside.join("secret.json");
        std::fs::write(&secret, r#"{"secret": true}"#).unwrap();

        create_project_app(
            &dir,
            &[],
            &[],
            CreateProjectAppRequest {
                slug: "notes".into(),
                name: "Notes".into(),
                description: String::new(),
                entry: None,
                html: "<h1>Notes</h1>".into(),
                initial_state: None,
                state_schema: None,
                overwrite_state: false,
            },
        )
        .unwrap();

        std::os::unix::fs::symlink(
            &secret,
            dir.join(".superviser/apps/notes/state.json"),
        )
        .unwrap();

        assert!(read_project_app_state(&dir, &[], "notes").is_err());
        assert!(write_project_app_state(&dir, &[], &[], "notes", &json!({"x": 1})).is_err());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn enforces_optimistic_revisions_and_json_schema_validation() {
        let dir = temp_project_dir("schema-rev");
        let schema = json!({
            "type": "object",
            "required": ["items"],
            "additionalProperties": false,
            "properties": {
                "items": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["title", "done"],
                        "properties": {
                            "title": { "type": "string", "minLength": 1 },
                            "done": { "type": "boolean" },
                            "priority": { "type": "string", "enum": ["low", "high"] }
                        }
                    }
                }
            }
        });

        // Initial state violating schema is rejected before creating broken state.
        let bad_init = create_project_app(
            &dir,
            &[],
            &[],
            CreateProjectAppRequest {
                slug: "tasks".into(),
                name: "Tasks".into(),
                description: String::new(),
                entry: None,
                html: "<h1>Tasks</h1>".into(),
                initial_state: Some(json!({"wrong": 1})),
                state_schema: Some(schema.clone()),
                overwrite_state: false,
            },
        );
        assert!(bad_init.is_err());

        // Valid initial state creates rev 1.
        let created = create_project_app(
            &dir,
            &[],
            &[],
            CreateProjectAppRequest {
                slug: "tasks".into(),
                name: "Tasks".into(),
                description: String::new(),
                entry: None,
                html: "<h1>Tasks</h1>".into(),
                initial_state: Some(json!({"items": [{"title": "Ship", "done": false, "priority": "high"}]})),
                state_schema: Some(schema),
                overwrite_state: false,
            },
        )
        .unwrap();
        assert_eq!(created.state_rev, 1);
        assert!(created.has_schema);

        let snap = read_project_app_state_with_rev(&dir, &[], "tasks").unwrap();
        assert_eq!(snap.rev, 1);

        // Stale expected_rev fails with a clear conflict error.
        let conflict = write_project_app_state_checked(
            &dir,
            &[],
            &[],
            "tasks",
            &json!({"items": []}),
            Some(0),
        )
        .unwrap_err();
        assert!(conflict.to_string().contains("revision conflict"), "{conflict:#}");

        // Schema violation fails and leaves rev at 1.
        let bad_write = write_project_app_state_checked(
            &dir,
            &[],
            &[],
            "tasks",
            &json!({"items": [{"title": "", "done": "nope", "priority": "urgent"}]}),
            Some(1),
        )
        .unwrap_err();
        assert!(bad_write.to_string().contains("schema validation"), "{bad_write:#}");
        assert_eq!(read_project_app_state_with_rev(&dir, &[], "tasks").unwrap().rev, 1);

        // Matching expected_rev + valid payload advances rev to 2.
        let rev2 = write_project_app_state_checked(
            &dir,
            &[],
            &[],
            "tasks",
            &json!({"items": [{"title": "Ship", "done": true, "priority": "low"}]}),
            Some(1),
        )
        .unwrap();
        assert_eq!(rev2, 2);
        assert_eq!(read_project_app_state_with_rev(&dir, &[], "tasks").unwrap().rev, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
