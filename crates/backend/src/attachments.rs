//! Image attachments shared by native GPUI, Tauri web UI, OpenCode ACP, and the built-in agent.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use superviser_core::project::Project;
use superviser_core::sandbox::Isolation;

/// Maximum size of a single attached image (20 MiB).
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
/// Maximum number of images attached to one message.
pub const MAX_IMAGES_PER_MESSAGE: usize = 8;
/// Prefix used for auto-appended image file path metadata notes so UIs can keep chat bubbles clean.
pub const IMAGE_PATHS_HEADER: &str = "[Attached image file paths]";

/// An image attached to a chat message (dragged & dropped, pasted from clipboard, or picked).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageAttachment {
    /// Human-readable file or paste label (e.g. `"screenshot.png"`, `"Pasted image"`).
    pub name: String,
    /// Canonical MIME type (e.g. `"image/png"`, `"image/jpeg"`, `"image/webp"`, `"image/gif"`).
    pub mime_type: String,
    /// Standard base64-encoded image bytes (without a `data:...;base64,` prefix).
    pub data_base64: String,
    /// Original byte length of the image (optional in incoming JSON payloads).
    #[serde(default)]
    pub size_bytes: usize,
    /// Original local filesystem path when dragged & dropped or picked from disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
}

impl ImageAttachment {
    /// Validates and base64-encodes raw image bytes into an attachment.
    pub fn from_bytes(name: String, mime_type: &str, bytes: &[u8]) -> anyhow::Result<Self> {
        if bytes.is_empty() {
            bail!("{name} is empty");
        }
        if bytes.len() > MAX_IMAGE_BYTES {
            bail!(
                "{name} is too large ({} — max {} MB)",
                format_bytes(bytes.len()),
                MAX_IMAGE_BYTES / (1024 * 1024)
            );
        }
        let detected = detect_mime_from_bytes(bytes)
            .with_context(|| format!("{name} does not contain a supported image format"))?;
        if !mime_type.trim().is_empty() {
            let declared = normalize_mime(mime_type)
                .with_context(|| format!("{name} has unsupported image format ({mime_type})"))?;
            if declared != detected {
                bail!("{name} declared {mime_type} but image bytes are {detected}");
            }
        }
        Ok(Self {
            name,
            mime_type: detected.to_string(),
            data_base64: BASE64.encode(bytes),
            size_bytes: bytes.len(),
            source_path: None,
        })
    }

