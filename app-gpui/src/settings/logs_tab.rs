//! Settings → Logs split master-detail view showing runtime and harness log files
//! from `paths.logs()`, with off-thread bounded tail reading, live filtering, Copy,
//! Reveal in Finder, and Open Logs Folder.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use super::*;
use crate::windows::reveal_in_file_manager;

const MAX_LOG_READ_BYTES: u64 = 256 * 1024;
const MAX_RENDERED_LINES: usize = 500;

#[derive(Debug, Clone)]
pub(super) struct LogFileEntry {
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub modified_epoch: f64,
}

#[derive(Debug, Clone)]
pub(super) struct LogFileView {
    pub path: PathBuf,
    pub content: String,
    pub lines: Vec<String>,
    pub total_bytes: u64,
    pub truncated: bool,
    pub error: Option<String>,
}

pub(super) fn list_log_files(logs_dir: &Path) -> Vec<LogFileEntry> {
    let Ok(rd) = std::fs::read_dir(logs_dir) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for item in rd.flatten() {
        let Ok(meta) = item.path().symlink_metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = item.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let modified_epoch = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0.0, |d| d.as_secs_f64());
        entries.push(LogFileEntry {
            name,
            path: item.path(),
            size: meta.len(),
            modified_epoch,
        });
    }
    entries.sort_by(|a, b| {
        b.modified_epoch
            .total_cmp(&a.modified_epoch)
            .then_with(|| a.name.cmp(&b.name))
    });
    entries
}

pub(super) fn read_log_tail(path: &Path) -> LogFileView {
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) => {
            return LogFileView {
                path: path.to_path_buf(),
                content: String::new(),
                lines: Vec::new(),
                total_bytes: 0,
                truncated: false,
                error: Some(format!("Could not read log file: {e}")),
            };
        }
    };
    let total_bytes = file.metadata().map_or(0, |m| m.len());
    let truncated = total_bytes > MAX_LOG_READ_BYTES;
    if truncated {
        let _ = file.seek(SeekFrom::Start(total_bytes - MAX_LOG_READ_BYTES));
    }
    let cap = total_bytes.min(MAX_LOG_READ_BYTES) as usize;
    let mut buf = Vec::with_capacity(cap);
    if let Err(e) = file.take(MAX_LOG_READ_BYTES).read_to_end(&mut buf) {
        return LogFileView {
            path: path.to_path_buf(),
            content: String::new(),
            lines: Vec::new(),
            total_bytes,
            truncated,
            error: Some(format!("Could not read log file: {e}")),
        };
    }
    let raw = String::from_utf8_lossy(&buf);
    let content = if truncated {
        match raw.find('\n') {
            Some(idx) => raw[idx + 1..].to_string(),
            None => raw.into_owned(),
        }
    } else {
        raw.into_owned()
    };
    let lines: Vec<String> = content.lines().map(str::to_string).collect();
    LogFileView {
        path: path.to_path_buf(),
        content,
        lines,
        total_bytes,
        truncated,
        error: None,
    }
}

fn log_line_color(line: &str, p: crate::theme::Palette) -> Hsla {
    let lower = line.to_ascii_lowercase();
    if lower.contains("error")
        || lower.contains("fatal")
        || lower.contains("panic")
        || lower.contains("failed")
    {
        p.bad
    } else if lower.contains("warn") {
        p.warn
    } else {
        p.text
    }
}

