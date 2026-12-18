//! Compact durable memory (`MEMORY.md`) for both global personal memory (`<data_dir>/MEMORY.md`)
//! and per-project memory (`<project>/.entropy/MEMORY.md`).
//!
//! Global memory captures durable facts and preferences that apply across every project (unless
//! a project disables `include_global_memory`). Project memory captures repository-specific facts
//! and integrates seamlessly with Entropy's `/memory` and `/learn` flows.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use superviser_core::paths::write_private;

/// Hard character budget for a single `MEMORY.md` file (~750 tokens), matching Entropy's compact
/// project memory budget so idle prompt overhead stays small.
pub const MAX_MEMORY_CHARS: usize = 3_000;

/// Maximum raw file size we will ever read from a `MEMORY.md` file (256 KiB).
const MAX_MEMORY_READ_BYTES: u64 = 256 * 1024;

/// Default Markdown heading written to `<data_dir>/MEMORY.md`.
pub const GLOBAL_MEMORY_HEADER: &str = "Global Memory";

/// Default Markdown heading written to `<project>/.entropy/MEMORY.md`.
pub const PROJECT_MEMORY_HEADER: &str = "Project Memory";

/// Returns the path to the user-global memory file (`<data_dir>/MEMORY.md`).
pub fn global_memory_path(data_dir: &Path) -> PathBuf {
    data_dir.join("MEMORY.md")
}

/// Returns the path to a project's memory file (`<project>/.entropy/MEMORY.md`).
pub fn project_memory_path(project_root: &Path) -> PathBuf {
    entropy::project_memory_path(project_root)
}

/// Rejects symlinks on `path` itself and its immediate parent directory (`.entropy` / `<data_dir>`)
/// so untrusted repositories cannot redirect `MEMORY.md` reads, writes, or deletes outside their root.
fn ensure_no_symlink_memory_path(path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        match std::fs::symlink_metadata(parent) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!("Refusing to access memory through symlinked directory {}", parent.display());
                }
                if !meta.is_dir() {
                    bail!("Memory parent {} is not a directory", parent.display());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("checking {}", parent.display()));
            }
        }
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                bail!("Refusing to access symlinked memory file {}", path.display());
            }
            if !meta.is_file() {
                bail!("Memory path {} is not a regular file", path.display());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("checking {}", path.display()));
        }
    }
    Ok(())
}

/// Reads an existing `MEMORY.md` file safely (rejecting symlinks, non-regular files, oversized
/// files, and invalid UTF-8). Returns `Ok(None)` **only** when the file does not exist.
fn read_existing_memory_for_write(path: &Path) -> anyhow::Result<Option<String>> {
    ensure_no_symlink_memory_path(path)?;
    let lstat = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("checking {}", path.display())),
    };
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let meta = file
        .metadata()
        .with_context(|| format!("stat {}", path.display()))?;
    if !meta.is_file() {
        bail!("Memory path {} is not a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.dev() != lstat.dev() || meta.ino() != lstat.ino() {
            bail!(
                "Memory path {} changed while opening (possible symlink swap)",
                path.display()
            );
        }
    }
    let _ = lstat;
    let mut buf = Vec::new();
    file.take(MAX_MEMORY_READ_BYTES + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("reading {}", path.display()))?;
    if buf.len() as u64 > MAX_MEMORY_READ_BYTES {
        bail!(
            "Memory file {} exceeds {} KiB safety limit",
            path.display(),
            MAX_MEMORY_READ_BYTES / 1024
        );
    }
    let text = String::from_utf8(buf)
        .with_context(|| format!("{} is not valid UTF-8", path.display()))?;
    Ok(Some(text))
}

/// Loads a `MEMORY.md` file if present and non-empty, trimmed and clamped to [`MAX_MEMORY_CHARS`]
/// at a UTF-8 character boundary. Rejects symlinks and oversized files.
pub fn load_memory_file(path: &Path) -> Option<String> {
    let raw = read_existing_memory_for_write(path).ok()??;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_chars(trimmed, MAX_MEMORY_CHARS))
}

