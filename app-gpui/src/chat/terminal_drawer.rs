//! Integrated per-thread bottom Terminal drawer (`⌘J`), 1-click Project Scripts runner,
//! and Live Preview panel (`Preview` tab in the unified right dock).

use std::collections::VecDeque;
use std::path::PathBuf;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::oneshot;

use super::*;

const MAX_TERMINAL_LINES: usize = 1200;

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
    pub(super) spans: Vec<AnsiSpan>,
    pub(super) raw: String,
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
    pub(super) lines: VecDeque<TerminalLine>,
    pub(super) history: Vec<String>,
    pub(super) history_cursor: Option<usize>,
    pub(super) kill_tx: Option<oneshot::Sender<()>>,
}

impl TerminalTab {
    pub(super) fn new(id: usize, title: String, cwd: PathBuf) -> Self {
        Self {
            id,
            title,
            cwd,
            running: false,
            exit_code: None,
            lines: VecDeque::new(),
            history: Vec::new(),
            history_cursor: None,
            kill_tx: None,
        }
    }

    pub(super) fn push_line(&mut self, text: &str, is_stderr: bool, is_cmd: bool) {
        let spans = parse_ansi_spans(text);
        let raw = spans.iter().map(|s| s.text.as_str()).collect::<String>();
        self.lines.push_back(TerminalLine {
            spans,
            raw,
            is_stderr,
            is_cmd,
        });
        while self.lines.len() > MAX_TERMINAL_LINES {
            self.lines.pop_front();
        }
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

/// Extracts unique `http://localhost:<port>...` or `http://127.0.0.1:<port>...` URLs from text.
pub(super) fn extract_local_urls(text: &str) -> Vec<String> {
    let mut urls = Vec::new();
    for prefix in ["http://localhost:", "http://127.0.0.1:", "http://[::1]:"] {
        let mut rest = text;
        while let Some(pos) = rest.find(prefix) {
            let slice = &rest[pos..];
            let end = slice
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(c, '"' | '\'' | '`' | ')' | ']' | '>' | ',' | ';')
                })
                .unwrap_or(slice.len());
            let candidate = slice[..end].trim_end_matches('.');
            if candidate.len() > prefix.len() && !urls.iter().any(|u| u == candidate) {
                urls.push(candidate.to_string());
            }
            rest = &slice[end..];
        }
    }
    urls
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
            if let Some(kill) = tab.kill_tx.take() {
                let _ = kill.send(());
            }
            tab.running = false;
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
        if let Some(tab) = self.terminal_tabs.iter_mut().find(|t| t.id == target_id) {
            if let Some(prev_kill) = tab.kill_tx.take() {
                let _ = prev_kill.send(());
            }
            tab.cwd = cwd.clone();
            tab.running = true;
            tab.exit_code = None;
            tab.kill_tx = Some(kill_tx);
            if tab.history.last().map(String::as_str) != Some(cmd_trimmed.as_str()) {
                tab.history.push(cmd_trimmed.clone());
            }
            tab.history_cursor = None;
            tab.push_line(&format!("$ {cmd_trimmed}"), false, true);
        }
        cx.notify();

