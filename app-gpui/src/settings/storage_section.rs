//! General → Storage: "Delete old tool-call output" (off by default) with a "Clean up now"
//! button, how much space stored chats take, and what the last cleanup freed. The trimming
//! rules live in `superviser_backend::tool_output_retention`.

use gpui_kit::AnyElement;
use gpui_kit::component::switch::Switch;

use super::kit;
use super::*;

/// What the Storage section shows while the settings window is open.
#[derive(Debug, Default)]
pub(super) struct StorageState {
    /// Bytes stored chats and sub-agent steps take, once measured.
    chat_bytes: Option<u64>,
    /// What cleanup has done so far, read with the size (not on every render).
    status: superviser_backend::tool_output_retention::CleanupStatus,
    /// A measurement finished (or failed) since the window opened or the last cleanup.
    measured: bool,
    measuring: bool,
    cleaning: bool,
    /// Result of the last "Clean up now", shown under the row.
    notice: Option<String>,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// "Freed 12 MB from 3 chats." style summary of a cleanup report.
pub(super) fn cleanup_summary(
    report: &superviser_backend::tool_output_retention::CleanupReport,
) -> String {
    let mut msg = if report.chats_trimmed > 0 {
        format!(
            "Freed {} from {}.",
            crate::format::format_bytes_compact(report.bytes_freed),
            plural(report.chats_trimmed, "chat", "chats")
        )
    } else {
        "Nothing old enough to clean up.".to_string()
    };
    if report.skipped_busy > 0 {
        msg.push_str(&format!(
            " Skipped {} in use.",
            plural(report.skipped_busy, "chat", "chats")
        ));
    }
    if !report.errors.is_empty() {
        msg.push_str(&format!(
            " {} could not be read.",
            plural(report.errors.len(), "file", "files")
        ));
    }
    msg
}

impl SettingsWindow {
    /// Measures stored chats off the UI thread (once per settings window, and after a cleanup).
    fn refresh_chat_storage_size(&mut self, cx: &mut Context<Self>) {
        if self.storage.measuring {
            return;
        }
        self.storage.measuring = true;
        let app = self.backend.app.clone();
        let task = self
            .backend
            .tokio
            .spawn_blocking(move || (app.chat_storage_bytes(), app.tool_output_cleanup_status()));
        cx.spawn(async move |this, cx| {
            let measured = task.await.ok();
            let _ = this.update(cx, |this, cx| {
                this.storage.measuring = false;
                this.storage.measured = true;
                if let Some((bytes, status)) = measured {
                    this.storage.chat_bytes = Some(bytes);
                    this.storage.status = status;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_tool_output_cleanup_now(&mut self, cx: &mut Context<Self>) {
        if self.storage.cleaning {
            return;
        }
        self.storage.cleaning = true;
        self.storage.notice = None;
        cx.notify();
        let app = self.backend.app.clone();
        let task = self
            .backend
            .tokio
            .spawn_blocking(move || app.clean_old_tool_output_now());
        cx.spawn(async move |this, cx| {
            let report = task.await.ok().flatten();
            let _ = this.update(cx, |this, cx| {
                this.storage.cleaning = false;
                this.storage.notice = Some(match report {
                    Some(r) => cleanup_summary(&r),
                    None => "A cleanup is already running. Try again in a moment.".to_string(),
                });
                this.storage.measured = false;
                this.refresh_chat_storage_size(cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_storage_section(
        &mut self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if !self.storage.measured && !self.storage.measuring {
            self.refresh_chat_storage_size(cx);
        }
        let on = self.backend.app.delete_old_tool_output();
        let status = self.storage.status;
        let cleaning = self.storage.cleaning;

        let mut size_line = match self.storage.chat_bytes {
            Some(bytes) => format!(
                "Chats use {} on disk.",
                crate::format::format_bytes_compact(bytes)
            ),
            None if self.storage.measured => "Couldn't measure chat storage.".to_string(),
            None => "Measuring chat storage…".to_string(),
        };
        if status.total_freed_bytes > 0 {
            size_line.push_str(&format!(
                " Cleanup has freed {} so far.",
                crate::format::format_bytes_compact(status.total_freed_bytes)
            ));
        }

        let rows: Vec<AnyElement> = vec![
            kit::row(
                "Delete old tool-call output",
                Some(
                    "Keeps saved chats small. Sub-agents lose tool output after 2 days idle, other chats after 30. Messages, answers, plans and failed steps stay."
                        .into(),
                ),
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("storage-clean-now")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Trash)
                            .label(if cleaning { "Cleaning…" } else { "Clean up now" })
                            .disabled(cleaning)
                            .tooltip("Run the cleanup once now, even with the switch off")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.run_tool_output_cleanup_now(cx);
                            })),
                    )
                    .child(
                        Switch::new("storage-delete-old-tool-output")
                            .checked(on)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                if let Err(e) = this.backend.app.set_delete_old_tool_output(*checked) {
                                    this.set_notice(format!("{e:#}"), true, cx);
                                } else {
                                    cx.notify();
                                }
                            })),
                    ),
                p,
            ),
            kit::row_body(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(p.muted).child(size_line))
                    .child(
                        div().text_xs().text_color(p.muted).child(
                            "Compacted chats also shorten long tool output from before the compaction after 2 days. Turning this off stops cleanup but does not bring anything back.",
                        ),
                    )
                    .when_some(self.storage.notice.clone(), |col, msg| {
                        col.child(div().text_xs().text_color(p.text).child(msg))
                    }),
            ),
        ];
        kit::section("Storage", rows, p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use superviser_backend::tool_output_retention::CleanupReport;

    #[test]
    fn cleanup_summary_reads_naturally() {
        let mut r = CleanupReport::default();
        assert_eq!(cleanup_summary(&r), "Nothing old enough to clean up.");
        r.chats_trimmed = 1;
        r.bytes_freed = 3 * 1024 * 1024;
        assert_eq!(cleanup_summary(&r), "Freed 3.0 MB from 1 chat.");
        r.chats_trimmed = 4;
        r.skipped_busy = 2;
        r.errors.push("x".into());
        assert_eq!(
            cleanup_summary(&r),
            "Freed 3.0 MB from 4 chats. Skipped 2 chats in use. 1 file could not be read."
        );
    }
}
