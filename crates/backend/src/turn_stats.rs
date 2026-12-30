//! Per-turn token stats saved with a chat, so reply footers such as
//! `12.4k in · 3.1k cached · 812 out · 38.2 tok/s · 4.2s` survive app restarts.
//!
//! Stored under `<data>/turn_stats/<project>/<chat>.json`, keyed by the index of the turn's
//! final assistant message in `Chat.messages` (like knowledge citations).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use superviser_core::paths::write_private;

use crate::knowledge::sanitize_segment;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ChatTurnStatsFile {
    turns: BTreeMap<usize, entropy::TurnMetrics>,
}

/// Saves and loads per-chat turn metrics.
pub struct TurnStatsStore {
    root: PathBuf,
    lock: Mutex<()>,
}

impl TurnStatsStore {
    pub fn in_dir(root: PathBuf) -> Self {
        Self {
            root,
            lock: Mutex::new(()),
        }
    }

    fn project_dir(&self, project_id: &str) -> PathBuf {
        self.root.join(sanitize_segment(project_id))
    }

    fn path(&self, project_id: &str, chat_id: &str) -> PathBuf {
        self.project_dir(project_id)
            .join(format!("{}.json", sanitize_segment(chat_id)))
    }

    fn load_unlocked(&self, project_id: &str, chat_id: &str) -> ChatTurnStatsFile {
        std::fs::read_to_string(self.path(project_id, chat_id))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save_unlocked(
        &self,
        project_id: &str,
        chat_id: &str,
        data: &ChatTurnStatsFile,
    ) -> anyhow::Result<()> {
        let path = self.path(project_id, chat_id);
        if data.turns.is_empty() {
            let _ = std::fs::remove_file(&path);
            return Ok(());
        }
        write_private(&path, serde_json::to_string(data)?.as_bytes())?;
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Saves `metrics` for the turn whose final assistant message is at `msg_index`, dropping
    /// stats for later messages (they belonged to turns that were rewound or replaced).
    pub fn record(
        &self,
        project_id: &str,
        chat_id: &str,
        msg_index: usize,
        metrics: entropy::TurnMetrics,
    ) -> anyhow::Result<()> {
        let _guard = self.lock();
        let mut data = self.load_unlocked(project_id, chat_id);
        data.turns.retain(|&i, _| i < msg_index);
        data.turns.insert(msg_index, metrics);
        self.save_unlocked(project_id, chat_id, &data)
    }

    /// All saved stats for a chat, keyed by message index.
    pub fn list(&self, project_id: &str, chat_id: &str) -> BTreeMap<usize, entropy::TurnMetrics> {
        let _guard = self.lock();
        self.load_unlocked(project_id, chat_id).turns
    }

    /// Copies stats for messages before `keep_messages` into a forked chat.
    pub fn copy_for_fork(
        &self,
        project_id: &str,
        source_chat_id: &str,
        forked_chat_id: &str,
        keep_messages: usize,
    ) {
        let _guard = self.lock();
        let mut data = self.load_unlocked(project_id, source_chat_id);
        data.turns.retain(|&i, _| i < keep_messages);
        if !data.turns.is_empty() {
            let _ = self.save_unlocked(project_id, forked_chat_id, &data);
        }
    }

    pub fn delete_chat(&self, project_id: &str, chat_id: &str) {
        let _guard = self.lock();
        let _ = std::fs::remove_file(self.path(project_id, chat_id));
    }

    pub fn delete_project(&self, project_id: &str) {
        let _guard = self.lock();
        let _ = std::fs::remove_dir_all(self.project_dir(project_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(out: u64) -> entropy::TurnMetrics {
        entropy::TurnMetrics {
            completion_tokens: out,
            ..Default::default()
        }
    }

    #[test]
    fn records_lists_forks_and_deletes() {
        let root = std::env::temp_dir().join(format!("sv-turn-stats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = TurnStatsStore::in_dir(root.clone());
        store.record("p/1", "c", 3, metrics(30)).unwrap();
        store.record("p/1", "c", 7, metrics(70)).unwrap();
        let listed = store.list("p/1", "c");
        assert_eq!(listed.keys().copied().collect::<Vec<_>>(), vec![3, 7]);
        assert_eq!(listed[&7].completion_tokens, 70);

        store.copy_for_fork("p/1", "c", "fork", 5);
        assert_eq!(store.list("p/1", "fork").keys().copied().collect::<Vec<_>>(), vec![3]);

        // A rewound chat records a new turn at an earlier index: later stats are stale.
        store.record("p/1", "c", 5, metrics(50)).unwrap();
        assert_eq!(store.list("p/1", "c").keys().copied().collect::<Vec<_>>(), vec![3, 5]);

        store.delete_chat("p/1", "c");
        assert!(store.list("p/1", "c").is_empty());
        store.delete_project("p/1");
        assert!(store.list("p/1", "fork").is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
