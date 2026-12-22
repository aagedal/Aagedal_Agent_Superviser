//! Turn-level workspace checkpoints for `/rewind` (restore code + chat) and "This Chat" diff view.
//!
//! Uses a temporary `GIT_INDEX_FILE` to snapshot the full working tree (tracked + untracked
//! non-ignored files) as a lightweight Git tree object without ever touching the user's real
//! staging area, stash, or commit history.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use superviser_core::paths::{find_program, write_private};

static TMP_INDEX_SEQ: AtomicU64 = AtomicU64::new(1);

/// A workspace snapshot captured right before a user turn at `msg_index`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCheckpoint {
    /// Index of the user message in `Chat.messages` that this snapshot precedes.
    pub msg_index: usize,
    /// Git tree object SHA capturing tracked + untracked (non-ignored) files.
    pub tree_sha: String,
    pub created_ms: u64,
}

/// A workspace snapshot captured for inverse `/undo` / `/redo` navigation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoRedoSnapshot {
    /// Git tree object SHA capturing tracked + untracked (non-ignored) files.
    pub tree_sha: String,
    pub created_ms: u64,
    /// Monotonic sequence number used for the pinned Git ref.
    pub seq: u64,
    /// `undo_cursor` active before this transition so `/redo` restores exact position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_cursor: Option<usize>,
    /// Optional user message index associated with the restored checkpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg_index: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ChatCheckpoints {
    checkpoints: Vec<TurnCheckpoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    redo_stack: Vec<UndoRedoSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    undo_stack: Vec<UndoRedoSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    undo_cursor: Option<usize>,
    #[serde(default)]
    next_seq: u64,
}

/// Persists per-chat turn checkpoints under `<data_dir>/checkpoints/<project>/<chat>.json`,
/// pinning each tree object under `refs/superviser/checkpoints/<project>/<chat>/<msg_index>`
/// so `git gc` never prunes active checkpoints.
pub struct CheckpointStore {
    root: PathBuf,
    /// Serializes workspace Git operations (`capture`, `restore`, `undo_latest`, `redo`,
    /// `diff_since_chat_start`, `delete_*`) so concurrent calls cannot interleave tree checkouts
    /// or corrupt `undo_stack` / `redo_stack`. Always acquired before `lock`.
    op_lock: Mutex<()>,
    lock: Mutex<()>,
}

impl CheckpointStore {
    pub fn in_dir(root: PathBuf) -> Self {
        Self {
            root,
            op_lock: Mutex::new(()),
            lock: Mutex::new(()),
        }
    }

    fn path(&self, project_id: &str, chat_id: &str) -> PathBuf {
        self.root
            .join(sanitize_segment(project_id))
            .join(format!("{}.json", sanitize_segment(chat_id)))
    }

    fn project_dir(&self, project_id: &str) -> PathBuf {
        self.root.join(sanitize_segment(project_id))
    }

    fn ref_name(project_id: &str, chat_id: &str, msg_index: usize) -> String {
        format!(
            "refs/superviser/checkpoints/{}/{}/{msg_index}",
            sanitize_segment(project_id),
            sanitize_segment(chat_id)
        )
    }

    fn redo_ref_name(project_id: &str, chat_id: &str, seq: u64) -> String {
        format!(
            "refs/superviser/redo/{}/{}/{seq}",
            sanitize_segment(project_id),
            sanitize_segment(chat_id)
        )
    }

    fn undo_ref_name(project_id: &str, chat_id: &str, seq: u64) -> String {
        format!(
            "refs/superviser/undo/{}/{}/{seq}",
            sanitize_segment(project_id),
            sanitize_segment(chat_id)
        )
    }

    fn load_unlocked(&self, project_id: &str, chat_id: &str) -> ChatCheckpoints {
        let path = self.path(project_id, chat_id);
        match std::fs::read_to_string(&path) {
            Ok(s) => match serde_json::from_str(&s) {
                Ok(parsed) => parsed,
                Err(e) => {
                    tracing::warn!("corrupt checkpoints file {}: {e}", path.display());
                    ChatCheckpoints::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ChatCheckpoints::default(),
            Err(e) => {
                tracing::warn!("failed reading checkpoints {}: {e}", path.display());
                ChatCheckpoints::default()
            }
        }
    }

    fn save_unlocked(&self, project_id: &str, chat_id: &str, data: &ChatCheckpoints) -> anyhow::Result<()> {
        let path = self.path(project_id, chat_id);
        write_private(&path, serde_json::to_string_pretty(data)?.as_bytes())?;
        Ok(())
    }

    /// Lists all captured checkpoints for `(project_id, chat_id)`, ordered by `msg_index`.
    pub fn list(&self, project_id: &str, chat_id: &str) -> Vec<TurnCheckpoint> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.load_unlocked(project_id, chat_id).checkpoints
    }

    /// Returns `true` when `/redo` has at least one inverse snapshot to re-apply.
    pub fn can_redo(&self, project_id: &str, chat_id: &str) -> bool {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        !self.load_unlocked(project_id, chat_id).redo_stack.is_empty()
    }

    /// Returns `true` when `/undo` can step back to an earlier workspace snapshot.
    pub fn can_undo(&self, project_id: &str, chat_id: &str) -> bool {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let data = self.load_unlocked(project_id, chat_id);
        if !data.undo_stack.is_empty() {
            return true;
        }
        match data.undo_cursor {
            None => !data.checkpoints.is_empty(),
            Some(c) => c > 0,
        }
    }

    /// Captures the current workspace state as a Git tree object before user message `msg_index`.
    /// Returns `Ok(None)` cleanly if `project_root` is not a Git repository.
    pub fn capture(
        &self,
        project_root: &Path,
        project_id: &str,
        chat_id: &str,
        msg_index: usize,
    ) -> anyhow::Result<Option<TurnCheckpoint>> {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(tree_sha) = snapshot_git_tree_in(project_root, Some(&self.root))? else {
            return Ok(None);
        };
        pin_git_ref(project_root, &Self::ref_name(project_id, chat_id, msg_index), &tree_sha);
        let cp = TurnCheckpoint {
            msg_index,
            tree_sha,
            created_ms: now_ms(),
        };
        let (stale_redo, stale_undo): (Vec<u64>, Vec<u64>) = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut data = self.load_unlocked(project_id, chat_id);
            data.checkpoints.retain(|c| c.msg_index != msg_index);
            data.checkpoints.push(cp.clone());
            data.checkpoints.sort_by_key(|c| c.msg_index);
            // A new forward turn invalidates any pending redo/undo navigation history.
            let stale_redo = data.redo_stack.drain(..).map(|s| s.seq).collect();
            let stale_undo = data.undo_stack.drain(..).map(|s| s.seq).collect();
            data.undo_cursor = None;
            self.save_unlocked(project_id, chat_id, &data)?;
            (stale_redo, stale_undo)
        };
        for seq in stale_redo {
            delete_git_ref(project_root, &Self::redo_ref_name(project_id, chat_id, seq));
        }
        for seq in stale_undo {
            delete_git_ref(project_root, &Self::undo_ref_name(project_id, chat_id, seq));
        }
        Ok(Some(cp))
    }

