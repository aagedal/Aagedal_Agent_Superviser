//! Data types, constants, and custom trigger widgets for the Chat window.

use super::*;

/// Sidebar quick-filter mode for focusing on active or attention-needing threads.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(super) enum SidebarFilter {
    #[default]
    All,
    Active,
    Attention,
}

/// Share of context window from which we suggest archiving and starting a new chat.
pub(super) const LONG_CHAT_RATIO: f64 = 0.78;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ChatEngine {
    OpenCode,
    EntropySidecar,
    Subscription(SubscriptionProvider),
    Builtin,
}

impl ChatEngine {
    pub(super) fn subscription(self) -> Option<SubscriptionProvider> {
        match self {
            Self::Subscription(p) => Some(p),
            Self::OpenCode | Self::EntropySidecar | Self::Builtin => None,
        }
    }

    pub(super) fn is_subscription(self) -> bool {
        self.subscription().is_some()
    }

    pub(super) fn short_label(self) -> &'static str {
        match self {
            Self::Builtin => "Local",
            Self::EntropySidecar => "Entropy (updated)",
            Self::OpenCode => "OpenCode",
            Self::Subscription(p) => p.label(),
        }
    }

    pub(super) fn harness_key(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::EntropySidecar => "entropy",
            Self::OpenCode => "opencode",
            Self::Subscription(p) => p.id(),
        }
    }

    pub(super) fn security_summary(self) -> &'static str {
        match self {
            Self::Builtin | Self::OpenCode => "Local kernel sandbox (models run on this Mac)",
            Self::EntropySidecar => {
                "Updated Entropy sidecar (local workspace sandbox + Superviser guard)"
            }
            Self::Subscription(p) => match p {
                SubscriptionProvider::Antigravity => {
                    "Cloud subscription (Antigravity sandbox + Superviser tool guard)"
                }
                SubscriptionProvider::Claude => {
                    "Cloud subscription (Claude ACP + Superviser tool guard)"
                }
                SubscriptionProvider::Codex => {
                    "Cloud subscription (Codex workspace sandbox + Superviser tool guard)"
                }
                SubscriptionProvider::OpenCodeGo => {
                    "Cloud subscription (OpenCode Go + Superviser tool guard)"
                }
            },
        }
    }

    pub(super) fn acp_backend(self) -> Option<superviser_backend::AcpBackend> {
        match self {
            Self::OpenCode => Some(superviser_backend::AcpBackend::OpenCode),
            Self::EntropySidecar => Some(superviser_backend::AcpBackend::Entropy),
            Self::Subscription(p) => {
                Some(superviser_backend::AcpBackend::from_subscription_provider(p))
            }
            Self::Builtin => None,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum DiffScope {
    #[default]
    WorkingTree,
    ThisChat,
    /// Checkpoint delta produced by a single turn (anchored at its user `msg_index`).
    Turn(usize),
}

/// Payload for the quick-view & inline-edit file modal dialog.
#[derive(Clone, Debug)]
pub(super) enum FileModalTarget {
    Loading(String),
    Loaded(Box<super::file_viewer::FileModalState>),
}

/// Unified single source of truth for mutually exclusive top-level modal overlays in `ChatWindow`.
/// Enforces mutual exclusion by construction and drives `has_blocking_modal()`,
/// `any_modal_over_preview`, `close_all_modals()`, focus trapping, and `Esc` dismissal.
#[derive(Clone)]
pub(super) enum ActiveModal {
    CommandPalette,
    ShortcutsHelp,
    ProjectsPopout,
    NewChat,
    NewProject {
        error: Option<String>,
        pending_core_folder_warning: Option<(std::path::PathBuf, String)>,
    },
    RecentSwitcher,
    StashDrawer,
    SnoozePicker {
        project_id: String,
        session_id: String,
        title: String,
    },
    FileViewer(FileModalTarget),
    ImageInspector(Box<AttachedImage>),
    /// Rendered office-document preview (Desk Docs tab, file quick-view).
    DocumentPreview(Box<super::doc_preview::DocPreviewModal>),
}

impl ActiveModal {
    /// Returns `true` when this modal traps `ChatWindow`-level keyboard actions & shortcuts.
    pub(super) fn is_blocking(&self) -> bool {
        !matches!(self, Self::StashDrawer)
    }

    /// Returns `true` when this modal renders over the main canvas and must hide the native
    /// WKWebView preview surface.
    pub(super) fn covers_preview(&self) -> bool {
        !matches!(self, Self::StashDrawer)
    }
}

/// Top-level chat workflow mode in the built-in harness:
/// - `Build`: engineering/coding mode (git controls, diff drawer, post-edit checks).
/// - `Plan`: read-only analysis and planning mode.
/// - `Desk`: meetings, audio transcription, notes, and documents (replaces git UI with Desk drawer).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ChatMode {
    #[default]
    Build,
    Plan,
    Desk,
}

/// Active tab inside the right-side Desk drawer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum DeskDrawerTab {
    #[default]
    Meetings,
    Documents,
    Slides,
}

impl ChatMode {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Build => "Build",
            Self::Plan => "Plan",
            Self::Desk => "Desk",
        }
    }

    pub(super) fn is_plan(self) -> bool {
        self == Self::Plan
    }

    pub(super) fn is_desk(self) -> bool {
        self == Self::Desk
    }
}

#[derive(Clone)]
pub(super) struct QueuedFollowup {
    pub(super) raw_text: String,
    pub(super) display_text: String,
    pub(super) prompt_text: String,
    pub(super) images: Vec<AttachedImage>,
    pub(super) referenced_threads: Vec<ReferencedThread>,
    pub(super) pasted_texts: Vec<super::composer_ux::PastedTextAttachment>,
    pub(super) quotes: Vec<super::side_chat::AssistantQuote>,
    pub(super) secrets: Vec<super::composer_ux::ComposerSecret>,
    pub(super) active_skill: Option<Skill>,
    pub(super) model_id: String,
}

