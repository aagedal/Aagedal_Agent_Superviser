//! Calls the guard didn't simply pass, kept as JSON lines for later inspection. Arguments can
//! hold secrets, so the file is readable by its owner only.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::{Map, Value};

/// Rotate `calls.jsonl` to `calls.jsonl.1` once it exceeds this size so the journal
/// (which records flagged tool arguments) never grows without bound on disk.
const DEFAULT_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// Tail window read on startup to recover the last entry id without loading a large journal.
const TAIL_SCAN_BYTES: u64 = 64 * 1024;
/// Maximum tail window read when the last line exceeds `TAIL_SCAN_BYTES`.
const MAX_TAIL_SCAN_BYTES: u64 = 1024 * 1024;

type PathNextId = Arc<Mutex<Option<u64>>>;

static PATH_LOCKS: LazyLock<Mutex<HashMap<PathBuf, PathNextId>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn canonicalize_lock_key(path: &Path) -> PathBuf {
    if let Ok(canon) = path.canonicalize() {
        return canon;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(canon_parent) = parent.canonicalize() {
            let mut key = canon_parent;
            for part in tail.into_iter().rev() {
                key.push(part);
            }
            return key;
        }
        cur = parent;
    }
    abs
}

fn shared_path_lock(path: &Path) -> PathNextId {
    let key = canonicalize_lock_key(path);
    let mut map = PATH_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(None)))
        .clone()
}

pub struct Journal {
    path: PathBuf,
    max_bytes: u64,
    next_id: Arc<Mutex<Option<u64>>>,
}

/// The recorded calls, oldest first; unreadable lines are skipped.
pub fn read(path: &Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry.get("id").is_some_and(Value::is_u64))
        .collect()
}

/// Scans the tail of `path`, expanding the window up to `MAX_TAIL_SCAN_BYTES` if an oversized
/// final line spans beyond `TAIL_SCAN_BYTES`, to find the max `id`.
fn last_id_in_file(path: &Path) -> Option<u64> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    let mut window = TAIL_SCAN_BYTES;
    loop {
        let start = len.saturating_sub(window);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut buf = Vec::with_capacity((len - start) as usize);
        file.read_to_end(&mut buf).ok()?;
        let text = String::from_utf8_lossy(&buf);
        if let Some(max_id) = text
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|entry| entry.get("id").and_then(Value::as_u64))
            .max()
        {
            return Some(max_id);
        }
        if start == 0 || window >= MAX_TAIL_SCAN_BYTES {
            return None;
        }
        window = window.saturating_mul(2).min(MAX_TAIL_SCAN_BYTES);
    }
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".1");
    PathBuf::from(os)
}