    /// Copies checkpoints up to `up_to_msg_index` when a chat is forked.
    pub fn copy_for_fork(
        &self,
        project_id: &str,
        from_chat: &str,
        to_chat: &str,
        up_to_msg_index: usize,
    ) {
        self.copy_for_fork_and_pin(None, project_id, from_chat, to_chat, up_to_msg_index);
    }

    /// Copies checkpoints up to `up_to_msg_index` when a chat is forked and pins Git refs for
    /// `to_chat` when `project_root` is provided so deleting `from_chat` cannot allow `git gc`
    /// to prune the forked chat's checkpoint trees.
    pub fn copy_for_fork_and_pin(
        &self,
        project_root: Option<&Path>,
        project_id: &str,
        from_chat: &str,
        to_chat: &str,
        up_to_msg_index: usize,
    ) {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let kept = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let src = self.load_unlocked(project_id, from_chat);
            let kept: Vec<TurnCheckpoint> = src
                .checkpoints
                .into_iter()
                .filter(|c| c.msg_index <= up_to_msg_index)
                .collect();
            if !kept.is_empty() {
                let _ = self.save_unlocked(
                    project_id,
                    to_chat,
                    &ChatCheckpoints {
                        checkpoints: kept.clone(),
                        ..Default::default()
                    },
                );
            }
            kept
        };
        if let Some(root) = project_root
            && is_git_repo(root)
        {
            for cp in kept {
                pin_git_ref(root, &Self::ref_name(project_id, to_chat, cp.msg_index), &cp.tree_sha);
            }
        }
    }

    /// Restores the working tree of `project_root` to the checkpoint recorded for `msg_index`,
    /// first capturing an inverse snapshot on the redo stack so `/redo` can re-apply the prior
    /// workspace state cleanly.
    pub fn restore(
        &self,
        project_root: &Path,
        project_id: &str,
        chat_id: &str,
        msg_index: usize,
    ) -> anyhow::Result<TurnCheckpoint> {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let cp = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let data = self.load_unlocked(project_id, chat_id);
            data.checkpoints
                .into_iter()
                .find(|c| c.msg_index == msg_index)
                .with_context(|| format!("no workspace checkpoint saved for turn {msg_index}"))?
        };
        let pre_restore_tree = snapshot_git_tree_in(project_root, Some(&self.root))?;
        restore_git_tree_in(project_root, &cp.tree_sha, Some(&self.root))?;
        let (dropped, dropped_undo, pinned_redo): (Vec<usize>, Vec<u64>, Option<(u64, String)>) = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut data = self.load_unlocked(project_id, chat_id);
            let prev_cursor = data.undo_cursor;
            let pinned_redo = if let Some(tree_sha) = pre_restore_tree {
                data.next_seq = data.next_seq.saturating_add(1);
                let seq = data.next_seq;
                data.redo_stack.push(UndoRedoSnapshot {
                    tree_sha: tree_sha.clone(),
                    created_ms: now_ms(),
                    seq,
                    prev_cursor,
                    msg_index: Some(msg_index),
                });
                Some((seq, tree_sha))
            } else {
                None
            };
            let dropped_undo = data.undo_stack.drain(..).map(|s| s.seq).collect();
            let mut removed = Vec::new();
            data.checkpoints.retain(|c| {
                let keep = c.msg_index <= msg_index;
                if !keep {
                    removed.push(c.msg_index);
                }
                keep
            });
            data.undo_cursor = data.checkpoints.iter().position(|c| c.msg_index == msg_index);
            self.save_unlocked(project_id, chat_id, &data)?;
            (removed, dropped_undo, pinned_redo)
        };
        if let Some((seq, tree_sha)) = pinned_redo {
            pin_git_ref(project_root, &Self::redo_ref_name(project_id, chat_id, seq), &tree_sha);
        }
        for idx in dropped {
            delete_git_ref(project_root, &Self::ref_name(project_id, chat_id, idx));
        }
        for seq in dropped_undo {
            delete_git_ref(project_root, &Self::undo_ref_name(project_id, chat_id, seq));
        }
        Ok(cp)
    }

    /// Steps the working tree back one checkpoint (`/undo`), capturing an exact inverse snapshot on
    /// the redo stack so `/redo` can re-apply the undone changes without losing files.
    pub fn undo_latest(
        &self,
        project_root: &Path,
        project_id: &str,
        chat_id: &str,
    ) -> anyhow::Result<Option<usize>> {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        enum UndoTarget {
            FromUndoStack(UndoRedoSnapshot),
            FromCheckpoint {
                idx: usize,
                cp: TurnCheckpoint,
            },
        }

        let target = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let data = self.load_unlocked(project_id, chat_id);
            if let Some(snap) = data.undo_stack.last().cloned() {
                UndoTarget::FromUndoStack(snap)
            } else if data.checkpoints.is_empty() {
                bail!("No workspace checkpoints saved for this chat yet.");
            } else {
                let idx = match data.undo_cursor {
                    None => data.checkpoints.len() - 1,
                    Some(0) => bail!("Already at the earliest workspace checkpoint for this chat."),
                    Some(c) => c.min(data.checkpoints.len()) - 1,
                };
                UndoTarget::FromCheckpoint {
                    idx,
                    cp: data.checkpoints[idx].clone(),
                }
            }
        };

        let pre_undo_tree = snapshot_git_tree_in(project_root, Some(&self.root))?
            .context("project folder is not a Git repository")?;
        let target_tree = match &target {
            UndoTarget::FromUndoStack(snap) => &snap.tree_sha,
            UndoTarget::FromCheckpoint { cp, .. } => &cp.tree_sha,
        };
        restore_git_tree_in(project_root, target_tree, Some(&self.root))?;

        let (redo_seq, popped_undo_seq, restored_msg_idx) = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut data = self.load_unlocked(project_id, chat_id);
            let prev_cursor = data.undo_cursor;
            data.next_seq = data.next_seq.saturating_add(1);
            let redo_seq = data.next_seq;
            let (popped_undo_seq, restored_msg_idx) = match target {
                UndoTarget::FromUndoStack(snap) => {
                    let popped = data.undo_stack.pop().map(|s| s.seq);
                    data.undo_cursor = snap.prev_cursor;
                    (popped, snap.msg_index)
                }
                UndoTarget::FromCheckpoint { idx, cp } => {
                    data.undo_cursor = Some(idx);
                    (None, Some(cp.msg_index))
                }
            };
            data.redo_stack.push(UndoRedoSnapshot {
                tree_sha: pre_undo_tree.clone(),
                created_ms: now_ms(),
                seq: redo_seq,
                prev_cursor,
                msg_index: restored_msg_idx,
            });
            self.save_unlocked(project_id, chat_id, &data)?;
            (redo_seq, popped_undo_seq, restored_msg_idx)
        };

        pin_git_ref(project_root, &Self::redo_ref_name(project_id, chat_id, redo_seq), &pre_undo_tree);
        if let Some(seq) = popped_undo_seq {
            delete_git_ref(project_root, &Self::undo_ref_name(project_id, chat_id, seq));
        }
        Ok(restored_msg_idx)
    }

    /// Re-applies the most recent `/undo` or workspace rewind (`/redo`), pushing the current
    /// working tree back onto the undo stack so `/undo` can step back again.
    pub fn redo(
        &self,
        project_root: &Path,
        project_id: &str,
        chat_id: &str,
    ) -> anyhow::Result<UndoRedoSnapshot> {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let entry = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let data = self.load_unlocked(project_id, chat_id);
            data.redo_stack
                .last()
                .cloned()
                .context("Nothing to redo for this chat.")?
        };
        let pre_redo_tree = snapshot_git_tree_in(project_root, Some(&self.root))?
            .context("project folder is not a Git repository")?;
        restore_git_tree_in(project_root, &entry.tree_sha, Some(&self.root))?;

        let (undo_seq, popped_redo_seq) = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let mut data = self.load_unlocked(project_id, chat_id);
            let prev_cursor = data.undo_cursor;
            let popped = data.redo_stack.pop().map(|s| s.seq);
            data.next_seq = data.next_seq.saturating_add(1);
            let undo_seq = data.next_seq;
            data.undo_stack.push(UndoRedoSnapshot {
                tree_sha: pre_redo_tree.clone(),
                created_ms: now_ms(),
                seq: undo_seq,
                prev_cursor,
                msg_index: entry.msg_index,
            });
            data.undo_cursor = entry.prev_cursor;
            self.save_unlocked(project_id, chat_id, &data)?;
            (undo_seq, popped)
        };

        pin_git_ref(project_root, &Self::undo_ref_name(project_id, chat_id, undo_seq), &pre_redo_tree);
        if let Some(seq) = popped_redo_seq {
            delete_git_ref(project_root, &Self::redo_ref_name(project_id, chat_id, seq));
        }
        Ok(entry)
    }

    /// Deletes persisted checkpoints and any pinned Git refs for a deleted chat.
    pub fn delete_chat(&self, project_root: Option<&Path>, project_id: &str, chat_id: &str) {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (indices, redo_seqs, undo_seqs): (Vec<usize>, Vec<u64>, Vec<u64>) = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let data = self.load_unlocked(project_id, chat_id);
            let _ = std::fs::remove_file(self.path(project_id, chat_id));
            (
                data.checkpoints.into_iter().map(|c| c.msg_index).collect(),
                data.redo_stack.into_iter().map(|s| s.seq).collect(),
                data.undo_stack.into_iter().map(|s| s.seq).collect(),
            )
        };
        if let Some(root) = project_root
            && is_git_repo(root)
        {
            for idx in indices {
                delete_git_ref(root, &Self::ref_name(project_id, chat_id, idx));
            }
            for seq in redo_seqs {
                delete_git_ref(root, &Self::redo_ref_name(project_id, chat_id, seq));
            }
            for seq in undo_seqs {
                delete_git_ref(root, &Self::undo_ref_name(project_id, chat_id, seq));
            }
        }
    }

    /// Deletes all persisted checkpoints and pinned Git refs for a deleted project.
    pub fn delete_project(&self, project_root: Option<&Path>, project_id: &str) {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let dir = self.project_dir(project_id);
        {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let _ = std::fs::remove_dir_all(&dir);
        }
        if let Some(root) = project_root
            && is_git_repo(root)
        {
            let seg = sanitize_segment(project_id);
            for kind in ["checkpoints", "redo", "undo"] {
                let prefix = format!("refs/superviser/{kind}/{seg}/");
                if let Ok(out) = git_cmd(root)
                    .args(["for-each-ref", "--format=%(refname)", &prefix])
                    .output()
                    && out.status.success()
                {
                    for refname in String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        delete_git_ref(root, refname);
                    }
                }
            }
        }
    }

    /// Computes a unified diff between this chat's earliest checkpoint tree and the current
    /// working tree, excluding any paths matching `hidden_paths`.
    pub fn diff_since_chat_start_filtered(
        &self,
        project_root: &Path,
        project_id: &str,
        chat_id: &str,
        hidden_paths: &[String],
    ) -> anyhow::Result<Option<String>> {
        let Some(diff) = self.diff_since_chat_start(project_root, project_id, chat_id)? else {
            return Ok(None);
        };
        Ok(Some(filter_checkpoint_diff(project_root, &diff, hidden_paths)))
    }

    /// Computes a unified diff between this chat's earliest checkpoint tree and the current
    /// working tree (including newly created untracked files) without writing orphan tree objects.
    pub fn diff_since_chat_start(
        &self,
        project_root: &Path,
        project_id: &str,
        chat_id: &str,
    ) -> anyhow::Result<Option<String>> {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let base_tree = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            self.load_unlocked(project_id, chat_id)
                .checkpoints
                .first()
                .map(|c| c.tree_sha.clone())
        };
        let Some(base_tree) = base_tree else {
            return Ok(None);
        };
        if !is_git_repo(project_root) {
            return Ok(None);
        }
        let tmp_index = TempIndexGuard::new_in(Some(&self.root), "diff");
        seed_temp_index(project_root, tmp_index.path());
        let add = git_cmd(project_root)
            .env("GIT_INDEX_FILE", tmp_index.path())
            .args(["add", "-A"])
            .output()
            .context("staging working tree for checkpoint diff")?;
        if !add.status.success() {
            bail!("checkpoint diff add failed: {}", String::from_utf8_lossy(&add.stderr).trim());
        }
        validate_tree_sha(&base_tree)?;
        const MAX_DIFF_BYTES: usize = 8 * 1024 * 1024;
        let mut child = git_cmd(project_root)
            .env("GIT_INDEX_FILE", tmp_index.path())
            .args(["diff", "--no-ext-diff", "--no-textconv", "--no-color", "--cached", &base_tree, "--"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .context("running git diff between chat checkpoint and working tree")?;
        let stderr_pipe = child.stderr.take();
        let stderr_handle = std::thread::spawn(move || {
            use std::io::Read;
            let mut err = Vec::new();
            if let Some(pipe) = stderr_pipe {
                let _ = pipe.take(256 * 1024).read_to_end(&mut err);
            }
            err
        });
        let mut stdout_buf = Vec::new();
        if let Some(pipe) = child.stdout.take() {
            use std::io::Read;
            let _ = pipe.take(MAX_DIFF_BYTES as u64 + 1).read_to_end(&mut stdout_buf);
        }
        let truncated = stdout_buf.len() > MAX_DIFF_BYTES;
        if truncated {
            stdout_buf.truncate(MAX_DIFF_BYTES);
            let _ = child.kill();
        }
        let status = child.wait().context("waiting for git diff")?;
        let stderr_buf = stderr_handle.join().unwrap_or_default();
        drop(tmp_index);
        if !truncated && !status.success() {
            bail!("git diff failed: {}", String::from_utf8_lossy(&stderr_buf).trim());
        }
        let mut text = String::from_utf8_lossy(&stdout_buf).into_owned();
        if truncated {
            text.push_str("\n... (diff truncated at 8 MB)\n");
        }
        Ok(Some(text))
    }

    /// Computes a unified diff covering ONLY the turn starting at `turn_msg_index`, excluding any
    /// paths matching `hidden_paths`.
    pub fn diff_for_turn_filtered(
        &self,
        project_root: &Path,
        project_id: &str,
        chat_id: &str,
        turn_msg_index: usize,
        hidden_paths: &[String],
    ) -> anyhow::Result<Option<String>> {
        let Some(diff) = self.diff_for_turn(project_root, project_id, chat_id, turn_msg_index)? else {
            return Ok(None);
        };
        Ok(Some(filter_checkpoint_diff(project_root, &diff, hidden_paths)))
    }

    /// Computes a unified diff covering ONLY the turn starting at `turn_msg_index` (the checkpoint
    /// with greatest `msg_index <= turn_msg_index` up to the next checkpoint, or up to the live
    /// working tree if `turn_msg_index` is the latest recorded turn).
    pub fn diff_for_turn(
        &self,
        project_root: &Path,
        project_id: &str,
        chat_id: &str,
        turn_msg_index: usize,
    ) -> anyhow::Result<Option<String>> {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (base_tree, next_tree) = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let cps = self.load_unlocked(project_id, chat_id).checkpoints;
            let Some(pos) = cps.iter().rposition(|c| c.msg_index <= turn_msg_index) else {
                return Ok(None);
            };
            let base = cps[pos].tree_sha.clone();
            let next = cps.get(pos + 1).map(|c| c.tree_sha.clone());
            (base, next)
        };
        if !is_git_repo(project_root) {
            return Ok(None);
        }
        validate_tree_sha(&base_tree)?;
        const MAX_DIFF_BYTES: usize = 8 * 1024 * 1024;
        if let Some(next_tree) = next_tree {
            validate_tree_sha(&next_tree)?;
            let mut child = git_cmd(project_root)
                .args([
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    &base_tree,
                    &next_tree,
                    "--",
                ])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .context("running git diff between turn checkpoints")?;
            let stderr_pipe = child.stderr.take();
            let stderr_handle = std::thread::spawn(move || {
                use std::io::Read;
                let mut err = Vec::new();
                if let Some(pipe) = stderr_pipe {
                    let _ = pipe.take(256 * 1024).read_to_end(&mut err);
                }
                err
            });
            let mut stdout_buf = Vec::new();
            if let Some(pipe) = child.stdout.take() {
                use std::io::Read;
                let _ = pipe.take(MAX_DIFF_BYTES as u64 + 1).read_to_end(&mut stdout_buf);
            }
            let truncated = stdout_buf.len() > MAX_DIFF_BYTES;
            if truncated {
                stdout_buf.truncate(MAX_DIFF_BYTES);
                let _ = child.kill();
            }
            let status = child.wait().context("waiting for turn git diff")?;
            let stderr_buf = stderr_handle.join().unwrap_or_default();
            if !truncated && !status.success() {
                bail!("turn git diff failed: {}", String::from_utf8_lossy(&stderr_buf).trim());
            }
            let mut text = String::from_utf8_lossy(&stdout_buf).into_owned();
            if truncated {
                text.push_str("\n... (diff truncated at 8 MB)\n");
            }
            return Ok(Some(text));
        }

        // Latest turn: diff base_tree against live working tree.
        let tmp_index = TempIndexGuard::new_in(Some(&self.root), "turndiff");
        seed_temp_index(project_root, tmp_index.path());
        let add = git_cmd(project_root)
            .env("GIT_INDEX_FILE", tmp_index.path())
            .args(["add", "-A"])
            .output()
            .context("staging working tree for turn checkpoint diff")?;
        if !add.status.success() {
            bail!("turn checkpoint diff add failed: {}", String::from_utf8_lossy(&add.stderr).trim());
        }
        let mut child = git_cmd(project_root)
            .env("GIT_INDEX_FILE", tmp_index.path())
            .args(["diff", "--no-ext-diff", "--no-textconv", "--no-color", "--cached", &base_tree, "--"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .context("running git diff between turn checkpoint and working tree")?;
        let stderr_pipe = child.stderr.take();
        let stderr_handle = std::thread::spawn(move || {
            use std::io::Read;
            let mut err = Vec::new();
            if let Some(pipe) = stderr_pipe {
                let _ = pipe.take(256 * 1024).read_to_end(&mut err);
            }
            err
        });
        let mut stdout_buf = Vec::new();
        if let Some(pipe) = child.stdout.take() {
            use std::io::Read;
            let _ = pipe.take(MAX_DIFF_BYTES as u64 + 1).read_to_end(&mut stdout_buf);
        }
        let truncated = stdout_buf.len() > MAX_DIFF_BYTES;
        if truncated {
            stdout_buf.truncate(MAX_DIFF_BYTES);
            let _ = child.kill();
        }
        let status = child.wait().context("waiting for turn git diff")?;
        let stderr_buf = stderr_handle.join().unwrap_or_default();
        drop(tmp_index);
        if !truncated && !status.success() {
            bail!("turn git diff failed: {}", String::from_utf8_lossy(&stderr_buf).trim());
        }
        let mut text = String::from_utf8_lossy(&stdout_buf).into_owned();
        if truncated {
            text.push_str("\n... (diff truncated at 8 MB)\n");
        }
        Ok(Some(text))
    }
}

fn filter_checkpoint_diff(project_root: &Path, diff: &str, hidden_paths: &[String]) -> String {
    if hidden_paths.is_empty() || diff.is_empty() {
        return diff.to_string();
    }
    let repo_prefix = git_cmd(project_root)
        .args(["rev-parse", "--show-prefix"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .trim_start_matches('/')
                .to_string()
        })
        .unwrap_or_default();
    crate::agent::filter_diff_excluding_hidden_with_prefix(diff, hidden_paths, &repo_prefix)
}

fn sanitize_segment(raw: &str) -> String {
    let mut cleaned: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') { c } else { '_' })
        .collect();
    while cleaned.starts_with('_') {
        cleaned.remove(0);
    }
    if cleaned.is_empty() {
        "_".into()
    } else {
        cleaned
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn private_temp_index_dir(store_root: Option<&Path>) -> PathBuf {
    let dir = match store_root {
        Some(r) => r.join(".tmp"),
        None => std::env::temp_dir().join(format!("superviser-cp-{}", std::process::id())),
    };
    let _ = superviser_core::paths::private_dir(&dir);
    dir
}

fn unique_temp_index(dir: &Path, kind: &str) -> PathBuf {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hash, Hasher};

    let seq = TMP_INDEX_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut h = RandomState::new().build_hasher();
    seq.hash(&mut h);
    now_ms().hash(&mut h);
    std::process::id().hash(&mut h);
    let nonce = format!("{:016x}", h.finish());
    dir.join(format!("cp-{kind}-{nonce}-{seq}"))
}

struct TempIndexGuard(PathBuf);

impl TempIndexGuard {
    #[cfg(test)]
    fn new(kind: &str) -> Self {
        Self::new_in(None, kind)
    }

    fn new_in(store_root: Option<&Path>, kind: &str) -> Self {
        let dir = private_temp_index_dir(store_root);
        let path = unique_temp_index(&dir, kind);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(Self::lock_path(&path));
        Self(path)
    }

    fn lock_path(path: &Path) -> PathBuf {
        let mut os = path.as_os_str().to_os_string();
        os.push(".lock");
        PathBuf::from(os)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempIndexGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(Self::lock_path(&self.0));
    }
}

fn git_cmd(root: &Path) -> Command {
    let git = find_program("git").unwrap_or_else(|| PathBuf::from("git"));
    let mut cmd = Command::new(git);
    // Neutralize repo-local command-execution hooks, filters, attributes, and proxies so
    // automated host-side checkpointing cannot execute unsandboxed commands planted in `.git/config`.
    cmd.current_dir(root);
    crate::git::apply_hardened_git_env_sync(&mut cmd, root, true);
    cmd
}

fn validate_tree_sha(sha: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        (40..=64).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid checkpoint tree SHA: `{sha}`"
    );
    Ok(())
}

fn pin_git_ref(root: &Path, refname: &str, tree_sha: &str) {
    if validate_tree_sha(tree_sha).is_err() {
        tracing::warn!("refusing to pin invalid checkpoint tree SHA `{tree_sha}`");
        return;
    }
    match git_cmd(root).args(["update-ref", "--", refname, tree_sha]).output() {
        Ok(out) if !out.status.success() => {
            tracing::warn!(
                "git update-ref {refname} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Err(e) => tracing::warn!("git update-ref {refname} error: {e}"),
        _ => {}
    }
}

fn delete_git_ref(root: &Path, refname: &str) {
    match git_cmd(root).args(["update-ref", "-d", "--", refname]).output() {
        Ok(out) if !out.status.success() => {
            tracing::debug!(
                "git update-ref -d {refname} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Err(e) => tracing::debug!("git update-ref -d {refname} error: {e}"),
        _ => {}
    }
}

/// Returns `true` only when `root` IS the Git repository toplevel (not a subdirectory of a
/// parent monorepo), ensuring `ls-files`/`ls-tree`/`checkout-index` paths match 1:1 and can
/// never delete or overwrite sibling folders outside `root`.
fn is_git_repo(root: &Path) -> bool {
    if let Err(e) = crate::git::check_repo_git_config_safe(root) {
        tracing::warn!("checkpoints: {e:#}");
        return false;
    }
    let Ok(out) = git_cmd(root)
        .args(["rev-parse", "--show-toplevel"])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let top = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    match (std::fs::canonicalize(&top), std::fs::canonicalize(root)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Seeds `tmp_index` from the repo's real Git index when present so force-staged gitignored
/// files (`git add -f`) remain tracked in checkpoints and are never deleted on restore.
/// Falls back to `git read-tree HEAD` when no index file exists yet.
fn seed_temp_index(root: &Path, tmp_index: &Path) {
    let copied = git_cmd(root)
        .args(["rev-parse", "--git-path", "index"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let raw = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if raw.is_empty() {
                return None;
            }
            let p = PathBuf::from(&raw);
            let full = if p.is_absolute() { p } else { root.join(p) };
            let meta = std::fs::symlink_metadata(&full).ok()?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return None;
            }
            let mut src = std::fs::File::open(&full).ok()?;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut dst = opts.open(tmp_index).ok()?;
            std::io::copy(&mut src, &mut dst).ok()?;
            // Preserve `.git/index`'s mtime so Git's racy-git detector still catches same-second,
            // same-size edits made after the index was last written (even when `seed_temp_index`
            // runs in a later second).
            if let Ok(mtime) = meta.modified() {
                let _ = dst.set_modified(mtime);
            }
            Some(())
        })
        .is_some();
    if !copied {
        // Remove any 0-byte or partial file left behind by a failed copy so `git read-tree`
        // creates a fresh index instead of failing with `index file smaller than expected`.
        let _ = std::fs::remove_file(tmp_index);
        let _ = git_cmd(root)
            .env("GIT_INDEX_FILE", tmp_index)
            .args(["read-tree", "HEAD"])
            .output();
    }
}

/// Captures tracked + untracked (non-ignored) files into a Git tree SHA using a temporary index.
fn snapshot_git_tree_in(root: &Path, store_root: Option<&Path>) -> anyhow::Result<Option<String>> {
    if !is_git_repo(root) {
        return Ok(None);
    }
    let tmp_index = TempIndexGuard::new_in(store_root, "index");
    seed_temp_index(root, tmp_index.path());

    // Stage all working-tree changes & untracked non-ignored files into the temp index only.
    let add = git_cmd(root)
        .env("GIT_INDEX_FILE", tmp_index.path())
        .args(["add", "-A"])
        .output()
        .context("git add -A into checkpoint index")?;
    if !add.status.success() {
        bail!("checkpoint git add failed: {}", String::from_utf8_lossy(&add.stderr).trim());
    }

    let write = git_cmd(root)
        .env("GIT_INDEX_FILE", tmp_index.path())
        .args(["write-tree"])
        .output()
        .context("git write-tree for checkpoint")?;
    drop(tmp_index);
    if !write.status.success() {
        bail!("checkpoint write-tree failed: {}", String::from_utf8_lossy(&write.stderr).trim());
    }
    let sha = String::from_utf8_lossy(&write.stdout).trim().to_string();
    if sha.is_empty() {
        return Ok(None);
    }
    Ok(Some(sha))
}

/// Restores `root` to match `tree_sha` without altering `.git/` or gitignored build caches.
fn restore_git_tree_in(root: &Path, tree_sha: &str, store_root: Option<&Path>) -> anyhow::Result<()> {
    if !is_git_repo(root) {
        bail!("project folder is not a Git repository");
    }
    // 1. Collect paths currently in the working tree (tracked + untracked non-ignored).
    let cur_out = git_cmd(root)
        .args(["ls-files", "-z", "--cached", "--others", "--exclude-standard"])
        .output()
        .context("listing current workspace files")?;
    if !cur_out.status.success() {
        bail!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&cur_out.stderr).trim()
        );
    }
    let current_paths: Vec<String> = String::from_utf8_lossy(&cur_out.stdout)
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();

    validate_tree_sha(tree_sha)?;
    // 2. Collect paths present in `tree_sha`.
    let tree_out = git_cmd(root)
        .args(["ls-tree", "-r", "-z", "--name-only", tree_sha])
        .output()
        .context("listing checkpoint tree files")?;
    if !tree_out.status.success() {
        bail!("checkpoint tree {tree_sha} is no longer available in Git");
    }
    let tree_paths: HashSet<String> = String::from_utf8_lossy(&tree_out.stdout)
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();

    // 2b. Verify no checkpoint file path is blocked by a non-empty directory containing files
    //     that Step 3 will not remove (e.g. gitignored files), before deleting anything.
    //     Recursively inspect nested subdirectories because `git ls-files` only lists leaf files,
    //     never intermediate directory paths.
    fn dir_has_unremovable_blocker(
        dir: &Path,
        rel_prefix: &str,
        current_set: &HashSet<&str>,
        is_root: bool,
    ) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return true;
        };
        let mut has_entries = false;
        for entry in entries {
            has_entries = true;
            let Ok(e) = entry else {
                return true;
            };
            let child_path = e.path();
            let Ok(meta) = std::fs::symlink_metadata(&child_path) else {
                return true;
            };
            let child_rel = format!("{rel_prefix}{}", e.file_name().to_string_lossy());
            if !meta.file_type().is_symlink() && meta.is_dir() {
                if dir_has_unremovable_blocker(&child_path, &format!("{child_rel}/"), current_set, false) {
                    return true;
                }
            } else if !current_set.contains(child_rel.as_str()) {
                return true;
            }
        }
        // An empty nested subdirectory is not listed by `git ls-files` and won't be pruned by
        // Step 3, so it would still block `remove_dir` on `p` in Step 3b.
        !is_root && !has_entries
    }

    let current_set: HashSet<&str> = current_paths.iter().map(String::as_str).collect();
    for rel in &tree_paths {
        let p = root.join(rel);
        if let Ok(meta) = std::fs::symlink_metadata(&p)
            && !meta.file_type().is_symlink()
            && meta.is_dir()
            && dir_has_unremovable_blocker(&p, &format!("{rel}/"), &current_set, true)
        {
            bail!("cannot restore `{rel}`: a non-empty directory blocks this path");
        }
    }

    // 3. Remove files (and now-empty parent subdirectories) created after the checkpoint,
    //    without ever traversing a symlinked parent directory outside the workspace.
    for rel in current_paths {
        if !tree_paths.contains(&rel) {
            remove_untracked_file_safely(root, &rel);
        }
    }

    // 3b. Remove any now-empty non-symlink directory that replaced a file in `tree_paths`
    //     so `git checkout-index` doesn't fail with `Is a directory`.
    for rel in &tree_paths {
        remove_empty_blocking_dir_safely(root, rel);
    }

    // 4. Checkout all files from `tree_sha` via a temporary index so we don't clobber staging.
    let tmp_index = TempIndexGuard::new_in(store_root, "restore");

    let read = git_cmd(root)
        .env("GIT_INDEX_FILE", tmp_index.path())
        .args(["read-tree", tree_sha])
        .output()
        .context("reading checkpoint tree")?;
    if !read.status.success() {
        bail!("git read-tree failed: {}", String::from_utf8_lossy(&read.stderr).trim());
    }

    let checkout = git_cmd(root)
        .env("GIT_INDEX_FILE", tmp_index.path())
        .args(["checkout-index", "-a", "-f"])
        .output()
        .context("checking out checkpoint tree")?;
    drop(tmp_index);
    if !checkout.status.success() {
        bail!("git checkout-index failed: {}", String::from_utf8_lossy(&checkout.stderr).trim());
    }

    Ok(())
}

/// Safely removes an empty non-symlink directory at `rel` inside `root` when a checkpoint
/// file was replaced by an empty directory, without ever traversing a symlinked parent.
fn remove_empty_blocking_dir_safely(root: &Path, rel: &str) {
    let mut cur = root.to_path_buf();
    let mut components = Vec::new();
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::Normal(part) => components.push(part),
            _ => return,
        }
    }
    let Some((leaf, parents)) = components.split_last() else {
        return;
    };
    for part in parents {
        cur.push(part);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
            _ => return,
        }
    }
    cur.push(leaf);
    if let Ok(meta) = std::fs::symlink_metadata(&cur)
        && !meta.file_type().is_symlink()
        && meta.is_dir()
    {
        let _ = std::fs::remove_dir(&cur);
    }
}