    /// Reads an image file from disk, validates its type & size, and encodes it (keeping its path).
    pub fn from_path(path: &Path) -> anyhow::Result<Self> {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("image")
            .to_string();
        let meta = std::fs::metadata(path)
            .with_context(|| format!("could not read {}", path.display()))?;
        if !meta.is_file() {
            bail!("{name} is not a file");
        }
        if meta.len() > MAX_IMAGE_BYTES as u64 {
            bail!(
                "{name} is too large ({} — max {} MB)",
                format_bytes(meta.len().min(usize::MAX as u64) as usize),
                MAX_IMAGE_BYTES / (1024 * 1024)
            );
        }
        let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_IMAGE_BYTES));
        {
            use std::io::Read;
            let file = std::fs::File::open(path)
                .with_context(|| format!("could not read {}", path.display()))?;
            file.take(MAX_IMAGE_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .with_context(|| format!("could not read {}", path.display()))?;
        }
        if bytes.len() > MAX_IMAGE_BYTES {
            bail!(
                "{name} is too large (max {} MB)",
                MAX_IMAGE_BYTES / (1024 * 1024)
            );
        }
        let detected = superviser_docs::detect_image_mime(&bytes).with_context(|| {
            format!(
                "{name} is not a supported image (PNG, JPEG, WebP, GIF, BMP, TIFF, AVIF, JPEG XL)"
            )
        })?;
        // Transcode AVIF and JPEG XL to PNG for GPUI thumbnails and vision-model compatibility
        // while keeping `source_path` pointing at the original file for `inspect_image`.
        let mut att = if matches!(detected, "image/avif" | "image/jxl") {
            let png = superviser_docs::transcode_image_to_png(&bytes)
                .with_context(|| format!("decoding {detected} image {name}"))?;
            Self::from_bytes(name, "image/png", &png)?
        } else {
            Self::from_bytes(name, detected, &bytes)?
        };
        let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        att.source_path = Some(resolved.display().to_string());
        Ok(att)
    }

    /// Decodes the base64 payload back into raw bytes (e.g. to render a preview thumbnail).
    pub fn decode_bytes(&self) -> anyhow::Result<Vec<u8>> {
        BASE64
            .decode(self.data_base64.trim())
            .context("invalid base64 image data")
    }

    /// Formats as an RFC 2397 `data:` URI for OpenAI multimodal `image_url` payloads.
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime_type, self.data_base64)
    }

    /// Parses a `data:image/...;base64,...` URI back into an [`ImageAttachment`].
    pub fn from_data_url(name: String, url: &str) -> Option<Self> {
        let rest = url.strip_prefix("data:")?;
        let (header, data) = rest.split_once(',')?;
        let mime_raw = header.strip_suffix(";base64")?;
        let mime = normalize_mime(mime_raw)?;
        let trimmed = data.trim();
        let approx_bytes = (trimmed.len().saturating_mul(3)) / 4;
        if approx_bytes > MAX_IMAGE_BYTES + 64 {
            return None;
        }
        let decoded = BASE64.decode(trimmed).ok()?;
        if decoded.is_empty() || decoded.len() > MAX_IMAGE_BYTES {
            return None;
        }
        let detected = detect_mime_from_bytes(&decoded)?;
        if detected != mime {
            return None;
        }
        Some(Self {
            name,
            mime_type: detected.to_string(),
            data_base64: trimmed.to_string(),
            size_bytes: decoded.len(),
            source_path: None,
        })
    }

    /// Validates an attachment received from a UI frontend (e.g. Tauri IPC).
    pub fn validate(&self) -> anyhow::Result<()> {
        let declared = normalize_mime(&self.mime_type)
            .with_context(|| format!("unsupported image MIME type: {}", self.mime_type))?;
        let trimmed = self.data_base64.trim();
        if trimmed.is_empty() {
            bail!("{} has no image data", self.name);
        }
        let approx_bytes = trimmed.len().saturating_mul(3) / 4;
        if approx_bytes > MAX_IMAGE_BYTES + 64 {
            bail!("{} exceeds the {} MB limit", self.name, MAX_IMAGE_BYTES / (1024 * 1024));
        }
        let decoded = BASE64
            .decode(trimmed)
            .with_context(|| format!("{} has invalid base64 image data", self.name))?;
        if decoded.is_empty() {
            bail!("{} has no image data", self.name);
        }
        if decoded.len() > MAX_IMAGE_BYTES {
            bail!("{} exceeds the {} MB limit", self.name, MAX_IMAGE_BYTES / (1024 * 1024));
        }
        let detected = detect_mime_from_bytes(&decoded)
            .with_context(|| format!("{} does not contain a supported image format", self.name))?;
        if declared != detected || self.mime_type != detected {
            bail!(
                "{} MIME type `{}` does not match detected image format `{detected}`",
                self.name,
                self.mime_type
            );
        }
        Ok(())
    }

    /// Optionally downscales oversized PNG/JPEG/WebP/GIF attachments (applying EXIF orientation
    /// before resizing) using Entropy's `maybe_resize_image_bytes`. Images already within
    /// `max_dimension` (and 10 MiB) or unsupported for resizing (BMP/TIFF) are returned untouched
    /// with zero re-encoding loss, preserving `name` and `source_path`.
    pub fn maybe_resize(
        &self,
        max_dimension: Option<u32>,
    ) -> anyhow::Result<(Self, Option<(u32, u32)>)> {
        let Some(max_dim) = max_dimension else {
            return Ok((self.clone(), None));
        };
        if !matches!(
            self.mime_type.as_str(),
            "image/png" | "image/jpeg" | "image/webp" | "image/gif"
        ) {
            return Ok((self.clone(), None));
        }
        let raw = self.decode_bytes()?;
        let processed = entropy::maybe_resize_image_bytes(&self.name, &raw, Some(max_dim))?;
        if processed.resized_from.is_none()
            && processed.mime == self.mime_type
            && processed.bytes.len() == raw.len()
        {
            return Ok((self.clone(), None));
        }
        Ok((
            Self {
                name: self.name.clone(),
                mime_type: processed.mime.to_string(),
                data_base64: BASE64.encode(&processed.bytes),
                size_bytes: processed.bytes.len(),
                source_path: self.source_path.clone(),
            },
            processed.resized_from,
        ))
    }
}

/// Applies [`ImageAttachment::maybe_resize`] across a slice of attachments, returning the
/// processed attachments ready to send to local or ACP vision models.
pub fn resize_images(
    images: &[ImageAttachment],
    max_dimension: Option<u32>,
) -> anyhow::Result<Vec<ImageAttachment>> {
    if images.is_empty() || max_dimension.is_none() {
        return Ok(images.to_vec());
    }
    let mut out = Vec::with_capacity(images.len());
    for img in images {
        let (processed, resized_from) = img.maybe_resize(max_dimension)?;
        if let Some((orig_w, orig_h)) = resized_from {
            tracing::debug!(
                "auto-resized attached image `{}` from {}x{} (max_dim={:?}, {} bytes)",
                processed.name,
                orig_w,
                orig_h,
                max_dimension,
                processed.size_bytes
            );
        }
        out.push(processed);
    }
    Ok(out)
}

/// Canonicalizes supported image MIME types (`image/jpg` -> `image/jpeg`, etc.).
pub fn normalize_mime(mime: &str) -> Option<&'static str> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/webp" => Some("image/webp"),
        "image/gif" => Some("image/gif"),
        "image/bmp" | "image/x-ms-bmp" => Some("image/bmp"),
        "image/tiff" | "image/tif" => Some("image/tiff"),
        _ => None,
    }
}

/// Infers an image MIME type from a file path's extension.
pub fn mime_from_extension(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "bmp" => Some("image/bmp"),
        "tif" | "tiff" => Some("image/tiff"),
        "avif" => Some("image/avif"),
        "jxl" => Some("image/jxl"),
        _ => None,
    }
}

/// Whether `path` has a supported image file extension (for drag-and-drop / paste filtering).
pub fn is_supported_image_path(path: &Path) -> bool {
    mime_from_extension(path).is_some()
}