#[derive(Clone)]
pub(super) struct ContextSlice {
    pub(super) label: &'static str,
    pub(super) detail: SharedString,
    pub(super) tokens: u64,
    pub(super) color: Hsla,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct UsageTelemetry {
    pub(super) used: u64,
    pub(super) size: u64,
    pub(super) prompt: u64,
    pub(super) cached: u64,
    pub(super) cache_write: u64,
    pub(super) estimated: bool,
    /// Prompt token count from the most recent non-estimated server response (for accurate KV hit rate).
    pub(super) last_real_prompt: u64,
    /// Cumulative prompt tokens across real server responses in this chat session.
    pub(super) session_prompt: u64,
    /// Cumulative KV-cached prompt tokens across real server responses in this chat session.
    pub(super) session_cached: u64,
    /// Number of real server responses observed in this chat session.
    pub(super) session_turns: u32,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ContextBreakdownKey {
    pub(super) chat_gen: u64,
    pub(super) blocks_len: usize,
    pub(super) blocks_fingerprint: u64,
    pub(super) usage: Option<UsageTelemetry>,
    pub(super) size: u64,
    pub(super) model_name: Option<String>,
}

#[derive(Clone)]
pub(super) struct ContextBreakdown {
    pub(super) used: u64,
    pub(super) size: u64,
    pub(super) input_tokens: u64,
    pub(super) image_tokens: u64,
    pub(super) image_count: usize,
    pub(super) output_tokens: u64,
    pub(super) thinking_tokens: u64,
    pub(super) prompt_tokens: u64,
    pub(super) cached_tokens: u64,
    pub(super) cache_write_tokens: u64,
    pub(super) session_prompt_tokens: u64,
    pub(super) session_cached_tokens: u64,
    pub(super) session_turns: u32,
    pub(super) estimated: bool,
}

pub(super) struct ContextRingTrigger {
    pub(super) pct: f64,
    pub(super) ring_color: Hsla,
    pub(super) track_color: Hsla,
    pub(super) text_color: Hsla,
    pub(super) hover_bg: Hsla,
    pub(super) tooltip: SharedString,
    pub(super) selected: bool,
}

impl Selectable for ContextRingTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for ContextRingTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let safe_pct = if self.pct.is_finite() { self.pct } else { 0.0 };
        let ratio = (safe_pct / 100.0).clamp(0.0, 1.0) as f32;
        let ring_color = self.ring_color;
        let track_color = self.track_color;
        let hover_bg = self.hover_bg;
        let pct_label = format!("{}%", safe_pct.round().clamp(0.0, 100.0) as u64);
        let tip = self.tooltip;

        div()
            .id("header-context-ring")
            .relative()
            .size(px(30.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .cursor_pointer()
            .when(self.selected, move |d| d.bg(hover_bg))
            .hover(move |d| d.bg(hover_bg))
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .child(
                canvas(
                    move |bounds: Bounds<Pixels>, _window: &mut Window, _cx: &mut App| bounds,
                    move |_bounds, bounds, window: &mut Window, _cx: &mut App| {
                        let size_px = bounds.size.width.min(bounds.size.height).as_f32();
                        let outer = (size_px / 2.0 - 1.0).max(4.0);
                        let inner = (outer - 2.4).max(2.0);
                        let arc = PlotArc::new().inner_radius(inner).outer_radius(outer);
                        arc.paint(
                            &ArcData::new(&(), 0, 100.0, 0.0, std::f32::consts::TAU),
                            track_color,
                            &bounds,
                            window,
                        );
                        if ratio > 0.0 {
                            let sweep = ratio.max(0.025) * std::f32::consts::TAU;
                            arc.paint(
                                &ArcData::new(&(), 1, ratio * 100.0, 0.0, sweep),
                                ring_color,
                                &bounds,
                                window,
                            );
                        }
                    },
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .text_size(px(8.5))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(self.text_color)
                    .child(pct_label),
            )
    }
}

pub(super) struct ModelThinkingTrigger {
    pub(super) label: SharedString,
    pub(super) thinking_suffix: Option<SharedString>,
    pub(super) dot_color: Hsla,
    pub(super) text_color: Hsla,
    pub(super) muted_color: Hsla,
    pub(super) bg_color: Hsla,
    pub(super) border_color: Hsla,
    pub(super) hover_bg: Hsla,
    pub(super) tooltip: SharedString,
    pub(super) selected: bool,
    pub(super) compact: bool,
}

impl Selectable for ModelThinkingTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for ModelThinkingTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        let tip = self.tooltip;
        div()
            .id("header-model-thinking-trigger")
            .h(px(if self.compact { 26.0 } else { 28.0 }))
            .px(px(if self.compact { 8.0 } else { 10.0 }))
            .flex()
            .items_center()
            .gap_1p5()
            .rounded(px(if self.compact { 7.0 } else { 6.0 }))
            .cursor_pointer()
            .bg(if self.selected { hover_bg } else { self.bg_color })
            .border_1()
            .border_color(self.border_color)
            .hover(move |d| d.bg(hover_bg))
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .child(
                div()
                    .size(px(7.0))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(self.dot_color),
            )
            .child(
                div()
                    .max_w(px(if self.compact { 150.0 } else { 164.0 }))
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(self.text_color)
                    .truncate()
                    .child(self.label),
            )
            .when_some(self.thinking_suffix, |row, suffix| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(self.muted_color)
                        .child(suffix),
                )
            })
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(12.0))
                    .text_color(self.muted_color),
            )
    }
}

pub(super) struct ReasoningTrigger {
    pub(super) id: SharedString,
    pub(super) label: Option<SharedString>,
    pub(super) icon_color: Hsla,
    pub(super) bg_color: Hsla,
    pub(super) border_color: Hsla,
    pub(super) hover_bg: Hsla,
    pub(super) tooltip: SharedString,
    pub(super) active_override: bool,
    pub(super) selected: bool,
    pub(super) compact: bool,
}

impl Selectable for ReasoningTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for ReasoningTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        let tip = self.tooltip;
        let sz = if self.compact { 26.0 } else { 28.0 };
        let has_label = self.label.is_some();
        div()
            .id(self.id)
            .h(px(sz))
            .when(!has_label, |d| d.w(px(sz)))
            .when(has_label, |d| d.px_2())
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap_1()
            .rounded(px(if self.compact { 7.0 } else { 6.0 }))
            .cursor_pointer()
            .bg(if self.selected {
                hover_bg
            } else if self.active_override {
                self.icon_color.opacity(0.11)
            } else {
                self.bg_color
            })
            .border_1()
            .border_color(if self.active_override {
                self.icon_color.opacity(0.45)
            } else {
                self.border_color
            })
            .hover(move |d| d.bg(hover_bg))
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .child(
                Icon::new(IconName::Brain)
                    .size(px(13.5))
                    .text_color(self.icon_color),
            )
            .when_some(self.label, |row, lbl| {
                row.child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(self.icon_color)
                        .child(lbl),
                )
            })
    }
}

