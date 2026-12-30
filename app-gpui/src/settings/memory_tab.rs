//! Settings → Memory tab (Global Personal Memory in `<data_dir>/MEMORY.md`) and
//! Projects → [Project] → Memory section (`<project>/.entropy/MEMORY.md`).

use std::path::Path;

use gpui_kit::AnyElement;
use gpui_kit::component::switch::Switch;

use super::kit;
use super::*;
use superviser_backend::memory::{
    MAX_MEMORY_CHARS, PROJECT_MEMORY_HEADER, append_global_memory, append_memory_note,
    clear_global_memory, clear_memory_file, estimate_memory_tokens, global_memory_path,
    load_global_memory, load_memory_file, parse_memory_notes, project_memory_path,
    remove_global_memory_at, remove_project_memory_at, save_global_memory_raw,
    save_project_memory_raw, update_global_memory_at, update_project_memory_at,
};

impl SettingsWindow {
    /// Reloads `<data_dir>/MEMORY.md` off the UI thread and updates cached notes & raw text.
    pub(super) fn refresh_global_memory(&mut self, cx: &mut Context<Self>) {
        let data_dir = self.backend.app.paths.data.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let loaded = tokio::task::spawn_blocking(move || {
                let raw = load_global_memory(&data_dir).unwrap_or_default();
                let notes = parse_memory_notes(&raw);
                (raw, notes)
            })
            .await
            .unwrap_or_default();
            let _ = tx.send(loaded);
        });
        cx.spawn(async move |this, cx| {
            if let Ok((raw, notes)) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    if this.global_memory_notes != notes {
                        this.global_memory_edit_index = None;
                    }
                    this.global_memory_raw = raw;
                    this.global_memory_notes = notes;
                    this.global_memory_loaded = true;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Reloads `<data_dir>/MEMORY.md` off the UI thread and also keeps `global_memory_raw_input`
    /// in sync when it wasn't dirty against the previous snapshot (so switching back to the
    /// Memory tab after external `/memory` or `/learn` updates never leaves stale raw text).
    pub(super) fn refresh_global_memory_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let data_dir = self.backend.app.paths.data.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let loaded = tokio::task::spawn_blocking(move || {
                let raw = load_global_memory(&data_dir).unwrap_or_default();
                let notes = parse_memory_notes(&raw);
                (raw, notes)
            })
            .await
            .unwrap_or_default();
            let _ = tx.send(loaded);
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok((raw, notes)) = rx.await {
                let _ = this.update_in(cx, |this, window, cx| {
                    let was_clean = !this.global_memory_raw_mode
                        || this.global_memory_raw_input.read(cx).value().trim()
                            == this.global_memory_raw.trim();
                    if this.global_memory_notes != notes {
                        this.global_memory_edit_index = None;
                    }
                    this.global_memory_raw = raw.clone();
                    this.global_memory_notes = notes;
                    this.global_memory_loaded = true;
                    if was_clean {
                        this.global_memory_raw_input.update(cx, |s, cx| {
                            s.set_value(raw, window, cx);
                        });
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Reloads the active project's `.entropy/MEMORY.md` off the UI thread, syncing raw input
    /// if it wasn't dirty against the previous snapshot.
    pub(super) fn refresh_project_editor_memory_in(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((project_id, project_root)) = self
            .editing_project
            .as_ref()
            .map(|ed| (ed.project.id.clone(), ed.project.main().to_path_buf()))
        else {
            return;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let loaded = tokio::task::spawn_blocking(move || {
                let path = project_memory_path(&project_root);
                let raw = load_memory_file(&path).unwrap_or_default();
                let notes = parse_memory_notes(&raw);
                (raw, notes)
            })
            .await
            .unwrap_or_default();
            let _ = tx.send(loaded);
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok((raw, notes)) = rx.await {
                let _ = this.update_in(cx, |this, window, cx| {
                    if let Some(ed) = this.editing_project.as_mut()
                        && ed.project.id == project_id
                    {
                        let was_clean = !ed.memory_raw_mode
                            || ed.memory_raw_input.read(cx).value().trim() == ed.memory_raw.trim();
                        if ed.memory_notes != notes {
                            ed.memory_edit_index = None;
                        }
                        ed.memory_raw = raw.clone();
                        ed.memory_notes = notes;
                        if was_clean {
                            ed.memory_raw_input.update(cx, |s, cx| {
                                s.set_value(raw, window, cx);
                            });
                        }
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub(super) fn add_global_memory_from_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = self
            .global_memory_add_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if text.is_empty() {
            return;
        }
        let data_dir = self.backend.app.paths.data.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let (_, added) = append_global_memory(&data_dir, &text)?;
                let raw = load_global_memory(&data_dir).unwrap_or_default();
                let notes = parse_memory_notes(&raw);
                Ok::<_, anyhow::Error>((added, raw, notes))
            })
            .await
            .map_err(|e| anyhow::anyhow!("saving global memory failed: {e}"))
            .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match res {
                    Ok((added, raw, notes)) => {
                        this.global_memory_add_input.update(cx, |s, cx| {
                            s.set_value("", window, cx);
                        });
                        this.global_memory_notes = notes;
                        this.global_memory_raw = raw.clone();
                        this.global_memory_raw_input.update(cx, |s, cx| {
                            s.set_value(raw, window, cx);
                        });
                        this.global_memory_loaded = true;
                        this.confirm_clear_global_memory = false;
                        this.set_notice(
                            if added {
                                "Saved to global memory.".to_string()
                            } else {
                                "That note is already in global memory.".to_string()
                            },
                            false,
                            cx,
                        );
                    }
                    Err(err) => this.set_notice(err, true, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn save_global_memory_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(idx) = self.global_memory_edit_index else {
            return;
        };
        let updated = self
            .global_memory_edit_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let data_dir = self.backend.app.paths.data.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let changed = update_global_memory_at(&data_dir, idx, &updated)?;
                let raw = load_global_memory(&data_dir).unwrap_or_default();
                let notes = parse_memory_notes(&raw);
                Ok::<_, anyhow::Error>((changed, raw, notes))
            })
            .await
            .map_err(|e| anyhow::anyhow!("updating global memory failed: {e}"))
            .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match res {
                    Ok((changed, raw, notes)) => {
                        this.global_memory_notes = notes;
                        this.global_memory_raw = raw.clone();
                        this.global_memory_raw_input.update(cx, |s, cx| {
                            s.set_value(raw, window, cx);
                        });
                        this.global_memory_edit_index = None;
                        this.set_notice(
                            if changed {
                                "Updated global memory note.".to_string()
                            } else {
                                "Global memory changed on disk; refreshed list.".to_string()
                            },
                            false,
                            cx,
                        );
                    }
                    Err(err) => this.set_notice(err, true, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn remove_global_memory_note(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let data_dir = self.backend.app.paths.data.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let removed = remove_global_memory_at(&data_dir, idx)?;
                let raw = load_global_memory(&data_dir).unwrap_or_default();
                let notes = parse_memory_notes(&raw);
                Ok::<_, anyhow::Error>((removed, raw, notes))
            })
            .await
            .map_err(|e| anyhow::anyhow!("removing global memory note failed: {e}"))
            .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match res {
                    Ok((removed, raw, notes)) => {
                        this.global_memory_notes = notes;
                        this.global_memory_raw = raw.clone();
                        this.global_memory_raw_input.update(cx, |s, cx| {
                            s.set_value(raw, window, cx);
                        });
                        if let Some(edit_idx) = this.global_memory_edit_index {
                            if !removed
                                || edit_idx == idx
                                || edit_idx >= this.global_memory_notes.len()
                            {
                                this.global_memory_edit_index = None;
                            } else if edit_idx > idx {
                                this.global_memory_edit_index = Some(edit_idx - 1);
                            }
                        }
                        this.confirm_clear_global_memory = false;
                        this.set_notice(
                            if removed {
                                "Removed global memory note.".to_string()
                            } else {
                                "Global memory changed on disk; refreshed list.".to_string()
                            },
                            false,
                            cx,
                        );
                    }
                    Err(err) => this.set_notice(err, true, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn save_global_memory_raw_from_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let content = self.global_memory_raw_input.read(cx).value().to_string();
        let data_dir = self.backend.app.paths.data.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                save_global_memory_raw(&data_dir, &content)?;
                let raw = load_global_memory(&data_dir).unwrap_or_default();
                let notes = parse_memory_notes(&raw);
                Ok::<_, anyhow::Error>((raw, notes))
            })
            .await
            .map_err(|e| anyhow::anyhow!("saving global MEMORY.md failed: {e}"))
            .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match res {
                    Ok((raw, notes)) => {
                        this.global_memory_notes = notes;
                        this.global_memory_raw = raw.clone();
                        this.global_memory_raw_input.update(cx, |s, cx| {
                            s.set_value(raw, window, cx);
                        });
                        this.global_memory_loaded = true;
                        this.global_memory_edit_index = None;
                        this.confirm_clear_global_memory = false;
                        this.set_notice("Saved global MEMORY.md.".to_string(), false, cx);
                    }
                    Err(err) => this.set_notice(err, true, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn clear_global_memory_confirmed(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let data_dir = self.backend.app.paths.data.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || clear_global_memory(&data_dir))
                .await
                .map_err(|e| anyhow::anyhow!("clearing global memory failed: {e}"))
                .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match res {
                    Ok(_) => {
                        this.global_memory_notes.clear();
                        this.global_memory_raw.clear();
                        this.global_memory_raw_input.update(cx, |s, cx| {
                            s.set_value("", window, cx);
                        });
                        this.global_memory_edit_index = None;
                        this.confirm_clear_global_memory = false;
                        this.set_notice("Cleared global memory.".to_string(), false, cx);
                    }
                    Err(err) => this.set_notice(err, true, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ── Project Memory actions (for `editing_project`) ───────────────────────

    pub(super) fn add_project_editor_memory_note(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((project_root, text)) = self.editing_project.as_ref().map(|ed| {
            (
                ed.project.main().to_path_buf(),
                ed.memory_add_input.read(cx).value().trim().to_string(),
            )
        }) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let root_for_task = project_root.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let path = project_memory_path(&root_for_task);
                let (_, added) = append_memory_note(&path, PROJECT_MEMORY_HEADER, &text)?;
                let raw = load_memory_file(&path).unwrap_or_default();
                let notes = parse_memory_notes(&raw);
                Ok::<_, anyhow::Error>((added, raw, notes))
            })
            .await
            .map_err(|e| anyhow::anyhow!("saving project memory failed: {e}"))
            .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match res {
                    Ok((added, raw, notes)) => {
                        if let Some(ed) = this.editing_project.as_mut()
                            && ed.project.main() == project_root
                        {
                            ed.memory_add_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            ed.memory_raw_input
                                .update(cx, |s, cx| s.set_value(raw.clone(), window, cx));
                            ed.memory_raw = raw;
                            ed.memory_notes = notes;
                            ed.confirm_clear_memory = false;
                        }
                        this.set_notice(
                            if added {
                                "Saved to project memory.".to_string()
                            } else {
                                "That note is already in project memory.".to_string()
                            },
                            false,
                            cx,
                        );
                    }
                    Err(err) => this.set_notice(err, true, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn save_project_editor_memory_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((project_root, idx, updated)) = self.editing_project.as_ref().and_then(|ed| {
            Some((
                ed.project.main().to_path_buf(),
                ed.memory_edit_index?,
                ed.memory_edit_input.read(cx).value().trim().to_string(),
            ))
        }) else {
            return;
        };
        let root_for_task = project_root.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let changed = update_project_memory_at(&root_for_task, idx, &updated)?;
                let path = project_memory_path(&root_for_task);
                let raw = load_memory_file(&path).unwrap_or_default();
                let notes = parse_memory_notes(&raw);
                Ok::<_, anyhow::Error>((changed, raw, notes))
            })
            .await
            .map_err(|e| anyhow::anyhow!("updating project memory failed: {e}"))
            .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match res {
                    Ok((changed, raw, notes)) => {
                        if let Some(ed) = this.editing_project.as_mut()
                            && ed.project.main() == project_root
                        {
                            ed.memory_raw_input
                                .update(cx, |s, cx| s.set_value(raw.clone(), window, cx));
                            ed.memory_raw = raw;
                            ed.memory_notes = notes;
                            ed.memory_edit_index = None;
                        }
                        this.set_notice(
                            if changed {
                                "Updated project memory note.".to_string()
                            } else {
                                "Project memory changed on disk; refreshed list.".to_string()
                            },
                            false,
                            cx,
                        );
                    }
                    Err(err) => this.set_notice(err, true, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn remove_project_editor_memory_note(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project_root) = self
            .editing_project
            .as_ref()
            .map(|ed| ed.project.main().to_path_buf())
        else {
            return;
        };
        let root_for_task = project_root.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let removed = remove_project_memory_at(&root_for_task, idx)?;
                let path = project_memory_path(&root_for_task);
                let raw = load_memory_file(&path).unwrap_or_default();
                let notes = parse_memory_notes(&raw);
                Ok::<_, anyhow::Error>((removed, raw, notes))
            })
            .await
            .map_err(|e| anyhow::anyhow!("removing project memory note failed: {e}"))
            .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match res {
                    Ok((removed, raw, notes)) => {
                        if let Some(ed) = this.editing_project.as_mut()
                            && ed.project.main() == project_root
                        {
                            ed.memory_raw_input
                                .update(cx, |s, cx| s.set_value(raw.clone(), window, cx));
                            ed.memory_raw = raw;
                            ed.memory_notes = notes;
                            if let Some(edit_idx) = ed.memory_edit_index {
                                if !removed || edit_idx == idx || edit_idx >= ed.memory_notes.len()
                                {
                                    ed.memory_edit_index = None;
                                } else if edit_idx > idx {
                                    ed.memory_edit_index = Some(edit_idx - 1);
                                }
                            }
                            ed.confirm_clear_memory = false;
                        }
                        this.set_notice(
                            if removed {
                                "Removed project memory note.".to_string()
                            } else {
                                "Project memory changed on disk; refreshed list.".to_string()
                            },
                            false,
                            cx,
                        );
                    }
                    Err(err) => this.set_notice(err, true, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn save_project_editor_memory_raw(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((project_root, content)) = self.editing_project.as_ref().map(|ed| {
            (
                ed.project.main().to_path_buf(),
                ed.memory_raw_input.read(cx).value().to_string(),
            )
        }) else {
            return;
        };
        let root_for_task = project_root.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                save_project_memory_raw(&root_for_task, &content)?;
                let path = project_memory_path(&root_for_task);
                let raw = load_memory_file(&path).unwrap_or_default();
                let notes = parse_memory_notes(&raw);
                Ok::<_, anyhow::Error>((raw, notes))
            })
            .await
            .map_err(|e| anyhow::anyhow!("saving project MEMORY.md failed: {e}"))
            .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match res {
                    Ok((raw, notes)) => {
                        if let Some(ed) = this.editing_project.as_mut()
                            && ed.project.main() == project_root
                        {
                            ed.memory_raw_input
                                .update(cx, |s, cx| s.set_value(raw.clone(), window, cx));
                            ed.memory_raw = raw;
                            ed.memory_notes = notes;
                            ed.memory_edit_index = None;
                            ed.confirm_clear_memory = false;
                        }
                        this.set_notice("Saved project MEMORY.md.".to_string(), false, cx);
                    }
                    Err(err) => this.set_notice(err, true, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn clear_project_editor_memory_confirmed(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project_root) = self
            .editing_project
            .as_ref()
            .map(|ed| ed.project.main().to_path_buf())
        else {
            return;
        };
        let root_for_task = project_root.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let path = project_memory_path(&root_for_task);
                clear_memory_file(&path)
            })
            .await
            .map_err(|e| anyhow::anyhow!("clearing project memory failed: {e}"))
            .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match res {
                    Ok(_) => {
                        if let Some(ed) = this.editing_project.as_mut()
                            && ed.project.main() == project_root
                        {
                            ed.memory_notes.clear();
                            ed.memory_raw.clear();
                            ed.memory_raw_input
                                .update(cx, |s, cx| s.set_value("", window, cx));
                            ed.memory_edit_index = None;
                            ed.confirm_clear_memory = false;
                        }
                        this.set_notice("Cleared project memory.".to_string(), false, cx);
                    }
                    Err(err) => this.set_notice(err, true, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ── Settings → Memory tab ────────────────────────────────────────────────

    pub(super) fn render_memory_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let mem_path = global_memory_path(&self.backend.app.paths.data);
        let active_text = if self.global_memory_raw_mode {
            self.global_memory_raw_input.read(cx).value().to_string()
        } else {
            self.global_memory_raw.clone()
        };
        let char_count = active_text.trim().chars().count();
        let token_est = estimate_memory_tokens(&active_text);
        let over_budget = char_count > MAX_MEMORY_CHARS;
        let has_notes =
            !self.global_memory_notes.is_empty() || !self.global_memory_raw.trim().is_empty();
        let raw_dirty = self.global_memory_raw_mode
            && self.global_memory_raw_input.read(cx).value().trim()
                != self.global_memory_raw.trim();
        let add_blank = self
            .global_memory_add_input
            .read(cx)
            .value()
            .trim()
            .is_empty();
        let folder_to_open = mem_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.backend.app.paths.data.clone());

        let note_count = self.global_memory_notes.len();
        let actions = h_flex()
            .gap_1p5()
            .items_center()
            .child(
                Button::new("global-mem-mode-toggle")
                    .small()
                    .ghost()
                    .label(if self.global_memory_raw_mode {
                        "Notes view"
                    } else {
                        "Edit Markdown"
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.global_memory_raw_mode = !this.global_memory_raw_mode;
                        if this.global_memory_raw_mode {
                            this.global_memory_edit_index = None;
                            let raw = this.global_memory_raw.clone();
                            this.global_memory_raw_input
                                .update(cx, |s, cx| s.set_value(raw, window, cx));
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("global-mem-open-folder")
                    .small()
                    .ghost()
                    .icon(IconName::FolderOpen)
                    .tooltip(format!(
                        "Show {} in your file manager",
                        home_relative(&mem_path)
                    ))
                    .on_click(move |_, _, _| {
                        open_folder_in_file_manager(&folder_to_open);
                    }),
            )
            .when(has_notes && !self.confirm_clear_global_memory, |row| {
                row.child(
                    Button::new("global-mem-clear-ask")
                        .small()
                        .ghost()
                        .label("Clear all")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_clear_global_memory = true;
                            cx.notify();
                        })),
                )
            });

        let mut rows: Vec<AnyElement> = Vec::new();
        if self.global_memory_raw_mode {
            rows.push(kit::row_body(Textarea::new(&self.global_memory_raw_input)));
            rows.push(kit::row_body(memory_raw_footer(
                "Saved as plain Markdown and added to every built-in agent chat. Adding or editing in Notes view turns headings into a flat list.",
                Some(
                    Button::new("global-mem-raw-reset")
                        .ghost()
                        .small()
                        .label("Reset")
                        .on_click(cx.listener(|this, _, window, cx| {
                            let raw = this.global_memory_raw.clone();
                            this.global_memory_raw_input
                                .update(cx, |s, cx| s.set_value(raw, window, cx));
                            cx.notify();
                        })),
                )
                .filter(|_| raw_dirty),
                Button::new("global-mem-raw-save")
                    .primary()
                    .small()
                    .disabled(!raw_dirty || over_budget)
                    .label("Save")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.save_global_memory_raw_from_input(window, cx);
                    })),
                p,
            )));
        } else {
            rows.push(kit::row_body(memory_add_row(
                Input::new(&self.global_memory_add_input).small(),
                Button::new("global-mem-add-btn")
                    .primary()
                    .small()
                    .disabled(add_blank)
                    .label("Add")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.add_global_memory_from_input(window, cx);
                    })),
            )));
            if self.global_memory_notes.is_empty() {
                rows.push(kit::empty_row(
                    "No notes yet. Good ones: tools you prefer (\"Use uv, not pip\", \"Use pnpm for JS\"), your OS and setup, or how you like answers written.",
                    p,
                ));
            }
            for (idx, note) in self.global_memory_notes.iter().enumerate() {
                if self.global_memory_edit_index == Some(idx) {
                    rows.push(memory_editing_row(
                        Input::new(&self.global_memory_edit_input).small(),
                        Button::new(("global-mem-edit-save", idx))
                            .primary()
                            .xsmall()
                            .label("Save")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_global_memory_edit(window, cx);
                            })),
                        Button::new(("global-mem-edit-cancel", idx))
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.global_memory_edit_index = None;
                                cx.notify();
                            })),
                        p,
                    ));
                } else {
                    let note_for_edit = note.clone();
                    rows.push(memory_note_row(
                        note.clone(),
                        Button::new(("global-mem-edit", idx))
                            .ghost()
                            .xsmall()
                            .label("Edit")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.global_memory_edit_index = Some(idx);
                                this.global_memory_edit_input.update(cx, |s, cx| {
                                    s.set_value(note_for_edit.clone(), window, cx);
                                    s.focus(window, cx);
                                });
                                cx.notify();
                            })),
                        Button::new(("global-mem-del", idx))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Trash)
                            .tooltip("Remove note")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.remove_global_memory_note(idx, window, cx);
                            })),
                        p,
                    ));
                }
            }
        }

        v_flex()
            .gap_6()
            .child(kit::page_header_with_actions(
                "Memory",
                "Facts and preferences the agent remembers in every project. A project can add its own notes, or leave these out, in Projects → Memory.",
                actions,
                p,
            ))
            .when(self.confirm_clear_global_memory, |col| {
                col.child(memory_clear_confirmation(
                    "Clear all global memory? This deletes your global MEMORY.md file.",
                    Button::new("global-mem-clear-confirm")
                        .danger()
                        .small()
                        .label("Clear memory")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_global_memory_confirmed(window, cx);
                        })),
                    Button::new("global-mem-clear-cancel")
                        .small()
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_clear_global_memory = false;
                            cx.notify();
                        })),
                    p,
                ))
            })
            .child(
                v_flex()
                    .gap_2()
                    .child(kit::section_with_trailing(
                        if self.global_memory_raw_mode {
                            "MEMORY.md".to_string()
                        } else {
                            format!(
                                "{note_count} {}",
                                if note_count == 1 { "note" } else { "notes" }
                            )
                        },
                        render_memory_budget_pill(char_count, token_est, over_budget, p),
                        rows,
                        p,
                    ))
                    .child(
                        div()
                            .px_1()
                            .text_xs()
                            .font_family(crate::design::font::MONO)
                            .text_color(p.muted)
                            .child(soft_break_long_tokens(&home_relative(&mem_path))),
                    ),
            )
    }

    // ── Projects → [Project] → Memory section ────────────────────────────────

    pub(super) fn render_project_memory_section(
        &self,
        editor: &ProjectEditor,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let mem_path = project_memory_path(editor.project.main());
        let active_text = if editor.memory_raw_mode {
            editor.memory_raw_input.read(cx).value().to_string()
        } else {
            editor.memory_raw.clone()
        };
        let char_count = active_text.trim().chars().count();
        let token_est = estimate_memory_tokens(&active_text);
        let over_budget = char_count > MAX_MEMORY_CHARS;
        let has_notes = !editor.memory_notes.is_empty() || !editor.memory_raw.trim().is_empty();
        let raw_dirty = editor.memory_raw_mode
            && editor.memory_raw_input.read(cx).value().trim() != editor.memory_raw.trim();
        let add_blank = editor.memory_add_input.read(cx).value().trim().is_empty();
        let global_count = self.global_memory_notes.len();

        let note_count = editor.memory_notes.len();

        let mut rows: Vec<AnyElement> = Vec::new();
        if editor.memory_raw_mode {
            rows.push(kit::row_body(Textarea::new(&editor.memory_raw_input)));
            rows.push(kit::row_body(memory_raw_footer(
                "Saved straight to `.entropy/MEMORY.md`. Adding or editing in Notes view, or with `/memory`, turns headings into a flat list.",
                Some(
                    Button::new("proj-mem-raw-reset")
                        .ghost()
                        .small()
                        .label("Reset")
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Some(ed) = this.editing_project.as_mut() {
                                let raw = ed.memory_raw.clone();
                                ed.memory_raw_input
                                    .update(cx, |s, cx| s.set_value(raw, window, cx));
                                cx.notify();
                            }
                        })),
                )
                .filter(|_| raw_dirty),
                Button::new("proj-mem-raw-save")
                    .primary()
                    .small()
                    .disabled(!raw_dirty || over_budget)
                    .label("Save")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.save_project_editor_memory_raw(window, cx);
                    })),
                p,
            )));
        } else {
            rows.push(kit::row_body(memory_add_row(
                Input::new(&editor.memory_add_input).small(),
                Button::new("proj-mem-add-btn")
                    .primary()
                    .small()
                    .disabled(add_blank)
                    .label("Add")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.add_project_editor_memory_note(window, cx);
                    })),
            )));
            if editor.memory_notes.is_empty() {
                rows.push(kit::empty_row(
                    "No project notes yet. Notes you add here, or with `/memory` and `/learn` in chat, save right away to `.entropy/MEMORY.md`.",
                    p,
                ));
            }
            for (idx, note) in editor.memory_notes.iter().enumerate() {
                if editor.memory_edit_index == Some(idx) {
                    rows.push(memory_editing_row(
                        Input::new(&editor.memory_edit_input).small(),
                        Button::new(("proj-mem-edit-save", idx))
                            .primary()
                            .xsmall()
                            .label("Save")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_project_editor_memory_edit(window, cx);
                            })),
                        Button::new(("proj-mem-edit-cancel", idx))
                            .ghost()
                            .xsmall()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(ed) = this.editing_project.as_mut() {
                                    ed.memory_edit_index = None;
                                    cx.notify();
                                }
                            })),
                        p,
                    ));
                } else {
                    let note_for_edit = note.clone();
                    rows.push(memory_note_row(
                        note.clone(),
                        Button::new(("proj-mem-edit", idx))
                            .ghost()
                            .xsmall()
                            .label("Edit")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(ed) = this.editing_project.as_mut() {
                                    ed.memory_edit_index = Some(idx);
                                    ed.memory_edit_input.update(cx, |s, cx| {
                                        s.set_value(note_for_edit.clone(), window, cx);
                                        s.focus(window, cx);
                                    });
                                    cx.notify();
                                }
                            })),
                        Button::new(("proj-mem-del", idx))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Trash)
                            .tooltip("Remove note")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.remove_project_editor_memory_note(idx, window, cx);
                            })),
                        p,
                    ));
                }
            }
        }

        let notes_actions = h_flex()
            .gap_1()
            .items_center()
            .child(render_memory_budget_pill(
                char_count,
                token_est,
                over_budget,
                p,
            ))
            .child(
                Button::new("proj-mem-mode-toggle")
                    .ghost()
                    .xsmall()
                    .label(if editor.memory_raw_mode {
                        "Notes view"
                    } else {
                        "Edit Markdown"
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        if let Some(ed) = this.editing_project.as_mut() {
                            ed.memory_raw_mode = !ed.memory_raw_mode;
                            if ed.memory_raw_mode {
                                ed.memory_edit_index = None;
                                let raw = ed.memory_raw.clone();
                                ed.memory_raw_input
                                    .update(cx, |s, cx| s.set_value(raw, window, cx));
                            }
                            cx.notify();
                        }
                    })),
            )
            .when(has_notes && !editor.confirm_clear_memory, |row| {
                row.child(
                    Button::new("proj-mem-clear-ask")
                        .ghost()
                        .xsmall()
                        .label("Clear")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(ed) = this.editing_project.as_mut() {
                                ed.confirm_clear_memory = true;
                                cx.notify();
                            }
                        })),
                )
            });

        v_flex()
            .gap_6()
            .child(kit::section_with_trailing(
                "Global memory",
                Button::new("proj-mem-open-global")
                    .ghost()
                    .xsmall()
                    .label("Edit global memory →")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_tab(SettingsTab::Memory, window, cx);
                    })),
                [kit::row(
                    "Include global memory",
                    Some(
                        format!(
                            "Adds your {global_count} global {} to this project's chats. Turn off to keep work or client projects separate.",
                            if global_count == 1 { "note" } else { "notes" }
                        )
                        .into(),
                    ),
                    Switch::new("proj-include-global-memory")
                        .checked(editor.project.include_global_memory)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            if let Some(ed) = this.editing_project.as_mut() {
                                ed.project.include_global_memory = *checked;
                                cx.notify();
                            }
                        })),
                    p,
                )],
                p,
            ))
            .when(editor.confirm_clear_memory, |col| {
                col.child(memory_clear_confirmation(
                    "Clear this project's `.entropy/MEMORY.md`?",
                    Button::new("proj-mem-clear-confirm")
                        .danger()
                        .small()
                        .label("Clear")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_project_editor_memory_confirmed(window, cx);
                        })),
                    Button::new("proj-mem-clear-cancel")
                        .ghost()
                        .small()
                        .label("Cancel")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(ed) = this.editing_project.as_mut() {
                                ed.confirm_clear_memory = false;
                                cx.notify();
                            }
                        })),
                    p,
                ))
            })
            .child(
                v_flex()
                    .gap_2()
                    .child(kit::section_with_trailing(
                        if editor.memory_raw_mode {
                            "Project MEMORY.md".to_string()
                        } else {
                            format!(
                                "Project notes · {note_count}"
                            )
                        },
                        notes_actions,
                        rows,
                        p,
                    ))
                    .child(
                        div()
                            .px_1()
                            .text_xs()
                            .font_family(crate::design::font::MONO)
                            .text_color(p.muted)
                            .child(soft_break_long_tokens(&home_relative(&mem_path))),
                    ),
            )
    }
}