/// Safely deletes an untracked/post-checkpoint file `rel` inside `root` and any
/// now-empty intermediate subdirectories without ever following symlinks.
fn remove_untracked_file_safely(root: &Path, rel: &str) {
    let mut components = Vec::new();
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::Normal(part) => components.push(part),
            _ => return,
        }
    }
    let Some((leaf, parents)) = components.split_last() else {
        return;
    };
    let mut cur = root.to_path_buf();
    let mut parent_dirs = Vec::with_capacity(parents.len());
    for part in parents {
        cur.push(part);
        let Ok(meta) = std::fs::symlink_metadata(&cur) else {
            return;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return;
        }
        parent_dirs.push(cur.clone());
    }
    let full = cur.join(leaf);
    let Ok(leaf_meta) = std::fs::symlink_metadata(&full) else {
        return;
    };
    if (leaf_meta.file_type().is_file() || leaf_meta.file_type().is_symlink())
        && std::fs::remove_file(&full).is_ok()
    {
        for dir in parent_dirs.into_iter().rev() {
            if std::fs::remove_dir(&dir).is_err() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_diffs_and_restores_working_tree_including_untracked() {
        let dir = std::env::temp_dir().join(format!("superviser-cp-test-{}", std::process::id()));
        let store_dir = std::env::temp_dir().join(format!("superviser-cp-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&store_dir);
        std::fs::create_dir_all(&dir).unwrap();

        let run = |args: &[&str]| {
            let st = Command::new("git").current_dir(&dir).args(args).status().unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run(&["init"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(dir.join("a.txt"), "v1\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-m", "init"]);

        let store = CheckpointStore::in_dir(store_dir.clone());
        let cp0 = store.capture(&dir, "proj", "chat1", 0).unwrap().expect("checkpoint");
        assert!(!cp0.tree_sha.is_empty());

        // Modify tracked file and create an untracked file inside a nested subdirectory.
        std::fs::write(dir.join("a.txt"), "v2\n").unwrap();
        std::fs::create_dir_all(dir.join("nested/sub")).unwrap();
        std::fs::write(dir.join("nested/sub/new.txt"), "hello\n").unwrap();

        let cp1 = store.capture(&dir, "proj", "chat1", 2).unwrap().expect("checkpoint 2");
        assert_ne!(cp0.tree_sha, cp1.tree_sha);

        let diff = store.diff_since_chat_start(&dir, "proj", "chat1").unwrap().unwrap();
        assert!(diff.contains("-v1") && diff.contains("+v2"), "diff: {diff}");
        assert!(diff.contains("nested/sub/new.txt"), "diff: {diff}");

        // Restore back to checkpoint 0: removes nested file + empty dirs, prunes later checkpoints,
        // and pushes an inverse snapshot onto the redo stack.
        store.restore(&dir, "proj", "chat1", 0).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "v1\n");
        assert!(!dir.join("nested/sub/new.txt").exists(), "untracked file should be removed on restore");
        assert!(!dir.join("nested").exists(), "empty nested dir created after checkpoint should be removed");
        assert_eq!(store.list("proj", "chat1").len(), 1);
        assert!(store.can_redo("proj", "chat1"));

        // Redo re-applies the pre-restore state cleanly (including untracked nested file).
        store.redo(&dir, "proj", "chat1").unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "v2\n");
        assert_eq!(std::fs::read_to_string(dir.join("nested/sub/new.txt")).unwrap(), "hello\n");
        assert!(!store.can_redo("proj", "chat1"));
        assert!(store.can_undo("proj", "chat1"));

        // Undo steps back to v1 again.
        store.undo_latest(&dir, "proj", "chat1").unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "v1\n");

        // Regression test: `seed_temp_index` must preserve `.git/index`'s mtime so Git's
        // racy-git detector still catches same-second, same-size edits even when the temp
        // index is created in a later second.
        let idx_mtime = std::fs::metadata(dir.join(".git/index")).unwrap().modified().unwrap();
        let probe_tmp = TempIndexGuard::new_in(Some(&store_dir), "mtime-probe");
        seed_temp_index(&dir, probe_tmp.path());
        assert_eq!(
            std::fs::metadata(probe_tmp.path()).unwrap().modified().unwrap(),
            idx_mtime,
            "seeded temp index must preserve .git/index mtime"
        );
        drop(probe_tmp);

        let orig_mtime = std::fs::metadata(dir.join("a.txt")).unwrap().modified().unwrap();
        std::fs::write(dir.join("a.txt"), "v3\n").unwrap();
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("a.txt"))
            .unwrap()
            .set_modified(orig_mtime);
        let racy_diff = store.diff_since_chat_start(&dir, "proj", "chat1").unwrap().unwrap();
        assert!(
            racy_diff.contains("-v1") && racy_diff.contains("+v3"),
            "same-size racy edit must appear in diff: {racy_diff}"
        );
        assert!(!dir.join("nested/sub/new.txt").exists());
        assert!(store.can_redo("proj", "chat1"));

        // Deleting chat removes persisted checkpoints and pinned Git refs.
        store.delete_chat(Some(&dir), "proj", "chat1");
        assert!(store.list("proj", "chat1").is_empty());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&store_dir);
    }

    #[test]
    fn multi_step_undo_and_redo_round_trip() {
        let dir = std::env::temp_dir().join(format!("superviser-cp-undoredo-{}", std::process::id()));
        let store_dir = std::env::temp_dir().join(format!("superviser-cp-undoredo-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&store_dir);
        std::fs::create_dir_all(&dir).unwrap();

        let run = |args: &[&str]| {
            let st = Command::new("git").current_dir(&dir).args(args).status().unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run(&["init"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(dir.join("f.txt"), "v0\n").unwrap();
        run(&["add", "f.txt"]);
        run(&["commit", "-m", "init"]);

        let store = CheckpointStore::in_dir(store_dir.clone());
        store.capture(&dir, "p", "c", 0).unwrap();
        std::fs::write(dir.join("f.txt"), "v1\n").unwrap();
        store.capture(&dir, "p", "c", 2).unwrap();
        std::fs::write(dir.join("f.txt"), "v2\n").unwrap();

        // Undo twice: v2 -> v1 -> v0.
        assert_eq!(store.undo_latest(&dir, "p", "c").unwrap(), Some(2));
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "v1\n");
        assert_eq!(store.undo_latest(&dir, "p", "c").unwrap(), Some(0));
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "v0\n");
        assert!(store.undo_latest(&dir, "p", "c").is_err());

        // Redo twice: v0 -> v1 -> v2.
        store.redo(&dir, "p", "c").unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "v1\n");
        store.redo(&dir, "p", "c").unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "v2\n");
        assert!(store.redo(&dir, "p", "c").is_err());

        // New forward capture clears redo/undo history.
        store.undo_latest(&dir, "p", "c").unwrap();
        assert!(store.can_redo("p", "c"));
        store.capture(&dir, "p", "c", 4).unwrap();
        assert!(!store.can_redo("p", "c"));

        store.delete_project(Some(&dir), "p");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&store_dir);
    }

    #[test]
    fn copy_for_fork_filters_indices_and_non_git_dir_returns_none() {
        let non_git = std::env::temp_dir().join(format!("superviser-cp-nongit-{}", std::process::id()));
        let store_dir = std::env::temp_dir().join(format!("superviser-cp-fork-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&non_git);
        let _ = std::fs::remove_dir_all(&store_dir);
        std::fs::create_dir_all(&non_git).unwrap();

        let store = CheckpointStore::in_dir(store_dir.clone());
        assert_eq!(store.capture(&non_git, "p", "c1", 0).unwrap(), None);
        let tmp_dir = private_temp_index_dir(Some(&store_dir));
        assert_ne!(unique_temp_index(&tmp_dir, "diff"), unique_temp_index(&tmp_dir, "diff"));

        // Seed 3 checkpoints directly and fork at msg_index 2.
        store
            .save_unlocked(
                "p",
                "c1",
                &ChatCheckpoints {
                    checkpoints: vec![
                        TurnCheckpoint { msg_index: 0, tree_sha: "t0".into(), created_ms: 1 },
                        TurnCheckpoint { msg_index: 2, tree_sha: "t2".into(), created_ms: 2 },
                        TurnCheckpoint { msg_index: 4, tree_sha: "t4".into(), created_ms: 3 },
                    ],
                    ..Default::default()
                },
            )
            .unwrap();
        store.copy_for_fork("p", "c1", "c2", 2);
        let forked = store.list("p", "c2");
        assert_eq!(forked.len(), 2);
        assert_eq!(forked[0].msg_index, 0);
        assert_eq!(forked[1].msg_index, 2);

        store.delete_project(None, "p");
        assert!(store.list("p", "c1").is_empty());
        assert!(store.list("p", "c2").is_empty());

        let _ = std::fs::remove_dir_all(&non_git);
        let _ = std::fs::remove_dir_all(&store_dir);
    }

    #[test]
    fn temp_index_guard_cleans_up_on_drop_and_concurrent_undo_redo_serializes() {
        // 1. TempIndexGuard deletes its backing file automatically on drop.
        let path = {
            let guard = TempIndexGuard::new("guard-test");
            std::fs::write(guard.path(), b"dummy-index").unwrap();
            assert!(guard.path().exists());
            guard.path().to_path_buf()
        };
        assert!(!path.exists(), "TempIndexGuard must remove temp index file on drop");

        // 2. Concurrent capture / undo / redo calls serialize cleanly under `op_lock`.
        use std::sync::Arc;
        let dir = std::env::temp_dir().join(format!("superviser-cp-conc-{}", std::process::id()));
        let store_dir = std::env::temp_dir().join(format!("superviser-cp-conc-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&store_dir);
        std::fs::create_dir_all(&dir).unwrap();

        let run = |args: &[&str]| {
            let st = Command::new("git").current_dir(&dir).args(args).status().unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run(&["init"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(dir.join("x.txt"), "v0\n").unwrap();
        run(&["add", "x.txt"]);
        run(&["commit", "-m", "init"]);

        let store = Arc::new(CheckpointStore::in_dir(store_dir.clone()));
        store.capture(&dir, "p", "c", 0).unwrap();
        std::fs::write(dir.join("x.txt"), "v1\n").unwrap();
        store.capture(&dir, "p", "c", 2).unwrap();
        std::fs::write(dir.join("x.txt"), "v2\n").unwrap();

        // Two threads racing `undo_latest`: both succeed cleanly (one gets turn 2, one gets turn 0)
        // and final state is v0 with 2 redo entries (never corrupted/duplicated).
        let s1 = Arc::clone(&store);
        let d1 = dir.clone();
        let h1 = std::thread::spawn(move || s1.undo_latest(&d1, "p", "c"));
        let s2 = Arc::clone(&store);
        let d2 = dir.clone();
        let h2 = std::thread::spawn(move || s2.undo_latest(&d2, "p", "c"));
        let r1 = h1.join().unwrap().unwrap();
        let r2 = h2.join().unwrap().unwrap();
        let mut results = vec![r1, r2];
        results.sort();
        assert_eq!(results, vec![Some(0), Some(2)]);
        assert_eq!(std::fs::read_to_string(dir.join("x.txt")).unwrap(), "v0\n");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&store_dir);
    }

    #[cfg(unix)]
    #[test]
    fn restore_does_not_follow_symlinked_parent_outside_workspace() {
        let base = std::env::temp_dir().join(format!("superviser-cp-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let outside = base.join("outside");
        let store_dir = base.join("store");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(outside.join("nested")).unwrap();
        let victim = outside.join("nested/victim.txt");
        std::fs::write(&victim, "precious host file\n").unwrap();

        let run = |args: &[&str]| {
            let st = Command::new("git").current_dir(&repo).args(args).status().unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run(&["init"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        run(&["add", "base.txt"]);
        run(&["commit", "-m", "init"]);

        let store = CheckpointStore::in_dir(store_dir);
        store.capture(&repo, "p", "c", 0).unwrap();

        // Stage a file under `sub/nested/victim.txt`, then replace `sub` with a symlink to `outside`.
        std::fs::create_dir_all(repo.join("sub/nested")).unwrap();
        std::fs::write(repo.join("sub/nested/victim.txt"), "staged\n").unwrap();
        run(&["add", "sub/nested/victim.txt"]);
        std::fs::remove_dir_all(repo.join("sub")).unwrap();
        std::os::unix::fs::symlink(&outside, repo.join("sub")).unwrap();

        store.undo_latest(&repo, "p", "c").unwrap();
        assert!(
            victim.exists(),
            "restore_git_tree must never delete files outside workspace through symlinked parents"
        );
        assert!(
            outside.join("nested").is_dir(),
            "restore_git_tree must never remove directories outside workspace through symlinked parents"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_replaces_empty_blocking_dir_and_rejects_nonempty_ignored_dir_before_deleting() {
        let base = std::env::temp_dir().join(format!("superviser-cp-dirblock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let store_dir = base.join("store");
        std::fs::create_dir_all(&repo).unwrap();

        let run = |args: &[&str]| {
            let st = Command::new("git").current_dir(&repo).args(args).status().unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run(&["init"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(repo.join(".gitignore"), "*.ignored\n").unwrap();
        std::fs::write(repo.join("target"), "original-file\n").unwrap();
        run(&["add", ".gitignore", "target"]);
        run(&["commit", "-m", "init"]);

        let store = CheckpointStore::in_dir(store_dir);
        store.capture(&repo, "p", "c", 0).unwrap();

        // Replace `target` with a directory containing a gitignored file + add a post-checkpoint file.
        std::fs::remove_file(repo.join("target")).unwrap();
        std::fs::create_dir(repo.join("target")).unwrap();
        std::fs::write(repo.join("target/keep.ignored"), "ignored\n").unwrap();
        std::fs::write(repo.join("later.txt"), "later\n").unwrap();
        assert!(store.undo_latest(&repo, "p", "c").is_err());
        // Must fail BEFORE deleting `later.txt`.
        assert!(repo.join("later.txt").exists());

        // Once the blocking directory is empty, restore removes it and restores `target`.
        std::fs::remove_file(repo.join("target/keep.ignored")).unwrap();
        store.undo_latest(&repo, "p", "c").unwrap();
        assert_eq!(std::fs::read_to_string(repo.join("target")).unwrap(), "original-file\n");
        assert!(!repo.join("later.txt").exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn diff_for_turn_isolates_single_turn_deltas() {
        let base = std::env::temp_dir().join(format!(
            "superviser-cp-turndiff-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let store_dir = base.join("store");
        std::fs::create_dir_all(&repo).unwrap();

        let run = |args: &[&str]| {
            let st = Command::new("git").current_dir(&repo).args(args).status().unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run(&["init"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test"]);
        std::fs::write(repo.join("a.txt"), "v0\n").unwrap();
        std::fs::write(repo.join("b.txt"), "v0\n").unwrap();
        run(&["add", "a.txt", "b.txt"]);
        run(&["commit", "-m", "init"]);

        let store = CheckpointStore::in_dir(store_dir);
        // Turn 1 starts at msg 0, modifies only a.txt
        store.capture(&repo, "p", "c", 0).unwrap();
        std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
        // Turn 2 starts at msg 2, modifies only b.txt
        store.capture(&repo, "p", "c", 2).unwrap();
        std::fs::write(repo.join("b.txt"), "v2\n").unwrap();

        let turn1 = store.diff_for_turn(&repo, "p", "c", 1).unwrap().unwrap();
        assert!(turn1.contains("a.txt") && turn1.contains("+v1"));
        assert!(!turn1.contains("b.txt"));

        let turn2 = store.diff_for_turn(&repo, "p", "c", 3).unwrap().unwrap();
        assert!(turn2.contains("b.txt") && turn2.contains("+v2"));
        assert!(!turn2.contains("a.txt"));

        let _ = std::fs::remove_dir_all(&base);
    }
}