/// Infers an image MIME type from leading magic bytes.
pub fn detect_mime_from_bytes(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 2 && &bytes[..2] == b"BM" {
        return Some("image/bmp");
    }
    if bytes.len() >= 4
        && (bytes[..4] == [b'I', b'I', 0x2A, 0x00] || bytes[..4] == [b'M', b'M', 0x00, 0x2A])
    {
        return Some("image/tiff");
    }
    None
}

/// Returns the workspace-relative forward-slash path if `source_path` is strictly inside `project_root`.
pub fn project_relative_image_path(source_path: &str, project_root: &Path) -> Option<String> {
    let raw = source_path.trim();
    if raw.is_empty() {
        return None;
    }
    let main = std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let path = std::fs::canonicalize(raw).unwrap_or_else(|_| PathBuf::from(raw));
    let rel = path.strip_prefix(&main).ok()?;
    if rel
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    (!rel_str.is_empty()).then_some(rel_str)
}

fn extension_for_mime(mime_type: &str) -> &'static str {
    match mime_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        _ => "png",
    }
}

fn sanitize_asset_stem(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "image".to_string()
    } else {
        trimmed
    }
}

/// Safely resolves `<project_root>/assets`, rejecting any symlinked `assets/` directory or path
/// escaping `project_root`.
fn resolve_safe_assets_dir(project_root: &Path) -> anyhow::Result<(PathBuf, PathBuf)> {
    let canon_root = std::fs::canonicalize(project_root)
        .with_context(|| format!("locating project root {}", project_root.display()))?;
    let assets_dir = canon_root.join("assets");
    if let Ok(a_meta) = std::fs::symlink_metadata(&assets_dir)
        && a_meta.file_type().is_symlink()
    {
        bail!("Refusing to copy image into symlinked assets/ folder.");
    }
    std::fs::create_dir_all(&assets_dir)
        .with_context(|| format!("could not create {}", assets_dir.display()))?;
    let canon_assets = std::fs::canonicalize(&assets_dir)
        .with_context(|| format!("resolving {}", assets_dir.display()))?;
    if !canon_assets.starts_with(&canon_root) {
        bail!("Refusing to copy image outside project workspace.");
    }
    Ok((canon_root, canon_assets))
}

/// Atomically creates a non-existing file inside `canon_assets` using `O_CREAT | O_EXCL` so a
/// concurrent symlink or file race cannot overwrite or redirect writes.
fn create_unique_asset_file(
    canon_assets: &Path,
    stem: &str,
    ext: &str,
) -> anyhow::Result<(PathBuf, std::fs::File)> {
    let mut suffix = 1u32;
    loop {
        let filename = if suffix == 1 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem}-{suffix}.{ext}")
        };
        let dest = canon_assets.join(filename);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
        {
            Ok(file) => return Ok((dest, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                suffix = suffix
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("too many colliding asset files for {stem}.{ext}"))?;
            }
            Err(e) => {
                return Err(e).with_context(|| format!("could not create {}", dest.display()));
            }
        }
    }
}

fn validated_image_extension(path: &Path, detected_mime: &str) -> String {
    let candidate = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| {
            matches!(
                e.as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "tif" | "tiff" | "avif" | "jxl"
            )
        });
    candidate.unwrap_or_else(|| match detected_mime {
        "image/avif" => "avif".to_string(),
        "image/jxl" => "jxl".to_string(),
        other => extension_for_mime(other).to_string(),
    })
}

/// Collision-safely copies an attached image (from `source_path` on disk or its base64 bytes for
/// clipboard pastes) into `<project_root>/assets/` so sandboxed agents and slide decks can access it.
/// If the image is already inside `project_root`, returns the existing path without duplicating it.
pub fn copy_image_into_project(
    attachment: &ImageAttachment,
    project_root: &Path,
) -> anyhow::Result<(PathBuf, String)> {
    use std::io::Write as _;

    if let Some(src_raw) = attachment
        .source_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let src_path = Path::new(src_raw);
        if src_path.is_file() {
            return copy_image_path_into_project(src_path, project_root);
        }
    }

    let bytes = BASE64
        .decode(attachment.data_base64.trim())
        .with_context(|| format!("{} has invalid image data", attachment.name))?;
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        bail!(
            "{} exceeds the {} MiB image size limit (or is empty).",
            attachment.name,
            MAX_IMAGE_BYTES / (1024 * 1024)
        );
    }
    let detected_mime = superviser_docs::detect_image_mime(&bytes).ok_or_else(|| {
        anyhow::anyhow!(
            "{} does not have a recognized image file signature.",
            attachment.name
        )
    })?;

    let (canon_root, canon_assets) = resolve_safe_assets_dir(project_root)?;
    let name_path = Path::new(&attachment.name);
    let stem = sanitize_asset_stem(
        name_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("image"),
    );
    let ext = validated_image_extension(name_path, detected_mime);
    let (dest, mut out_file) = create_unique_asset_file(&canon_assets, &stem, &ext)?;
    if let Err(e) = out_file.write_all(&bytes) {
        let _ = std::fs::remove_file(&dest);
        return Err(e).with_context(|| format!("could not write {}", dest.display()));
    }

    let rel = dest
        .strip_prefix(&canon_root)
        .unwrap_or(&dest)
        .to_string_lossy()
        .replace('\\', "/");
    Ok((dest, rel))
}