/// Per-thread UI state preserved across thread switches so drafts, attachments,
/// follow-up queues, and scroll positions are never leaked or lost.
#[derive(Clone, Default)]
pub(super) struct ThreadUiState {
    pub(super) draft_text: String,
    pub(super) pending_images: Vec<AttachedImage>,
    pub(super) pending_referenced_threads: Vec<superviser_backend::ReferencedThread>,
    pub(super) pending_pasted_texts: Vec<composer_ux::PastedTextAttachment>,
    pub(super) pending_quotes: Vec<side_chat::AssistantQuote>,
    pub(super) pending_secrets: Vec<composer_ux::ComposerSecret>,
    pub(super) active_skill: Option<superviser_backend::skills::Skill>,
    pub(super) queued_followups: Vec<QueuedFollowup>,
    pub(super) queue_paused: bool,
    pub(super) scroll_offset_y: Option<Pixels>,
}

#[derive(Clone)]
pub(super) enum ToastUndo {
    Archive(String, String),
    /// A parent archived with the threads it started: undo restores them all.
    ArchiveTree(Vec<(String, String)>),
    Snooze(String, String),
}

/// Quick presets for T3 Code-style thread snoozing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SnoozePreset {
    ThirtyMinutes,
    OneHour,
    ThreeHours,
    TomorrowMorning,
    NextWeek,
}

impl SnoozePreset {
    pub(super) const ALL: &'static [Self] = &[
        Self::ThirtyMinutes,
        Self::OneHour,
        Self::ThreeHours,
        Self::TomorrowMorning,
        Self::NextWeek,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::ThirtyMinutes => "30 minutes",
            Self::OneHour => "1 hour",
            Self::ThreeHours => "3 hours",
            Self::TomorrowMorning => "Tomorrow morning",
            Self::NextWeek => "Next Monday",
        }
    }

    pub(super) fn shortcut(self) -> &'static str {
        match self {
            Self::ThirtyMinutes => "1",
            Self::OneHour => "2",
            Self::ThreeHours => "3",
            Self::TomorrowMorning => "4",
            Self::NextWeek => "5",
        }
    }

    pub(super) fn wake_at_from(self, now_unix: u64) -> u64 {
        use chrono::{Datelike, Duration as ChronoDuration, Local, TimeZone, Weekday};

        match self {
            Self::ThirtyMinutes => now_unix.saturating_add(30 * 60),
            Self::OneHour => now_unix.saturating_add(60 * 60),
            Self::ThreeHours => now_unix.saturating_add(3 * 60 * 60),
            Self::TomorrowMorning => {
                let Some(now_dt) = Local.timestamp_opt(now_unix as i64, 0).single() else {
                    return now_unix.saturating_add(24 * 3600);
                };
                let tomorrow = now_dt.date_naive() + ChronoDuration::days(1);
                tomorrow
                    .and_hms_opt(9, 0, 0)
                    .and_then(|naive| Local.from_local_datetime(&naive).earliest())
                    .map(|dt| dt.timestamp().max(0) as u64)
                    .unwrap_or_else(|| now_unix.saturating_add(24 * 3600))
            }
            Self::NextWeek => {
                let Some(now_dt) = Local.timestamp_opt(now_unix as i64, 0).single() else {
                    return now_unix.saturating_add(7 * 24 * 3600);
                };
                let days_until_mon = match now_dt.weekday() {
                    Weekday::Mon => 7,
                    Weekday::Tue => 6,
                    Weekday::Wed => 5,
                    Weekday::Thu => 4,
                    Weekday::Fri => 3,
                    Weekday::Sat => 2,
                    Weekday::Sun => 1,
                };
                let next_mon = now_dt.date_naive() + ChronoDuration::days(days_until_mon);
                next_mon
                    .and_hms_opt(9, 0, 0)
                    .and_then(|naive| Local.from_local_datetime(&naive).earliest())
                    .map(|dt| dt.timestamp().max(0) as u64)
                    .unwrap_or_else(|| now_unix.saturating_add(7 * 24 * 3600))
            }
        }
    }
}

pub(super) fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Compact countdown or local wake-time badge for a snoozed thread (e.g. `42m`, `3h`, `Tomorrow 09:00`).
pub(super) fn format_snooze_until(wake_at: u64, now_unix: u64) -> String {
    use chrono::{Duration as ChronoDuration, Local, TimeZone};

    let remaining = wake_at.saturating_sub(now_unix);
    if remaining < 60 {
        return "<1m".to_string();
    }
    if remaining < 3600 {
        return format!("{}m", remaining.div_ceil(60));
    }
    if remaining < 12 * 3600 {
        let hrs = remaining / 3600;
        let mins = (remaining % 3600) / 60;
        if mins >= 10 {
            return format!("{hrs}h {mins}m");
        }
        return format!("{hrs}h");
    }
    if let (Some(now_dt), Some(wake_dt)) = (
        Local.timestamp_opt(now_unix as i64, 0).single(),
        Local.timestamp_opt(wake_at as i64, 0).single(),
    ) {
        let today = now_dt.date_naive();
        let wake_date = wake_dt.date_naive();
        let hhmm = wake_dt.format("%H:%M");
        if wake_date == today {
            return format!("Today {hhmm}");
        }
        if wake_date == today + ChronoDuration::days(1) {
            return format!("Tomorrow {hhmm}");
        }
        return wake_dt.format("%a %H:%M").to_string();
    }
    format!("{}h", remaining / 3600)
}

/// Calm non-blocking toast shown at the bottom-right of the chat pane (with optional Undo action).
#[derive(Clone)]
pub(super) struct ChatToast {
    pub(super) message: String,
    pub(super) undo: Option<ToastUndo>,
    pub(super) created_at: std::time::Instant,
}

/// Floating drag preview shown while dragging a thread card from the sidebar into the chat.
pub(super) struct DraggedThreadChip {
    pub(super) thread: superviser_backend::ReferencedThread,
}

