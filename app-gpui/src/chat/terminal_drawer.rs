//! Integrated per-thread bottom Terminal drawer (`⌘J`), 1-click Project Scripts runner,
//! and Live Preview panel (`Preview` tab in the unified right dock).

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::{
    Context, Entity, HighlightStyle, IntoElement, Render, StyledText, Subscription,
    UniformListScrollHandle, WeakEntity, Window, uniform_list,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::oneshot;

use super::*;

const MAX_TERMINAL_LINES: usize = 1200;
const MAX_OSC_7501_BYTES: usize = 4096;
const MAX_OSC_7501_TEXT_CHARS: usize = 160;

/// Program lifecycle state reported via Rex / Superlogical's OSC 7501 Program Status Protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProgramStatusState {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
}

/// Optional reason why a program is blocked waiting on the user (`state=blocked`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProgramBlockedKind {
    Permission,
    Question,
    Auth,
}

/// Structured terminal program status parsed from `ESC ] 7501 ; ... ST`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ProgramStatus {
    pub(super) state: ProgramStatusState,
    pub(super) kind: Option<ProgramBlockedKind>,
    pub(super) progress: Option<u8>,
    pub(super) app: Option<String>,
    pub(super) title: Option<String>,
    pub(super) message: Option<String>,
    pub(super) id: Option<String>,
}

impl ProgramStatus {
    pub(super) fn is_transient(&self) -> bool {
        matches!(
            self.state,
            ProgramStatusState::Idle | ProgramStatusState::Working | ProgramStatusState::Blocked
        )
    }

    pub(super) fn badge_label(&self) -> Option<String> {
        match self.state {
            ProgramStatusState::Idle => None,
            ProgramStatusState::Working => Some(match self.progress {
                Some(pct) => format!("{pct}%"),
                None => "working".to_string(),
            }),
            ProgramStatusState::Blocked => Some(match self.kind {
                Some(ProgramBlockedKind::Permission) => "permission".to_string(),
                Some(ProgramBlockedKind::Question) => "question".to_string(),
                Some(ProgramBlockedKind::Auth) => "auth".to_string(),
                None => "blocked".to_string(),
            }),
            ProgramStatusState::Done => Some("done".to_string()),
            ProgramStatusState::Error => Some("error".to_string()),
        }
    }

    pub(super) fn summary_text(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if let Some(app) = self.app.as_deref() {
            parts.push(app.to_string());
        }
        if let Some(title) = self.title.as_deref() {
            parts.push(title.to_string());
        }
        if let Some(msg) = self.message.as_deref() {
            parts.push(msg.to_string());
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" · "))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Osc7501Update {
    Set(ProgramStatus),
    Clear,
}

fn sanitize_osc_text(raw: &str, max_chars: usize) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        return None;
    }
    Some(cleaned.chars().take(max_chars).collect())
}

fn decode_osc_base64_utf8(raw: &str) -> Option<String> {
    use base64::Engine as _;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_OSC_7501_BYTES {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(trimmed))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(trimmed))
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    sanitize_osc_text(&text, MAX_OSC_7501_TEXT_CHARS)
}

fn parse_osc_7501_payload(payload: &str) -> Option<Osc7501Update> {
    let trimmed = payload.trim();
    if trimmed.is_empty() || trimmed == "?" || trimmed.len() > MAX_OSC_7501_BYTES {
        return None;
    }
    let mut state: Option<ProgramStatusState> = None;
    let mut clear = false;
    let mut kind: Option<ProgramBlockedKind> = None;
    let mut progress: Option<u8> = None;
    let mut app: Option<String> = None;
    let mut title: Option<String> = None;
    let mut message: Option<String> = None;
    let mut id: Option<String> = None;

    for pair in trimmed.split(':') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        match k.trim() {
            "state" => match v.trim() {
                "idle" => {
                    clear = false;
                    state = Some(ProgramStatusState::Idle);
                }
                "working" => {
                    clear = false;
                    state = Some(ProgramStatusState::Working);
                }
                "blocked" => {
                    clear = false;
                    state = Some(ProgramStatusState::Blocked);
                }
                "done" => {
                    clear = false;
                    state = Some(ProgramStatusState::Done);
                }
                "error" => {
                    clear = false;
                    state = Some(ProgramStatusState::Error);
                }
                "clear" => {
                    clear = true;
                    state = None;
                }
                _ => return None,
            },
            "kind" => {
                kind = match v.trim() {
                    "permission" => Some(ProgramBlockedKind::Permission),
                    "question" => Some(ProgramBlockedKind::Question),
                    "auth" => Some(ProgramBlockedKind::Auth),
                    _ => None,
                };
            }
            "progress" => {
                if let Ok(pct) = v.trim().parse::<u8>()
                    && pct <= 100
                {
                    progress = Some(pct);
                }
            }
            "app" => {
                app = sanitize_osc_text(v, 48);
            }
            "title" => {
                title = decode_osc_base64_utf8(v);
            }
            "msg" => {
                message = decode_osc_base64_utf8(v);
            }
            "id" => {
                id = sanitize_osc_text(v, 96);
            }
            _ => {}
        }
    }

    if clear {
        return Some(Osc7501Update::Clear);
    }
    let state = state?;
    Some(Osc7501Update::Set(ProgramStatus {
        state,
        kind: if state == ProgramStatusState::Blocked {
            kind
        } else {
            None
        },
        progress: if matches!(state, ProgramStatusState::Working | ProgramStatusState::Blocked) {
            progress
        } else {
            None
        },
        app,
        title,
        message,
        id,
    }))
}

/// Extracts all valid OSC 7501 Program Status updates from a raw terminal output chunk.
pub(super) fn extract_osc_7501_updates(input: &str) -> Vec<Osc7501Update> {
    let mut updates = Vec::new();
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i + 2 < len {
        if bytes[i] == 0x1b && bytes[i + 1] == b']' {
            let start = i + 2;
            let mut j = start;
            let mut end_payload = None;
            while j < len {
                if bytes[j] == 0x07 {
                    end_payload = Some((j, j + 1));
                    break;
                }
                if bytes[j] == 0x1b && j + 1 < len && bytes[j + 1] == b'\\' {
                    end_payload = Some((j, j + 2));
                    break;
                }
                j += 1;
            }
            if let Some((payload_end, next_i)) = end_payload {
                if let Some(body) = input[start..payload_end].strip_prefix("7501;")
                    && let Some(update) = parse_osc_7501_payload(body)
                {
                    updates.push(update);
                }
                i = next_i;
                continue;
            }
            break;
        }
        i += 1;
    }
    updates
}

/// ANSI SGR color classification for lightweight styled terminal output rendering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum AnsiColor {
    #[default]
    Default,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    Dim,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AnsiSpan {
    pub(super) text: String,
    pub(super) color: AnsiColor,
    pub(super) bold: bool,
}

#[derive(Clone, Debug)]
pub(super) struct TerminalLine {
    pub(super) raw: String,
    /// Precomputed byte-range ANSI style runs over `styled_text` so `render()` builds one
    /// `StyledText` element per line instead of one `div()` per ANSI span.
    pub(super) styled_text: SharedString,
    pub(super) styled_runs: Vec<(Range<usize>, AnsiColor, bool)>,
    pub(super) links: Vec<TerminalLink>,
    pub(super) is_stderr: bool,
    pub(super) is_cmd: bool,
}

/// One tab inside the per-thread bottom Terminal drawer.
pub(super) struct TerminalTab {
    pub(super) id: usize,
    pub(super) title: String,
    pub(super) cwd: PathBuf,
    pub(super) running: bool,
    pub(super) exit_code: Option<i32>,
    pub(super) program_status: Option<ProgramStatus>,
    pub(super) lines: VecDeque<TerminalLine>,
    pub(super) history: Vec<String>,
    pub(super) history_cursor: Option<usize>,
    pub(super) kill_tx: Option<oneshot::Sender<()>>,
    pub(super) run_gen: u64,
}

impl TerminalTab {
    pub(super) fn new(id: usize, title: String, cwd: PathBuf) -> Self {
        Self {
            id,
            title,
            cwd,
            running: false,
            exit_code: None,
            program_status: None,
            lines: VecDeque::new(),
            history: Vec::new(),
            history_cursor: None,
            kill_tx: None,
            run_gen: 0,
        }
    }

    pub(super) fn apply_osc_7501_updates(&mut self, text: &str) -> bool {
        let updates = extract_osc_7501_updates(text);
        if updates.is_empty() {
            return false;
        }
        for update in updates {
            match update {
                Osc7501Update::Set(status) => self.program_status = Some(status),
                Osc7501Update::Clear => self.program_status = None,
            }
        }
        true
    }

    pub(super) fn clear_transient_program_status(&mut self) {
        if self
            .program_status
            .as_ref()
            .is_some_and(ProgramStatus::is_transient)
        {
            self.program_status = None;
        }
    }

    pub(super) fn push_line(&mut self, text: &str, is_stderr: bool, is_cmd: bool) -> String {
        let had_osc_7501 = !is_cmd && self.apply_osc_7501_updates(text);
        let spans = parse_ansi_spans(text);
        let mut raw = String::new();
        let mut styled_runs = Vec::with_capacity(spans.len());
        for sp in &spans {
            let start = raw.len();
            raw.push_str(&sp.text);
            let end = raw.len();
            if start < end {
                styled_runs.push((start..end, sp.color, sp.bold));
            }
        }
        if had_osc_7501 && raw.is_empty() {
            return String::new();
        }
        let ret = raw.clone();
        let styled_text: SharedString = if raw.is_empty() {
            " ".into()
        } else {
            raw.clone().into()
        };
        let links = if is_cmd {
            Vec::new()
        } else {
            extract_terminal_links(&raw)
        };
        self.lines.push_back(TerminalLine {
            raw,
            styled_text,
            styled_runs,
            links,
            is_stderr,
            is_cmd,
        });
        while self.lines.len() > MAX_TERMINAL_LINES {
            self.lines.pop_front();
        }
        ret
    }

