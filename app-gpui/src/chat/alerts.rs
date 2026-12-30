//! The chat window's side of app-wide alerts: the low-memory strip (what Superviser is using
//! memory on, with Unload / Stop) and the questions turn notifications ask a chat view (is this
//! thread on screen, what is it called).

use gpui_kit::AnyElement;
use superviser_backend::memory_watch::MemoryAction;
use superviser_core::memory_pressure::format_memory;

use super::*;

/// Items listed in the low-memory strip; the headline total still counts the rest.
const MEMORY_ALERT_MAX_ITEMS: usize = 4;

impl ChatWindow {
    /// Threads this view has on screen: the selected one and the split pane's.
    pub fn sessions_on_screen(&self) -> Vec<String> {
        self.active_session
            .iter()
            .cloned()
            .chain(
                self.split_thread_pane
                    .as_ref()
                    .map(|pane| pane.session_id.clone()),
            )
            .collect()
    }

    /// The project and sidebar title of a thread this view lists, if it lists it.
    pub fn session_label(&self, session: &str) -> Option<(String, String)> {
        self.sessions
            .iter()
            .find(|s| s.id == session)
            .map(|s| (s.project_id.clone(), s.title.trim().to_string()))
    }

    /// The low-memory strip, while macOS reports memory pressure and it isn't dismissed.
    pub(super) fn render_memory_alert(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let alert = self.backend.app.memory_watch.alert()?;
        let critical = alert.level == superviser_core::memory_pressure::PressureLevel::Critical;
        let tone = if critical { p.bad } else { p.warn };
        let rows = alert
            .items
            .iter()
            .take(MEMORY_ALERT_MAX_ITEMS)
            .enumerate()
            .map(|(ix, item)| {
                let name = match &item.detail {
                    Some(detail) => format!("{} · {detail}", item.label),
                    None => item.label.clone(),
                };
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .pl(px(22.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(p.text)
                            .child(name),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(p.muted)
                            .child(format_memory(item.bytes)),
                    )
                    .when_some(item.action.clone(), |row, action| {
                        let label = match action {
                            MemoryAction::Unload { .. } => "Unload",
                            MemoryAction::StopEngine { .. } => "Stop",
                        };
                        row.child(
                            Button::new(("memory-alert-action", ix))
                                .xsmall()
                                .label(label)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    crate::memory_alert::free_memory(
                                        &this.backend,
                                        action.clone(),
                                        cx,
                                    );
                                })),
                        )
                    })
                    .into_any_element()
            })
            .collect::<Vec<_>>();

        Some(
            v_flex()
                .flex_shrink_0()
                .px_4()
                .py(px(6.0))
                .gap_1()
                .bg(tone.opacity(0.10))
                .border_b_1()
                .border_color(tone.opacity(0.5))
                .child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_2()
                                .items_center()
                                .child(
                                    Icon::new(IconName::TriangleAlert)
                                        .size(px(14.0))
                                        .text_color(tone),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child(alert.headline()),
                                ),
                        )
                        .child(
                            Button::new("memory-alert-dismiss")
                                .xsmall()
                                .ghost()
                                .label("Dismiss")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.backend.app.memory_watch.dismiss();
                                    crate::memory_alert::refresh_views(cx);
                                })),
                        ),
                )
                .children(rows)
                .into_any_element(),
        )
    }
}