impl gpui_kit::Render for DraggedThreadChip {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = crate::theme::palette(is_dark);
        let short_branch = self
            .thread
            .worktree_branch
            .as_deref()
            .map(|b| b.strip_prefix("as/").unwrap_or(b).to_string());
        h_flex()
            .px_2p5()
            .py_1p5()
            .gap_1p5()
            .items_center()
            .max_w(px(280.0))
            .rounded(crate::design::radius::MD)
            .bg(p.panel)
            .shadow(crate::design::shadow::notice(p.accent, is_dark))
            .child(
                Icon::new(IconName::MessagesSquare)
                    .size(px(13.0))
                    .flex_shrink_0()
                    .text_color(p.accent),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(p.text)
                    .truncate()
                    .child(self.thread.title.clone()),
            )
            .when_some(short_branch, |row, br| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .px_1()
                        .py(px(0.5))
                        .rounded(px(4.0))
                        .bg(p.accent.opacity(0.14))
                        .text_size(px(10.0))
                        .text_color(p.accent)
                        .child(format!("⎇ {br}")),
                )
            })
    }
}

pub(super) struct ComposerPlusTrigger {
    pub(super) text_color: Hsla,
    pub(super) hover_bg: Hsla,
    pub(super) border_color: Hsla,
    pub(super) selected: bool,
}

impl Selectable for ComposerPlusTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for ComposerPlusTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        div()
            .id("composer-plus-trigger")
            .size(px(26.0))
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .rounded(px(7.0))
            .cursor_pointer()
            .when(self.selected, move |d| d.bg(hover_bg))
            .border_1()
            .border_color(if self.selected {
                self.border_color
            } else {
                self.border_color.opacity(0.0)
            })
            .hover(move |d| d.bg(hover_bg))
            .tooltip(|w, cx| {
                Tooltip::new("Attach image & chat options (Web search, Auto-check, Memory, Skills)")
                    .build(w, cx)
            })
            .child(
                Icon::new(IconName::Plus)
                    .size(px(14.0))
                    .text_color(self.text_color),
            )
    }
}

#[derive(Clone)]
pub(super) struct SessionMeta {
    pub(super) id: String,
    pub(super) engine: ChatEngine,
    pub(super) project_id: String,
    pub(super) project_name: String,
    pub(super) isolation: Isolation,
    pub(super) title: String,
    pub(super) updated_at: Option<u64>,
    pub(super) model_name: Option<String>,
    pub(super) parent_id: Option<String>,
    pub(super) forked_at: Option<usize>,
    pub(super) message_count: usize,
    pub(super) worktree_branch: Option<String>,
}

pub(super) type SessionTree = Vec<(SessionMeta, usize)>;

#[derive(Clone)]
pub(super) struct DiffLine {
    pub(super) kind: DiffKind,
    pub(super) text: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DiffKind {
    Same,
    Del,
    Add,
    Hunk,
}

#[derive(Clone)]
pub(super) struct PermissionOption {
    pub(super) option_id: String,
    pub(super) kind: String,
    pub(super) label: String,
}

#[derive(Clone)]
pub(super) struct PendingApproval {
    pub(super) request_id: String,
    pub(super) options: Vec<PermissionOption>,
    /// Raw ACP `toolCall` payload captured with `AcpEvent::Permission` so switching back to a busy
    /// ACP session can materialize a missing `ToolCall` card and keep the approval answerable.
    pub(super) tool_call: Option<Value>,
}

#[derive(Clone)]
pub(super) struct ToolCallBlock {
    pub(super) id: usize,
    pub(super) call_id: String,
    pub(super) kind: String,
    pub(super) verb: String,
    pub(super) subject: String,
    pub(super) status: String,
    pub(super) open: bool,
    pub(super) diff: Vec<DiffLine>,
    pub(super) output: Option<String>,
    pub(super) approval: Option<PendingApproval>,
    pub(super) raw: Value,
}

#[derive(Clone)]
pub(super) struct AttachedImage {
    pub(super) id: usize,
    pub(super) attachment: Arc<ImageAttachment>,
    pub(super) preview: Option<Arc<Image>>,
    pub(super) dimensions: Option<(u32, u32)>,
}

impl AttachedImage {
    pub(super) fn from_attachment(id: usize, attachment: ImageAttachment) -> Self {
        let bytes = attachment.decode_bytes().ok();
        let dimensions = bytes.as_deref().and_then(attachments::image_dimensions);
        let preview = ImageFormat::from_mime_type(&attachment.mime_type).and_then(|format| {
            Some(Arc::new(Image::from_bytes(format, bytes?)))
        });
        Self {
            id,
            attachment: Arc::new(attachment),
            preview,
            dimensions,
        }
    }

    pub(super) fn from_gpui_image(id: usize, image: &Image, name: String) -> anyhow::Result<Self> {
        let dimensions = attachments::image_dimensions(&image.bytes);
        let attachment =
            ImageAttachment::from_bytes(name, image.format.mime_type(), &image.bytes)?;
        Ok(Self {
            id,
            attachment: Arc::new(attachment),
            preview: Some(Arc::new(image.clone())),
            dimensions,
        })
    }
}

/// Maximum number of recently visited threads kept warm in memory for instant switching.
pub(super) const MAX_CACHED_SESSION_SNAPSHOTS: usize = 24;

/// Cached transcript + metadata snapshot of a recently viewed session so switching back and forth
/// between threads paints immediately without blanking or re-reading disk / ACP RPCs.
#[derive(Clone)]
pub(super) struct CachedSessionSnapshot {
    pub blocks: Vec<ChatBlock>,
    pub builtin_msg_count: usize,
    pub active_parent_id: Option<String>,
    pub active_goal: Option<String>,
    pub tasks: Vec<TaskItem>,
    pub tasks_expanded: bool,
    pub usage: Option<UsageTelemetry>,
    pub last_turn_metrics: Option<TurnMetrics>,
    pub session_metrics: TurnMetrics,
    pub turn_stats: super::turn_stats::TurnStatsMap,
    pub subagents: Vec<SubagentRecord>,
    pub checkpoints: HashSet<usize>,
    pub can_redo: bool,
    pub citations_by_msg: HashMap<usize, superviser_backend::TurnCitations>,
    pub cached_at: Instant,
    pub last_accessed: Instant,
}

/// Inserts a session snapshot into a bounded LRU cache, evicting the least recently accessed entry
/// if full.
pub(super) fn insert_bounded_session_snapshot<K: Eq + std::hash::Hash + Clone>(
    cache: &mut HashMap<K, CachedSessionSnapshot>,
    key: K,
    snapshot: CachedSessionSnapshot,
    max_entries: usize,
) {
    if cache.len() >= max_entries
        && !cache.contains_key(&key)
        && let Some(oldest_key) = cache
            .iter()
            .min_by_key(|(_, v)| v.last_accessed)
            .map(|(k, _)| k.clone())
    {
        cache.remove(&oldest_key);
    }
    cache.insert(key, snapshot);
}

#[cfg(test)]
mod session_cache_tests {
    use super::*;