    pub(super) fn plain_text_tail(&self, max_lines: usize) -> String {
        let start = self.lines.len().saturating_sub(max_lines);
        self.lines
            .iter()
            .skip(start)
            .map(|l| l.raw.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Renders one precomputed ANSI terminal line as a single `StyledText` element (zero per-token `div()`s).
fn render_terminal_line_styled(
    line: &TerminalLine,
    p: crate::theme::Palette,
    is_dark: bool,
) -> StyledText {
    if line.is_cmd {
        return StyledText::new(line.styled_text.clone()).with_highlights([(
            0..line.styled_text.len(),
            HighlightStyle {
                color: Some(p.accent),
                font_weight: Some(gpui_kit::FontWeight::SEMIBOLD),
                ..Default::default()
            },
        )]);
    }
    if line.styled_runs.is_empty() {
        return StyledText::new(line.styled_text.clone());
    }
    let highlights = line.styled_runs.iter().map(|(range, color, bold)| {
        let col_hsla = if line.is_stderr && *color == AnsiColor::Default {
            p.bad.opacity(0.9)
        } else {
            ansi_color_hsla(*color, p, is_dark)
        };
        (
            range.clone(),
            HighlightStyle {
                color: Some(col_hsla),
                font_weight: bold.then_some(gpui_kit::FontWeight::SEMIBOLD),
                ..Default::default()
            },
        )
    });
    StyledText::new(line.styled_text.clone()).with_highlights(highlights)
}

#[derive(Default)]
pub(super) struct TerminalOutputSnapshot {
    pub(super) active_tab_id: Option<usize>,
    pub(super) line_count: usize,
    pub(super) search_match_set: HashSet<usize>,
    pub(super) active_search_line: Option<usize>,
    pub(super) palette: Option<crate::theme::Palette>,
    pub(super) is_dark: bool,
}

/// Isolated child GPUI view hosting the virtualized `uniform_list` for terminal output.
/// High-frequency stdout/stderr streaming and trackpad scrolling repaint ONLY visible terminal
/// rows without re-rendering `ChatWindow`.
pub(super) struct TerminalOutputView {
    chat: WeakEntity<ChatWindow>,
    snapshot: Rc<RefCell<TerminalOutputSnapshot>>,
    scroll_handle: UniformListScrollHandle,
    _chat_obs: Subscription,
}

impl TerminalOutputView {
    pub(super) fn new(
        chat: Entity<ChatWindow>,
        snapshot: Rc<RefCell<TerminalOutputSnapshot>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let obs = cx.observe(&chat, |_, _, cx| cx.notify());
        Self {
            chat: chat.downgrade(),
            snapshot,
            scroll_handle: UniformListScrollHandle::new(),
            _chat_obs: obs,
        }
    }

    pub(super) fn scroll_handle(&self) -> &UniformListScrollHandle {
        &self.scroll_handle
    }

    pub(super) fn scroll_to_line(&self, line_idx: usize) {
        self.scroll_handle
            .scroll_to_item(line_idx, gpui_kit::ScrollStrategy::Center);
    }

    pub(super) fn scroll_to_bottom(&self, line_count: usize) {
        if let Some(last) = line_count.checked_sub(1) {
            self.scroll_handle
                .scroll_to_item(last, gpui_kit::ScrollStrategy::Bottom);
        }
    }
}

impl Render for TerminalOutputView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let item_count = self.snapshot.borrow().line_count;
        uniform_list(
            "terminal-output-virtual",
            item_count,
            cx.processor(move |this, range: Range<usize>, _window, cx| {
                let Some(chat_ent) = this.chat.upgrade() else {
                    return Vec::new();
                };
                let snap = this.snapshot.borrow();
                let Some(p) = snap.palette else {
                    return Vec::new();
                };
                let is_dark = snap.is_dark;
                let mono_font = crate::design::font::mono();
                let chat = chat_ent.read(cx);
                let active_id = snap
                    .active_tab_id
                    .or_else(|| chat.terminal_tabs.first().map(|t| t.id));
                let Some(tab) =
                    active_id.and_then(|id| chat.terminal_tabs.iter().find(|t| t.id == id))
                else {
                    return Vec::new();
                };

                range
                    .filter_map(|li| {
                        let line = tab.lines.get(li)?;
                        let is_active_match = snap.active_search_line == Some(li);
                        let is_match = snap.search_match_set.contains(&li);
                        let mut row = h_flex()
                            .id(("term-line", li))
                            .w_full()
                            .h(px(18.0))
                            .min_w_0()
                            .items_center()
                            .gap_x_1p5()
                            .px_1()
                            .rounded(px(3.0))
                            .font_family(mono_font)
                            .text_size(px(11.0))
                            .when(is_active_match, |r| {
                                r.bg(p.accent.opacity(if is_dark { 0.28 } else { 0.20 }))
                            })
                            .when(!is_active_match && is_match, |r| {
                                r.bg(p.warn.opacity(if is_dark { 0.16 } else { 0.14 }))
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(render_terminal_line_styled(line, p, is_dark)),
                            );

                        if !line.is_cmd {
                            for (link_i, link) in line.links.iter().enumerate() {
                                match link {
                                    TerminalLink::LocalUrl { url } => {
                                        let url_open = url.clone();
                                        let url_tip = url.clone();
                                        let chat_url = chat_ent.clone();
                                        row = row.child(
                                            div()
                                                .id(("term-url-link", li * 8 + link_i))
                                                .flex_shrink_0()
                                                .cursor_pointer()
                                                .px_1p5()
                                                .rounded(px(4.0))
                                                .bg(p.accent.opacity(0.14))
                                                .text_size(px(10.0))
                                                .text_color(p.accent)
                                                .hover(move |d| d.bg(p.accent.opacity(0.24)))
                                                .tooltip(move |w, cx| {
                                                    Tooltip::new(format!(
                                                        "Open {url_tip} in Preview tab"
                                                    ))
                                                    .build(w, cx)
                                                })
                                                .on_click(move |_, _, cx| {
                                                    chat_url.update(cx, |this, cx| {
                                                        this.select_right_dock_tab(
                                                            file_viewer::RightDockTab::Preview,
                                                            cx,
                                                        );
                                                        this.open_preview_url(
                                                            url_open.clone(),
                                                            cx,
                                                        );
                                                    });
                                                })
                                                .child(format!("↗ {url}")),
                                        );
                                    }
                                    TerminalLink::FileRef {
                                        path,
                                        line: lno,
                                        label,
                                    } => {
                                        let p_open = path.clone();
                                        let tip_lbl = label.clone();
                                        let lno = *lno;
                                        let chat_file = chat_ent.clone();
                                        row = row.child(
                                            div()
                                                .id(("term-file-link", li * 8 + link_i))
                                                .flex_shrink_0()
                                                .cursor_pointer()
                                                .px_1p5()
                                                .rounded(px(4.0))
                                                .bg(p.chip)
                                                .text_size(px(10.0))
                                                .text_color(p.accent)
                                                .hover(move |d| d.bg(p.hover))
                                                .tooltip(move |w, cx| {
                                                    Tooltip::new(format!(
                                                        "Open {tip_lbl} in File Dialog"
                                                    ))
                                                    .build(w, cx)
                                                })
                                                .on_click(move |_, window, cx| {
                                                    chat_file.update(cx, |this, cx| {
                                                        this.open_file_in_modal(
                                                            p_open.clone(),
                                                            Some(lno),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                })
                                                .child(label.clone()),
                                        );
                                    }
                                }
                            }
                        }
                        Some(row.into_any_element())
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .size_full()
        .track_scroll(&self.scroll_handle)
    }
}

/// Finds the best default `index.html` / `index.htm` file in `workspace_files` to render
/// automatically when opening the Preview tab (preferring root `index.html`, then shallowest
/// nested `index.html`, while skipping any file matched by `hidden_paths`).
pub(super) fn find_default_preview_index(
    workspace_files: &[String],
    hidden_paths: &[String],
) -> Option<String> {
    let mut candidates: Vec<(usize, u8, &str)> = workspace_files
        .iter()
        .filter_map(|rel| {
            let name = rel.rsplit('/').next().unwrap_or(rel);
            let ext_rank = if name.eq_ignore_ascii_case("index.html") {
                0u8
            } else if name.eq_ignore_ascii_case("index.htm") {
                1u8
            } else {
                return None;
            };
            if rel.starts_with(".superviser/apps/")
                || hidden_paths
                    .iter()
                    .any(|rule| superviser_core::project::path_matches_rule(rel, rule))
            {
                return None;
            }
            let depth = rel.bytes().filter(|&b| b == b'/').count();
            Some((depth, ext_rank, rel.as_str()))
        })
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(b.2)));
    candidates.first().map(|(_, _, rel)| (*rel).to_string())
}

/// Active target rendered inside the right-hand Preview tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PreviewTarget {
    Html {
        rel_path: String,
        root: PathBuf,
        hidden_paths: Vec<String>,
        write_protected_paths: Vec<String>,
        app_slug: Option<String>,
        app_title: Option<String>,
        project_id: Option<String>,
    },
    Markdown {
        rel_path: String,
        content: String,
    },
    Url(String),
}

impl PreviewTarget {
    pub(super) fn is_web(&self) -> bool {
        matches!(self, Self::Html { .. } | Self::Url(_))
    }

    pub(super) fn is_app(&self) -> bool {
        matches!(self, Self::Html { app_slug: Some(_), .. })
    }

    pub(super) fn web_source(&self) -> Option<html_preview::WebPreviewSource> {
        match self {
            Self::Html {
                rel_path,
                root,
                hidden_paths,
                write_protected_paths,
                app_slug,
                project_id,
                ..
            } => Some(html_preview::WebPreviewSource::LocalFile {
                rel_path: rel_path.clone(),
                root: root.clone(),
                hidden_paths: hidden_paths.clone(),
                write_protected_paths: write_protected_paths.clone(),
                app_slug: app_slug.clone(),
                project_id: project_id.clone(),
            }),
            Self::Url(url) => Some(html_preview::WebPreviewSource::LocalUrl(url.clone())),
            Self::Markdown { .. } => None,
        }
    }

    pub(super) fn label(&self) -> &str {
        match self {
            Self::Html {
                app_title: Some(title),
                ..
            } => title,
            Self::Html { rel_path, .. } | Self::Markdown { rel_path, .. } => rel_path,
            Self::Url(url) => url,
        }
    }
}

/// Live HTTP probe snapshot for a localhost preview URL.
#[derive(Clone, Debug)]
pub(super) struct PreviewProbe {
    pub(super) url: String,
    pub(super) status: Option<u16>,
    pub(super) content_type: Option<String>,
    pub(super) title: Option<String>,
    pub(super) body_snippet: String,
    pub(super) error: Option<String>,
}

/// Parses basic ANSI SGR color sequences (`\x1b[...m`) while stripping non-SGR control sequences.
pub(super) fn parse_ansi_spans(input: &str) -> Vec<AnsiSpan> {
    let mut spans: Vec<AnsiSpan> = Vec::new();
    let mut color = AnsiColor::Default;
    let mut bold = false;
    let mut buf = String::new();
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    let flush = |spans: &mut Vec<AnsiSpan>, buf: &mut String, color: AnsiColor, bold: bool| {
        if buf.is_empty() {
            return;
        }
        let text = std::mem::take(buf);
        if let Some(last) = spans.last_mut()
            && last.color == color
            && last.bold == bold
        {
            last.text.push_str(&text);
            return;
        }
        spans.push(AnsiSpan { text, color, bold });
    };

    while i < len {
        if bytes[i] == 0x1b && i + 1 < len && bytes[i + 1] == b']' {
            // Strip OSC sequences (`\x1b]...\x07` or `\x1b]...\x1b\\`) such as terminal titles/hyperlinks.
            i += 2;
            while i < len {
                if bytes[i] == 0x07 {
                    i += 1;
                    break;
                }
                if bytes[i] == 0x1b && i + 1 < len && bytes[i + 1] == b'\\' {
                    i += 2;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if bytes[i] == 0x1b && i + 1 < len && bytes[i + 1] == b'[' {
            flush(&mut spans, &mut buf, color, bold);
            i += 2;
            let start = i;
            while i < len && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            if i < len {
                let final_byte = bytes[i];
                let params = &input[start..i];
                i += 1;
                if final_byte == b'm' {
                    if params.is_empty() {
                        color = AnsiColor::Default;
                        bold = false;
                    } else {
                        for code in params.split(';') {
                            match code {
                                "0" | "" => {
                                    color = AnsiColor::Default;
                                    bold = false;
                                }
                                "1" => bold = true,
                                "2" | "90" => color = AnsiColor::Dim,
                                "22" => bold = false,
                                "31" | "91" => color = AnsiColor::Red,
                                "32" | "92" => color = AnsiColor::Green,
                                "33" | "93" => color = AnsiColor::Yellow,
                                "34" | "94" => color = AnsiColor::Blue,
                                "35" | "95" => color = AnsiColor::Magenta,
                                "36" | "96" => color = AnsiColor::Cyan,
                                "39" => color = AnsiColor::Default,
                                _ => {}
                            }
                        }
                    }
                }
            }
            continue;
        }
        if bytes[i] == b'\r' {
            i += 1;
            continue;
        }
        let ch_len = input[i..].chars().next().map_or(1, char::len_utf8);
        buf.push_str(&input[i..i + ch_len]);
        i += ch_len;
    }
    flush(&mut spans, &mut buf, color, bold);
    if spans.is_empty() {
        spans.push(AnsiSpan {
            text: String::new(),
            color: AnsiColor::Default,
            bold: false,
        });
    }
    spans
}

/// Extracts unique `http(s)://localhost:<port>...`, `127.0.0.1:<port>...`, or `[::1]:<port>...`
/// URLs from terminal output, validated against [`super::html_preview::is_allowed_local_preview_url`].
pub(super) fn extract_local_urls(text: &str) -> Vec<String> {
    let mut urls = Vec::new();
    for prefix in [
        "http://localhost:",
        "https://localhost:",
        "http://127.0.0.1:",
        "https://127.0.0.1:",
        "http://[::1]:",
        "https://[::1]:",
    ] {
        let mut rest = text;
        while let Some(pos) = rest.find(prefix) {
            let slice = &rest[pos..];
            let end = slice
                .find(|c: char| {
                    c.is_whitespace()
                        || c.is_control()
                        || matches!(c, '"' | '\'' | '`' | ')' | ']' | '>' | ',' | ';')
                })
                .unwrap_or(slice.len());
            let candidate = slice[..end].trim_end_matches('.');
            if candidate.len() > prefix.len()
                && super::html_preview::is_allowed_local_preview_url(candidate)
                && !urls.iter().any(|u| u == candidate)
            {
                urls.push(candidate.to_string());
            }
            rest = &slice[end..];
        }
    }
    urls
}

/// A clickable link detected inside a terminal output line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TerminalLink {
    LocalUrl { url: String },
    FileRef { path: String, line: usize, label: String },
}

/// Extracts clickable loopback URLs and `path:line` / `path:line:col` references (including
/// shell-escaped spaces like `my\ folder/app.rs:42`) from a plain-text terminal output line.
pub(super) fn extract_terminal_links(line: &str) -> Vec<TerminalLink> {
    let mut out = Vec::new();
    let mut seen_urls = std::collections::HashSet::new();
    for url in extract_local_urls(line) {
        if seen_urls.insert(url.clone()) {
            out.push(TerminalLink::LocalUrl { url });
        }
    }

    // Tokenize while keeping `\ ` (shell-escaped spaces) intact inside a single path token.
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && i + 1 < chars.len() && chars[i + 1] == ' ' {
            cur.push(' ');
            i += 2;
            continue;
        }
        if ch.is_whitespace() || matches!(ch, '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | ',' | ';')
        {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
        i += 1;
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }

    let mut seen_files = std::collections::HashSet::new();
    for raw_tok in tokens {
        let tok = raw_tok
            .trim_start_matches("-->")
            .trim_matches(|c: char| matches!(c, '`' | ':'));
        if tok.is_empty() || tok.contains("://") || tok.len() > 260 || !tok.contains(':') {
            continue;
        }
        let (path_part, parsed_line) = files::parse_file_line_ref(tok);
        let Some(line_no) = parsed_line else {
            continue;
        };
        let path_clean = path_part.trim_start_matches("./");
        if path_clean.is_empty() || path_clean.starts_with('-') {
            continue;
        }
        // Require either a directory separator or a plausible file extension (avoids timestamps like `12:34:56`).
        let has_sep = path_clean.contains('/');
        let has_ext = std::path::Path::new(path_clean)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| {
                !e.is_empty() && e.len() <= 10 && e.chars().all(|c| c.is_ascii_alphanumeric())
            });
        if !has_sep && !has_ext {
            continue;
        }
        if path_clean
            .chars()
            .all(|c| c.is_ascii_digit() || c == ':' || c == '.')
        {
            continue;
        }
        let key = (path_clean.to_string(), line_no);
        if seen_files.insert(key) {
            let label = format!("{path_clean}:{line_no}");
            out.push(TerminalLink::FileRef {
                path: path_clean.to_string(),
                line: line_no,
                label,
            });
            if out.len() >= 4 {
                break;
            }
        }
    }
    out
}

/// Returns 0-based line indices inside `tab` whose plain text matches `query` (case-insensitive).
pub(super) fn matching_terminal_line_indices(tab: &TerminalTab, query: &str) -> Vec<usize> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    tab.lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            line.raw.to_ascii_lowercase().contains(&q).then_some(idx)
        })
        .collect()
}

/// Extracts an HTML `<title>...</title>` string if present.
pub(super) fn extract_html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let after_open = html[start..].find('>')? + start + 1;
    let end = lower[after_open..].find("</title>")? + after_open;
    let title = html[after_open..end].trim();
    (!title.is_empty()).then(|| title.to_string())
}

fn ansi_color_hsla(c: AnsiColor, p: crate::theme::Palette, is_dark: bool) -> Hsla {
    match c {
        AnsiColor::Default => p.text,
        AnsiColor::Red => p.bad,
        AnsiColor::Green => p.good,
        AnsiColor::Yellow => p.warn,
        AnsiColor::Blue => p.info,
        AnsiColor::Magenta => {
            if is_dark {
                rgb(0xc695f2).into()
            } else {
                rgb(0x7c3aed).into()
            }
        }
        AnsiColor::Cyan => {
            if is_dark {
                rgb(0x5eead4).into()
            } else {
                rgb(0x0f766e).into()
            }
        }
        AnsiColor::Dim => p.muted,
    }
}

impl ChatWindow {
    /// Toggles the integrated bottom Terminal drawer (`⌘J`), ensuring at least one tab exists
    /// anchored to the active thread's worktree or project root.
    pub(super) fn toggle_terminal_drawer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_terminal_drawer = !self.show_terminal_drawer;
        if self.show_terminal_drawer {
            self.ensure_default_terminal_tab();
            self.terminal_cmd_input
                .update(cx, |s, cx| s.focus(window, cx));
        } else {
            self.focus_composer(window, cx);
        }
        cx.notify();
    }

    pub(super) fn ensure_default_terminal_tab(&mut self) {
        let cwd = self
            .project_root()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        if self.terminal_tabs.is_empty() {
            self.terminal_next_tab_id = self.terminal_next_tab_id.wrapping_add(1);
            let id = self.terminal_next_tab_id;
            let mut tab = TerminalTab::new(id, "Shell".into(), cwd.clone());
            tab.push_line(
                &format!("Terminal ready in {}", cwd.display()),
                false,
                false,
            );
            self.terminal_tabs.push(tab);
            self.active_terminal_tab = Some(id);
        } else if self.active_terminal_tab.is_none() {
            self.active_terminal_tab = self.terminal_tabs.first().map(|t| t.id);
        }
    }

    pub(super) fn create_terminal_tab(&mut self, title: String, cx: &mut Context<Self>) -> usize {
        let cwd = self
            .project_root()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        self.terminal_next_tab_id = self.terminal_next_tab_id.wrapping_add(1);
        let id = self.terminal_next_tab_id;
        let mut tab = TerminalTab::new(id, title, cwd.clone());
        tab.push_line(&format!("cwd: {}", cwd.display()), false, false);
        self.terminal_tabs.push(tab);
        self.active_terminal_tab = Some(id);
        self.show_terminal_drawer = true;
        cx.notify();
        id
    }

    pub(super) fn close_terminal_tab(&mut self, tab_id: usize, cx: &mut Context<Self>) {
        if let Some(pos) = self.terminal_tabs.iter().position(|t| t.id == tab_id) {
            let mut removed = self.terminal_tabs.remove(pos);
            if let Some(kill) = removed.kill_tx.take() {
                let _ = kill.send(());
            }
        }
        if self.active_terminal_tab == Some(tab_id) {
            self.active_terminal_tab = self.terminal_tabs.last().map(|t| t.id);
        }
        if self.terminal_tabs.is_empty() {
            self.show_terminal_drawer = false;
        }
        cx.notify();
    }

    pub(super) fn stop_terminal_tab(&mut self, tab_id: usize, cx: &mut Context<Self>) {
        if let Some(tab) = self.terminal_tabs.iter_mut().find(|t| t.id == tab_id) {
            tab.run_gen = tab.run_gen.wrapping_add(1);
            if let Some(kill) = tab.kill_tx.take() {
                let _ = kill.send(());
            }
            tab.running = false;
            tab.program_status = None;
            tab.push_line("^C (stopped)", true, false);
            cx.notify();
        }
    }

    /// Runs a command in the active (or newly created named) terminal tab, streaming stdout/stderr
    /// live and auto-detecting any localhost dev-server URLs for the Preview tab.
    pub(super) fn run_in_terminal_tab(
        &mut self,
        tab_id: Option<usize>,
        new_tab_title: Option<String>,
        command: String,
        cx: &mut Context<Self>,
    ) {
        let cmd_trimmed = command.trim().to_string();
        if cmd_trimmed.is_empty() {
            return;
        }
        self.show_terminal_drawer = true;
        let target_id = if let Some(id) = tab_id {
            id
        } else if let Some(title) = new_tab_title {
            self.create_terminal_tab(title, cx)
        } else {
            self.ensure_default_terminal_tab();
            self.active_terminal_tab.unwrap_or(1)
        };
        self.active_terminal_tab = Some(target_id);

        let cwd = self
            .project_root()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
        let mut my_run_gen = 0u64;
        if let Some(tab) = self.terminal_tabs.iter_mut().find(|t| t.id == target_id) {
            tab.run_gen = tab.run_gen.wrapping_add(1);
            my_run_gen = tab.run_gen;
            if let Some(prev_kill) = tab.kill_tx.take() {
                let _ = prev_kill.send(());
            }
            tab.cwd = cwd.clone();
            tab.running = true;
            tab.exit_code = None;
            tab.program_status = None;
            tab.kill_tx = Some(kill_tx);
            if tab.history.last().map(String::as_str) != Some(cmd_trimmed.as_str()) {
                tab.history.push(cmd_trimmed.clone());
            }
            tab.history_cursor = None;
            tab.push_line(&format!("$ {cmd_trimmed}"), false, true);
        }
        cx.notify();

        let (line_tx, mut line_rx) =
            tokio::sync::mpsc::channel::<(String, bool, Option<Option<i32>>)>(512);
        let cmd_run = cmd_trimmed.clone();
        let cwd_run = cwd.clone();
        self.backend.tokio.spawn(async move {
            #[cfg(windows)]
            let mut proc_cmd = {
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                let mut c = tokio::process::Command::new("cmd");
                c.arg("/C").raw_arg(&cmd_run).creation_flags(CREATE_NO_WINDOW);
                c
            };
            #[cfg(not(windows))]
            let mut proc_cmd = {
                let shell = std::env::var("SHELL")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        if cfg!(target_os = "macos") {
                            "/bin/zsh".into()
                        } else {
                            "/bin/sh".into()
                        }
                    });
                let mut c = tokio::process::Command::new(shell);
                c.args(["-lc", &cmd_run]);
                #[cfg(unix)]
                c.process_group(0);
                c
            };
            proc_cmd
                .current_dir(&cwd_run)
                .env("FORCE_COLOR", "1")
                .env("CLICOLOR_FORCE", "1")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);

            let mut child = match proc_cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    let _ = line_tx
                        .send((format!("Failed to launch shell: {e}"), true, Some(Some(127))))
                        .await;
                    return;
                }
            };
            let child_pid = child.id();
            let _pid_guard = ActiveTerminalPidGuard::register(child_pid);

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let tx_out = line_tx.clone();
            let mut out_task = tokio::spawn(async move {
                if let Some(out) = stdout {
                    let mut reader = BufReader::new(out);
                    let mut buf = Vec::new();
                    while read_line_bounded(&mut reader, &mut buf, 16 * 1024).await {
                        let line = String::from_utf8_lossy(&buf).into_owned();
                        if tx_out.send((line, false, None)).await.is_err() {
                            break;
                        }
                    }
                }
            });
            let tx_err = line_tx.clone();
            let mut err_task = tokio::spawn(async move {
                if let Some(err) = stderr {
                    let mut reader = BufReader::new(err);
                    let mut buf = Vec::new();
                    while read_line_bounded(&mut reader, &mut buf, 16 * 1024).await {
                        let line = String::from_utf8_lossy(&buf).into_owned();
                        if tx_err.send((line, true, None)).await.is_err() {
                            break;
                        }
                    }
                }
            });

            let exit_code = tokio::select! {
                status = child.wait() => status.ok().and_then(|s| s.code()),
                _ = &mut kill_rx => {
                    terminate_process_tree(child_pid).await;
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    None
                }
            };
            if tokio::time::timeout(Duration::from_millis(300), &mut out_task)
                .await
                .is_err()
            {
                out_task.abort();
            }
            if tokio::time::timeout(Duration::from_millis(300), &mut err_task)
                .await
                .is_err()
            {
                err_task.abort();
            }
            let _ = line_tx.send((String::new(), false, Some(exit_code))).await;
        });