impl SettingsWindow {
    pub(super) fn refresh_logs_tab(
        &mut self,
        prefer_name: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.logs_refresh_gen = self.logs_refresh_gen.wrapping_add(1);
        let req_gen = self.logs_refresh_gen;
        self.logs_loading = true;
        let logs_dir = self.backend.app.paths.logs();
        let current_selected = self.logs_selected.clone();
        cx.notify();

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let files = list_log_files(&logs_dir);
                let chosen = prefer_name
                    .as_deref()
                    .and_then(|name| files.iter().find(|f| f.name == name).map(|f| f.path.clone()))
                    .or_else(|| {
                        current_selected
                            .as_ref()
                            .filter(|sel| files.iter().any(|f| &f.path == *sel))
                            .cloned()
                    })
                    .or_else(|| files.first().map(|f| f.path.clone()));
                let view = chosen.as_deref().map(read_log_tail);
                (files, chosen, view)
            })
            .await;
            if let Ok(data) = res {
                let _ = tx.send(data);
            }
        });

        cx.spawn(async move |this, cx| {
            let result = rx.await.ok();
            let _ = this.update(cx, |this, cx| {
                if this.logs_refresh_gen != req_gen {
                    return;
                }
                this.logs_loading = false;
                if let Some((files, chosen, view)) = result {
                    this.logs_loaded = true;
                    this.logs_files = files;
                    this.logs_selected = chosen;
                    this.logs_view = view;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn select_log_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.logs_selected = Some(path.clone());
        self.logs_refresh_gen = self.logs_refresh_gen.wrapping_add(1);
        let req_gen = self.logs_refresh_gen;
        self.logs_loading = true;
        self.logs_detail_scroll
            .set_offset(gpui_kit::point(px(0.0), px(0.0)));
        cx.notify();

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || read_log_tail(&path)).await;
            if let Ok(view) = res {
                let _ = tx.send(view);
            }
        });

        cx.spawn(async move |this, cx| {
            let result = rx.await.ok();
            let _ = this.update(cx, |this, cx| {
                if this.logs_refresh_gen != req_gen {
                    return;
                }
                this.logs_loading = false;
                if let Some(view) = result {
                    this.logs_view = Some(view);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn open_logs_tab_for(
        &mut self,
        log_path: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.surface == SettingsSurface::Server {
            // Route through `windows::open_settings_logs` so `MainWindow.secondary_nav`
            // transitions to `Settings` and `Escape`/`Cmd+,` stay synchronized.
            crate::windows::open_settings_logs(log_path, cx);
            return;
        }
        if let Some(name) = log_path
            .as_deref()
            .and_then(|p| Path::new(p).file_name().and_then(|n| n.to_str()))
        {
            self.logs_selected = Some(self.backend.app.paths.logs().join(name));
        }
        self.surface = SettingsSurface::Settings;
        self.set_tab(SettingsTab::Logs, window, cx);
    }

    pub(super) fn render_logs_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let logs_dir = self.backend.app.paths.logs();
        let selected_path = self.logs_selected.as_ref();
        let selected_entry = selected_path
            .and_then(|sel| self.logs_files.iter().find(|f| &f.path == sel))
            .or_else(|| self.logs_files.first());

        let left_rail = v_flex()
            .w(px(248.0))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .bg(p.bg)
            .border_r_1()
            .border_color(p.line.opacity(0.75))
            .p_3()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.muted)
                                    .child("Log files"),
                            )
                            .when(!self.logs_files.is_empty(), |row| {
                                row.child(
                                    Tag::secondary()
                                        .xsmall()
                                        .child(self.logs_files.len().to_string()),
                                )
                            }),
                    )
                    .child(
                        Button::new("logs-refresh-list")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .tooltip("Refresh log files")
                            .disabled(self.logs_loading)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_logs_tab(None, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .id("logs-list-scroll")
                    .track_scroll(&self.logs_list_scroll)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(if self.logs_files.is_empty() {
                        v_flex()
                            .w_full()
                            .py_6()
                            .px_2()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(if self.logs_loading {
                                        "Loading logs…"
                                    } else {
                                        "No log files yet."
                                    }),
                            )
                            .into_any_element()
                    } else {
                        v_flex()
                            .w_full()
                            .gap_1()
                            .children(self.logs_files.iter().enumerate().map(|(ix, entry)| {
                                let is_sel =
                                    selected_entry.is_some_and(|s| s.path == entry.path);
                                let path_click = entry.path.clone();
                                let meta_text = format!(
                                    "{} · {}",
                                    crate::format::format_bytes_compact(entry.size),
                                    format_event_time(entry.modified_epoch),
                                );
                                v_flex()
                                    .id(("logs-rail-item", ix))
                                    .w_full()
                                    .px_2p5()
                                    .py_2()
                                    .gap_0p5()
                                    .rounded(crate::design::radius::MD)
                                    .cursor_pointer()
                                    .bg(if is_sel {
                                        p.selected
                                    } else {
                                        hsla(0.0, 0.0, 0.0, 0.0)
                                    })
                                    .hover(|s| s.bg(if is_sel { p.selected } else { p.hover }))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select_log_file(path_click.clone(), cx);
                                    }))
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(
                                                Icon::new(IconName::FileText)
                                                    .size(px(12.0))
                                                    .text_color(if is_sel {
                                                        p.accent
                                                    } else {
                                                        p.muted
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_xs()
                                                    .font_weight(if is_sel {
                                                        gpui_kit::FontWeight::SEMIBOLD
                                                    } else {
                                                        gpui_kit::FontWeight::MEDIUM
                                                    })
                                                    .text_color(p.text)
                                                    .truncate()
                                                    .child(entry.name.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .pl(px(18.0))
                                            .text_size(px(10.5))
                                            .text_color(p.muted)
                                            .truncate()
                                            .child(meta_text),
                                    )
                            }))
                            .into_any_element()
                    }),
            )
            .child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(p.line.opacity(0.6))
                    .child(
                        Button::new("logs-open-folder-rail")
                            .ghost()
                            .small()
                            .icon(IconName::FolderOpen)
                            .label("Open Logs Folder")
                            .tooltip(logs_dir.display().to_string())
                            .on_click(|_, _, cx| {
                                open_logs_folder(cx);
                            }),
                    ),
            );

        let filter_query = self.logs_search_input.read(cx).value().trim().to_string();
        let filter_lower = filter_query.to_ascii_lowercase();

        let right_pane = if let Some(entry) = selected_entry {
            let entry_path = entry.path.clone();
            let entry_name = entry.name.clone();
            let entry_meta = format!(
                "{} · updated {}",
                crate::format::format_bytes_compact(entry.size),
                format_event_time(entry.modified_epoch),
            );
            let view = self
                .logs_view
                .as_ref()
                .filter(|v| v.path == entry.path);
            let copied = self.copied_field.as_deref() == Some("log-content");

            let (matching_lines, total_matching, truncated_bytes, view_total_bytes, read_error, has_copyable) =
                if let Some(v) = view {
                    let filtered: Vec<&str> = if filter_lower.is_empty() {
                        v.lines.iter().map(String::as_str).collect()
                    } else {
                        v.lines
                            .iter()
                            .map(String::as_str)
                            .filter(|l| l.to_ascii_lowercase().contains(&filter_lower))
                            .collect()
                    };
                    let total_matching = filtered.len();
                    let start = total_matching.saturating_sub(MAX_RENDERED_LINES);
                    let visible: Vec<String> =
                        filtered[start..].iter().map(|s| (*s).to_string()).collect();
                    let has_copy = if filter_lower.is_empty() {
                        !v.content.is_empty()
                    } else {
                        !filtered.is_empty()
                    };
                    (
                        visible,
                        total_matching,
                        v.truncated,
                        v.total_bytes,
                        v.error.clone(),
                        has_copy,
                    )
                } else {
                    (Vec::new(), 0, false, entry.size, None, false)
                };
            let hidden_line_count = total_matching.saturating_sub(matching_lines.len());

            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .min_h_0()
                .p_4()
                .gap_3()
                .child(
                    h_flex()
                        .w_full()
                        .justify_between()
                        .items_center()
                        .gap_3()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .font_family(crate::design::font::MONO)
                                                .text_color(p.text)
                                                .truncate()
                                                .child(entry_name),
                                        )
                                        .when(truncated_bytes, |row| {
                                            row.child(Tag::secondary().xsmall().child(format!(
                                                "Last 256 KiB of {}",
                                                crate::format::format_bytes_compact(
                                                    view_total_bytes
                                                )
                                            )))
                                        }),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(entry_meta),
                                ),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    Button::new("logs-copy-content")
                                        .small()
                                        .disabled(!has_copyable)
                                        .icon(if copied {
                                            IconName::Check
                                        } else {
                                            IconName::Copy
                                        })
                                        .label(if copied { "Copied" } else { "Copy" })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let Some(view) = this.logs_view.as_ref() else {
                                                return;
                                            };
                                            let q = this
                                                .logs_search_input
                                                .read(cx)
                                                .value()
                                                .trim()
                                                .to_ascii_lowercase();
                                            let payload = if q.is_empty() {
                                                view.content.clone()
                                            } else {
                                                view.lines
                                                    .iter()
                                                    .filter(|l| l.to_ascii_lowercase().contains(&q))
                                                    .map(String::as_str)
                                                    .collect::<Vec<_>>()
                                                    .join("\n")
                                            };
                                            if !payload.is_empty() {
                                                this.copy_text("log-content", payload, cx);
                                            }
                                        })),
                                )
                                .child(
                                    Button::new("logs-reveal-file")
                                        .ghost()
                                        .small()
                                        .icon(IconName::FolderOpen)
                                        .label("Reveal")
                                        .tooltip("Reveal log file in Finder")
                                        .on_click(move |_, _, _| {
                                            reveal_in_file_manager(&entry_path);
                                        }),
                                )
                                .child(
                                    Button::new("logs-refresh-detail")
                                        .ghost()
                                        .small()
                                        .icon(IconName::RefreshCw)
                                        .tooltip("Reload log file")
                                        .disabled(self.logs_loading)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.refresh_logs_tab(None, cx);
                                        })),
                                ),
                        ),
                )
                .child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&self.logs_search_input).small()),
                        )
                        .when(!filter_query.is_empty(), |row| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(format!("{total_matching} matching")),
                            )
                            .child(
                                Button::new("logs-clear-filter")
                                    .ghost()
                                    .xsmall()
                                    .label("Clear")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.logs_search_input
                                            .update(cx, |s, cx| s.set_value("", window, cx));
                                        cx.notify();
                                    })),
                            )
                        }),
                )
                .child(
                    div()
                        .id("logs-detail-scroll")
                        .track_scroll(&self.logs_detail_scroll)
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .rounded(px(10.0))
                        .bg(p.panel)
                        .border_1()
                        .border_color(p.line)
                        .overflow_y_scrollbar()
                        .child(
                            v_flex()
                                .w_full()
                                .p_3()
                                .gap_0p5()
                                .when_some(read_error, |col, err| {
                                    col.child(
                                        div()
                                            .text_xs()
                                            .text_color(p.bad)
                                            .child(err),
                                    )
                                })
                                .when(hidden_line_count > 0, |col| {
                                    col.child(
                                        div()
                                            .pb_1p5()
                                            .text_size(px(11.0))
                                            .text_color(p.muted)
                                            .child(format!(
                                                "Showing last {} of {} lines (copy or reveal file for full tail)",
                                                matching_lines.len(),
                                                total_matching
                                            )),
                                    )
                                })
                                .when(
                                    view.is_none() && self.logs_loading,
                                    |col| {
                                        col.child(
                                            div()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child("Reading log…"),
                                        )
                                    },
                                )
                                .when(
                                    view.is_some()
                                        && matching_lines.is_empty()
                                        && view.is_some_and(|v| v.error.is_none()),
                                    |col| {
                                        col.child(div().text_xs().text_color(p.muted).child(
                                            if filter_query.is_empty() {
                                                "This log file is empty."
                                            } else {
                                                "No lines match the current filter."
                                            },
                                        ))
                                    },
                                )
                                .children(matching_lines.into_iter().map(|line| {
                                    let color = log_line_color(&line, p);
                                    div()
                                        .w_full()
                                        .text_size(px(11.5))
                                        .line_height(px(16.0))
                                        .font_family(crate::design::font::MONO)
                                        .text_color(color)
                                        .child(soft_break_long_tokens(&line))
                                })),
                        ),
                )
                .into_any_element()
        } else {
            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .items_center()
                .justify_center()
                .p_6()
                .gap_3()
                .child(
                    Icon::new(IconName::FileText)
                        .size(px(28.0))
                        .text_color(p.muted),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child("No log files yet"),
                )
                .child(
                    div()
                        .max_w(px(380.0))
                        .text_xs()
                        .text_color(p.muted)
                        .text_center()
                        .child("Model server, judge, offline docs, and external harness logs appear here as they run."),
                )
                .child(
                    Button::new("logs-empty-open-folder")
                        .small()
                        .icon(IconName::FolderOpen)
                        .label("Open Logs Folder")
                        .on_click(|_, _, cx| {
                            open_logs_folder(cx);
                        }),
                )
                .into_any_element()
        };

        h_flex()
            .size_full()
            .min_h_0()
            .child(left_rail)
            .child(right_pane)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_log_tail_reads_small_file_and_truncates_large_file_on_line_boundary() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-logs-tab-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let small = dir.join("small.log");
        std::fs::write(&small, "info start\nwarn mild\nerror boom\n").unwrap();
        let small_view = read_log_tail(&small);
        assert!(small_view.error.is_none());
        assert!(!small_view.truncated);
        assert_eq!(small_view.lines, vec!["info start", "warn mild", "error boom"]);

        let large = dir.join("large.log");
        let line = "2026-12-19 INFO log line payload 0123456789abcdef\n";
        let repeat = (MAX_LOG_READ_BYTES as usize / line.len()) + 50;
        let big_body = line.repeat(repeat);
        std::fs::write(&large, &big_body).unwrap();
        let large_view = read_log_tail(&large);
        assert!(large_view.error.is_none());
        assert!(large_view.truncated);
        assert!(large_view.total_bytes > MAX_LOG_READ_BYTES);
        assert!(large_view.lines.iter().all(|l| l == line.trim_end()));

        let listed = list_log_files(&dir);
        assert_eq!(listed.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