    fn empty_snapshot(age_secs: u64) -> CachedSessionSnapshot {
        let ts = Instant::now() - Duration::from_secs(age_secs);
        CachedSessionSnapshot {
            blocks: Vec::new(),
            builtin_msg_count: 0,
            active_parent_id: None,
            active_goal: None,
            tasks: Vec::new(),
            tasks_expanded: false,
            usage: None,
            last_turn_metrics: None,
            session_metrics: TurnMetrics::default(),
            turn_stats: Default::default(),
            subagents: Vec::new(),
            checkpoints: HashSet::new(),
            can_redo: false,
            citations_by_msg: HashMap::new(),
            cached_at: ts,
            last_accessed: ts,
        }
    }

    #[test]
    fn session_snapshot_cache_evicts_oldest_entry_when_full() {
        let mut cache: HashMap<&'static str, CachedSessionSnapshot> = HashMap::new();
        insert_bounded_session_snapshot(&mut cache, "old", empty_snapshot(60), 2);
        insert_bounded_session_snapshot(&mut cache, "mid", empty_snapshot(20), 2);
        insert_bounded_session_snapshot(&mut cache, "new", empty_snapshot(1), 2);
        assert_eq!(cache.len(), 2);
        assert!(!cache.contains_key("old"));
        assert!(cache.contains_key("mid"));
        assert!(cache.contains_key("new"));
    }
}

#[derive(Clone)]
pub(super) enum ChatBlock {
    User {
        key: Option<String>,
        text: String,
        images: Vec<AttachedImage>,
        msg_index: Option<usize>,
        steered: bool,
    },
    Thinking {
        id: usize,
        key: String,
        text: String,
        open: bool,
    },
    Assistant {
        id: usize,
        key: String,
        raw_text: String,
        text: String,
        guard_notes: Vec<String>,
        msg_index: Option<usize>,
    },
    ToolCall(Box<ToolCallBlock>),
    Compaction {
        id: usize,
        before_index: usize,
        summary: String,
        open: bool,
    },
    StatusNote {
        text: String,
        is_error: bool,
    },
    SessionDivider {
        id: usize,
        label: String,
    },
}

pub(super) struct PendingSend {
    pub(super) raw_text: String,
    pub(super) display_text: String,
    pub(super) prompt_text: String,
    pub(super) images: Vec<AttachedImage>,
    pub(super) referenced_threads: Vec<ReferencedThread>,
    pub(super) pasted_texts: Vec<super::composer_ux::PastedTextAttachment>,
    pub(super) quotes: Vec<super::side_chat::AssistantQuote>,
    pub(super) secrets: Vec<super::composer_ux::ComposerSecret>,
    pub(super) active_skill: Option<Skill>,
    pub(super) model_id: String,
    pub(super) model_name: String,
    pub(super) unload_ids: Vec<String>,
    pub(super) unload_names: Vec<String>,
    /// True when the pending send originated from the composer (so confirming should clear it);
    /// false when it came from a queued follow-up.
    pub(super) from_composer: bool,
}

/// Confirmation state shown when the user switches harness inside an existing thread.
#[derive(Clone)]
pub(super) struct PendingHarnessSwitch {
    pub(super) from: ChatEngine,
    pub(super) to: ChatEngine,
    pub(super) turn_count: usize,
    pub(super) target_model_id: Option<String>,
}

/// Non-blocking warning shown when the user switches models inside an active thread.
#[derive(Clone)]
pub(super) struct MidThreadModelWarning {
    pub(super) engine: ChatEngine,
    pub(super) from_id: Option<String>,
    pub(super) from_selection: Option<superviser_core::model_families::CloudModelSelection>,
    pub(super) from_name: String,
    pub(super) to_name: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WorkingPhase {
    StartingAgent,
    ReadingPrompt,
    Thinking,
    Writing,
    RunningTool,
}

pub(super) struct SkillEditor {
    pub(super) scope: SkillScope,
    pub(super) name_input: Entity<InputState>,
    pub(super) desc_input: Entity<InputState>,
    pub(super) body_input: Entity<TextareaState>,
    pub(super) editing_original: Option<Skill>,
    pub(super) _subs: Vec<Subscription>,
}

pub(super) enum SlashMenuItem {
    Skill(Skill),
    Plan,
    Desk,
    Voice,
    Goal,
    Tools,
    Minimal,
    Context,
    Check,
    Review,
    Doctor,
    Shell,
    WebSearch,
    Tasks,
    PrWatch,
    Memory,
    Learn,
    Undo,
    Redo,
    Trust,
    Mcp,
    Import,
    Compact,
    Export,
    Handoff,
    EditMode,
    Agent,
    Fork,
    Secret,
    SideChat,
    Clear,
    NewSkill,
    ListSkills,
}

pub(super) enum GitPanel {
    Commit {
        message_input: Entity<InputState>,
        selected_files: HashSet<String>,
        confirm_discard: Option<String>,
        _sub: Subscription,
    },
    Pr {
        title_input: Entity<InputState>,
        body_input: Entity<TextareaState>,
        draft: bool,
        watch_after: bool,
        _sub: Subscription,
    },
    PrWatch {
        watch_id: Option<String>,
    },
    Publish {
        repo_name_input: Entity<InputState>,
        private: bool,
        _sub: Subscription,
    },
    Setup {
        status: Option<git::GitSetupStatus>,
        checking: bool,
        name_input: Entity<InputState>,
        email_input: Entity<InputState>,
        _name_sub: Subscription,
        _email_sub: Subscription,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DeskCopyTarget {
    Summary,
    Transcript,
}

#[derive(Clone)]
pub(super) struct GitNotice {
    pub(super) text: String,
    pub(super) url: Option<String>,
    pub(super) is_error: bool,
    pub(super) thread_link: Option<(String, String, ChatEngine)>,
    pub(super) thread_link_label: Option<String>,
}

impl GitNotice {
    pub(super) fn new(text: impl Into<String>, url: Option<String>, is_error: bool) -> Self {
        Self {
            text: text.into(),
            url,
            is_error,
            thread_link: None,
            thread_link_label: None,
        }
    }
}

#[derive(Clone)]
pub(super) enum ModelExplainState {
    Loading { model_name: String },
    Ready { model_name: String, text: String },
    Error(String),
}

pub(super) struct CommandTokenTrigger {
    pub(super) id: usize,
    pub(super) text: String,
    pub(super) space_left: Pixels,
    pub(super) text_color: Hsla,
    pub(super) underline_color: Hsla,
    pub(super) hover_bg: Hsla,
    pub(super) selected: bool,
}

impl Selectable for CommandTokenTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for CommandTokenTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        div()
            .id(("cmd-tok-trig", self.id))
            .ml(self.space_left)
            .px(px(2.0))
            .pb(px(1.0))
            .rounded(px(3.0))
            .cursor_pointer()
            .border_b_1()
            .border_dashed()
            .border_color(self.underline_color)
            .when(self.selected, move |d| d.bg(hover_bg))
            .hover(move |d| d.bg(hover_bg))
            .text_xs()
            .text_color(self.text_color)
            .child(self.text)
    }
}

/// Clickable green project name in the empty-thread hero (`What should we build in Photos ▾ ?`).
pub(super) struct HeroProjectTrigger {
    pub(super) label: SharedString,
    pub(super) text_color: Hsla,
    pub(super) hover_bg: Hsla,
    pub(super) selected: bool,
}

impl Selectable for HeroProjectTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for HeroProjectTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        let text_color = self.text_color;
        div()
            .id("hero-project-name-trigger")
            .px_1p5()
            .py(px(1.0))
            .rounded(px(8.0))
            .cursor_pointer()
            .flex()
            .items_center()
            .gap_1()
            .when(self.selected, move |d| d.bg(hover_bg))
            .hover(move |d| d.bg(hover_bg))
            .child(
                div()
                    .text_size(px(26.0))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(text_color)
                    .child(self.label),
            )
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(16.0))
                    .text_color(text_color.opacity(0.75)),
            )
    }
}