/// The input for a new note with its Add button.
fn memory_add_row(input: Input, add: Button) -> impl IntoElement {
    h_flex()
        .gap_2()
        .items_center()
        .child(div().flex_1().min_w_0().child(input))
        .child(add)
}

/// One saved note inside the memory card, with Edit and Remove on the right.
fn memory_note_row(
    note: String,
    edit: Button,
    remove: Button,
    p: crate::theme::Palette,
) -> AnyElement {
    h_flex()
        .w_full()
        .px_4()
        .py_2()
        .gap_3()
        .items_center()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_sm()
                .text_color(p.text)
                .child(note),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .gap_1()
                .items_center()
                .child(edit)
                .child(remove),
        )
        .into_any_element()
}

/// A note being edited in place: its input with Save and Cancel.
fn memory_editing_row(
    input: Input,
    save: Button,
    cancel: Button,
    p: crate::theme::Palette,
) -> AnyElement {
    h_flex()
        .w_full()
        .px_4()
        .py_2()
        .gap_1p5()
        .items_center()
        .bg(p.accent.opacity(0.06))
        .child(div().flex_1().min_w_0().child(input))
        .child(save)
        .child(cancel)
        .into_any_element()
}

/// The explanation and buttons under the Markdown editor. The buttons drop below the
/// text when there isn't room for both, instead of running out of the card.
fn memory_raw_footer(
    hint: &'static str,
    reset: Option<Button>,
    save: Button,
    p: crate::theme::Palette,
) -> impl IntoElement {
    h_flex()
        .w_full()
        .gap_x_4()
        .gap_y_2()
        .flex_wrap()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex_1()
                .min_w(px(220.0))
                .text_xs()
                .text_color(p.muted)
                .child(hint),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .gap_2()
                .items_center()
                .children(reset)
                .child(save),
        )
}

