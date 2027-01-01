//! Downloads the user paused: their partial (`.part`) files stay on disk, and Resume starts the
//! same download again, which picks up from those files. Saved in `<data>/paused_downloads.json`
//! so Resume also works after a restart.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use superviser_core::catalog::CatalogModel;
use superviser_core::knowledge::{RemoteGuidePack, RemoteLibrary};
use superviser_core::paths::{Paths, write_private};

use crate::events::DownloadEvent;

/// What to start again on Resume.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResumeKind {
    Model { model: Box<CatalogModel> },
    Judge,
    Knowledge { remote: Box<RemoteLibrary> },
    CuratedKnowledge {
        slug_name: String,
        flavour: String,
        display_title: String,
        approx_bytes: u64,
    },
    GuidePack { remote: Box<RemoteGuidePack> },
    CuratedGuidePack { pack_key: String },
}

impl ResumeKind {
    /// Folders holding this download's partial files, which the stale-partial sweep must keep.
    pub fn partial_dirs(&self, paths: &Paths) -> Vec<PathBuf> {
        match self {
            Self::Model { model } => superviser_core::installed::model_dir(paths, model)
                .into_iter()
                .collect(),
            Self::Judge => vec![paths.judge_model()],
            Self::Knowledge { .. }
            | Self::CuratedKnowledge { .. }
            | Self::GuidePack { .. }
            | Self::CuratedGuidePack { .. } => vec![paths.knowledge()],
        }
    }
}

/// A paused download as shown in the downloads list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PausedDownload {
    pub id: String,
    pub name: String,
    pub needs: Option<u64>,
    pub done: u64,
    pub total: u64,
    pub resume: ResumeKind,
}

impl PausedDownload {
    pub fn event(&self) -> DownloadEvent {
        DownloadEvent {
            id: self.id.clone(),
            name: self.name.clone(),
            needs: self.needs,
            done: self.done,
            total: self.total,
            finished: false,
            error: None,
            paused: true,
        }
    }
}

/// The saved list of paused downloads.
pub struct PausedDownloads {
    path: PathBuf,
    map: Mutex<BTreeMap<String, PausedDownload>>,
}

impl PausedDownloads {
    pub fn load(path: PathBuf) -> Self {
        let map: BTreeMap<String, PausedDownload> =
            crate::state::load_json_or_backup(&path, "paused_downloads.json");
        Self {
            path,
            map: Mutex::new(map),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, PausedDownload>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, map: &BTreeMap<String, PausedDownload>) {
        let result = if map.is_empty() {
            match std::fs::remove_file(&self.path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                _ => Ok(()),
            }
        } else {
            serde_json::to_vec_pretty(map)
                .map_err(anyhow::Error::from)
                .and_then(|bytes| write_private(&self.path, &bytes).map_err(Into::into))
        };
        if let Err(e) = result {
            tracing::warn!("failed to save paused downloads: {e:#}");
        }
    }

    pub fn insert(&self, paused: PausedDownload) {
        let mut map = self.lock();
        map.insert(paused.id.clone(), paused);
        self.save(&map);
    }

    pub fn remove(&self, id: &str) -> Option<PausedDownload> {
        let mut map = self.lock();
        let removed = map.remove(id);
        if removed.is_some() {
            self.save(&map);
        }
        removed
    }

    pub fn contains(&self, id: &str) -> bool {
        self.lock().contains_key(id)
    }

    pub fn list(&self) -> Vec<PausedDownload> {
        self.lock().values().cloned().collect()
    }

    /// Partial-file folders of every paused download.
    pub fn partial_dirs(&self, paths: &Paths) -> Vec<PathBuf> {
        self.lock()
            .values()
            .flat_map(|p| p.resume.partial_dirs(paths))
            .collect()
    }
}

/// Deletes the `.part` files under `dir` (a cancelled paused download).
pub fn remove_partials_in(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            remove_partials_in(&path);
        } else if path.extension().is_some_and(|e| e == "part") {
            let _ = std::fs::remove_file(&path);
            // A stale segment map would make the next download of this file trust ranges
            // that are no longer on disk.
            let _ = std::fs::remove_file(superviser_core::hub_segments::segments_path(&path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_reloads_paused_downloads() {
        let dir = std::env::temp_dir().join(format!("sv-paused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("paused_downloads.json");
        let store = PausedDownloads::load(path.clone());
        store.insert(PausedDownload {
            id: "judge".into(),
            name: "Judge".into(),
            needs: None,
            done: 5,
            total: 10,
            resume: ResumeKind::Judge,
        });
        store.insert(PausedDownload {
            id: "pack:x".into(),
            name: "Pack".into(),
            needs: Some(1),
            done: 1,
            total: 2,
            resume: ResumeKind::CuratedGuidePack {
                pack_key: "x".into(),
            },
        });
        let reloaded = PausedDownloads::load(path.clone());
        assert!(reloaded.contains("judge"));
        let ev = reloaded.list()[0].event();
        assert!(ev.paused && !ev.finished && ev.error.is_none());
        assert!(reloaded.remove("judge").is_some());
        assert!(reloaded.remove("pack:x").is_some());
        assert!(!path.exists(), "an empty list removes the file");

        let nested = dir.join("m/a");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("w.gguf.part"), b"x").unwrap();
        std::fs::write(nested.join("w.gguf"), b"x").unwrap();
        remove_partials_in(&dir.join("m"));
        assert!(!nested.join("w.gguf.part").exists());
        assert!(nested.join("w.gguf").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