/// Quiet clickable footer pill trigger for direct `Internet` and `Approvals` popovers near the composer.
pub(super) struct FooterPopoverTrigger {
    pub(super) id: SharedString,
    pub(super) icon: Option<IconName>,
    pub(super) label: SharedString,
    pub(super) text_color: Hsla,
    pub(super) hover_bg: Hsla,
    pub(super) selected: bool,
}

impl Selectable for FooterPopoverTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for FooterPopoverTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        let text_color = self.text_color;
        div()
            .id(self.id)
            .px_1p5()
            .py(px(2.0))
            .rounded(px(5.0))
            .cursor_pointer()
            .flex()
            .items_center()
            .gap_1()
            .text_xs()
            .text_color(text_color)
            .when(self.selected, move |d| d.bg(hover_bg))
            .hover(move |d| d.bg(hover_bg))
            .when_some(self.icon, |row, icon| {
                row.child(Icon::new(icon).size(px(12.0)).text_color(text_color))
            })
            .child(self.label)
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(10.0))
                    .text_color(text_color.opacity(0.7)),
            )
    }
}

/// Compact ghost-button trigger for inline confirmation when opening a runnable file in its default app.
pub(super) struct InlineOpenFileTrigger {
    pub(super) id: SharedString,
    pub(super) text_color: Hsla,
    pub(super) hover_bg: Hsla,
    pub(super) hover_text: Hsla,
    pub(super) selected: bool,
}

impl Selectable for InlineOpenFileTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for InlineOpenFileTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        let hover_text = self.hover_text;
        div()
            .id(self.id)
            .h(px(20.0))
            .px_1p5()
            .rounded(px(4.0))
            .cursor_pointer()
            .flex()
            .items_center()
            .text_xs()
            .text_color(self.text_color)
            .when(self.selected, move |d| d.bg(hover_bg).text_color(hover_text))
            .hover(move |d| d.bg(hover_bg).text_color(hover_text))
            .tooltip(|w, cx| Tooltip::new("Open in default system app (confirm first)").build(w, cx))
            .child("Open")
    }
}

/// Builds beginner-friendly tooltip copy explaining what a Git branch (and `main`) is.
pub(super) fn branch_tooltip_content(
    branch: &str,
    detached: bool,
    worktree_path: Option<&str>,
) -> (
    SharedString,
    SharedString,
    Vec<(SharedString, SharedString)>,
    SharedString,
) {
    let (title, body) = if detached {
        (
            SharedString::from("Git branch: detached HEAD"),
            SharedString::from(
                "You're viewing a specific saved snapshot (commit) rather than a named branch. Switch to or create a branch before making new commits.",
            ),
        )
    } else if branch == "main" || branch == "master" {
        (
            SharedString::from(format!("Git branch: {branch}")),
            SharedString::from(format!(
                "A branch is a separate timeline for edits to your project. \"{branch}\" is the default primary timeline — create a new branch to try out changes without altering \"{branch}\" directly."
            )),
        )
    } else {
        (
            SharedString::from(format!("Git branch: {branch}")),
            SharedString::from(
                "A branch is a separate timeline for edits to your project, letting you build features or test ideas without altering your main code.",
            ),
        )
    };
    let points = match worktree_path {
        Some(path) => vec![(
            SharedString::from("Linked worktree"),
            SharedString::from(format!("Isolated folder for this thread: {path}")),
        )],
        None => Vec::new(),
    };
    let hint = SharedString::from("Click to switch branches or create a new one");
    (title, body, points, hint)
}

/// Quiet clickable Git branch selector placed below the chat input (T3 Code–style),
/// with a rich beginner-friendly tooltip explaining branches and `main`.
pub(super) struct FooterBranchTrigger {
    pub(super) id: SharedString,
    pub(super) branch: SharedString,
    pub(super) detached: bool,
    pub(super) worktree_path: Option<String>,
    pub(super) text_color: Hsla,
    pub(super) accent_color: Hsla,
    pub(super) hover_bg: Hsla,
    pub(super) selected: bool,
}