/// Collision-safely copies a local image file on disk into `<project_root>/assets/` so slide decks
/// and sandboxed agents can reference it via a workspace-relative path.
///
/// - Rejects non-files, oversized files (> 20 MiB), and files whose extension or magic bytes do
///   not match a supported image format.
/// - If `source_path` is already strictly inside `project_root` (and not an escaping symlink),
///   returns the existing path without duplicating it.
pub fn copy_image_path_into_project(
    source_path: &Path,
    project_root: &Path,
) -> anyhow::Result<(PathBuf, String)> {
    use std::io::{Read as _, Write as _};

    if !is_supported_image_path(source_path) {
        bail!(
            "{} is not a supported image format (png, jpg, jpeg, webp, gif, bmp, tif, tiff, avif, jxl).",
            source_path.display()
        );
    }
    // Open once and read with a hard byte bound so the validated bytes are the exact bytes
    // written into the project assets directory (no TOCTOU between metadata/header check and copy).
    let src_file = std::fs::File::open(source_path)
        .with_context(|| format!("reading image {}", source_path.display()))?;
    let meta = src_file
        .metadata()
        .with_context(|| format!("inspecting image {}", source_path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file.", source_path.display());
    }
    let mut bytes = Vec::new();
    src_file
        .take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading image {}", source_path.display()))?;
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        bail!(
            "{} exceeds the {} MiB image size limit (or is empty).",
            source_path.display(),
            MAX_IMAGE_BYTES / (1024 * 1024)
        );
    }
    let detected_mime = superviser_docs::detect_image_mime(&bytes).ok_or_else(|| {
        anyhow::anyhow!(
            "{} does not have a recognized image file signature.",
            source_path.display()
        )
    })?;

    let canon_root = std::fs::canonicalize(project_root)
        .with_context(|| format!("locating project root {}", project_root.display()))?;
    if let Ok(sym_meta) = std::fs::symlink_metadata(source_path)
        && !sym_meta.file_type().is_symlink()
        && let Ok(canon_src) = std::fs::canonicalize(source_path)
        && let Ok(rel) = canon_src.strip_prefix(&canon_root)
    {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if !rel_str.is_empty() {
            return Ok((canon_src, rel_str));
        }
    }

    let (canon_root, canon_assets) = resolve_safe_assets_dir(project_root)?;
    let stem = sanitize_asset_stem(
        source_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("image"),
    );
    let ext = validated_image_extension(source_path, detected_mime);
    let (dest, mut out_file) = create_unique_asset_file(&canon_assets, &stem, &ext)?;
    if let Err(e) = out_file.write_all(&bytes) {
        let _ = std::fs::remove_file(&dest);
        return Err(e).with_context(|| {
            format!(
                "could not copy {} into {}",
                source_path.display(),
                dest.display()
            )
        });
    }

    let rel = dest
        .strip_prefix(&canon_root)
        .unwrap_or(&dest)
        .to_string_lossy()
        .replace('\\', "/");
    Ok((dest, rel))
}

/// Formats a metadata note listing the local file paths of dragged/picked images so the agent
/// can inspect metadata (EXIF, dimensions), embed workspace assets, or run local image tools.
pub fn format_image_paths_note(
    images: &[ImageAttachment],
    project: Option<&Project>,
) -> Option<String> {
    format_image_paths_note_with_policy(images, project, true)
}

/// Like [`format_image_paths_note`], always sharing workspace-relative paths for images inside
/// the active project while gating external host paths behind `include_external_paths`.
pub fn format_image_paths_note_with_policy(
    images: &[ImageAttachment],
    project: Option<&Project>,
    include_external_paths: bool,
) -> Option<String> {
    let mut lines = Vec::new();
    for img in images {
        let Some(raw_path) = img.source_path.as_deref().map(str::trim).filter(|s| !s.is_empty())
        else {
            continue;
        };
        let display_path = match project {
            Some(proj) => {
                if let Some(rel) = project_relative_image_path(raw_path, proj.main()) {
                    if proj.isolation == Isolation::LinuxVm {
                        format!("/workspace/{rel} (workspace path: {rel})")
                    } else {
                        format!("{rel} (inside project workspace)")
                    }
                } else if !include_external_paths {
                    continue;
                } else if proj.isolation == Isolation::LinuxVm {
                    format!(
                        "{raw_path} (host path outside Linux VM — not accessible to tools; ask the user to click \"Copy to project\" on the image)"
                    )
                } else {
                    format!(
                        "{raw_path} (outside project sandbox — tools & presentations cannot read it directly; ask the user to click \"Copy to project\" on the image)"
                    )
                }
            }
            None => {
                if !include_external_paths {
                    continue;
                }
                raw_path.to_string()
            }
        };
        lines.push(format!("- {}: {}", img.name, display_path));
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!("{IMAGE_PATHS_HEADER}\n{}", lines.join("\n")))
}