/// The red "are you sure?" strip shown before memory is cleared.
fn memory_clear_confirmation(
    message: &'static str,
    confirm: Button,
    cancel: Button,
    p: crate::theme::Palette,
) -> impl IntoElement {
    h_flex()
        .min_w_0()
        .p_2p5()
        .gap_2()
        .items_center()
        .justify_between()
        .flex_wrap()
        .rounded(crate::design::radius::MD)
        .bg(p.bad.opacity(0.12))
        .border_1()
        .border_color(p.bad.opacity(0.45))
        .child(
            div()
                .flex_1()
                .min_w(px(180.0))
                .text_xs()
                .text_color(p.text)
                .child(message),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .gap_2()
                .items_center()
                .child(confirm)
                .child(cancel),
        )
}

fn render_memory_budget_pill(
    char_count: usize,
    token_est: u64,
    over_budget: bool,
    p: crate::theme::Palette,
) -> impl IntoElement {
    div()
        .px_2()
        .py_0p5()
        .rounded(crate::design::radius::SM)
        .bg(if over_budget {
            p.bad.opacity(0.14)
        } else {
            p.bg
        })
        .border_1()
        .border_color(if over_budget { p.bad } else { p.line })
        .text_size(px(11.0))
        .text_color(if over_budget { p.bad } else { p.muted })
        .child(format!(
            "{char_count} / {MAX_MEMORY_CHARS} chars · ~{token_est} tokens"
        ))
}

/// `path` with the home folder shown as `~`, for display.
fn home_relative(path: &Path) -> String {
    match std::env::var_os("HOME").map(std::path::PathBuf::from) {
        Some(home) if !home.as_os_str().is_empty() => match path.strip_prefix(&home) {
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.display().to_string(),
        },
        _ => path.display().to_string(),
    }
}