impl Selectable for FooterBranchTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for FooterBranchTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        let text_color = self.text_color;
        let accent_color = self.accent_color;
        let is_worktree = self.worktree_path.is_some();
        let (tip_title, tip_body, tip_points, tip_hint) = branch_tooltip_content(
            self.branch.as_ref(),
            self.detached,
            self.worktree_path.as_deref(),
        );
        div()
            .id(self.id)
            .px_1p5()
            .py(px(2.0))
            .rounded(px(5.0))
            .cursor_pointer()
            .flex()
            .items_center()
            .gap_1()
            .text_xs()
            .text_color(text_color)
            .when(self.selected, move |d| d.bg(hover_bg))
            .hover(move |d| d.bg(hover_bg))
            .tooltip(move |w, cx| {
                build_info_tooltip(
                    tip_title.clone(),
                    tip_body.clone(),
                    tip_points.clone(),
                    tip_hint.clone(),
                    w,
                    cx,
                )
            })
            .child(
                Icon::new(IconName::GitBranch)
                    .size(px(12.0))
                    .flex_shrink_0()
                    .text_color(if is_worktree {
                        accent_color
                    } else {
                        text_color
                    }),
            )
            .child(
                div()
                    .max_w(px(150.0))
                    .truncate()
                    .child(self.branch),
            )
            .when(is_worktree, |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .px_1()
                        .py(px(0.5))
                        .rounded(crate::design::radius::XS)
                        .bg(accent_color.opacity(0.14))
                        .text_size(px(9.5))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(accent_color)
                        .child("WT"),
                )
            })
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(10.0))
                    .flex_shrink_0()
                    .text_color(text_color.opacity(0.7)),
            )
    }
}

pub(super) type PromptIdeaPair = ((&'static str, &'static str), (&'static str, &'static str));

/// Contextual composer placeholder suggestion shown when Diff Review is open with changes.
pub(super) const DIFF_REVIEW_IDEA_PAIR: PromptIdeaPair = (
    (
        "Code review",
        "Review the current git diff for bugs, edge cases, regressions, and missed tests. Report concrete findings with file paths and line numbers before changing anything.",
    ),
    (
        "Explain these changes",
        "Summarize the current git diff and explain the intent and impact of each change before modifying anything.",
    ),
);

/// Rotating placeholder prompt pairs shown inside an idle empty chat input when the active
/// project folder has uncommitted Git changes.
pub(super) const DIRTY_PROJECT_IDEAS: &[PromptIdeaPair] = &[
    DIFF_REVIEW_IDEA_PAIR,
    (
        (
            "Look for bugs",
            "Look through this project for bugs. Tell me what you find and how you'd fix each one before changing anything.",
        ),
        (
            "Make an HTML presentation",
            "Create a clean, interactive single-file HTML presentation summarizing this project's architecture and key features.",
        ),
    ),
    (
        (
            "Explain this project",
            "Explain what this project does and how its main files fit together. Don't change anything.",
        ),
        (
            "Add unit tests",
            "Inspect this project for untested critical logic and add focused unit tests.",
        ),
    ),
];

/// Rotating placeholder prompt pairs shown inside an idle empty chat input when the active
/// project folder already contains files.
pub(super) const POPULATED_PROJECT_IDEAS: &[PromptIdeaPair] = &[
    (
        (
            "Look for bugs",
            "Look through this project for bugs. Tell me what you find and how you'd fix each one before changing anything.",
        ),
        (
            "Make an HTML presentation",
            "Create a clean, interactive single-file HTML presentation summarizing this project's architecture and key features.",
        ),
    ),
    (
        (
            "Code review",
            "Do a code review of this project for bugs, edge cases, and maintainability issues. Report concrete findings with file paths and line numbers before changing anything.",
        ),
        (
            "Explain this project",
            "Explain what this project does and how its main files fit together. Don't change anything.",
        ),
    ),
    (
        (
            "Write a README",
            "Write a README.md that explains what this project is, how to set it up, and how to run it.",
        ),
        (
            "Add unit tests",
            "Inspect this project for untested critical logic and add focused unit tests.",
        ),
    ),
];

/// Clickable starter suggestion shown below the centered composer when the active project folder is empty.
#[derive(Clone, Copy)]
pub(super) struct EmptyProjectStarter {
    pub(super) icon: IconName,
    pub(super) label: &'static str,
    pub(super) hint: &'static str,
    pub(super) prompt: &'static str,
}

/// Curated starter chips for newly created / empty project folders.
pub(super) const EMPTY_PROJECT_STARTERS: &[EmptyProjectStarter] = &[
    EmptyProjectStarter {
        icon: IconName::Gamepad2,
        label: "Mini browser game",
        hint: "Playable single-file HTML5 canvas game with keyboard controls and score tracking",
        prompt: "Create a fun, responsive single-file HTML5 canvas mini-game in index.html with keyboard controls, crisp visuals, and score tracking.",
    },
    EmptyProjectStarter {
        icon: IconName::Presentation,
        label: "HTML presentation",
        hint: "Interactive slide deck in index.html with arrow-key navigation",
        prompt: "Create a clean, interactive single-file HTML presentation in index.html with keyboard slide navigation and modern styling.",
    },
    EmptyProjectStarter {
        icon: IconName::LayoutGrid,
        label: "Interactive web app",
        hint: "Self-contained HTML/CSS/JS app you can open right in your browser",
        prompt: "Create a self-contained single-page web app in index.html with clean HTML, CSS, and JavaScript.",
    },
    EmptyProjectStarter {
        icon: IconName::ChartBar,
        label: "Data dashboard",
        hint: "Standalone HTML dashboard with interactive charts and editable sample data",
        prompt: "Create a standalone interactive HTML dashboard in index.html with clean charts, filters, and sample data I can customize.",
    },
    EmptyProjectStarter {
        icon: IconName::FileCode,
        label: "Landing page",
        hint: "Polished responsive website with hero, features, and light/dark theme",
        prompt: "Create a polished, responsive single-file landing page in index.html with a hero section, feature grid, and dark/light theme support.",
    },
    EmptyProjectStarter {
        icon: IconName::ListTodo,
        label: "Pomodoro & tasks",
        hint: "Offline focus timer and checklist saved locally in the browser",
        prompt: "Build a clean offline-first Pomodoro timer and task list web app in index.html that saves progress to localStorage.",
    },
    EmptyProjectStarter {
        icon: IconName::Palette,
        label: "Creative canvas toy",
        hint: "Interactive generative art or physics sandbox in HTML5 Canvas",
        prompt: "Build an interactive generative art and particle physics playground in index.html with sliders to tweak speed, colors, and patterns.",
    },
    EmptyProjectStarter {
        icon: IconName::Terminal,
        label: "Python CLI tool",
        hint: "Structured Python script with CLI flags, comments, and a small test suite",
        prompt: "Write a well-structured Python CLI script in main.py with argparse flags, helpful comments, and a small self-test.",
    },
    EmptyProjectStarter {
        icon: IconName::FileText,
        label: "Project plan",
        hint: "Outline goals, architecture, and milestones in a concise PLAN.md",
        prompt: "Help me plan a new project in this folder: ask a few quick clarifying questions, then write a concise PLAN.md with goals, architecture, and milestones.",
    },
];