        cx.spawn(async move |this, cx| {
            while let Some(first) = line_rx.recv().await {
                // Coalesce bursty output lines into a single UI update so verbose logs never
                // starve the GPUI main thread with per-line full-window re-renders.
                let mut batch = Vec::with_capacity(32);
                batch.push(first);
                while batch.len() < 128 {
                    match line_rx.try_recv() {
                        Ok(item) => batch.push(item),
                        Err(_) => break,
                    }
                }
                let had_burst = batch.len() >= 16;
                let updated = this.update(cx, |this, cx| {
                    let mut needs_window_notify = false;
                    let mut new_line_count: Option<usize> = None;
                    let is_active_tab = this
                        .active_terminal_tab
                        .or_else(|| this.terminal_tabs.first().map(|t| t.id))
                        == Some(target_id);
                    if let Some(tab) = this.terminal_tabs.iter_mut().find(|t| t.id == target_id) {
                        if tab.run_gen != my_run_gen {
                            return;
                        }
                        let prev_status = tab.program_status.clone();
                        for (line, is_stderr, finished) in batch {
                            if !line.is_empty() {
                                let plain = tab.push_line(&line, is_stderr, false);
                                for url in extract_local_urls(&plain) {
                                    if !this.detected_preview_urls.contains(&url) {
                                        this.detected_preview_urls.insert(0, url.clone());
                                        if this.detected_preview_urls.len() > 8 {
                                            this.detected_preview_urls.truncate(8);
                                        }
                                        if this.active_preview_url.is_none() {
                                            this.active_preview_url = Some(url);
                                        }
                                        needs_window_notify = true;
                                    }
                                }
                            }
                            if let Some(code) = finished {
                                tab.running = false;
                                tab.exit_code = code;
                                tab.kill_tx = None;
                                tab.clear_transient_program_status();
                                needs_window_notify = true;
                            }
                        }
                        if tab.program_status != prev_status {
                            needs_window_notify = true;
                        }
                        new_line_count = Some(tab.lines.len());
                    }
                    if needs_window_notify || this.show_terminal_search {
                        cx.notify();
                    } else if is_active_tab
                        && let Some(line_count) = new_line_count
                    {
                        // Fast path: repaint ONLY the isolated `TerminalOutputView` child entity
                        // instead of re-rendering `ChatWindow` on every streaming output burst.
                        {
                            let mut snap = this.terminal_output_snapshot.borrow_mut();
                            snap.active_tab_id = Some(target_id);
                            snap.line_count = line_count;
                        }
                        this.terminal_output_view.update(cx, |view, cx| {
                            if line_count > 0 {
                                view.scroll_to_bottom(line_count);
                            }
                            cx.notify();
                        });
                    }
                });
                if updated.is_err() {
                    break;
                }
                if had_burst {
                    cx.background_executor()
                        .timer(Duration::from_millis(16))
                        .await;
                }
            }
        })
        .detach();
    }

    /// Cancels any in-flight preview load/probe, clears preview target state, and disarms/clears
    /// the native WebView so stale project/worktree content can never reappear.
    pub(super) fn clear_preview_state(&mut self, dismissed_auto: bool) {
        self.preview_gen = self.preview_gen.wrapping_add(1);
        self.preview_target = None;
        self.preview_dismissed_auto = dismissed_auto;
        self.preview_show_source = false;
        self.preview_source_text = None;
        self.preview_probe = None;
        self.preview_loading = false;
        self.preview_error = None;
        if let Ok(mut host) = self.html_preview_host.try_borrow_mut() {
            host.clear();
        }
    }

    pub(super) fn submit_terminal_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cmd = self.terminal_cmd_input.read(cx).value().trim().to_string();
        if cmd.is_empty() {
            return;
        }
        self.terminal_cmd_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        let active = self.active_terminal_tab;
        self.run_in_terminal_tab(active, None, cmd, cx);
    }

    /// Discovers project scripts (`package.json`, `Cargo.toml`, `Makefile`) off the UI thread
    /// and caches them by project root so `render()` never performs synchronous disk I/O.
    pub(super) fn refresh_project_scripts(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.project_root() else {
            return;
        };
        if self.cached_discovered_scripts.contains_key(&root) {
            return;
        }
        self.scripts_discover_gen = self.scripts_discover_gen.wrapping_add(1);
        let gen_id = self.scripts_discover_gen;
        let root_bg = root.clone();
        let (tx, rx) = oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let discovered = superviser_core::project::discover_project_scripts(&root_bg);
            let _ = tx.send(discovered);
        });
        cx.spawn(async move |this, cx| {
            let Ok(discovered) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.scripts_discover_gen != gen_id {
                    return;
                }
                this.cached_discovered_scripts.insert(root, discovered);
                cx.notify();
            });
        })
        .detach();
    }

    /// Returns merged user-configured + cached auto-discovered scripts for the active project.
    /// Never performs synchronous disk I/O during `render()`.
    pub(super) fn active_project_scripts(
        &self,
        proj: &Project,
    ) -> Vec<superviser_core::project::ProjectScript> {
        let mut scripts = proj.scripts.clone();
        let root = self
            .project_root()
            .unwrap_or_else(|| proj.main().to_path_buf());
        if let Some(discovered) = self.cached_discovered_scripts.get(&root) {
            for disc in discovered {
                if !scripts
                    .iter()
                    .any(|s| s.command == disc.command || s.name.eq_ignore_ascii_case(&disc.name))
                {
                    scripts.push(disc.clone());
                }
            }
        }
        scripts
    }

    /// Runs a project's `worktree_setup_command` in a dedicated `"Setup"` terminal tab when set.
    pub(super) fn maybe_run_worktree_setup_script(&mut self, cx: &mut Context<Self>) {
        let Some(proj) = self.active_project() else {
            return;
        };
        let cmd = proj.worktree_setup_command.trim().to_string();
        if cmd.is_empty() {
            return;
        }
        self.run_in_terminal_tab(None, Some("Setup".into()), cmd, cx);
    }

    /// Discovers sandboxed workspace apps in `<project_root>/.superviser/apps/` off the UI thread.
    pub(super) fn refresh_project_apps(&mut self, cx: &mut Context<Self>) {
        let Some(proj) = self.active_project() else {
            self.project_apps.clear();
            return;
        };
        let Some(root) = self.project_root() else {
            self.project_apps.clear();
            return;
        };
        self.project_apps_gen = self.project_apps_gen.wrapping_add(1);
        let gen_id = self.project_apps_gen;
        let hidden = proj.hidden_paths.clone();
        let (tx, rx) = oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let apps = superviser_backend::list_project_apps(&root, &hidden);
            let _ = tx.send(apps);
        });
        cx.spawn(async move |this, cx| {
            let Ok(apps) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.project_apps_gen != gen_id {
                    return;
                }
                this.project_apps = apps;
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens a sandboxed Project App (`.superviser/apps/<slug>/`) live in the Preview tab.
    pub(super) fn open_project_app(&mut self, slug: String, cx: &mut Context<Self>) {
        let Some(proj) = self.active_project() else {
            return;
        };
        let Some(root) = self.project_root() else {
            return;
        };
        self.select_right_dock_tab(file_viewer::RightDockTab::Preview, cx);
        if let Some(existing) = self.project_apps.iter().find(|a| a.slug == slug).cloned() {
            self.open_preview_file(existing.rel_entry_path, cx);
            return;
        }
        let hidden = proj.hidden_paths.clone();
        let (tx, rx) = oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = superviser_backend::get_project_app(&root, &hidden, &slug)
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update(cx, |this, cx| match res {
                Ok(app) => {
                    this.open_preview_file(app.rel_entry_path, cx);
                }
                Err(err) => {
                    this.preview_error = Some(err);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Deletes a sandboxed Project App from `.superviser/apps/<slug>/` and refreshes the list.
    pub(super) fn delete_project_app_ui(&mut self, slug: String, cx: &mut Context<Self>) {
        let Some(proj) = self.active_project() else {
            return;
        };
        let Some(root) = self.project_root() else {
            return;
        };
        let pid = proj.id.clone();
        let hidden = proj.hidden_paths.clone();
        let protected = proj.write_protected_paths.clone();
        let bus = self.backend.app.bus.clone();
        let slug_bg = slug.clone();
        let (tx, rx) = oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let res = superviser_backend::delete_project_app(&root, &hidden, &protected, &slug_bg)
                .map_err(|e| format!("{e:#}"));
            if res.is_ok() {
                bus.emit(AppEvent::ProjectApp(
                    superviser_backend::ProjectAppEvent::Changed { project_id: pid },
                ));
            }
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update(cx, |this, cx| match res {
                Ok(()) => {
                    if matches!(
                        &this.preview_target,
                        Some(PreviewTarget::Html { app_slug: Some(active), .. }) if *active == slug
                    ) {
                        this.clear_preview_state(true);
                    }
                    this.refresh_project_apps(cx);
                    this.show_toast(format!("Removed workspace app `{slug}`."), None, cx);
                }
                Err(err) => {
                    this.show_toast(format!("Could not remove app: {err}"), None, cx);
                }
            });
        })
        .detach();
    }

    /// Pre-fills the chat composer with a starter prompt to vibe-code a new interactive workspace app.
    pub(super) fn prompt_create_project_app(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |state, cx| {
            state.set_value(
                "Create an interactive workspace app for this project: ",
                window,
                cx,
            );
            state.focus(window, cx);
        });
        cx.notify();
    }

    /// Automatically opens the workspace's default `index.html` / `index.htm` when entering the
    /// Preview tab with no active target (unless the user explicitly clicked Back to the list).
    pub(super) fn maybe_auto_open_index_preview(&mut self, cx: &mut Context<Self>) {
        if self.preview_target.is_some() || self.preview_dismissed_auto {
            return;
        }
        let Some(proj) = self.active_project() else {
            return;
        };
        if let Some(index_rel) =
            find_default_preview_index(&self.workspace_files, &proj.hidden_paths)
        {
            self.open_preview_file(index_rel, cx);
        }
    }

    /// Opens a workspace HTML, SVG, or Markdown file directly inside the Live Preview tab
    /// (rendering HTML/SVG live via native WebView on macOS and Markdown via GPUI TextView).
    pub(super) fn open_preview_file(&mut self, rel_path: String, cx: &mut Context<Self>) {
        let Some(proj) = self.active_project() else {
            return;
        };
        self.preview_dismissed_auto = false;
        if proj
            .hidden_paths
            .iter()
            .any(|rule| superviser_core::project::path_matches_rule(&rel_path, rule))
        {
            self.preview_error = Some(format!("`{rel_path}` is hidden by project privacy rules."));
            cx.notify();
            return;
        }
        let Some(root) = self.project_root() else {
            return;
        };
        self.preview_error = None;
        self.preview_dismissed_auto = false;
        self.preview_show_source = false;
        self.preview_source_text = None;
        self.preview_loading = true;
        self.preview_gen = self.preview_gen.wrapping_add(1);
        let gen_id = self.preview_gen;
        let low = rel_path.to_ascii_lowercase();
        let is_md = low.ends_with(".md") || low.ends_with(".markdown");

        if is_md {
            if let Ok(mut host) = self.html_preview_host.try_borrow_mut() {
                host.hide();
            }
            let pid = proj.id.clone();
            let sid = self.active_session.clone();
            let rel_req = rel_path.clone();
            let app = self.backend.app.clone();
            let (tx, rx) = oneshot::channel();
            self.backend.tokio.spawn_blocking(move || {
                let res = files::read_project_file_for_chat(
                    &app,
                    &pid,
                    sid.as_deref(),
                    &rel_req,
                )
                .map_err(|e| format!("{e:#}"));
                let _ = tx.send(res);
            });
            cx.spawn(async move |this, cx| {
                let Ok(res) = rx.await else { return };
                let _ = this.update(cx, |this, cx| {
                    if this.preview_gen != gen_id {
                        return;
                    }
                    this.preview_loading = false;
                    match res {
                        Ok(read) => {
                            this.preview_source_text = Some(read.content.clone());
                            this.preview_target = Some(PreviewTarget::Markdown {
                                rel_path,
                                content: read.content,
                            });
                        }
                        Err(err) => {
                            this.preview_error = Some(err);
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
            cx.notify();
            return;
        }

        // Local HTML / SVG preview: validate canonical containment off the UI thread, then let
        // the wry WebView load it via the `aspreview` custom protocol (enforcing `hidden_paths`
        // for all assets) while reading the source so the Preview | Source toggle is instant.
        let pid = proj.id.clone();
        let hidden_paths = proj.hidden_paths.clone();
        let write_protected_paths = proj.write_protected_paths.clone();
        let app_slug = superviser_backend::extract_app_slug_from_rel_path(&rel_path);
        let sid = self.active_session.clone();
        let app = self.backend.app.clone();
        let rel_bg = rel_path.clone();
        let hidden_bg = hidden_paths.clone();
        let slug_bg = app_slug.clone();
        let (tx, rx) = oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let resolved = html_preview::resolve_local_html_preview_path(&root, &rel_bg)
                .map(|(_abs, canonical_root)| canonical_root)
                .map_err(|e| format!("{e}"));
            let res = match resolved {
                Ok(canonical_root) => {
                    let app_title = slug_bg.as_deref().and_then(|slug| {
                        superviser_backend::get_project_app(&canonical_root, &hidden_bg, slug)
                            .ok()
                            .map(|a| a.name)
                    });
                    let src_text = files::read_project_file_for_chat(
                        &app,
                        &pid,
                        sid.as_deref(),
                        &rel_bg,
                    )
                    .ok()
                    .map(|r| r.content);
                    Ok((canonical_root, app_title, src_text))
                }
                Err(err) => Err(err),
            };
            let _ = tx.send(res);
        });
        let pid_target = proj.id.clone();
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.preview_gen != gen_id {
                    return;
                }
                this.preview_loading = false;
                match res {
                    Ok((canonical_root, app_title, src_text)) => {
                        this.preview_target = Some(PreviewTarget::Html {
                            rel_path,
                            root: canonical_root,
                            hidden_paths,
                            write_protected_paths,
                            app_slug,
                            app_title,
                            project_id: Some(pid_target),
                        });
                        this.preview_source_text = src_text;
                        this.preview_web_change_stamp = Some(std::time::SystemTime::now());
                    }
                    Err(err) => {
                        this.preview_error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Opens a localhost dev-server URL inside the Live Preview tab (live WebView + HTTP probe).
    pub(super) fn open_preview_url(&mut self, raw_url: String, cx: &mut Context<Self>) {
        let Some(url) = html_preview::normalize_local_preview_url(&raw_url) else {
            self.preview_error =
                Some("Only localhost URLs (http://localhost:…, 127.0.0.1, [::1]) can preview here.".into());
            cx.notify();
            return;
        };
        self.preview_error = None;
        self.preview_dismissed_auto = false;
        self.preview_show_source = false;
        self.preview_target = Some(PreviewTarget::Url(url.clone()));
        self.preview_web_change_stamp = Some(std::time::SystemTime::now());
        self.probe_preview_url(url, cx);
    }

    /// Reloads the currently active preview target (WebView or local Markdown file).
    pub(super) fn reload_active_preview(&mut self, cx: &mut Context<Self>) {
        self.preview_web_change_stamp = Some(std::time::SystemTime::now());
        match self.preview_target.clone() {
            Some(PreviewTarget::Html { rel_path, .. }) => {
                if let Ok(mut host) = self.html_preview_host.try_borrow_mut() {
                    host.reload();
                }
                self.open_preview_file(rel_path, cx);
            }
            Some(PreviewTarget::Markdown { rel_path, .. }) => {
                self.open_preview_file(rel_path, cx);
            }
            Some(PreviewTarget::Url(url)) => {
                if let Ok(mut host) = self.html_preview_host.try_borrow_mut() {
                    host.reload();
                }
                self.probe_preview_url(url, cx);
            }
            None => {}
        }
    }

    /// When optional preview auto-refresh is enabled and the agent finishes or pauses a turn,
    /// checks off the UI thread whether any relevant website file changed since the last reload
    /// and refreshes the preview only if something actually changed.
    pub(super) fn maybe_auto_refresh_preview_after_agent_pause(&mut self, cx: &mut Context<Self>) {
        if !self.preview_auto_refresh {
            return;
        }
        let Some(target) = self.preview_target.clone() else {
            return;
        };
        let Some(scan_root) = (match &target {
            PreviewTarget::Html { root, rel_path, .. } => {
                let target_file = root.join(rel_path);
                let dir = target_file
                    .parent()
                    .filter(|d| d.starts_with(root))
                    .unwrap_or(root.as_path())
                    .to_path_buf();
                Some(dir)
            }
            PreviewTarget::Markdown { rel_path, .. } => {
                self.project_root().map(|r| r.join(rel_path))
            }
            PreviewTarget::Url(_) => self.project_root(),
        }) else {
            return;
        };
        let last_stamp = self
            .preview_web_change_stamp
            .unwrap_or(std::time::UNIX_EPOCH);
        let gen_check = self.preview_gen;
        let (tx, rx) = oneshot::channel();
        self.backend.tokio.spawn_blocking(move || {
            let newest = latest_website_file_mtime(&scan_root);
            let _ = tx.send(newest);
        });
        cx.spawn(async move |this, cx| {
            let Ok(Some(newest)) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if !this.preview_auto_refresh || this.preview_gen != gen_check {
                    return;
                }
                if newest > last_stamp {
                    this.preview_web_change_stamp = Some(newest);
                    this.reload_active_preview(cx);
                }
            });
        })
        .detach();
    }

    /// Probes a local `http://localhost:<port>` URL asynchronously to populate the Live Preview tab.
    pub(super) fn probe_preview_url(&mut self, url: String, cx: &mut Context<Self>) {
        self.active_preview_url = Some(url.clone());
        self.preview_loading = true;
        self.preview_probe = None;
        self.preview_gen = self.preview_gen.wrapping_add(1);
        let gen_id = self.preview_gen;
        let url_req = url.clone();
        let (tx, rx) = oneshot::channel();
        self.backend.tokio.spawn(async move {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(4))
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    if attempt.previous().len() >= 5
                        || !html_preview::is_allowed_local_preview_url(attempt.url().as_str())
                    {
                        attempt.stop()
                    } else {
                        attempt.follow()
                    }
                }))
                .build();
            let probe = match client {
                Ok(c) => match c.get(&url_req).send().await {
                    Ok(mut resp) => {
                        let status = Some(resp.status().as_u16());
                        let content_type = resp
                            .headers()
                            .get(reqwest::header::CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        const MAX_PROBE_BYTES: usize = 64 * 1024;
                        let mut raw_body = Vec::new();
                        while raw_body.len() < MAX_PROBE_BYTES {
                            match resp.chunk().await {
                                Ok(Some(chunk)) => {
                                    let take = (MAX_PROBE_BYTES - raw_body.len()).min(chunk.len());
                                    raw_body.extend_from_slice(&chunk[..take]);
                                }
                                Ok(None) | Err(_) => break,
                            }
                        }
                        let body = String::from_utf8_lossy(&raw_body);
                        let title = extract_html_title(&body);
                        let body_snippet: String = body.chars().take(4000).collect();
                        PreviewProbe {
                            url: url_req,
                            status,
                            content_type,
                            title,
                            body_snippet,
                            error: None,
                        }
                    }
                    Err(e) => PreviewProbe {
                        url: url_req,
                        status: None,
                        content_type: None,
                        title: None,
                        body_snippet: String::new(),
                        error: Some(format!("Could not reach server: {e}")),
                    },
                },
                Err(e) => PreviewProbe {
                    url: url_req,
                    status: None,
                    content_type: None,
                    title: None,
                    body_snippet: String::new(),
                    error: Some(format!("{e}")),
                },
            };
            let _ = tx.send(probe);
        });
        cx.spawn(async move |this, cx| {
            let Ok(probe) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.preview_gen != gen_id {
                    return;
                }
                this.preview_loading = false;
                this.preview_probe = Some(probe);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Renders the header `▶ Run` project & global run commands menu popover.
    pub(super) fn render_scripts_header_popover(
        &self,
        proj: &Project,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let scripts = self.active_project_scripts(proj);
        let global_scripts = self.backend.app.global_scripts();
        let setup_cmd = proj.worktree_setup_command.trim().to_string();
        let ent = cx.entity().downgrade();
        let proj_id = proj.id.clone();

        Popover::new("header-scripts-popover")
            .anchor(Anchor::TopRight)
            .arrow(false)
            .trigger(
                Button::new("header-scripts-trigger")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Play)
                    .label("Run")
                    .tooltip("Run project & global commands in integrated Terminal (⌘J)"),
            )
            .content(move |_, _, cx| {
                let pop_state = cx.entity().downgrade();
                let ent_term = ent.clone();
                let ent_cfg = proj_id.clone();
                let pop_term = pop_state.clone();
                let pop_cfg = pop_state.clone();
                let has_project_scripts = !scripts.is_empty();
                let has_global_scripts = !global_scripts.is_empty();
                let render_script_row = |id_prefix: &'static str,
                                         si: usize,
                                         script: &superviser_core::project::ProjectScript| {
                    let ent_run = ent.clone();
                    let pop_run = pop_state.clone();
                    let s_name = script.name.clone();
                    let s_cmd = script.command.clone();
                    let kind_lbl = script.kind.label();
                    h_flex()
                        .id((id_prefix, si))
                        .w_full()
                        .cursor_pointer()
                        .px_2()
                        .py_1p5()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .rounded(crate::design::radius::SM)
                        .hover(move |d| d.bg(p.hover))
                        .on_click(move |_, window, cx| {
                            if let Some(pop) = pop_run.upgrade() {
                                pop.update(cx, |s, cx| s.dismiss(window, cx));
                            }
                            if let Some(v) = ent_run.upgrade() {
                                v.update(cx, |this, cx| {
                                    this.run_in_terminal_tab(
                                        None,
                                        Some(s_name.clone()),
                                        s_cmd.clone(),
                                        cx,
                                    );
                                });
                            }
                        })
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.text)
                                        .truncate()
                                        .child(script.name.clone()),
                                )
                                .child(
                                    div()
                                        .font_family(crate::design::font::mono())
                                        .text_size(px(10.0))
                                        .text_color(p.muted)
                                        .truncate()
                                        .child(script.command.clone()),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .px_1()
                                .rounded(crate::design::radius::XS)
                                .bg(p.chip)
                                .text_size(px(9.5))
                                .text_color(p.muted)
                                .child(kind_lbl),
                        )
                };

                v_flex()
                    .w(px(280.0))
                    .gap_1()
                    .child(
                        v_flex()
                            .id("hdr-scripts-scroll")
                            .w_full()
                            .max_h(px(340.0))
                            .overflow_y_scroll()
                            .gap_1()
                            .when(has_project_scripts || !has_global_scripts, |col| {
                                col.child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .text_size(px(10.0))
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.muted)
                                        .child("PROJECT RUN COMMANDS"),
                                )
                            })
                            .when(!has_project_scripts && !has_global_scripts, |col| {
                                col.child(
                                    div()
                                        .px_2()
                                        .py_1p5()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child("No commands configured or detected (package.json, Cargo.toml, Makefile)."),
                                )
                            })
                            .children(
                                scripts
                                    .iter()
                                    .enumerate()
                                    .map(|(si, script)| render_script_row("hdr-script-item", si, script)),
                            )
                            .when(has_global_scripts, |col| {
                                col.when(has_project_scripts, |col| {
                                    col.child(
                                        div().w_full().h(px(1.0)).my_0p5().bg(p.line.opacity(0.6)),
                                    )
                                })
                                .child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .text_size(px(10.0))
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.muted)
                                        .child("GLOBAL RUN COMMANDS"),
                                )
                                .children(global_scripts.iter().enumerate().map(|(si, script)| {
                                    render_script_row("hdr-global-script-item", si, script)
                                }))
                            }),
                    )
                    .when(!setup_cmd.is_empty(), |col| {
                        let ent_setup = ent.clone();
                        let pop_setup = pop_state.clone();
                        let cmd_run = setup_cmd.clone();
                        col.child(div().w_full().h(px(1.0)).my_0p5().bg(p.line.opacity(0.6)))
                            .child(
                                h_flex()
                                    .id("hdr-script-worktree-setup")
                                    .w_full()
                                    .cursor_pointer()
                                    .px_2()
                                    .py_1p5()
                                    .gap_2()
                                    .items_center()
                                    .rounded(crate::design::radius::SM)
                                    .hover(move |d| d.bg(p.hover))
                                    .on_click(move |_, window, cx| {
                                        if let Some(pop) = pop_setup.upgrade() {
                                            pop.update(cx, |s, cx| s.dismiss(window, cx));
                                        }
                                        if let Some(v) = ent_setup.upgrade() {
                                            v.update(cx, |this, cx| {
                                                this.run_in_terminal_tab(
                                                    None,
                                                    Some("Setup".into()),
                                                    cmd_run.clone(),
                                                    cx,
                                                );
                                            });
                                        }
                                    })
                                    .child(
                                        Icon::new(IconName::Wrench)
                                            .size(px(12.0))
                                            .text_color(p.accent),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(p.text)
                                            .truncate()
                                            .child("Run worktree setup"),
                                    ),
                            )
                    })
                    .child(div().w_full().h(px(1.0)).my_0p5().bg(p.line.opacity(0.6)))
                    .child(
                        h_flex()
                            .id("hdr-script-open-term")
                            .w_full()
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .rounded(crate::design::radius::SM)
                            .hover(move |d| d.bg(p.hover))
                            .on_click(move |_, window, cx| {
                                if let Some(pop) = pop_term.upgrade() {
                                    pop.update(cx, |s, cx| s.dismiss(window, cx));
                                }
                                if let Some(v) = ent_term.upgrade() {
                                    v.update(cx, |this, cx| {
                                        this.show_terminal_drawer = true;
                                        this.ensure_default_terminal_tab();
                                        this.terminal_cmd_input
                                            .update(cx, |s, cx| s.focus(window, cx));
                                        cx.notify();
                                    });
                                }
                            })
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        Icon::new(IconName::Terminal)
                                            .size(px(12.0))
                                            .text_color(p.muted),
                                    )
                                    .child(div().text_xs().text_color(p.text).child("Open Terminal")),
                            )
                            .child(div().text_size(px(10.0)).text_color(p.muted).child("⌘J")),
                    )
                    .child(
                        h_flex()
                            .id("hdr-script-project-settings")
                            .w_full()
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .gap_1p5()
                            .items_center()
                            .rounded(crate::design::radius::SM)
                            .hover(move |d| d.bg(p.hover))
                            .on_click(move |_, window, cx| {
                                if let Some(pop) = pop_cfg.upgrade() {
                                    pop.update(cx, |s, cx| s.dismiss(window, cx));
                                }
                                open_project_settings(
                                    ent_cfg.clone(),
                                    Some(ProjectEditorTab::Capabilities),
                                    cx,
                                );
                            })
                            .child(
                                Icon::new(IconName::Settings2)
                                    .size(px(12.0))
                                    .text_color(p.muted),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Configure run commands…"),
                            ),
                    )
            })
    }

    /// Renders the integrated resizable bottom Terminal drawer inside the chat column.
    /// Opens (or focuses) the inline terminal search bar (`⌘F` inside the terminal drawer).
    pub(super) fn open_terminal_search(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_terminal_drawer = true;
        self.show_terminal_search = true;
        self.terminal_search_input
            .update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    pub(super) fn close_terminal_search(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_terminal_search = false;
        self.terminal_search_idx = 0;
        self.terminal_search_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.terminal_cmd_input
            .update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    pub(super) fn step_terminal_search(
        &mut self,
        delta: isize,
        cx: &mut Context<Self>,
    ) {
        let query = self.terminal_search_input.read(cx).value().to_string();
        let active_id = self
            .active_terminal_tab
            .or_else(|| self.terminal_tabs.first().map(|t| t.id));
        let Some(tab) = active_id.and_then(|id| self.terminal_tabs.iter().find(|t| t.id == id))
        else {
            return;
        };
        let matches = matching_terminal_line_indices(tab, &query);
        if matches.is_empty() {
            self.terminal_search_idx = 0;
            cx.notify();
            return;
        }
        let len = matches.len() as isize;
        let cur = (self.terminal_search_idx.min(matches.len().saturating_sub(1))) as isize;
        let next = (cur + delta).rem_euclid(len) as usize;
        self.terminal_search_idx = next;
        let line_idx = matches[next];
        self.terminal_output_view.read(cx).scroll_to_line(line_idx);
        cx.notify();
    }

    pub(super) fn render_terminal_drawer(
        &self,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let drawer_h = self.terminal_drawer_height.clamp(140.0, 480.0);
        let active_id = self
            .active_terminal_tab
            .or_else(|| self.terminal_tabs.first().map(|t| t.id));
        let active_tab = active_id.and_then(|id| self.terminal_tabs.iter().find(|t| t.id == id));
        let mono_font = crate::design::font::mono();
        let is_resizing = self.terminal_resizing.is_some();
        let detected_url = self.detected_preview_urls.first().cloned();
        let search_query = if self.show_terminal_search {
            self.terminal_search_input.read(cx).value().to_string()
        } else {
            String::new()
        };
        let search_matches: Vec<usize> = active_tab
            .map(|tab| matching_terminal_line_indices(tab, &search_query))
            .unwrap_or_default();
        let search_match_set: std::collections::HashSet<usize> =
            search_matches.iter().copied().collect();
        let active_search_line: Option<usize> = if search_matches.is_empty() {
            None
        } else {
            let idx = self.terminal_search_idx.min(search_matches.len() - 1);
            Some(search_matches[idx])
        };
        let search_counter = if search_query.trim().is_empty() {
            String::new()
        } else if search_matches.is_empty() {
            "0 matches".to_string()
        } else {
            format!(
                "{}/{}",
                self.terminal_search_idx.min(search_matches.len() - 1) + 1,
                search_matches.len()
            )
        };
        {
            let mut snap = self.terminal_output_snapshot.borrow_mut();
            snap.active_tab_id = active_id;
            snap.line_count = active_tab.map_or(0, |t| t.lines.len());
            snap.search_match_set = search_match_set;
            snap.active_search_line = active_search_line;
            snap.palette = Some(p);
            snap.is_dark = is_dark;
        }

        v_flex()
            .w_full()
            .h(px(drawer_h))
            .flex_shrink_0()
            .bg(if is_dark { p.bg } else { p.surface_subtle })
            // Top horizontal resize handle
            .child(
                div()
                    .id("terminal-resize-handle")
                    .w_full()
                    .h(px(5.0))
                    .flex_shrink_0()
                    .cursor_row_resize()
                    .flex()
                    .items_center()
                    .bg(if is_resizing {
                        p.accent.opacity(0.22)
                    } else {
                        hsla(0.0, 0.0, 0.0, 0.0)
                    })
                    .hover(move |d| d.bg(p.accent.opacity(0.14)))
                    .tooltip(|w, cx| {
                        Tooltip::new("Drag to resize terminal (double-click to reset)")
                            .build(w, cx)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &gpui_kit::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            if ev.click_count >= 2 {
                                this.terminal_drawer_height = 220.0;
                                this.terminal_resizing = None;
                            } else {
                                this.terminal_resizing = Some((ev.position.y.as_f32(), drawer_h));
                            }
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(1.0))
                            .bg(if is_resizing {
                                p.accent
                            } else {
                                p.line.opacity(0.75)
                            }),
                    ),
            )
            // Tab strip & controls
            .child(
                h_flex()
                    .w_full()
                    .h(px(32.0))
                    .flex_shrink_0()
                    .px_2p5()
                    .gap_1p5()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(p.line.opacity(0.6))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .items_center()
                            .overflow_hidden()
                            .children(self.terminal_tabs.iter().map(|tab| {
                                let tid = tab.id;
                                let selected = active_id == Some(tid);
                                let close_tip = if tab.running {
                                    "Close tab and stop its process"
                                } else {
                                    "Close tab"
                                };
                                let status_dot_color = match tab.program_status.as_ref().map(|s| s.state) {
                                    Some(ProgramStatusState::Blocked) => p.warn,
                                    Some(ProgramStatusState::Error) => p.bad,
                                    Some(ProgramStatusState::Done) => p.good,
                                    Some(ProgramStatusState::Working) => p.accent,
                                    Some(ProgramStatusState::Idle) => p.muted.opacity(0.6),
                                    None => {
                                        if tab.running {
                                            p.accent
                                        } else if tab.exit_code.is_some_and(|c| c != 0) {
                                            p.bad
                                        } else {
                                            p.muted.opacity(0.45)
                                        }
                                    }
                                };
                                let status_badge = tab
                                    .program_status
                                    .as_ref()
                                    .and_then(ProgramStatus::badge_label);
                                let status_tooltip = tab
                                    .program_status
                                    .as_ref()
                                    .and_then(ProgramStatus::summary_text);
                                h_flex()
                                    .id(("term-tab", tid))
                                    .cursor_pointer()
                                    .px_2()
                                    .py(px(3.0))
                                    .gap_1()
                                    .items_center()
                                    .rounded(crate::design::radius::SM)
                                    .bg(if selected {
                                        p.selected
                                    } else {
                                        hsla(0.0, 0.0, 0.0, 0.0)
                                    })
                                    .hover(move |d| d.bg(p.hover))
                                    .when_some(status_tooltip, |el, tip| {
                                        el.tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.active_terminal_tab = Some(tid);
                                        cx.notify();
                                    }))
                                    .child(
                                        div()
                                            .size(px(6.0))
                                            .rounded_full()
                                            .bg(status_dot_color),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(if selected {
                                                gpui_kit::FontWeight::SEMIBOLD
                                            } else {
                                                gpui_kit::FontWeight::NORMAL
                                            })
                                            .text_color(if selected { p.text } else { p.muted })
                                            .child(tab.title.clone()),
                                    )
                                    .when_some(status_badge, |row, badge| {
                                        row.child(
                                            div()
                                                .px(px(4.0))
                                                .py(px(1.0))
                                                .rounded(crate::design::radius::SM)
                                                .bg(status_dot_color.opacity(0.16))
                                                .text_color(status_dot_color)
                                                .text_size(px(10.0))
                                                .child(badge),
                                        )
                                    })
                                    .child(
                                        Button::new(("term-tab-close", tid))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Close)
                                            .tooltip(close_tip)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.close_terminal_tab(tid, cx);
                                            })),
                                    )
                            }))
                            .child(
                                Button::new("term-new-tab")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Plus)
                                    .tooltip("New terminal tab")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let n = this.terminal_tabs.len() + 1;
                                        this.create_terminal_tab(format!("Shell {n}"), cx);
                                        this.terminal_cmd_input
                                            .update(cx, |s, cx| s.focus(window, cx));
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_1()
                            .items_center()
                            .when_some(detected_url, |row, url| {
                                let url_open = url.clone();
                                row.child(
                                    Button::new("term-preview-detected-url")
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::Globe)
                                        .label("Preview →")
                                        .tooltip(format!("Inspect {url} in Preview tab"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.select_right_dock_tab(
                                                file_viewer::RightDockTab::Preview,
                                                cx,
                                            );
                                            this.open_preview_url(url_open.clone(), cx);
                                        })),
                                )
                            })
                            .when_some(active_tab.filter(|t| t.running), |row, tab| {
                                let tid = tab.id;
                                row.child(
                                    Button::new("term-stop-running")
                                        .danger()
                                        .xsmall()
                                        .label("Stop")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.stop_terminal_tab(tid, cx);
                                        })),
                                )
                            })
                            .when_some(active_tab, |row, tab| {
                                let tid = tab.id;
                                row.child(
                                    Button::new("term-ask-output")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::MessageSquareDiff)
                                        .label("Ask")
                                        .tooltip("Send recent terminal output to composer")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            let Some(tail) = this
                                                .terminal_tabs
                                                .iter()
                                                .find(|x| x.id == tid)
                                                .map(|t| t.plain_text_tail(40))
                                            else {
                                                return;
                                            };
                                            let prompt = format!(
                                                "Here is the recent terminal output:\n```\n{tail}\n```\n"
                                            );
                                            this.composer.update(cx, |s, cx| {
                                                s.set_value(prompt, window, cx);
                                                s.focus(window, cx);
                                            });
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("term-find-toggle")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Search)
                                        .tooltip("Search terminal output (⌘F)")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            if this.show_terminal_search {
                                                this.close_terminal_search(window, cx);
                                            } else {
                                                this.open_terminal_search(window, cx);
                                            }
                                        })),
                                )
                                .child(
                                    Button::new("term-copy-output")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Copy)
                                        .tooltip("Copy terminal output")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let Some(tail_copy) = this
                                                .terminal_tabs
                                                .iter()
                                                .find(|x| x.id == tid)
                                                .map(|t| t.plain_text_tail(40))
                                            else {
                                                return;
                                            };
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                tail_copy,
                                            ));
                                            this.show_toast(
                                                "Copied terminal output.".into(),
                                                None,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new("term-clear-output")
                                        .ghost()
                                        .xsmall()
                                        .label("Clear")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Some(t) =
                                                this.terminal_tabs.iter_mut().find(|x| x.id == tid)
                                            {
                                                t.lines.clear();
                                            }
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                Button::new("term-close-drawer")
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .tooltip("Hide Terminal (⌘J)")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.show_terminal_drawer = false;
                                        this.focus_composer(window, cx);
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Inline terminal search bar (`⌘F`)
            .when(self.show_terminal_search, |drawer| {
                drawer.child(
                    h_flex()
                        .w_full()
                        .flex_shrink_0()
                        .px_2p5()
                        .py_1()
                        .gap_1p5()
                        .items_center()
                        .bg(p.panel)
                        .border_b_1()
                        .border_color(p.line.opacity(0.6))
                        .child(
                            Icon::new(IconName::Search)
                                .size(px(12.0))
                                .text_color(p.muted),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&self.terminal_search_input).small()),
                        )
                        .when(!search_counter.is_empty(), |bar| {
                            bar.child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(10.5))
                                    .text_color(if search_matches.is_empty() {
                                        p.bad
                                    } else {
                                        p.muted
                                    })
                                    .child(search_counter.clone()),
                            )
                        })
                        .child(
                            Button::new("term-search-prev")
                                .ghost()
                                .xsmall()
                                .disabled(search_matches.is_empty())
                                .label("↑")
                                .tooltip("Previous match (⇧↵)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.step_terminal_search(-1, cx);
                                })),
                        )
                        .child(
                            Button::new("term-search-next")
                                .ghost()
                                .xsmall()
                                .disabled(search_matches.is_empty())
                                .label("↓")
                                .tooltip("Next match (↵)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.step_terminal_search(1, cx);
                                })),
                        )
                        .child(
                            Button::new("term-search-close")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .tooltip("Close search (Esc)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_terminal_search(window, cx);
                                })),
                        ),
                )
            })
            // Virtualized ANSI output area hosted in isolated `TerminalOutputView`
            // (`uniform_list` + `StyledText` runs; streaming output & scrolling never repaint ChatWindow)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .px_3()
                    .py_1p5()
                    .child(self.terminal_output_view.clone())
                    .vertical_scrollbar(self.terminal_output_view.read(cx).scroll_handle()),
            )
            // Bottom interactive command prompt bar
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .px_2p5()
                    .py_1p5()
                    .gap_1p5()
                    .items_center()
                    .border_t_1()
                    .border_color(p.line.opacity(0.55))
                    .child(
                        div()
                            .font_family(mono_font)
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.accent)
                            .child("$"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.terminal_cmd_input).small()),
                    )
                    .child(
                        Button::new("term-run-cmd")
                            .primary()
                            .xsmall()
                            .label("Run")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_terminal_command(window, cx);
                            })),
                    ),
            )
    }

    /// Renders the Live Preview tab body inside the unified right-hand Workspace Dock:
    /// renders HTML/SVG files & localhost servers LIVE (via embedded native WKWebView on macOS),
    /// Markdown files via GPUI TextView, and includes a `Preview | Source` toggle + Reload + Open.
    pub(super) fn render_live_preview_body(
        &self,
        preview_webview_active: bool,
        p: crate::theme::Palette,
        is_dark: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mono_font = crate::design::font::mono();

        if let Some(target) = self.preview_target.clone() {
            let show_source = self.preview_show_source;
            let label = target.label().to_string();
            let is_app = target.is_app();
            let web_source = target.web_source();
            let local_rel_for_files = match &target {
                PreviewTarget::Html { rel_path, .. }
                | PreviewTarget::Markdown { rel_path, .. } => Some(rel_path.clone()),
                PreviewTarget::Url(_) => None,
            };
            let target_for_external = target.clone();
            let probe_status = self
                .preview_probe
                .as_ref()
                .filter(|pr| matches!(&target, PreviewTarget::Url(u) if u == &pr.url))
                .and_then(|pr| pr.status);

            return v_flex()
                .size_full()
                .min_h_0()
                // Compact active-preview toolbar
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .w_full()
                        .px_2()
                        .py_1p5()
                        .gap_1p5()
                        .items_center()
                        .justify_between()
                        .border_b_1()
                        .border_color(p.line.opacity(0.6))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .items_center()
                                .child(
                                    Button::new("preview-back-btn")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::ArrowLeft)
                                        .tooltip("Back to Preview list")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.clear_preview_state(true);
                                            cx.notify();
                                        })),
                                )
                                .when(is_app, |row| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .px_1p5()
                                            .py(px(1.0))
                                            .rounded(crate::design::radius::XS)
                                            .bg(p.accent.opacity(0.16))
                                            .text_size(px(9.5))
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.accent)
                                            .child("App"),
                                    )
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .when(!is_app, |d| d.font_family(mono_font))
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.text)
                                        .truncate()
                                        .child(label),
                                )
                                .when_some(probe_status, |row, code| {
                                    let col = if (200..300).contains(&code) {
                                        p.good
                                    } else if (300..400).contains(&code) {
                                        p.info
                                    } else {
                                        p.bad
                                    };
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .px_1()
                                            .rounded(crate::design::radius::XS)
                                            .bg(col.opacity(0.14))
                                            .font_family(mono_font)
                                            .text_size(px(9.5))
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(col)
                                            .child(format!("{code}")),
                                    )
                                }),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_1()
                                .items_center()
                                // Preview | Source segmented switch
                                .child(
                                    h_flex()
                                        .p(px(1.5))
                                        .gap(px(1.5))
                                        .rounded(crate::design::radius::SM)
                                        .bg(p.chip)
                                        .border_1()
                                        .border_color(p.line.opacity(0.6))
                                        .child(
                                            div()
                                                .id("preview-mode-live")
                                                .cursor_pointer()
                                                .px_1p5()
                                                .py(px(1.5))
                                                .rounded(crate::design::radius::XS)
                                                .bg(if !show_source {
                                                    if is_dark { p.surface_subtle } else { p.panel }
                                                } else {
                                                    hsla(0.0, 0.0, 0.0, 0.0)
                                                })
                                                .text_size(px(10.5))
                                                .font_weight(if !show_source {
                                                    gpui_kit::FontWeight::SEMIBOLD
                                                } else {
                                                    gpui_kit::FontWeight::NORMAL
                                                })
                                                .text_color(if !show_source { p.text } else { p.muted })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.preview_show_source = false;
                                                    cx.notify();
                                                }))
                                                .child("Preview"),
                                        )
                                        .child(
                                            div()
                                                .id("preview-mode-source")
                                                .cursor_pointer()
                                                .px_1p5()
                                                .py(px(1.5))
                                                .rounded(crate::design::radius::XS)
                                                .bg(if show_source {
                                                    if is_dark { p.surface_subtle } else { p.panel }
                                                } else {
                                                    hsla(0.0, 0.0, 0.0, 0.0)
                                                })
                                                .text_size(px(10.5))
                                                .font_weight(if show_source {
                                                    gpui_kit::FontWeight::SEMIBOLD
                                                } else {
                                                    gpui_kit::FontWeight::NORMAL
                                                })
                                                .text_color(if show_source { p.text } else { p.muted })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.preview_show_source = true;
                                                    if let Ok(mut host) =
                                                        this.html_preview_host.try_borrow_mut()
                                                    {
                                                        host.hide();
                                                    }
                                                    cx.notify();
                                                }))
                                                .child("Source"),
                                        ),
                                )
                                .child({
                                    let auto_on = self.preview_auto_refresh;
                                    h_flex()
                                        .id("preview-auto-refresh-btn")
                                        .cursor_pointer()
                                        .px_1p5()
                                        .py(px(2.0))
                                        .gap_1()
                                        .items_center()
                                        .rounded(crate::design::radius::SM)
                                        .border_1()
                                        .border_color(if auto_on {
                                            p.good.opacity(0.55)
                                        } else {
                                            p.line
                                        })
                                        .bg(if auto_on {
                                            p.good.opacity(0.14)
                                        } else {
                                            p.surface_subtle
                                        })
                                        .hover(move |d| {
                                            d.bg(if auto_on {
                                                p.good.opacity(0.22)
                                            } else {
                                                p.hover
                                            })
                                        })
                                        .text_size(px(10.5))
                                        .font_weight(if auto_on {
                                            gpui_kit::FontWeight::SEMIBOLD
                                        } else {
                                            gpui_kit::FontWeight::MEDIUM
                                        })
                                        .text_color(if auto_on { p.good } else { p.muted })
                                        .tooltip(move |w, cx| {
                                            let tip = if auto_on {
                                                "Auto-refresh ON: reloads preview when the agent pauses after changing website files. Click to disable."
                                            } else {
                                                "Enable auto-refresh when the agent pauses after editing website files"
                                            };
                                            Tooltip::new(tip).build(w, cx)
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.preview_auto_refresh = !this.preview_auto_refresh;
                                            if this.preview_auto_refresh {
                                                this.preview_web_change_stamp =
                                                    Some(std::time::SystemTime::now());
                                            }
                                            cx.notify();
                                        }))
                                        .when(auto_on, |d| {
                                            d.child(div().size(px(5.5)).rounded_full().bg(p.good))
                                        })
                                        .child("Auto")
                                })
                                .child(
                                    Button::new("preview-reload-btn")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::RefreshCw)
                                        .tooltip("Reload preview")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.reload_active_preview(cx);
                                        })),
                                )
                                .when_some(local_rel_for_files, |row, rel| {
                                    row.child(
                                        Button::new("preview-jump-files")
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::FileCode)
                                            .tooltip("Open in Files viewer")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Ok(mut host) =
                                                    this.html_preview_host.try_borrow_mut()
                                                {
                                                    host.hide();
                                                }
                                                this.open_file_in_viewer(rel.clone(), None, cx);
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("preview-open-external")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::ExternalLink)
                                        .tooltip("Open in default browser")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            match &target_for_external {
                                                PreviewTarget::Url(u) => {
                                                    if let Err(e) = files::open_local_url(u) {
                                                        this.show_toast(format!("{e}"), None, cx);
                                                    }
                                                }
                                                PreviewTarget::Html { rel_path, .. }
                                                | PreviewTarget::Markdown {
                                                    rel_path, ..
                                                } => {
                                                    if let Some(pid) =
                                                        this.selected_project.as_deref()
                                                    {
                                                        let sid = this.active_session.as_deref();
                                                        let how = if matches!(
                                                            target_for_external,
                                                            PreviewTarget::Html { .. }
                                                        ) {
                                                            "default_force"
                                                        } else {
                                                            "default"
                                                        };
                                                        if let Err(e) = files::open_file_for_chat(
                                                            &this.backend.app,
                                                            pid,
                                                            sid,
                                                            rel_path,
                                                            how,
                                                            None,
                                                        ) {
                                                            this.show_toast(
                                                                format!("{e:#}"),
                                                                None,
                                                                cx,
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                        })),
                                ),
                        ),
                )
                // Main Preview Viewport
                .child(match (&target, show_source) {
                    (PreviewTarget::Markdown { content, .. }, false) => div()
                        .id("preview-markdown-scroll")
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_y_scroll()
                        .p_4()
                        .child(
                            TextView::markdown("preview-markdown-view", content.clone())
                                .selectable(true),
                        )
                        .into_any_element(),
                    (_, false) if web_source.is_some() => {
                        let source = web_source.unwrap();
                        if html_preview::NativeHtmlPreview::is_supported() {
                            if !preview_webview_active {
                                div()
                                    .relative()
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .bg(p.bg)
                                    .into_any_element()
                            } else {
                                let host = self.html_preview_host.clone();
                                let tokio_handle = self.backend.tokio.handle().clone();
                                let bus = self.backend.app.bus.clone();
                                let webview_data_dir =
                                    Some(self.backend.app.paths.data.join("webview"));
                                div()
                                    .relative()
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .bg(p.bg)
                                    .child(
                                        canvas(
                                            move |bounds, _, _| bounds,
                                            move |bounds, _, window, cx| {
                                                html_preview::NativeHtmlPreview::sync_or_defer(
                                                    &host,
                                                    window,
                                                    cx,
                                                    bounds,
                                                    &source,
                                                    tokio_handle.clone(),
                                                    bus.clone(),
                                                    webview_data_dir.clone(),
                                                );
                                            },
                                        )
                                        .size_full(),
                                    )
                                    .into_any_element()
                            }
                        } else {
                            let fallback_text = self
                                .preview_probe
                                .as_ref()
                                .map(|pr| pr.body_snippet.clone())
                                .or_else(|| self.preview_source_text.clone())
                                .unwrap_or_else(|| {
                                    "Embedded live WebView preview is currently available on macOS. Click the external-link button above to open in your browser."
                                        .into()
                                });
                            div()
                                .id("preview-fallback-scroll")
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .overflow_y_scroll()
                                .p_3()
                                .child(
                                    div()
                                        .font_family(mono_font)
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(fallback_text),
                                )
                                .into_any_element()
                        }
                    }
                    (_, true) => {
                        let probe_header = match &target {
                            PreviewTarget::Url(_) => self.preview_probe.as_ref().map(|pr| {
                                let mut meta = Vec::new();
                                if let Some(t) = pr.title.as_deref().filter(|t| !t.is_empty()) {
                                    meta.push(t.to_string());
                                }
                                if let Some(ct) = pr.content_type.as_deref().filter(|c| !c.is_empty()) {
                                    meta.push(ct.to_string());
                                }
                                meta.join(" · ")
                            }),
                            _ => None,
                        };
                        let source_body = match &target {
                            PreviewTarget::Url(_) => self
                                .preview_probe
                                .as_ref()
                                .map(|pr| {
                                    if let Some(err) = &pr.error {
                                        err.clone()
                                    } else {
                                        pr.body_snippet.clone()
                                    }
                                })
                                .unwrap_or_else(|| "Loading HTTP response…".into()),
                            _ => self
                                .preview_source_text
                                .clone()
                                .unwrap_or_else(|| "Loading source…".into()),
                        };
                        div()
                            .id("preview-source-scroll")
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_y_scroll()
                            .p_3()
                            .child(
                                v_flex()
                                    .w_full()
                                    .gap_2()
                                    .when_some(
                                        probe_header.filter(|h| !h.is_empty()),
                                        |col, hdr| {
                                            col.child(
                                                div()
                                                    .font_family(mono_font)
                                                    .text_size(px(10.5))
                                                    .text_color(p.muted)
                                                    .child(hdr),
                                            )
                                        },
                                    )
                                    .child(
                                        div()
                                            .font_family(mono_font)
                                            .text_size(px(11.0))
                                            .line_height(px(17.0))
                                            .text_color(p.text.opacity(0.9))
                                            .child(source_body),
                                    ),
                            )
                            .into_any_element()
                    }
                    _ => div().flex_1().into_any_element(),
                })
                .into_any_element();
        }

        let preview_files: Vec<&String> = self
            .workspace_files
            .iter()
            .filter(|f| {
                if f.starts_with(".superviser/apps/") {
                    return false;
                }
                let low = f.to_ascii_lowercase();
                low.ends_with(".html")
                    || low.ends_with(".htm")
                    || low.ends_with(".svg")
                    || low.ends_with(".md")
            })
            .take(40)
            .collect();
        let project_apps = self.project_apps.clone();

        v_flex()
            .size_full()
            .min_h_0()
            // URL bar for opening any localhost dev server live
            .child(
                h_flex()
                    .flex_shrink_0()
                    .w_full()
                    .px_2p5()
                    .py_2()
                    .gap_1p5()
                    .items_center()
                    .border_b_1()
                    .border_color(p.line.opacity(0.6))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.preview_url_input).small()),
                    )
                    .child(
                        Button::new("preview-probe-go")
                            .primary()
                            .xsmall()
                            .label("Preview")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let url = this.preview_url_input.read(cx).value().trim().to_string();
                                if !url.is_empty() {
                                    this.open_preview_url(url, cx);
                                }
                            })),
                    )
                    .when_some(self.active_preview_url.clone(), |row, url| {
                        let url_open = url.clone();
                        row.child(
                            Button::new("preview-open-browser")
                                .ghost()
                                .xsmall()
                                .icon(IconName::ExternalLink)
                                .tooltip(format!("Open {url} in default browser"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Err(e) = files::open_local_url(&url_open) {
                                        this.show_toast(
                                            format!("Only localhost URLs can open here: {e}"),
                                            None,
                                            cx,
                                        );
                                    }
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .id("preview-panel-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .child(
                        v_flex()
                            .w_full()
                            .p_3()
                            .gap_3()
                            .when_some(self.preview_error.clone(), |col, err| {
                                col.child(
                                    div()
                                        .px_2p5()
                                        .py_1p5()
                                        .rounded(crate::design::radius::SM)
                                        .bg(p.bad.opacity(0.12))
                                        .text_xs()
                                        .text_color(p.bad)
                                        .child(err),
                                )
                            })
                            // Detected localhost servers from terminal output
                            .when(!self.detected_preview_urls.is_empty(), |col| {
                                col.child(
                                    v_flex()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .text_size(px(10.0))
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(p.muted)
                                                .child("DETECTED LOCAL SERVERS"),
                                        )
                                        .children(self.detected_preview_urls.iter().enumerate().map(
                                            |(ui, url)| {
                                                let u_probe = url.clone();
                                                let u_open = url.clone();
                                                let is_active =
                                                    self.active_preview_url.as_deref() == Some(url.as_str());
                                                h_flex()
                                                    .id(("preview-detected", ui))
                                                    .w_full()
                                                    .px_2()
                                                    .py_1()
                                                    .gap_1p5()
                                                    .items_center()
                                                    .justify_between()
                                                    .rounded(crate::design::radius::SM)
                                                    .bg(if is_active {
                                                        p.selected
                                                    } else {
                                                        p.surface_subtle
                                                    })
                                                    .border_1()
                                                    .border_color(if is_active {
                                                        p.accent.opacity(0.5)
                                                    } else {
                                                        p.line.opacity(0.65)
                                                    })
                                                    .child(
                                                        h_flex()
                                                            .id(("preview-det-click", ui))
                                                            .flex_1()
                                                            .min_w_0()
                                                            .gap_1p5()
                                                            .items_center()
                                                            .cursor_pointer()
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.preview_url_input.update(
                                                                        cx,
                                                                        |s, cx| {
                                                                            s.set_value(
                                                                                u_probe.clone(),
                                                                                window,
                                                                                cx,
                                                                            )
                                                                        },
                                                                    );
                                                                    this.open_preview_url(
                                                                        u_probe.clone(),
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child(
                                                                div()
                                                                    .size(px(6.5))
                                                                    .rounded_full()
                                                                    .bg(p.good),
                                                            )
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .font_family(mono_font)
                                                                    .text_xs()
                                                                    .text_color(p.text)
                                                                    .truncate()
                                                                    .child(url.clone()),
                                                            ),
                                                    )
                                                    .child(
                                                        Button::new(("preview-det-open", ui))
                                                            .ghost()
                                                            .xsmall()
                                                            .icon(IconName::ExternalLink)
                                                            .tooltip("Open in browser")
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    if let Err(e) =
                                                                        files::open_local_url(&u_open)
                                                                    {
                                                                        this.show_toast(
                                                                            format!("{e}"),
                                                                            None,
                                                                            cx,
                                                                        );
                                                                    }
                                                                },
                                                            )),
                                                    )
                                            },
                                        )),
                                )
                            })
                            // Sandboxed interactive Workspace Apps (`.superviser/apps/<slug>/`)
                            .child(
                                v_flex()
                                    .gap_1p5()
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(px(10.0))
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.muted)
                                                    .child("WORKSPACE APPS"),
                                            )
                                            .child(
                                                Button::new("preview-new-app-btn")
                                                    .ghost()
                                                    .xsmall()
                                                    .icon(IconName::Plus)
                                                    .label("New app")
                                                    .tooltip("Ask the agent to build a sandboxed interactive tool for this project")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.prompt_create_project_app(window, cx);
                                                    })),
                                            ),
                                    )
                                    .when(project_apps.is_empty(), |col| {
                                        col.child(
                                            div()
                                                .px_2p5()
                                                .py_2()
                                                .rounded(crate::design::radius::SM)
                                                .bg(p.surface_subtle)
                                                .border_1()
                                                .border_color(p.line.opacity(0.55))
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child("Ask the agent to build an interactive checklist, tracker, board, or mini-app. Apps run sandboxed here with shared JSON state."),
                                        )
                                    })
                                    .children(project_apps.into_iter().enumerate().map(
                                        |(ai, app)| {
                                            let open_slug = app.slug.clone();
                                            let del_slug = app.slug.clone();
                                            let arm_slug = app.slug.clone();
                                            let confirming_delete = self
                                                .confirm_delete_project_app
                                                .as_deref()
                                                == Some(app.slug.as_str());
                                            h_flex()
                                                .id(("preview-ws-app", ai))
                                                .w_full()
                                                .px_2()
                                                .py_1p5()
                                                .gap_1p5()
                                                .items_center()
                                                .justify_between()
                                                .rounded(crate::design::radius::SM)
                                                .bg(p.surface_subtle)
                                                .border_1()
                                                .border_color(p.line.opacity(0.65))
                                                .hover(move |d| d.bg(p.hover))
                                                .child(
                                                    h_flex()
                                                        .id(("preview-ws-app-open", ai))
                                                        .flex_1()
                                                        .min_w_0()
                                                        .gap_2()
                                                        .items_center()
                                                        .cursor_pointer()
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.open_project_app(
                                                                    open_slug.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        .child(
                                                            Icon::new(IconName::LayoutDashboard)
                                                                .size(px(13.0))
                                                                .text_color(p.accent),
                                                        )
                                                        .child(
                                                            v_flex()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .gap(px(1.0))
                                                                .child(
                                                                    h_flex()
                                                                        .gap_1p5()
                                                                        .items_center()
                                                                        .child(
                                                                            div()
                                                                                .text_xs()
                                                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                                                .text_color(p.text)
                                                                                .truncate()
                                                                                .child(app.name.clone()),
                                                                        )
                                                                        .when(app.has_state, |row| {
                                                                            row.child(
                                                                                div()
                                                                                    .flex_shrink_0()
                                                                                    .px_1()
                                                                                    .rounded(crate::design::radius::XS)
                                                                                    .bg(p.good.opacity(0.14))
                                                                                    .text_size(px(9.0))
                                                                                    .text_color(p.good)
                                                                                    .child("State"),
                                                                            )
                                                                        }),
                                                                )
                                                                .when(!app.description.is_empty(), |col| {
                                                                    col.child(
                                                                        div()
                                                                            .text_size(px(10.5))
                                                                            .text_color(p.muted)
                                                                            .truncate()
                                                                            .child(app.description.clone()),
                                                                    )
                                                                }),
                                                        ),
                                                )
                                                .when(!confirming_delete, |row| {
                                                    row.child(
                                                        Button::new(("preview-ws-app-del", ai))
                                                            .ghost()
                                                            .xsmall()
                                                            .icon(IconName::Trash)
                                                            .tooltip("Delete workspace app")
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    cx.stop_propagation();
                                                                    this.confirm_delete_project_app =
                                                                        Some(arm_slug.clone());
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                })
                                                .when(confirming_delete, |row| {
                                                    row.child(
                                                        Button::new(("preview-ws-app-del-yes", ai))
                                                            .danger()
                                                            .xsmall()
                                                            .label("Delete")
                                                            .tooltip("Permanently delete this app's folder and saved state")
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    cx.stop_propagation();
                                                                    this.confirm_delete_project_app = None;
                                                                    this.delete_project_app_ui(
                                                                        del_slug.clone(),
                                                                        cx,
                                                                    );
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new(("preview-ws-app-del-no", ai))
                                                            .ghost()
                                                            .xsmall()
                                                            .label("Cancel")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    cx.stop_propagation();
                                                                    this.confirm_delete_project_app = None;
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                })
                                        },
                                    )),
                            )
                            // Workspace HTML / SVG / Markdown files — click to render LIVE in Preview
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.muted)
                                            .child("HTML, SVG & MARKDOWN FILES"),
                                    )
                                    .when(preview_files.is_empty(), |col| {
                                        col.child(
                                            div()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child("Start a dev server in Terminal (⌘J) or add an HTML/Markdown file to preview it here."),
                                        )
                                    })
                                    .children(preview_files.into_iter().enumerate().map(
                                        |(pi, rel)| {
                                            let open_rel = rel.clone();
                                            let low = rel.to_ascii_lowercase();
                                            let kind_badge = if low.ends_with(".md") {
                                                "Markdown"
                                            } else if low.ends_with(".svg") {
                                                "SVG"
                                            } else {
                                                "HTML"
                                            };
                                            h_flex()
                                                .id(("preview-ws-file", pi))
                                                .w_full()
                                                .cursor_pointer()
                                                .px_2()
                                                .py_1p5()
                                                .gap_1p5()
                                                .items_center()
                                                .justify_between()
                                                .rounded(crate::design::radius::SM)
                                                .hover(move |d| d.bg(p.hover))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.open_preview_file(open_rel.clone(), cx);
                                                }))
                                                .child(
                                                    h_flex()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .gap_1p5()
                                                        .items_center()
                                                        .child(
                                                            Icon::new(if low.ends_with(".md") {
                                                                IconName::FileText
                                                            } else {
                                                                IconName::Globe
                                                            })
                                                            .size(px(12.0))
                                                            .text_color(p.accent),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .font_family(mono_font)
                                                                .text_xs()
                                                                .text_color(p.text)
                                                                .truncate()
                                                                .child(rel.clone()),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px_1p5()
                                                        .py(px(1.0))
                                                        .rounded(crate::design::radius::XS)
                                                        .bg(p.chip)
                                                        .text_size(px(9.5))
                                                        .text_color(p.muted)
                                                        .child(kind_badge),
                                                )
                                        },
                                    )),
                            ),
                    ),
            )
            .into_any_element()
    }
}