/// Compact human-readable byte size (e.g. `"182 KB"`, `"2.4 MB"`).
pub fn format_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Parses `(width, height)` in pixels directly from PNG, JPEG, WebP, GIF, or BMP header bytes
/// without decoding pixel data.
pub fn image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG: 8-byte signature + 4-byte IHDR length + "IHDR" + u32 width + u32 height.
    if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
        let h = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
        return (w > 0 && h > 0).then_some((w, h));
    }

    // GIF: "GIF87a" / "GIF89a" + u16 LE width + u16 LE height.
    if bytes.len() >= 10 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let w = u16::from_le_bytes(bytes[6..8].try_into().ok()?) as u32;
        let h = u16::from_le_bytes(bytes[8..10].try_into().ok()?) as u32;
        return (w > 0 && h > 0).then_some((w, h));
    }

    // BMP: "BM" + ... + i32 LE width @ 18 + i32 LE height @ 22.
    if bytes.len() >= 26 && bytes.starts_with(b"BM") {
        let w = i32::from_le_bytes(bytes[18..22].try_into().ok()?).unsigned_abs();
        let h = i32::from_le_bytes(bytes[22..26].try_into().ok()?).unsigned_abs();
        return (w > 0 && h > 0).then_some((w, h));
    }

    // WebP: RIFF....WEBP followed by VP8X / VP8L / VP8  chunk.
    if bytes.len() >= 30 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        match &bytes[12..16] {
            b"VP8X" => {
                let w = 1 + (bytes[24] as u32 | ((bytes[25] as u32) << 8) | ((bytes[26] as u32) << 16));
                let h = 1 + (bytes[27] as u32 | ((bytes[28] as u32) << 8) | ((bytes[29] as u32) << 16));
                return Some((w, h));
            }
            b"VP8L" if bytes.len() >= 25 && bytes[20] == 0x2f => {
                let bits = u32::from_le_bytes(bytes[21..25].try_into().ok()?);
                let w = (bits & 0x3fff) + 1;
                let h = ((bits >> 14) & 0x3fff) + 1;
                return Some((w, h));
            }
            b"VP8 " if bytes.len() >= 30 && bytes[23..26] == [0x9d, 0x01, 0x2a] => {
                let w = (u16::from_le_bytes(bytes[26..28].try_into().ok()?) & 0x3fff) as u32;
                let h = (u16::from_le_bytes(bytes[28..30].try_into().ok()?) & 0x3fff) as u32;
                return (w > 0 && h > 0).then_some((w, h));
            }
            _ => {}
        }
    }

    // JPEG: scan marker segments for SOF0..SOF15 (excluding DHT=0xC4, JPG=0xC8, DAC=0xCC).
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 3 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            while i < bytes.len() && bytes[i] == 0xFF {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let marker = bytes[i];
            i += 1;
            // Standalone markers with no length field (RST0..RST7, SOI, EOI, TEM).
            if marker == 0x00 || marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
                if marker == 0xD9 {
                    break;
                }
                continue;
            }
            if marker == 0xDA {
                // Start of Scan — frame header always precedes SOS.
                break;
            }
            if i + 2 > bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }
            let is_sof = matches!(
                marker,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
            );
            if is_sof && seg_len >= 7 {
                let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
                let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                return (w > 0 && h > 0).then_some((w, h));
            }
            i += seg_len;
        }
    }

    None
}