        let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<(String, bool, Option<Option<i32>>)>();
        let cmd_run = cmd_trimmed.clone();
        let cwd_run = cwd.clone();
        self.backend.tokio.spawn(async move {
            let mut proc_cmd = if cfg!(windows) {
                let mut c = tokio::process::Command::new("cmd");
                c.args(["/C", &cmd_run]);
                c
            } else {
                let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
                let mut c = tokio::process::Command::new(shell);
                c.args(["-lc", &cmd_run]);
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
                    let _ = line_tx.send((format!("Failed to launch shell: {e}"), true, Some(Some(127))));
                    return;
                }
            };

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let tx_out = line_tx.clone();
            let out_task = tokio::spawn(async move {
                if let Some(out) = stdout {
                    let mut lines = BufReader::new(out).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if tx_out.send((line, false, None)).is_err() {
                            break;
                        }
                    }
                }
            });
            let tx_err = line_tx.clone();
            let err_task = tokio::spawn(async move {
                if let Some(err) = stderr {
                    let mut lines = BufReader::new(err).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if tx_err.send((line, true, None)).is_err() {
                            break;
                        }
                    }
                }
            });

            let exit_code = tokio::select! {
                status = child.wait() => status.ok().and_then(|s| s.code()),
                _ = &mut kill_rx => {
                    let _ = child.kill().await;
                    None
                }
            };
            let _ = tokio::time::timeout(Duration::from_millis(300), out_task).await;
            let _ = tokio::time::timeout(Duration::from_millis(300), err_task).await;
            let _ = line_tx.send((String::new(), false, Some(exit_code)));
        });

        cx.spawn(async move |this, cx| {
            while let Some((line, is_stderr, finished)) = line_rx.recv().await {
                let updated = this.update(cx, |this, cx| {
                    if let Some(tab) = this.terminal_tabs.iter_mut().find(|t| t.id == target_id) {
                        if !line.is_empty() {
                            tab.push_line(&line, is_stderr, false);
                            for url in extract_local_urls(&line) {
                                if !this.detected_preview_urls.contains(&url) {
                                    this.detected_preview_urls.insert(0, url.clone());
                                    if this.detected_preview_urls.len() > 8 {
                                        this.detected_preview_urls.truncate(8);
                                    }
                                    if this.active_preview_url.is_none() {
                                        this.active_preview_url = Some(url);
                                    }
                                }
                            }
                        }
                        if let Some(code) = finished {
                            tab.running = false;
                            tab.exit_code = code;
                            tab.kill_tx = None;
                        }
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
        .detach();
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
                .build();
            let probe = match client {
                Ok(c) => match c.get(&url_req).send().await {
                    Ok(resp) => {
                        let status = Some(resp.status().as_u16());
                        let content_type = resp
                            .headers()
                            .get(reqwest::header::CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let body = resp.text().await.unwrap_or_default();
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

    /// Renders the header `▶ Run` project scripts menu popover.
    pub(super) fn render_scripts_header_popover(
        &self,
        proj: &Project,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let scripts = self.active_project_scripts(proj);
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
                    .tooltip("Run project scripts in integrated Terminal (⌘J)"),
            )
            .content(move |_, _, cx| {
                let pop_state = cx.entity().downgrade();
                let ent_term = ent.clone();
                let ent_cfg = proj_id.clone();
                let pop_term = pop_state.clone();
                let pop_cfg = pop_state.clone();
                v_flex()
                    .w(px(260.0))
                    .gap_1()
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .text_size(px(10.0))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.muted)
                            .child("PROJECT SCRIPTS"),
                    )
                    .when(scripts.is_empty(), |col| {
                        col.child(
                            div()
                                .px_2()
                                .py_1p5()
                                .text_xs()
                                .text_color(p.muted)
                                .child("No scripts detected (package.json, Cargo.toml, Makefile)."),
                        )
                    })
                    .children(scripts.iter().enumerate().map(|(si, script)| {
                        let ent_run = ent.clone();
                        let pop_run = pop_state.clone();
                        let s_name = script.name.clone();
                        let s_cmd = script.command.clone();
                        let kind_lbl = script.kind.label();
                        h_flex()
                            .id(("hdr-script-item", si))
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
                    }))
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
                                open_project_settings(ent_cfg.clone(), None, cx);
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
                                    .child("Configure worktree setup…"),
                            ),
                    )
            })
    }

    /// Renders the integrated resizable bottom Terminal drawer inside the chat column.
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
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.active_terminal_tab = Some(tid);
                                        cx.notify();
                                    }))
                                    .child(
                                        div()
                                            .size(px(6.0))
                                            .rounded_full()
                                            .bg(if tab.running {
                                                p.accent
                                            } else if tab.exit_code.is_some_and(|c| c != 0) {
                                                p.bad
                                            } else {
                                                p.muted.opacity(0.45)
                                            }),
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
                                    .child(
                                        Button::new(("term-tab-close", tid))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Close)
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
                                            this.probe_preview_url(url_open.clone(), cx);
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
                                let tail = tab.plain_text_tail(40);
                                let tail_copy = tail.clone();
                                row.child(
                                    Button::new("term-ask-output")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::MessageSquareDiff)
                                        .label("Ask")
                                        .tooltip("Send recent terminal output to composer")
                                        .on_click(cx.listener(move |this, _, window, cx| {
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
                                    Button::new("term-copy-output")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Copy)
                                        .tooltip("Copy terminal output")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                tail_copy.clone(),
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
            // Scrollable ANSI output area
            .child(
                div()
                    .id("terminal-output-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .px_3()
                    .py_1p5()
                    .child(v_flex().w_full().gap(px(1.0)).when_some(active_tab, |col, tab| {
                        col.children(tab.lines.iter().enumerate().map(|(li, line)| {
                            let mut row = h_flex()
                                .id(("term-line", li))
                                .w_full()
                                .min_w_0()
                                .flex_wrap()
                                .font_family(mono_font)
                                .text_size(px(11.0))
                                .line_height(px(16.0));
                            if line.is_cmd {
                                row = row
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.accent)
                                    .child(line.raw.clone());
                            } else {
                                for span in &line.spans {
                                    let col_hsla = if line.is_stderr
                                        && span.color == AnsiColor::Default
                                    {
                                        p.bad.opacity(0.9)
                                    } else {
                                        ansi_color_hsla(span.color, p, is_dark)
                                    };
                                    row = row.child(
                                        div()
                                            .text_color(col_hsla)
                                            .when(span.bold, |d| {
                                                d.font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            })
                                            .child(if span.text.is_empty() {
                                                " ".to_string()
                                            } else {
                                                span.text.clone()
                                            }),
                                    );
                                }
                            }
                            row
                        }))
                    })),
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
    /// auto-detected localhost dev servers (with live HTTP probe + open in browser) and
    /// workspace HTML/SVG/Markdown files.
    pub(super) fn render_live_preview_body(
        &self,
        p: crate::theme::Palette,
        _is_dark: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mono_font = crate::design::font::mono();
        let preview_files: Vec<&String> = self
            .workspace_files
            .iter()
            .filter(|f| {
                let low = f.to_ascii_lowercase();
                low.ends_with(".html")
                    || low.ends_with(".htm")
                    || low.ends_with(".svg")
                    || low.ends_with(".md")
            })
            .take(40)
            .collect();

        v_flex()
            .size_full()
            .min_h_0()
            // URL bar for probing any localhost dev server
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
                            .label("Inspect")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let url = this.preview_url_input.read(cx).value().trim().to_string();
                                if !url.is_empty() {
                                    this.probe_preview_url(url, cx);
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
                                                                    this.probe_preview_url(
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
                            // Live HTTP probe card
                            .when(self.preview_loading, |col| {
                                col.child(
                                    div()
                                        .text_xs()
                                        .text_color(p.accent)
                                        .child("Probing local server…"),
                                )
                            })
                            .when_some(self.preview_probe.as_ref(), |col, probe| {
                                let status_color = match probe.status {
                                    Some(s) if (200..300).contains(&s) => p.good,
                                    Some(s) if (300..400).contains(&s) => p.info,
                                    Some(_) => p.bad,
                                    None => p.bad,
                                };
                                col.child(
                                    v_flex()
                                        .w_full()
                                        .p_2p5()
                                        .gap_1p5()
                                        .rounded(crate::design::radius::MD)
                                        .bg(p.surface_subtle)
                                        .border_1()
                                        .border_color(p.line.opacity(0.75))
                                        .child(
                                            h_flex()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .text_color(p.text)
                                                        .truncate()
                                                        .child(
                                                            probe
                                                                .title
                                                                .clone()
                                                                .unwrap_or_else(|| probe.url.clone()),
                                                        ),
                                                )
                                                .when_some(probe.status, |row, code| {
                                                    row.child(
                                                        div()
                                                            .px_1p5()
                                                            .py(px(1.0))
                                                            .rounded(crate::design::radius::XS)
                                                            .bg(status_color.opacity(0.14))
                                                            .font_family(mono_font)
                                                            .text_size(px(10.5))
                                                            .font_weight(
                                                                gpui_kit::FontWeight::SEMIBOLD,
                                                            )
                                                            .text_color(status_color)
                                                            .child(format!("HTTP {code}")),
                                                    )
                                                }),
                                        )
                                        .when_some(probe.content_type.clone(), |box_, ct| {
                                            box_.child(
                                                div()
                                                    .font_family(mono_font)
                                                    .text_size(px(10.5))
                                                    .text_color(p.muted)
                                                    .child(ct),
                                            )
                                        })
                                        .when_some(probe.error.clone(), |box_, err| {
                                            box_.child(
                                                div().text_xs().text_color(p.bad).child(err),
                                            )
                                        })
                                        .when(!probe.body_snippet.is_empty(), |box_| {
                                            box_.child(
                                                div()
                                                    .w_full()
                                                    .max_h(px(220.0))
                                                    .overflow_hidden()
                                                    .p_2()
                                                    .rounded(crate::design::radius::SM)
                                                    .bg(p.bg)
                                                    .font_family(mono_font)
                                                    .text_size(px(10.5))
                                                    .text_color(p.muted)
                                                    .child(probe.body_snippet.clone()),
                                            )
                                        }),
                                )
                            })
                            // Workspace HTML / SVG / Markdown files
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
                                            h_flex()
                                                .id(("preview-ws-file", pi))
                                                .w_full()
                                                .cursor_pointer()
                                                .px_2()
                                                .py_1()
                                                .gap_1p5()
                                                .items_center()
                                                .rounded(crate::design::radius::SM)
                                                .hover(move |d| d.bg(p.hover))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.open_file_in_viewer(
                                                        open_rel.clone(),
                                                        None,
                                                        cx,
                                                    );
                                                }))
                                                .child(
                                                    Icon::new(IconName::FileText)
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
                                                )
                                        },
                                    )),
                            ),
                    ),
            )
    }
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
}