/// Loads global personal memory from `<data_dir>/MEMORY.md` if present and non-empty.
pub fn load_global_memory(data_dir: &Path) -> Option<String> {
    load_memory_file(&global_memory_path(data_dir))
}

/// Parses individual bullet notes from a `MEMORY.md` document.
///
/// Strips leading `- ` / `* ` / `• ` markers and skips blank lines and top-level Markdown headings
/// (e.g., `# Global Memory` or `# Project Memory`).
pub fn parse_memory_notes(raw: &str) -> Vec<String> {
    raw.lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with('#')
                && !matches!(*line, "-" | "*" | "•")
        })
        .map(|line| {
            line.strip_prefix("- ")
                .or_else(|| line.strip_prefix("* "))
                .or_else(|| line.strip_prefix("• "))
                .unwrap_or(line)
                .trim()
                .to_string()
        })
        .filter(|line| !line.is_empty())
        .collect()
}

/// Loads parsed bullet notes from a `MEMORY.md` file.
pub fn load_memory_notes(path: &Path) -> Vec<String> {
    load_memory_file(path)
        .map(|raw| parse_memory_notes(&raw))
        .unwrap_or_default()
}

/// Loads parsed bullet notes from `<data_dir>/MEMORY.md`.
pub fn load_global_memory_notes(data_dir: &Path) -> Vec<String> {
    load_memory_notes(&global_memory_path(data_dir))
}

/// Formats a list of bullet notes into a clean `MEMORY.md` document.
pub fn format_memory_notes(header: &str, notes: &[String]) -> String {
    if notes.is_empty() {
        return String::new();
    }
    let mut out = format!("# {header}\n\n");
    for note in notes {
        let cleaned = normalize_note(note);
        if !cleaned.is_empty() {
            out.push_str("- ");
            out.push_str(&cleaned);
            out.push('\n');
        }
    }
    out
}

/// Appends a single note to `path` with case-insensitive deduplication.
///
/// Returns `(path, added)` where `added == false` if an equivalent note already exists.
pub fn append_memory_note(
    path: &Path,
    header: &str,
    note: &str,
) -> anyhow::Result<(PathBuf, bool)> {
    let cleaned = normalize_note(note);
    if cleaned.is_empty() {
        bail!("Memory note cannot be empty.");
    }
    let mut notes = read_existing_memory_for_write(path)?
        .map(|raw| parse_memory_notes(&raw))
        .unwrap_or_default();
    let needle = cleaned.to_ascii_lowercase();
    if notes.iter().any(|n| n.to_ascii_lowercase() == needle) {
        return Ok((path.to_path_buf(), false));
    }
    notes.push(cleaned);
    let formatted = format_memory_notes(header, &notes);
    let char_count = formatted.chars().count();
    if char_count > MAX_MEMORY_CHARS {
        bail!(
            "Memory budget exceeded ({char_count} / {MAX_MEMORY_CHARS} chars). Shorten or remove an older note first."
        );
    }
    write_memory_file(path, &formatted)?;
    Ok((path.to_path_buf(), true))
}

/// Updates the note at `index` in `path`. Returns `true` if updated.
pub fn update_memory_note_at(
    path: &Path,
    header: &str,
    index: usize,
    updated: &str,
) -> anyhow::Result<bool> {
    let cleaned = normalize_note(updated);
    if cleaned.is_empty() {
        bail!("Memory note cannot be empty.");
    }
    let mut notes = read_existing_memory_for_write(path)?
        .map(|raw| parse_memory_notes(&raw))
        .unwrap_or_default();
    if index >= notes.len() {
        return Ok(false);
    }
    let needle = cleaned.to_ascii_lowercase();
    if notes
        .iter()
        .enumerate()
        .any(|(i, n)| i != index && n.to_ascii_lowercase() == needle)
    {
        bail!("An identical memory note already exists.");
    }
    notes[index] = cleaned;
    let formatted = format_memory_notes(header, &notes);
    let char_count = formatted.chars().count();
    if char_count > MAX_MEMORY_CHARS {
        bail!(
            "Memory budget exceeded ({char_count} / {MAX_MEMORY_CHARS} chars). Keep notes concise."
        );
    }
    write_memory_file(path, &formatted)?;
    Ok(true)
}