/// Estimates how many vision tokens an attached image consumes for `model_name` based on its pixel
/// dimensions and the model family's patch/soft-token budget.
///
/// Local OpenAI-compatible servers (`llama-server`, `mlx_lm.server`) report a single combined
/// `prompt_tokens` count without breaking out vision embeddings separately, so this estimate lets
/// the UI separate image token cost from text tokens in context stats and image previews.
pub fn estimate_image_tokens(dimensions: Option<(u32, u32)>, model_name: Option<&str>) -> u64 {
    let model = model_name.unwrap_or("").to_ascii_lowercase();

    // Helper: scale (w, h) preserving aspect ratio so max(w, h) <= max_edge.
    let fit_edge = |w: u32, h: u32, max_edge: f64| -> (f64, f64) {
        let (wf, hf) = (w as f64, h as f64);
        let longest = wf.max(hf);
        if longest > max_edge && longest > 0.0 {
            let scale = max_edge / longest;
            (wf * scale, hf * scale)
        } else {
            (wf, hf)
        }
    };

    if model.contains("gemma") {
        // Gemma 4 uses variable soft-token budgets (70 / 140 / 280 / 560, default cap 560 in llama.cpp);
        // Gemma 3 uses 256 tokens per 896x896 tile.
        let Some((w, h)) = dimensions else {
            return 280;
        };
        let (sw, sh) = fit_edge(w, h, 896.0);
        let raw = ((sw / 32.0).ceil() * (sh / 32.0).ceil()) as u64;
        return if raw <= 105 {
            70
        } else if raw <= 210 {
            140
        } else if raw <= 420 {
            280
        } else {
            560
        };
    }

    if model.contains("qwen") {
        // Qwen2.5-VL / Qwen3-VL / Qwen3.5 / Qwen3.6: spatial 2x2 merged patches (28px or 32px),
        // scaled within ~1M pixels (~1280 tokens cap).
        let Some((w, h)) = dimensions else {
            return 512;
        };
        let patch = if model.contains("qwen3.5") || model.contains("qwen3.6") || model.contains("qwen3.8") {
            32.0
        } else {
            28.0
        };
        let max_pixels = 1280.0 * patch * patch;
        let pixels = (w as f64) * (h as f64);
        let scale = if pixels > max_pixels {
            (max_pixels / pixels).sqrt()
        } else {
            1.0
        };
        let cols = ((w as f64 * scale) / patch).ceil().max(1.0) as u64;
        let rows = ((h as f64 * scale) / patch).ceil().max(1.0) as u64;
        return (cols * rows).clamp(64, 1_280);
    }

    if model.contains("mistral") || model.contains("devstral") || model.contains("pixtral") {
        let Some((w, h)) = dimensions else {
            return 512;
        };
        let (sw, sh) = fit_edge(w, h, 1024.0);
        let cols = (sw / 32.0).ceil().max(1.0) as u64;
        let rows = (sh / 32.0).ceil().max(1.0) as u64;
        return (cols * rows).clamp(64, 1_024);
    }

    // Generic ViT / OpenAI-style fallback.
    let Some((w, h)) = dimensions else {
        return 512;
    };
    let (sw, sh) = fit_edge(w, h, 1024.0);
    let cols = (sw / 28.0).ceil().max(1.0) as u64;
    let rows = (sh / 28.0).ceil().max(1.0) as u64;
    (cols * rows).clamp(85, 1_105)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TINY_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R',
    ];

    #[test]
    fn encodes_and_roundtrips_data_url() {
        let att = ImageAttachment::from_bytes("shot.png".into(), "image/png", TINY_PNG).unwrap();
        assert_eq!(att.mime_type, "image/png");
        assert_eq!(att.size_bytes, TINY_PNG.len());
        assert_eq!(att.decode_bytes().unwrap(), TINY_PNG);

        let url = att.data_url();
        assert!(url.starts_with("data:image/png;base64,"));
        let parsed = ImageAttachment::from_data_url("replayed.png".into(), &url).unwrap();
        assert_eq!(parsed.mime_type, "image/png");
        assert_eq!(parsed.data_base64, att.data_base64);
        assert_eq!(parsed.size_bytes, TINY_PNG.len());
    }

    #[test]
    fn detects_magic_bytes_and_extensions() {
        assert_eq!(detect_mime_from_bytes(TINY_PNG), Some("image/png"));
        assert_eq!(detect_mime_from_bytes(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(detect_mime_from_bytes(b"RIFF\x00\x00\x00\x00WEBP"), Some("image/webp"));
        assert_eq!(detect_mime_from_bytes(b"GIF89a"), Some("image/gif"));
        assert!(is_supported_image_path(Path::new("/tmp/SCR-2026.PNG")));
        assert!(is_supported_image_path(Path::new("/tmp/photo.jpeg")));
        assert!(!is_supported_image_path(Path::new("/tmp/readme.md")));
    }

    #[test]
    fn rejects_empty_or_oversized_or_unsupported() {
        assert!(ImageAttachment::from_bytes("empty.png".into(), "image/png", &[]).is_err());
        assert!(ImageAttachment::from_bytes("doc.pdf".into(), "application/pdf", b"%PDF").is_err());
    }

    #[test]
    fn formats_image_paths_note_for_host_and_vm() {
        let mut att = ImageAttachment::from_bytes("shot.png".into(), "image/png", TINY_PNG).unwrap();
        assert_eq!(format_image_paths_note(std::slice::from_ref(&att), None), None);

        att.source_path = Some("/tmp/proj/assets/shot.png".into());
        let note = format_image_paths_note(std::slice::from_ref(&att), None).unwrap();
        assert!(note.starts_with(IMAGE_PATHS_HEADER));
        assert!(note.contains("- shot.png: /tmp/proj/assets/shot.png"));

        let mut vm_proj = Project::new("/tmp/proj".into());
        vm_proj.isolation = Isolation::LinuxVm;
        let vm_note = format_image_paths_note(std::slice::from_ref(&att), Some(&vm_proj)).unwrap();
        assert!(vm_note.contains("- shot.png: /workspace/assets/shot.png"));

        let mut mac_proj = Project::new("/tmp/proj".into());
        mac_proj.isolation = Isolation::MacosSandbox;
        let mac_note = format_image_paths_note_with_policy(
            std::slice::from_ref(&att),
            Some(&mac_proj),
            false,
        )
        .unwrap();
        assert!(mac_note.contains("- shot.png: assets/shot.png (inside project workspace)"));

        att.source_path = Some("/tmp/outside/photo.png".into());
        assert_eq!(
            format_image_paths_note_with_policy(
                std::slice::from_ref(&att),
                Some(&mac_proj),
                false,
            ),
            None
        );
        let ext_note = format_image_paths_note(std::slice::from_ref(&att), Some(&mac_proj)).unwrap();
        assert!(ext_note.contains("Copy to project"));
    }

    #[test]
    fn copies_pasted_and_external_images_into_project_assets() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-att-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pasted = ImageAttachment::from_bytes("Pasted image".into(), "image/png", TINY_PNG).unwrap();
        let (dest, rel) = copy_image_into_project(&pasted, &dir).unwrap();
        assert_eq!(rel, "assets/Pasted-image.png");
        assert!(dest.is_file());

        // Collision-safe second copy
        let (dest2, rel2) = copy_image_into_project(&pasted, &dir).unwrap();
        assert_eq!(rel2, "assets/Pasted-image-2.png");
        assert!(dest2.is_file());

        // Already inside project returns existing path without duplicating
        let mut local = pasted.clone();
        local.source_path = Some(dest.display().to_string());
        let (same_dest, same_rel) = copy_image_into_project(&local, &dir).unwrap();
        assert_eq!(same_rel, "assets/Pasted-image.png");
        assert_eq!(
            std::fs::canonicalize(same_dest).unwrap(),
            std::fs::canonicalize(dest).unwrap()
        );

        // Disk-path helper copies external image collision-safely, reuses workspace image, rejects fake PNG
        let ext_dir = dir.join("external");
        std::fs::create_dir_all(&ext_dir).unwrap();
        let ext_png = ext_dir.join("Hero Shot.png");
        std::fs::write(&ext_png, TINY_PNG).unwrap();
        let proj_dir = dir.join("proj");
        std::fs::create_dir_all(&proj_dir).unwrap();
        let (copied_abs, copied_rel) = copy_image_path_into_project(&ext_png, &proj_dir).unwrap();
        assert_eq!(copied_rel, "assets/Hero-Shot.png");
        assert!(copied_abs.is_file());
        let (reused_abs, reused_rel) = copy_image_path_into_project(&copied_abs, &proj_dir).unwrap();
        assert_eq!(reused_rel, "assets/Hero-Shot.png");
        assert_eq!(
            std::fs::canonicalize(reused_abs).unwrap(),
            std::fs::canonicalize(copied_abs).unwrap()
        );
        let fake_png = ext_dir.join("not-a-png.png");
        std::fs::write(&fake_png, b"plain text pretending to be png").unwrap();
        assert!(copy_image_path_into_project(&fake_png, &proj_dir).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_dimensions_for_png_jpeg_gif_bmp_and_webp() {
        // PNG 1920x1080
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1920u32.to_be_bytes());
        png.extend_from_slice(&1080u32.to_be_bytes());
        assert_eq!(image_dimensions(&png), Some((1920, 1080)));

        // JPEG SOF0 1280x720
        let jpeg: &[u8] = &[
            0xFF, 0xD8, // SOI
            0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, // dummy APP0
            0xFF, 0xC0, 0x00, 0x0B, 0x08, // SOF0, len=11, precision=8
            0x02, 0xD0, // height = 720
            0x05, 0x00, // width = 1280
            0x03, 0x01, 0x11, 0x00,
        ];
        assert_eq!(image_dimensions(jpeg), Some((1280, 720)));

        // GIF 640x480
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&640u16.to_le_bytes());
        gif.extend_from_slice(&480u16.to_le_bytes());
        assert_eq!(image_dimensions(&gif), Some((640, 480)));

        // BMP 800x600 (top-down negative height)
        let mut bmp = vec![0u8; 26];
        bmp[0] = b'B';
        bmp[1] = b'M';
        bmp[18..22].copy_from_slice(&800i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&(-600i32).to_le_bytes());
        assert_eq!(image_dimensions(&bmp), Some((800, 600)));

        // WebP VP8X 1024x512
        let mut webp = vec![0u8; 30];
        webp[0..4].copy_from_slice(b"RIFF");
        webp[8..12].copy_from_slice(b"WEBP");
        webp[12..16].copy_from_slice(b"VP8X");
        let w_m1: u32 = 1023;
        let h_m1: u32 = 511;
        webp[24] = (w_m1 & 0xff) as u8;
        webp[25] = ((w_m1 >> 8) & 0xff) as u8;
        webp[26] = ((w_m1 >> 16) & 0xff) as u8;
        webp[27] = (h_m1 & 0xff) as u8;
        webp[28] = ((h_m1 >> 8) & 0xff) as u8;
        webp[29] = ((h_m1 >> 16) & 0xff) as u8;
        assert_eq!(image_dimensions(&webp), Some((1024, 512)));
    }

    #[test]
    fn estimates_image_tokens_by_model_and_dimensions() {
        assert_eq!(estimate_image_tokens(Some((1920, 1080)), Some("Gemma 4 12B")), 560);
        assert_eq!(estimate_image_tokens(Some((256, 256)), Some("Gemma 4 12B")), 70);
        assert_eq!(estimate_image_tokens(None, Some("Gemma 4 12B")), 280);

        let qwen_hd = estimate_image_tokens(Some((1920, 1080)), Some("Qwen3.5 9B"));
        assert!((64..=1_280).contains(&qwen_hd), "qwen_hd={qwen_hd}");

        let devstral_hd = estimate_image_tokens(Some((1920, 1080)), Some("Devstral Small 2 24B"));
        assert!((64..=1_024).contains(&devstral_hd), "devstral_hd={devstral_hd}");
    }

    #[test]
    fn validate_rejects_invalid_base64_empty_and_non_image_bytes() {
        let invalid_b64 = ImageAttachment {
            name: "bad.png".into(),
            mime_type: "image/png".into(),
            data_base64: "====".into(),
            size_bytes: 0,
            source_path: None,
        };
        assert!(invalid_b64.validate().is_err());
        let non_image = ImageAttachment {
            name: "txt.png".into(),
            mime_type: "image/png".into(),
            data_base64: BASE64.encode(b"not an image"),
            size_bytes: 12,
            source_path: None,
        };
        assert!(non_image.validate().is_err());
        assert!(ImageAttachment::from_data_url("empty.png".into(), "data:image/png;base64,").is_none());
        // Mismatched MIME/magic bytes and non-image payloads must be rejected across all constructors & validate.
        assert!(ImageAttachment::from_bytes("fake.png".into(), "image/png", b"<html>hi</html>").is_err());
        assert!(ImageAttachment::from_bytes("gif.png".into(), "image/png", b"GIF89a\x01\x00\x01\x00").is_err());
        assert!(
            ImageAttachment::from_data_url(
                "fake.png".into(),
                &format!("data:image/png;base64,{}", BASE64.encode(b"not an image"))
            )
            .is_none()
        );
        let mismatched = ImageAttachment {
            name: "gif-as-png.png".into(),
            mime_type: "image/png".into(),
            data_base64: BASE64.encode(b"GIF89a\x01\x00\x01\x00"),
            size_bytes: 10,
            source_path: None,
        };
        assert!(mismatched.validate().is_err());
        let non_canonical = ImageAttachment {
            name: "photo.jpg".into(),
            mime_type: "image/jpg".into(),
            data_base64: BASE64.encode([0xFF, 0xD8, 0xFF, 0xE0]),
            size_bytes: 4,
            source_path: None,
        };
        assert!(non_canonical.validate().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn copy_image_into_project_rejects_symlink_assets_and_non_image_extensions() {
        let base = std::env::temp_dir().join(format!(
            "superviser-attachments-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let project = base.join("project");
        let outside = base.join("outside");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, project.join("assets")).unwrap();

        let png = [
            0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
            0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
        ];
        let att = ImageAttachment {
            name: "evil.sh".into(),
            mime_type: "image/png".into(),
            data_base64: BASE64.encode(png),
            size_bytes: png.len(),
            source_path: None,
        };
        assert!(copy_image_into_project(&att, &project).is_err());

        // Replace symlink with real assets dir; `.sh` extension must be coerced to `.png`.
        std::fs::remove_file(project.join("assets")).unwrap();
        let (dest, rel) = copy_image_into_project(&att, &project).unwrap();
        assert!(rel.ends_with(".png"), "unexpected rel: {rel}");
        assert!(dest.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn maybe_resize_preserves_small_images_and_downscales_oversized_png() {
        fn crc32(data: &[u8]) -> u32 {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in data {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if crc & 1 != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        fn adler32(data: &[u8]) -> u32 {
            let (mut s1, mut s2) = (1u32, 0u32);
            for &b in data {
                s1 = (s1 + u32::from(b)) % 65_521;
                s2 = (s2 + s1) % 65_521;
            }
            (s2 << 16) | s1
        }
        fn make_chunk(kind: &[u8; 4], payload: &[u8], out: &mut Vec<u8>) {
            out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            let start = out.len();
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            let crc = crc32(&out[start..]);
            out.extend_from_slice(&crc.to_be_bytes());
        }
        fn make_solid_rgb_png(w: u32, h: u32) -> Vec<u8> {
            let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
            let mut ihdr = Vec::with_capacity(13);
            ihdr.extend_from_slice(&w.to_be_bytes());
            ihdr.extend_from_slice(&h.to_be_bytes());
            ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB
            make_chunk(b"IHDR", &ihdr, &mut out);

            let row_len = 1 + (w as usize) * 3;
            let mut raw = Vec::with_capacity(row_len * (h as usize));
            for _ in 0..h {
                raw.push(0); // filter type None
                raw.resize(raw.len() + (w as usize) * 3, 128);
            }
            // Uncompressed zlib stream (stored blocks <= 65535 bytes).
            let mut zlib = vec![0x78, 0x01];
            let mut offset = 0;
            while offset < raw.len() {
                let len = (raw.len() - offset).min(65_535);
                let is_last = offset + len >= raw.len();
                zlib.push(u8::from(is_last));
                let len16 = len as u16;
                zlib.extend_from_slice(&len16.to_le_bytes());
                zlib.extend_from_slice(&(!len16).to_le_bytes());
                zlib.extend_from_slice(&raw[offset..offset + len]);
                offset += len;
            }
            zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
            make_chunk(b"IDAT", &zlib, &mut out);
            make_chunk(b"IEND", &[], &mut out);
            out
        }
        fn read_png_dims(bytes: &[u8]) -> (u32, u32) {
            assert!(bytes.len() >= 24 && &bytes[..8] == b"\x89PNG\r\n\x1a\n");
            let w = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
            let h = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
            (w, h)
        }

        // Small PNG passes through byte-for-byte untouched.
        let small = ImageAttachment::from_bytes("small.png".into(), "image/png", TINY_PNG).unwrap();
        let (unchanged, from) = small.maybe_resize(Some(2048)).unwrap();
        assert_eq!(unchanged, small);
        assert_eq!(from, None);

        // Oversized 600x300 PNG downscales to 256x128 when capped at 256px.
        let big_png = make_solid_rgb_png(600, 300);
        let mut big = ImageAttachment::from_bytes("retina.png".into(), "image/png", &big_png).unwrap();
        big.source_path = Some("/tmp/retina.png".into());

        // Disabled resize (`None`) leaves it untouched.
        let (disabled, from_none) = big.maybe_resize(None).unwrap();
        assert_eq!(disabled, big);
        assert_eq!(from_none, None);

        // Downscaling to 256px shrinks dimensions while preserving name & source_path.
        let (resized, resized_from) = big.maybe_resize(Some(256)).unwrap();
        assert_eq!(resized_from, Some((600, 300)));
        assert_eq!(resized.name, "retina.png");
        assert_eq!(resized.source_path.as_deref(), Some("/tmp/retina.png"));
        assert!(resized.validate().is_ok());
        let decoded = resized.decode_bytes().unwrap();
        assert_eq!(read_png_dims(&decoded), (256, 128));
    }
}