/// Reads up to `max_bytes` of a line from `reader`, discarding any trailing bytes beyond
/// `max_bytes` until `\n` or EOF so binary/unbroken output can never allocate unbounded RAM.
async fn read_line_bounded<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> bool {
    buf.clear();
    let mut read_any = false;
    loop {
        let available = match reader.fill_buf().await {
            Ok(slice) => slice,
            Err(_) => return false,
        };
        if available.is_empty() {
            break;
        }
        read_any = true;
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take = nl_pos.min(max_bytes.saturating_sub(buf.len()));
            buf.extend_from_slice(&available[..take]);
            reader.consume(nl_pos + 1);
            break;
        }
        let take = available.len().min(max_bytes.saturating_sub(buf.len()));
        buf.extend_from_slice(&available[..take]);
        let consumed = available.len();
        reader.consume(consumed);
    }
    while matches!(buf.last(), Some(b'\n' | b'\r')) {
        buf.pop();
    }
    read_any
}

fn active_terminal_pids() -> &'static std::sync::Mutex<std::collections::HashSet<u32>> {
    static PIDS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u32>>> =
        std::sync::OnceLock::new();
    PIDS.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

struct ActiveTerminalPidGuard(Option<u32>);

impl ActiveTerminalPidGuard {
    fn register(pid: Option<u32>) -> Self {
        if let Some(p) = pid {
            active_terminal_pids()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(p);
        }
        Self(pid)
    }
}