/// Removes the note at `index` from `path` (deleting the file if no notes remain).
pub fn remove_memory_note_at(path: &Path, header: &str, index: usize) -> anyhow::Result<bool> {
    let mut notes = read_existing_memory_for_write(path)?
        .map(|raw| parse_memory_notes(&raw))
        .unwrap_or_default();
    if index >= notes.len() {
        return Ok(false);
    }
    notes.remove(index);
    if notes.is_empty() {
        let _ = clear_memory_file(path)?;
    } else {
        let formatted = format_memory_notes(header, &notes);
        write_memory_file(path, &formatted)?;
    }
    Ok(true)
}

/// Saves raw Markdown content to `path`. If blank, removes the file.
pub fn save_raw_memory(path: &Path, content: &str) -> anyhow::Result<PathBuf> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        let _ = clear_memory_file(path)?;
        return Ok(path.to_path_buf());
    }
    let char_count = trimmed.chars().count();
    if char_count > MAX_MEMORY_CHARS {
        bail!(
            "Memory is {char_count} chars (limit is {MAX_MEMORY_CHARS} chars). Trim it before saving."
        );
    }
    let mut normalized = trimmed.to_string();
    normalized.push('\n');
    write_memory_file(path, &normalized)?;
    Ok(path.to_path_buf())
}

/// Removes a `MEMORY.md` file if it exists. Returns `true` if a file was removed.
/// Refuses to follow symlinks on the file or its parent directory.
pub fn clear_memory_file(path: &Path) -> anyhow::Result<bool> {
    ensure_no_symlink_memory_path(path)?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("failed to clear {}", path.display())),
    }
}

/// Convenience wrapper for appending a global personal memory note.
pub fn append_global_memory(data_dir: &Path, note: &str) -> anyhow::Result<(PathBuf, bool)> {
    append_memory_note(&global_memory_path(data_dir), GLOBAL_MEMORY_HEADER, note)
}

/// Convenience wrapper for updating a global personal memory note by index.
pub fn update_global_memory_at(
    data_dir: &Path,
    index: usize,
    updated: &str,
) -> anyhow::Result<bool> {
    update_memory_note_at(
        &global_memory_path(data_dir),
        GLOBAL_MEMORY_HEADER,
        index,
        updated,
    )
}

/// Convenience wrapper for removing a global personal memory note by index.
pub fn remove_global_memory_at(data_dir: &Path, index: usize) -> anyhow::Result<bool> {
    remove_memory_note_at(&global_memory_path(data_dir), GLOBAL_MEMORY_HEADER, index)
}

/// Convenience wrapper for saving raw global personal memory Markdown.
pub fn save_global_memory_raw(data_dir: &Path, content: &str) -> anyhow::Result<PathBuf> {
    save_raw_memory(&global_memory_path(data_dir), content)
}

/// Convenience wrapper for clearing global personal memory.
pub fn clear_global_memory(data_dir: &Path) -> anyhow::Result<bool> {
    clear_memory_file(&global_memory_path(data_dir))
}

/// Convenience wrapper for updating a project memory note by index.
pub fn update_project_memory_at(
    project_root: &Path,
    index: usize,
    updated: &str,
) -> anyhow::Result<bool> {
    update_memory_note_at(
        &project_memory_path(project_root),
        PROJECT_MEMORY_HEADER,
        index,
        updated,
    )
}

/// Convenience wrapper for removing a project memory note by index.
pub fn remove_project_memory_at(project_root: &Path, index: usize) -> anyhow::Result<bool> {
    remove_memory_note_at(
        &project_memory_path(project_root),
        PROJECT_MEMORY_HEADER,
        index,
    )
}

/// Convenience wrapper for saving raw project memory Markdown.
pub fn save_project_memory_raw(project_root: &Path, content: &str) -> anyhow::Result<PathBuf> {
    save_raw_memory(&project_memory_path(project_root), content)
}