/// Rotating placeholder prompt pairs shown inside an idle empty chat input when the active
/// project folder is empty (never suggests reading non-existent files like "Explain this project").
pub(super) const EMPTY_FOLDER_IDEAS: &[PromptIdeaPair] = &[
    (
        (
            "Make an HTML presentation",
            "Create a clean, interactive single-file HTML presentation in index.html with keyboard slide navigation and modern styling.",
        ),
        (
            "Build a small web app",
            "Create a self-contained single-page web app in index.html with clean HTML, CSS, and JavaScript.",
        ),
    ),
    (
        (
            "Make a mini browser game",
            "Create a fun, responsive single-file HTML5 canvas mini-game in index.html with keyboard controls, crisp visuals, and score tracking.",
        ),
        (
            "Build an interactive dashboard",
            "Create a standalone interactive HTML dashboard in index.html with clean charts, filters, and sample data I can customize.",
        ),
    ),
    (
        (
            "Build a Pomodoro & tasks app",
            "Build a clean offline-first Pomodoro timer and task list web app in index.html that saves progress to localStorage.",
        ),
        (
            "Design a landing page",
            "Create a polished, responsive single-file landing page in index.html with a hero section, feature grid, and dark/light theme support.",
        ),
    ),
    (
        (
            "Build a flashcard study app",
            "Create an offline single-file HTML flashcard and quiz app in index.html where I can flip cards, track mastery, and add my own deck.",
        ),
        (
            "Create a generative art toy",
            "Build an interactive generative art and particle physics playground in index.html with sliders to tweak speed, colors, and patterns.",
        ),
    ),
    (
        (
            "Create a Python script",
            "Write a well-structured Python CLI script in main.py with argparse flags, helpful comments, and a small self-test.",
        ),
        (
            "Build a Markdown notes editor",
            "Create a single-file Markdown notes editor in index.html with live split preview, search, and localStorage persistence.",
        ),
    ),
    (
        (
            "Draft a project plan",
            "Help me plan a new project in this folder: ask a few quick clarifying questions, then write a concise PLAN.md with goals, architecture, and milestones.",
        ),
        (
            "Build an expense calculator",
            "Create a clean interactive budget and expense tracker in index.html with category breakdowns and CSV export.",
        ),
    ),
];

/// Rotating placeholder prompt pairs shown inside an idle empty chat input in Desk mode
/// when the workspace already contains meetings, documents, or presentations.
pub(super) const DESK_POPULATED_IDEAS: &[PromptIdeaPair] = &[
    (
        (
            "Summarize a meeting",
            "Read my latest meeting transcript in meetings/ and summarize the key decisions, open questions, and action items with owners.",
        ),
        (
            "Build a slide deck",
            "Create a clean presentation deck (.deck.json) in presentations/ summarizing the key findings from the documents and meetings in this folder.",
        ),
    ),
    (
        (
            "Analyze a document",
            "Inspect the documents in this folder, summarize the main takeaways with citations, and highlight any numbers or risks I should pay attention to.",
        ),
        (
            "Extract action items",
            "Review the meetings and notes in this folder and compile a prioritized action-item checklist with owners and next steps.",
        ),
    ),
    (
        (
            "Draft an executive brief",
            "Write a concise one-page executive brief synthesizing the key points from the files and transcripts in this folder.",
        ),
        (
            "Compare documents",
            "Compare the documents in this folder and highlight the key differences, overlapping themes, and anything that conflicts.",
        ),
    ),
];

/// Rotating placeholder prompt pairs shown inside an idle empty chat input in Desk mode
/// when the workspace folder does not have any documents or meetings yet.
pub(super) const DESK_EMPTY_IDEAS: &[PromptIdeaPair] = &[
    (
        (
            "Build a slide deck",
            "Help me create a polished presentation deck (.deck.json) in presentations/: ask me for the topic and audience, then draft the slides.",
        ),
        (
            "Draft a meeting agenda",
            "Create a clear, time-boxed meeting agenda with goals, discussion topics, and space for decisions and action items.",
        ),
    ),
    (
        (
            "Write a proposal",
            "Help me draft a concise proposal document covering the problem, recommended approach, timeline, and key risks.",
        ),
        (
            "Outline a report",
            "Ask a few quick questions about my audience and goals, then create a structured outline for a clear, persuasive report.",
        ),
    ),
    (
        (
            "Draft a decision memo",
            "Write a concise decision memo comparing options, trade-offs, and a clear recommendation.",
        ),
        (
            "Plan a quarterly review",
            "Draft a quarterly review structure with KPI highlights, wins, blockers, and next-quarter priorities.",
        ),
    ),
];

#[cfg(test)]
mod snooze_tests {
    use super::*;

    #[test]
    fn snooze_presets_compute_future_deadlines_and_readable_labels() {
        let now = 1_766_750_400u64; // 2025-12-26 12:00:00 UTC
        assert_eq!(SnoozePreset::ThirtyMinutes.wake_at_from(now), now + 1800);
        assert_eq!(SnoozePreset::OneHour.wake_at_from(now), now + 3600);
        assert_eq!(SnoozePreset::ThreeHours.wake_at_from(now), now + 10_800);
        assert!(SnoozePreset::TomorrowMorning.wake_at_from(now) > now);
        assert!(SnoozePreset::NextWeek.wake_at_from(now) > now);

        assert_eq!(format_snooze_until(now + 20, now), "<1m");
        assert_eq!(format_snooze_until(now + 1800, now), "30m");
        assert_eq!(format_snooze_until(now + 3600, now), "1h");
        assert_eq!(format_snooze_until(now + 5400, now), "1h 30m");
        assert_eq!(format_snooze_until(now + 10_800, now), "3h");
    }
}