impl Journal {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::with_max_bytes(path, DEFAULT_MAX_BYTES)
    }

    pub fn with_max_bytes(path: impl Into<PathBuf>, max_bytes: u64) -> Self {
        let path = path.into();
        let next_id = shared_path_lock(&path);
        Self { path, max_bytes, next_id }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends `entry` with the next id, rotating when the journal exceeds `max_bytes`,
    /// and returns that id.
    pub fn append(&self, entry: Map<String, Value>) -> std::io::Result<u64> {
        let mut next = self.next_id.lock().unwrap_or_else(|e| e.into_inner());
        if !self.path.exists() && !rotated_path(&self.path).exists() {
            *next = None;
        }
        let id = match *next {
            Some(id) => id,
            None => {
                if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    #[cfg(unix)]
                    let existed = parent.exists();
                    std::fs::create_dir_all(parent)?;
                    #[cfg(unix)]
                    if !existed {
                        let _ = std::fs::set_permissions(parent, std::os::unix::fs::PermissionsExt::from_mode(0o700));
                    }
                }
                let max_id = last_id_in_file(&self.path)
                    .or_else(|| last_id_in_file(&rotated_path(&self.path)))
                    .unwrap_or(0);
                max_id.saturating_add(1)
            }
        };
        let mut line = Map::new();
        line.extend(entry);
        line.insert("id".into(), id.into());
        let encoded = format!("{}\n", Value::Object(line));

        // Rotate before writing if appending this entry would exceed the size cap.
        if self.max_bytes > 0
            && let Ok(meta) = std::fs::metadata(&self.path)
            && meta.len() > 0
            && meta.len().saturating_add(encoded.len() as u64) > self.max_bytes
        {
            let backup = rotated_path(&self.path);
            if let Err(e) = std::fs::rename(&self.path, &backup) {
                tracing::warn!("guard journal: failed to rotate {}: {e}", self.path.display());
            } else {
                #[cfg(unix)]
                let _ = std::fs::set_permissions(&backup, std::os::unix::fs::PermissionsExt::from_mode(0o600));
            }
        }

        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&self.path)?;
        #[cfg(unix)]
        file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        file.write_all(encoded.as_bytes())?;
        *next = Some(id.saturating_add(1));
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_after_existing_entries() {
        let dir = std::env::temp_dir().join(format!("guard-journal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("calls.jsonl");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "{\"id\": 7}\nnot json\n").unwrap();
        let journal = Journal::new(&path);
        let mut entry = Map::new();
        entry.insert("verdict".into(), "blocked".into());
        assert_eq!(journal.append(entry.clone()).unwrap(), 8);
        assert_eq!(journal.append(entry).unwrap(), 9);
        assert_eq!(read(&path).len(), 3);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rotates_when_exceeding_max_bytes_and_preserves_id_sequence() {
        let dir = std::env::temp_dir().join(format!("guard-journal-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("calls.jsonl");
        let journal = Journal::with_max_bytes(&path, 80);
        let mut entry = Map::new();
        entry.insert("verdict".into(), "blocked".into());
        entry.insert("summary".into(), "a".repeat(40).into());
        assert_eq!(journal.append(entry.clone()).unwrap(), 1);
        assert_eq!(journal.append(entry.clone()).unwrap(), 2);
        assert!(rotated_path(&path).is_file(), "should rotate old journal to .1");
        assert_eq!(read(&path).len(), 1);
        assert_eq!(read(&path)[0]["id"], 2);

        // Fresh Journal instance recovers ID continuity across rotation.
        let journal2 = Journal::with_max_bytes(&path, 80);
        assert_eq!(journal2.append(entry).unwrap(), 3);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recovers_id_across_oversized_last_line_beyond_initial_tail_window() {
        let dir = std::env::temp_dir().join(format!("guard-journal-bigline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("calls.jsonl");
        std::fs::create_dir_all(&dir).unwrap();
        let big_payload = "x".repeat(150 * 1024);
        std::fs::write(&path, format!("{{\"id\":42,\"arguments\":\"{big_payload}\"}}\n")).unwrap();
        let journal = Journal::new(&path);
        let mut entry = Map::new();
        entry.insert("verdict".into(), "blocked".into());
        assert_eq!(journal.append(entry).unwrap(), 43);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn separate_journal_instances_on_same_path_do_not_collide_ids() {
        let dir = std::env::temp_dir().join(format!("guard-journal-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("calls.jsonl");
        let j1 = Journal::new(&path);
        let j2 = Journal::new(&path);
        let mut entry = Map::new();
        entry.insert("verdict".into(), "blocked".into());
        assert_eq!(j1.append(entry.clone()).unwrap(), 1);
        assert_eq!(j2.append(entry.clone()).unwrap(), 2);
        assert_eq!(j1.append(entry).unwrap(), 3);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn shared_path_lock_matches_before_and_after_creation_through_symlink() {
        let dir = std::env::temp_dir().join(format!("guard-journal-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real = dir.join("real");
        let link = dir.join("link");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let before = Journal::new(link.join("calls.jsonl"));
        let mut entry = Map::new();
        entry.insert("verdict".into(), "blocked".into());
        assert_eq!(before.append(entry.clone()).unwrap(), 1);
        // After creation, constructing via the canonical path must share the exact same mutex/next_id.
        let after = Journal::new(real.join("calls.jsonl"));
        assert_eq!(after.append(entry.clone()).unwrap(), 2);
        assert_eq!(before.append(entry).unwrap(), 3);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