impl Drop for ActiveTerminalPidGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            active_terminal_pids()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&p);
        }
    }
}

/// Synchronously terminates every active terminal drawer process group (called on app quit and
/// window drop so detached dev servers never linger holding ports).
pub fn terminate_all_active_terminal_trees() {
    let pids: Vec<u32> = active_terminal_pids()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain()
        .collect();
    if pids.is_empty() {
        return;
    }
    #[cfg(unix)]
    {
        for pid in &pids {
            let pgid_arg = format!("-{pid}");
            let _ = std::process::Command::new("/bin/kill")
                .args(["-TERM", "--", &pgid_arg])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        std::thread::sleep(Duration::from_millis(60));
        for pid in &pids {
            let pgid_arg = format!("-{pid}");
            let _ = std::process::Command::new("/bin/kill")
                .args(["-KILL", "--", &pgid_arg])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        for pid in &pids {
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

/// Terminates a spawned shell and its entire process tree (e.g. dev-server grandchildren)
/// so Stop / tab close never leaves orphaned servers holding listening ports.
async fn terminate_process_tree(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    #[cfg(unix)]
    {
        let pgid_arg = format!("-{pid}");
        let _ = tokio::process::Command::new("/bin/kill")
            .args(["-TERM", "--", &pgid_arg])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = tokio::process::Command::new("/bin/kill")
            .args(["-KILL", "--", &pgid_arg])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await;
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = tokio::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await;
    }
}

fn is_website_file(path: &std::path::Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "html"
            | "htm"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "js"
            | "mjs"
            | "cjs"
            | "ts"
            | "tsx"
            | "jsx"
            | "svg"
            | "json"
            | "vue"
            | "svelte"
            | "astro"
            | "md"
            | "markdown"
    )
}

/// Scans `root` (a single file or directory, bounded to 1,500 entries and skipping heavy build /
/// VCS caches) and returns the newest modification time among website source files.
fn latest_website_file_mtime(root: &std::path::Path) -> Option<std::time::SystemTime> {
    if root.is_file() {
        return std::fs::metadata(root).ok()?.modified().ok();
    }
    let mut newest: Option<std::time::SystemTime> = None;
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if depth > 4 || visited >= 1_500 {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited >= 1_500 {
                break;
            }
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if matches!(
                    name_str.as_ref(),
                    "node_modules" | ".git" | "target" | ".next" | ".svelte-kit" | ".venv" | "venv"
                ) {
                    continue;
                }
                stack.push((path, depth + 1));
            } else if ft.is_file()
                && is_website_file(&path)
                && let Ok(meta) = entry.metadata()
                && let Ok(mtime) = meta.modified()
            {
                newest = Some(match newest {
                    Some(cur) if cur >= mtime => cur,
                    _ => mtime,
                });
            }
        }
    }
    newest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ansi_sgr_colors_and_strips_control_codes() {
        let spans = parse_ansi_spans("\x1b[1;32mPASS\x1b[0m \x1b[31merr\x1b[0m plain");
        assert_eq!(spans[0].text, "PASS");
        assert_eq!(spans[0].color, AnsiColor::Green);
        assert!(spans[0].bold);
        assert_eq!(spans[2].text, "err");
        assert_eq!(spans[2].color, AnsiColor::Red);
        assert_eq!(spans[3].text, " plain");
        assert_eq!(spans[3].color, AnsiColor::Default);
    }

    #[test]
    fn extracts_localhost_urls_and_html_titles() {
        let log = "  ➜  Local:   http://localhost:5173/app\n  Network: http://127.0.0.1:8080/health,";
        let urls = extract_local_urls(log);
        assert_eq!(
            urls,
            vec!["http://localhost:5173/app", "http://127.0.0.1:8080/health"]
        );
        assert_eq!(
            extract_html_title("<html><head><TITLE> My App </TITLE></head></html>"),
            Some("My App".into())
        );
    }

    #[test]
    fn picks_root_or_shallowest_index_html_for_auto_preview() {
        let files = vec![
            "src/main.rs".into(),
            "docs/nested/index.html".into(),
            "public/index.html".into(),
            "about.html".into(),
        ];
        assert_eq!(
            find_default_preview_index(&files, &[]),
            Some("public/index.html".into())
        );

        let with_root = vec![
            "public/index.html".into(),
            "index.htm".into(),
            "index.html".into(),
        ];
        assert_eq!(
            find_default_preview_index(&with_root, &[]),
            Some("index.html".into())
        );

        // Respects hidden_paths when selecting an automatic preview target.
        assert_eq!(
            find_default_preview_index(&files, &["public/".into()]),
            Some("docs/nested/index.html".into())
        );
    }

    #[test]
    fn extracts_terminal_links_with_localhost_urls_and_escaped_spaces() {
        let links = extract_terminal_links(
            "  --> my\\ folder/app.rs:42:9 and server at http://localhost:5173/demo",
        );
        assert!(links.contains(&TerminalLink::LocalUrl {
            url: "http://localhost:5173/demo".into(),
        }));
        assert!(links.contains(&TerminalLink::FileRef {
            path: "my folder/app.rs".into(),
            line: 42,
            label: "my folder/app.rs:42".into(),
        }));

        // Timestamps should never be misdetected as file:line links.
        let ts = extract_terminal_links("12:34:56 INFO server ready");
        assert!(ts.is_empty());
    }

    #[test]
    fn matching_terminal_lines_finds_case_insensitive_hits() {
        let mut tab = TerminalTab::new(1, "Shell 1".into(), PathBuf::from("/tmp"));
        tab.push_line("Compiling superviser v1.0.3", false, false);
        tab.push_line("error[E0308]: mismatched types", true, false);
        tab.push_line("All ERROR checks complete", false, false);

        assert_eq!(matching_terminal_line_indices(&tab, "error"), vec![1, 2]);
        assert!(matching_terminal_line_indices(&tab, "   ").is_empty());
    }

    #[test]
    fn parses_osc_7501_program_status_and_handles_lifecycle() {
        let seq = "\x1b]7501;state=blocked:kind=permission:app=terraform:msg=QXBwbHkgMyB0byBhZGQsIDEgdG8gY2hhbmdlLCAwIHRvIGRlc3Ryb3k/\x1b\\";
        let updates = extract_osc_7501_updates(seq);
        assert_eq!(updates.len(), 1);
        let Osc7501Update::Set(status) = &updates[0] else {
            panic!("expected Set update");
        };
        assert_eq!(status.state, ProgramStatusState::Blocked);
        assert_eq!(status.kind, Some(ProgramBlockedKind::Permission));
        assert_eq!(status.app.as_deref(), Some("terraform"));
        assert_eq!(
            status.message.as_deref(),
            Some("Apply 3 to add, 1 to change, 0 to destroy?")
        );
        assert_eq!(status.badge_label().as_deref(), Some("permission"));
        assert_eq!(
            status.summary_text().as_deref(),
            Some("terraform · Apply 3 to add, 1 to change, 0 to destroy?")
        );

        // Pure OSC 7501 lines update tab status without polluting scrollback with empty lines.
        let mut tab = TerminalTab::new(1, "Deploy".into(), PathBuf::from("/tmp"));
        let plain = tab.push_line(seq, false, false);
        assert!(plain.is_empty());
        assert!(tab.lines.is_empty());
        assert_eq!(
            tab.program_status.as_ref().map(|s| s.state),
            Some(ProgramStatusState::Blocked)
        );

        // BEL terminator + progress + inline visible text keeps visible text and updates status.
        let mixed = "\x1b]7501;state=working:progress=65:app=cargo\x07Compiling crate...";
        let visible = tab.push_line(mixed, false, false);
        assert_eq!(visible, "Compiling crate...");
        assert_eq!(tab.lines.len(), 1);
        assert_eq!(
            tab.program_status.as_ref().and_then(ProgramStatus::badge_label).as_deref(),
            Some("65%")
        );

        // Transient states clear on process exit; terminal states (`done`/`error`) survive.
        tab.clear_transient_program_status();
        assert!(tab.program_status.is_none());

        tab.push_line("\x1b]7501;state=done:app=cargo\x07", false, false);
        tab.clear_transient_program_status();
        assert_eq!(
            tab.program_status.as_ref().map(|s| s.state),
            Some(ProgramStatusState::Done)
        );

        // `state=clear` resets status; probe `?`, unknown states, and oversized payloads are ignored.
        tab.push_line("\x1b]7501;state=clear\x1b\\", false, false);
        assert!(tab.program_status.is_none());
        assert!(extract_osc_7501_updates("\x1b]7501;?\x1b\\").is_empty());
        assert!(extract_osc_7501_updates("\x1b]7501;state=bogus\x07").is_empty());
        let huge = format!("\x1b]7501;state=working:app={}\x07", "a".repeat(5000));
        assert!(extract_osc_7501_updates(&huge).is_empty());
    }

    #[test]
    fn latest_website_file_mtime_tracks_web_assets_and_skips_non_web_files() {
        let dir = std::env::temp_dir().join(format!(
            "superviser-web-mtime-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
        std::fs::write(dir.join("notes.txt"), "non-web").unwrap();
        std::fs::write(dir.join("node_modules/pkg/index.js"), "ignored").unwrap();
        assert!(latest_website_file_mtime(&dir).is_none());

        std::fs::write(dir.join("index.html"), "<h1>hi</h1>").unwrap();
        assert!(latest_website_file_mtime(&dir).is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