/// Estimates approximate token count for a memory document (`~4 chars / token`).
pub fn estimate_memory_tokens(text: &str) -> u64 {
    let chars = text.trim().chars().count() as u64;
    if chars == 0 {
        0
    } else {
        chars.div_ceil(4)
    }
}

fn normalize_note(note: &str) -> String {
    let collapsed: String = note
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    collapsed
        .strip_prefix("- ")
        .or_else(|| collapsed.strip_prefix("* "))
        .or_else(|| collapsed.strip_prefix("• "))
        .unwrap_or(&collapsed)
        .trim()
        .to_string()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}

fn write_memory_file(path: &Path, content: &str) -> anyhow::Result<()> {
    ensure_no_symlink_memory_path(path)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    ensure_no_symlink_memory_path(path)?;
    write_private(path, content.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "superviser-memory-test-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn global_memory_crud_round_trip() {
        let dir = temp_dir("global");
        assert!(load_global_memory(&dir).is_none());
        assert!(load_global_memory_notes(&dir).is_empty());

        let (path, added1) = append_global_memory(&dir, "Prefer Rust 2024 and concise explanations").unwrap();
        assert!(added1);
        assert!(path.ends_with("MEMORY.md"));

        let (_, added_dup) = append_global_memory(&dir, "prefer rust 2024 and concise explanations").unwrap();
        assert!(!added_dup);

        let (_, added2) = append_global_memory(&dir, "- Runs macOS on Apple Silicon").unwrap();
        assert!(added2);

        let notes = load_global_memory_notes(&dir);
        assert_eq!(
            notes,
            vec![
                "Prefer Rust 2024 and concise explanations".to_string(),
                "Runs macOS on Apple Silicon".to_string(),
            ]
        );

        assert!(update_global_memory_at(&dir, 1, "Runs macOS on Apple Silicon (M4 Max)").unwrap());
        let notes = load_global_memory_notes(&dir);
        assert_eq!(notes[1], "Runs macOS on Apple Silicon (M4 Max)");

        assert!(remove_global_memory_at(&dir, 0).unwrap());
        assert_eq!(load_global_memory_notes(&dir).len(), 1);

        assert!(remove_global_memory_at(&dir, 0).unwrap());
        assert!(load_global_memory(&dir).is_none());
        assert!(!path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn raw_memory_save_enforces_budget_and_clears_when_empty() {
        let dir = temp_dir("raw");
        let path = global_memory_path(&dir);

        let oversized = "x".repeat(MAX_MEMORY_CHARS + 5);
        assert!(save_raw_memory(&path, &oversized).is_err());

        save_raw_memory(&path, "# Global Memory\n\n- Likes clean diffs\n").unwrap();
        assert_eq!(load_memory_notes(&path), vec!["Likes clean diffs".to_string()]);

        save_raw_memory(&path, "   \n  ").unwrap();
        assert!(!path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_utf8_without_wiping_and_ignores_bare_bullets() {
        assert!(parse_memory_notes("# Global Memory\n\n-\n*\n•\n").is_empty());

        let dir = temp_dir("utf8");
        let path = global_memory_path(&dir);
        std::fs::write(&path, [0xff, 0xfe, 0xfd]).unwrap();
        assert!(load_memory_file(&path).is_none());
        assert!(append_global_memory(&dir, "new note").is_err());
        // Original bytes must remain untouched (no silent wipe).
        assert_eq!(std::fs::read(&path).unwrap(), vec![0xff, 0xfe, 0xfd]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_memory_file_and_parent() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("symlink");
        let victim = dir.join("secret.txt");
        std::fs::write(&victim, "TOP_SECRET").unwrap();

        let proj = dir.join("repo");
        std::fs::create_dir_all(proj.join(".entropy")).unwrap();
        let mem = proj.join(".entropy/MEMORY.md");
        symlink(&victim, &mem).unwrap();

        assert!(load_memory_file(&mem).is_none());
        assert!(clear_memory_file(&mem).is_err());
        assert!(save_raw_memory(&mem, "- note").is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "TOP_SECRET");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
