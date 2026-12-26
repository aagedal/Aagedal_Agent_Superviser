//! Unified right-hand Workspace Dock (`Workspace` | `Diff` | `Files` | `Preview` + contextual
//! `Side Chat` / `Subagent` tabs) and built-in syntax-highlighted Files & Code Viewer.
//!
//! Also provides a lightweight, zero-latency line syntax tokenizer shared between the in-app
//! Files Viewer and the Diff Review Drawer.

use std::collections::HashSet;

use super::*;

/// Active tab inside the unified right-hand Workspace Dock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RightDockTab {
    #[default]
    Workspace,
    Diff,
    Files,
    Preview,
    SideChat,
    Subagent,
}

impl RightDockTab {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Workspace => "Workspace",
            Self::Diff => "Diff",
            Self::Files => "Files",
            Self::Preview => "Preview",
            Self::SideChat => "Side",
            Self::Subagent => "Agent",
        }
    }
}

/// Loaded file state for the in-app Files & Code Viewer.
#[derive(Clone, Debug)]
pub(super) struct ViewedFile {
    pub(super) path: String,
    pub(super) lines: Vec<String>,
    pub(super) truncated: bool,
    pub(super) is_binary: bool,
    pub(super) byte_len: u64,
    pub(super) highlight_line: Option<usize>,
}

/// Token classification for lightweight per-line syntax highlighting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SyntaxKind {
    Plain,
    Keyword,
    TypeName,
    StringLit,
    Comment,
    Number,
    Attribute,
    Key,
}

/// Language group inferred from a file path's extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SyntaxLang {
    Rust,
    JsTs,
    Python,
    Go,
    Swift,
    CStyle,
    Shell,
    Markup,
    Data,
    Sql,
    Plain,
}

pub(super) fn detect_syntax_lang(path: &str) -> SyntaxLang {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "rs" => SyntaxLang::Rust,
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => SyntaxLang::JsTs,
        "py" | "pyi" => SyntaxLang::Python,
        "go" => SyntaxLang::Go,
        "swift" => SyntaxLang::Swift,
        "c" | "h" | "cc" | "cpp" | "hpp" | "java" | "kt" | "cs" | "zig" => SyntaxLang::CStyle,
        "sh" | "bash" | "zsh" | "fish" | "mk" | "makefile" => SyntaxLang::Shell,
        "html" | "htm" | "xml" | "svg" | "css" | "scss" => SyntaxLang::Markup,
        "json" | "toml" | "yaml" | "yml" | "ini" | "env" => SyntaxLang::Data,
        "sql" => SyntaxLang::Sql,
        _ => {
            let name = std::path::Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if name.eq_ignore_ascii_case("makefile") || name.eq_ignore_ascii_case("dockerfile") {
                SyntaxLang::Shell
            } else {
                SyntaxLang::Plain
            }
        }
    }
}

fn is_keyword(lang: SyntaxLang, word: &str) -> bool {
    match lang {
        SyntaxLang::Rust => matches!(
            word,
            "fn" | "let" | "mut" | "pub" | "struct" | "enum" | "impl" | "trait" | "for" | "in"
                | "while" | "loop" | "if" | "else" | "match" | "return" | "use" | "mod" | "crate"
                | "super" | "self" | "Self" | "async" | "await" | "move" | "where" | "type"
                | "const" | "static" | "ref" | "break" | "continue" | "as" | "unsafe" | "extern"
                | "true" | "false"
        ),
        SyntaxLang::JsTs => matches!(
            word,
            "function" | "const" | "let" | "var" | "return" | "if" | "else" | "for" | "while"
                | "switch" | "case" | "break" | "continue" | "import" | "export" | "from"
                | "default" | "class" | "extends" | "implements" | "interface" | "type" | "enum"
                | "async" | "await" | "try" | "catch" | "finally" | "throw" | "new" | "typeof"
                | "keyof" | "as" | "in" | "of" | "true" | "false" | "null" | "undefined" | "this"
        ),
        SyntaxLang::Python => matches!(
            word,
            "def" | "class" | "return" | "if" | "elif" | "else" | "for" | "while" | "in" | "not"
                | "and" | "or" | "import" | "from" | "as" | "with" | "try" | "except" | "finally"
                | "raise" | "yield" | "async" | "await" | "lambda" | "pass" | "break" | "continue"
                | "True" | "False" | "None" | "self"
        ),
        SyntaxLang::Go => matches!(
            word,
            "func" | "package" | "import" | "var" | "const" | "type" | "struct" | "interface"
                | "if" | "else" | "for" | "range" | "switch" | "case" | "default" | "return"
                | "go" | "defer" | "select" | "chan" | "map" | "break" | "continue" | "true"
                | "false" | "nil"
        ),
        SyntaxLang::Swift => matches!(
            word,
            "func" | "let" | "var" | "struct" | "class" | "enum" | "protocol" | "extension"
                | "if" | "else" | "guard" | "switch" | "case" | "for" | "in" | "while" | "return"
                | "import" | "public" | "private" | "internal" | "fileprivate" | "async" | "await"
                | "throws" | "try" | "catch" | "self" | "Self" | "true" | "false" | "nil"
        ),
        SyntaxLang::CStyle => matches!(
            word,
            "void" | "int" | "char" | "bool" | "float" | "double" | "long" | "short" | "unsigned"
                | "signed" | "const" | "static" | "struct" | "enum" | "union" | "typedef"
                | "return" | "if" | "else" | "for" | "while" | "switch" | "case" | "break"
                | "continue" | "class" | "public" | "private" | "protected" | "namespace"
                | "template" | "auto" | "fn" | "pub" | "var" | "true" | "false" | "nullptr"
                | "NULL"
        ),
        SyntaxLang::Shell => matches!(
            word,
            "if" | "then" | "else" | "elif" | "fi" | "for" | "do" | "done" | "while" | "case"
                | "esac" | "in" | "function" | "local" | "export" | "return" | "exit" | "set"
                | "true" | "false"
        ),
        SyntaxLang::Sql => {
            let up = word.to_ascii_uppercase();
            matches!(
                up.as_str(),
                "SELECT" | "FROM" | "WHERE" | "INSERT" | "INTO" | "UPDATE" | "DELETE" | "CREATE"
                    | "TABLE" | "INDEX" | "JOIN" | "LEFT" | "RIGHT" | "INNER" | "ON" | "AND"
                    | "OR" | "NOT" | "NULL" | "ORDER" | "BY" | "GROUP" | "LIMIT" | "AS" | "VALUES"
            )
        }
        SyntaxLang::Data => matches!(word, "true" | "false" | "null"),
        SyntaxLang::Markup | SyntaxLang::Plain => false,
    }
}

/// Tokenizes a single line of code into `(text, SyntaxKind)` spans for fast GPUI rendering.
pub(super) fn highlight_code_line(line: &str, lang: SyntaxLang) -> Vec<(String, SyntaxKind)> {
    const MAX_HIGHLIGHT_LINE_BYTES: usize = 2_000;
    if line.is_empty() || lang == SyntaxLang::Plain || line.len() > MAX_HIGHLIGHT_LINE_BYTES {
        return vec![(line.to_string(), SyntaxKind::Plain)];
    }
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out: Vec<(String, SyntaxKind)> = Vec::new();
    let mut i = 0usize;

    let push_span = |out: &mut Vec<(String, SyntaxKind)>, slice: &str, kind: SyntaxKind| {
        if slice.is_empty() {
            return;
        }
        if let Some((last_text, last_kind)) = out.last_mut()
            && *last_kind == kind
        {
            last_text.push_str(slice);
            return;
        }
        out.push((slice.to_string(), kind));
    };

    let hash_comment = matches!(
        lang,
        SyntaxLang::Python | SyntaxLang::Shell | SyntaxLang::Data
    );
    let slash_comment = matches!(
        lang,
        SyntaxLang::Rust
            | SyntaxLang::JsTs
            | SyntaxLang::Go
            | SyntaxLang::Swift
            | SyntaxLang::CStyle
    );
    let dash_comment = lang == SyntaxLang::Sql;

    while i < len {
        // Line comments
        if (slash_comment && i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/')
            || (hash_comment && bytes[i] == b'#')
            || (dash_comment && i + 1 < len && bytes[i] == b'-' && bytes[i + 1] == b'-')
        {
            push_span(&mut out, &line[i..], SyntaxKind::Comment);
            break;
        }
        // Rust attributes `#[...]` or `#![...]`
        if lang == SyntaxLang::Rust && bytes[i] == b'#' && i + 1 < len && (bytes[i + 1] == b'[' || bytes[i + 1] == b'!') {
            push_span(&mut out, &line[i..], SyntaxKind::Attribute);
            break;
        }
        // Decorators `@foo`
        if matches!(lang, SyntaxLang::Python | SyntaxLang::JsTs | SyntaxLang::Swift)
            && bytes[i] == b'@'
        {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            push_span(&mut out, &line[start..i], SyntaxKind::Attribute);
            continue;
        }
        // Quoted strings
        if bytes[i] == b'"' || bytes[i] == b'`' || (bytes[i] == b'\'' && lang != SyntaxLang::Rust) {
            let quote = bytes[i];
            let start = i;
            i += 1;
            let mut escaped = false;
            while i < len {
                let b = bytes[i];
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            // In JSON/YAML/TOML, quoted string followed by `:` is a key.
            let rest_trim = line[i..].trim_start();
            let kind = if lang == SyntaxLang::Data && rest_trim.starts_with(':') {
                SyntaxKind::Key
            } else {
                SyntaxKind::StringLit
            };
            push_span(&mut out, &line[start..i], kind);
            continue;
        }
        // Numbers
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < len
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_')
            {
                i += 1;
            }
            push_span(&mut out, &line[start..i], SyntaxKind::Number);
            continue;
        }
        // Identifiers / keywords / types
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            let kind = if is_keyword(lang, word) {
                SyntaxKind::Keyword
            } else if lang == SyntaxLang::Rust && i < len && bytes[i] == b'!' {
                i += 1;
                SyntaxKind::Attribute
            } else if lang == SyntaxLang::Data && line[i..].trim_start().starts_with(['=', ':']) {
                SyntaxKind::Key
            } else if word.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                && word.chars().any(|c| c.is_ascii_lowercase())
            {
                SyntaxKind::TypeName
            } else {
                SyntaxKind::Plain
            };
            push_span(&mut out, &line[start..i], kind);
            continue;
        }
        // Advance cleanly by one UTF-8 char
        let ch_len = line[i..].chars().next().map_or(1, char::len_utf8);
        push_span(&mut out, &line[i..i + ch_len], SyntaxKind::Plain);
        i += ch_len;
    }
    out
}

/// Maps a [`SyntaxKind`] to a calm, high-contrast color tuned for both light and dark modes.
pub(super) fn syntax_color(kind: SyntaxKind, p: crate::theme::Palette, is_dark: bool) -> Hsla {
    match kind {
        SyntaxKind::Plain => p.text,
        SyntaxKind::Keyword => {
            if is_dark {
                rgb(0xc695f2).into()
            } else {
                rgb(0x7c3aed).into()
            }
        }
        SyntaxKind::TypeName => {
            if is_dark {
                rgb(0x6ec3f5).into()
            } else {
                rgb(0x0369a1).into()
            }
        }
        SyntaxKind::StringLit => {
            if is_dark {
                rgb(0x8fd39e).into()
            } else {
                rgb(0x15803d).into()
            }
        }
        SyntaxKind::Comment => p.muted.opacity(0.82),
        SyntaxKind::Number => {
            if is_dark {
                rgb(0xe8a866).into()
            } else {
                rgb(0xb45309).into()
            }
        }
        SyntaxKind::Attribute => {
            if is_dark {
                rgb(0xe6c873).into()
            } else {
                rgb(0x9a6400).into()
            }
        }
        SyntaxKind::Key => {
            if is_dark {
                rgb(0x7cc4fa).into()
            } else {
                rgb(0x1d4ed8).into()
            }
        }
    }
}

/// Renders a single syntax-highlighted code line as an inline flex row of spans.
pub(super) fn render_syntax_line(
    line: &str,
    lang: SyntaxLang,
    p: crate::theme::Palette,
    is_dark: bool,
) -> Div {
    let tokens = highlight_code_line(line, lang);
    let mut row = h_flex().min_w_0().items_baseline().flex_wrap();
    for (text, kind) in tokens {
        let color = syntax_color(kind, p, is_dark);
        row = row.child(div().text_color(color).child(text));
    }
    row
}

impl ChatWindow {
    /// Whether the unified right-hand Workspace Dock is currently visible (outside Desk mode and
    /// full-screen Sub-Agent view).
    pub(super) fn is_right_dock_visible(&self) -> bool {
        if self.chat_mode.is_desk() {
            return false;
        }
        self.show_info_panel
            || self.show_diff_drawer
            || self.show_files_viewer
            || self.show_preview_panel
            || self.show_side_chat
            || self.inspected_subagent.is_some()
    }

    /// Resolves the active tab inside the unified right-hand Workspace Dock so legacy toggle flags
    /// (`show_diff_drawer`, `show_info_panel`, `show_side_chat`, `inspected_subagent`) remain
    /// 100% consistent with `right_dock_tab`.
    pub(super) fn active_right_dock_tab(&self) -> RightDockTab {
        match self.right_dock_tab {
            RightDockTab::Diff if self.show_diff_drawer => RightDockTab::Diff,
            RightDockTab::Files if self.show_files_viewer => RightDockTab::Files,
            RightDockTab::Preview if self.show_preview_panel => RightDockTab::Preview,
            RightDockTab::SideChat if self.show_side_chat => RightDockTab::SideChat,
            RightDockTab::Subagent if self.inspected_subagent.is_some() => RightDockTab::Subagent,
            RightDockTab::Workspace if self.show_info_panel => RightDockTab::Workspace,
            _ => {
                if self.show_diff_drawer {
                    RightDockTab::Diff
                } else if self.show_files_viewer {
                    RightDockTab::Files
                } else if self.show_preview_panel {
                    RightDockTab::Preview
                } else if self.show_side_chat {
                    RightDockTab::SideChat
                } else if self.inspected_subagent.is_some() {
                    RightDockTab::Subagent
                } else {
                    RightDockTab::Workspace
                }
            }
        }
    }

    /// Switches to `tab` inside the unified right-hand Workspace Dock, opening the dock if closed.
    pub(super) fn select_right_dock_tab(&mut self, tab: RightDockTab, cx: &mut Context<Self>) {
        if self.chat_mode.is_desk() {
            self.chat_mode = ChatMode::Build;
            self.pause_desk_audio();
        }
        self.right_dock_tab = tab;
        // Keep `show_diff_drawer` aligned with the active tab so Workspace's Changes row, Esc
        // filter handling, and background `git diff` refreshes don't stay stuck on when viewing
        // another tab.
        if tab != RightDockTab::Diff {
            self.show_diff_drawer = false;
        }
        match tab {
            RightDockTab::Workspace => {
                self.show_info_panel = true;
            }
            RightDockTab::Diff => {
                self.show_diff_drawer = true;
                self.refresh_diff_drawer(cx);
            }
            RightDockTab::Files => {
                self.show_files_viewer = true;
                self.refresh_workspace_files_if_needed(cx);
            }
            RightDockTab::Preview => {
                self.show_preview_panel = true;
                self.refresh_workspace_files_if_needed(cx);
                self.maybe_auto_open_index_preview(cx);
            }
            RightDockTab::SideChat => {
                self.show_side_chat = true;
            }
            RightDockTab::Subagent => {
                if self.inspected_subagent.is_none()
                    && let Some(first) = self.subagents.last()
                {
                    self.inspected_subagent = Some(first.id.clone());
                }
            }
        }
        cx.notify();
    }

    /// Closes the unified right-hand Workspace Dock cleanly.
    pub(super) fn close_right_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_info_panel = false;
        self.show_diff_drawer = false;
        self.show_files_viewer = false;
        self.show_preview_panel = false;
        self.show_side_chat = false;
        self.inspected_subagent = None;
        self.subagent_full_view = false;
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Toggles the in-app Files & Code Viewer tab (`⌘O`).
    pub(super) fn toggle_files_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_right_dock_visible() && self.active_right_dock_tab() == RightDockTab::Files {
            self.close_right_dock(window, cx);
            return;
        }
        self.select_right_dock_tab(RightDockTab::Files, cx);
        self.files_filter_input.update(cx, |s, cx| s.focus(window, cx));
    }

    /// Opens a workspace file directly inside the in-app Files & Code Viewer at optional `line`.
    pub(super) fn open_file_in_viewer(
        &mut self,
        raw_path: String,
        explicit_line: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let (clean_path, parsed_line) = files::parse_file_line_ref(&raw_path);
        let target_line = explicit_line.or(parsed_line);
        let Some(pid) = self.selected_project.clone() else {
            return;
        };
        let sid = self.active_session.clone();
        self.select_right_dock_tab(RightDockTab::Files, cx);
        self.file_viewer_loading = Some(clean_path.clone());
        self.file_viewer_error = None;
        self.file_viewer_untruncated = false;
        self.file_viewer_gen = self.file_viewer_gen.wrapping_add(1);
        let req_gen = self.file_viewer_gen;
        let app = self.backend.app.clone();
        let pid_check = pid.clone();
        let sid_check = sid.clone();
        let path_bg = clean_path.clone();

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                files::read_project_file_for_chat(&app, &pid, sid.as_deref(), &path_bg)
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .map_err(|e| format!("{e}"))
            .and_then(|r| r);
            let _ = tx.send(res);
        });

        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.file_viewer_gen != req_gen
                    || this.selected_project.as_deref() != Some(pid_check.as_str())
                    || this.active_session != sid_check
                {
                    return;
                }
                this.file_viewer_loading = None;
                match res {
                    Ok(preview) => {
                        let lines: Vec<String> = preview.content.lines().map(str::to_string).collect();
                        let path_changed = this
                            .viewed_file
                            .as_ref()
                            .is_none_or(|cur| cur.path != preview.path);
                        if path_changed {
                            this.file_viewer_selection = None;
                        }
                        this.viewed_file = Some(ViewedFile {
                            path: preview.path,
                            lines,
                            truncated: preview.truncated,
                            is_binary: preview.is_binary,
                            byte_len: preview.byte_len,
                            highlight_line: target_line,
                        });
                        this.file_viewer_error = None;
                    }
                    Err(err) => {
                        this.file_viewer_error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Renders the single unified right-hand Workspace Dock hosting `Workspace`, `Diff`, `Files`,
    /// `Preview`, and contextual `Side Chat` / `Subagent` tabs without stacking separate drawers.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_right_workspace_dock(
        &self,
        proj: Option<&Project>,
        inspected_rec: Option<&SubagentRecord>,
        preview_webview_active: bool,
        p: crate::theme::Palette,
        is_dark: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active_tab = self.active_right_dock_tab();
        let viewport_w = window.viewport_size().width.as_f32();
        let (min_w, max_w) = self.active_drawer_width_bounds(viewport_w);
        let default_w = match active_tab {
            RightDockTab::Workspace => 310.0,
            RightDockTab::Files | RightDockTab::Diff | RightDockTab::Preview => 440.0,
            RightDockTab::SideChat => 360.0,
            RightDockTab::Subagent => 440.0,
        };
        let drawer_w = if self.right_dock_expanded {
            max_w
        } else {
            self.diff_drawer_width.clamp(min_w.min(default_w), max_w)
        };
        let is_resizing = self.diff_resizing.is_some();

        let diff_added = self
            .git_status
            .as_ref()
            .filter(|s| s.is_repo)
            .map(|s| s.total_added)
            .unwrap_or(0);
        let diff_removed = self
            .git_status
            .as_ref()
            .filter(|s| s.is_repo)
            .map(|s| s.total_removed)
            .unwrap_or(0);
        let has_diff_stats = diff_added > 0 || diff_removed > 0;
        let has_side_chat = self.show_side_chat || !self.side_chat_messages.is_empty();
        let has_subagent = inspected_rec.is_some();

        let body: gpui_kit::AnyElement = match active_tab {
            RightDockTab::Workspace => {
                if let Some(pr) = proj {
                    self.render_workspace_dock_info_body(pr, p, is_dark, cx)
                        .into_any_element()
                } else {
                    div()
                        .p_4()
                        .text_xs()
                        .text_color(p.muted)
                        .child("Select a project to inspect workspace status.")
                        .into_any_element()
                }
            }
            RightDockTab::Diff => self
                .render_diff_drawer_body(p, window, cx)
                .into_any_element(),
            RightDockTab::Files => self
                .render_files_viewer_body(p, is_dark, cx)
                .into_any_element(),
            RightDockTab::Preview => self
                .render_live_preview_body(preview_webview_active, p, is_dark, window, cx)
                .into_any_element(),
            RightDockTab::SideChat => self
                .render_side_chat_drawer(p, is_dark, cx)
                .into_any_element(),
            RightDockTab::Subagent => {
                if let Some(rec) = inspected_rec {
                    self.render_subagent_inspector(rec, false, p, window, cx)
                        .into_any_element()
                } else {
                    div()
                        .p_4()
                        .text_xs()
                        .text_color(p.muted)
                        .child("No sub-agent selected.")
                        .into_any_element()
                }
            }
        };

        let compact_tabs = drawer_w < 390.0;
        let make_tab = |tab: RightDockTab, icon: IconName, badge: Option<gpui_kit::AnyElement>| {
            let selected = active_tab == tab;
            let show_label = selected || !compact_tabs;
            let tip = tab.label();
            h_flex()
                .id(("dock-tab", tab as usize))
                .flex_shrink_0()
                .cursor_pointer()
                .px(if show_label { px(7.0) } else { px(6.0) })
                .py(px(4.0))
                .gap_1()
                .items_center()
                .rounded(crate::design::radius::SM)
                .bg(if selected {
                    if is_dark { p.surface_subtle } else { p.bg }
                } else {
                    hsla(0.0, 0.0, 0.0, 0.0)
                })
                .when(!selected, |el| el.hover(move |d| d.bg(p.hover)))
                .tooltip(move |w, cx| Tooltip::new(tip).build(w, cx))
                .text_xs()
                .font_weight(if selected {
                    gpui_kit::FontWeight::SEMIBOLD
                } else {
                    gpui_kit::FontWeight::MEDIUM
                })
                .text_color(if selected { p.text } else { p.muted })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_right_dock_tab(tab, cx);
                }))
                .child(
                    Icon::new(icon)
                        .size(px(12.0))
                        .flex_shrink_0()
                        .text_color(if selected { p.accent } else { p.muted }),
                )
                .when(show_label, |row| row.child(tab.label()))
                .when_some(badge, |row, b| row.child(b))
        };

        let diff_badge = (has_diff_stats && (!compact_tabs || active_tab == RightDockTab::Diff))
            .then(|| {
                h_flex()
                    .gap(px(3.0))
                    .font_family(crate::design::font::mono())
                    .text_size(px(10.0))
                    .child(div().text_color(p.good).child(format!("+{diff_added}")))
                    .child(div().text_color(p.bad).child(format!("-{diff_removed}")))
                    .into_any_element()
            });

        h_flex()
            .w(px(drawer_w))
            .flex_shrink_0()
            .min_h_0()
            .h_full()
            .bg(p.panel)
            // Single calm left-edge resize handle
            .child(
                div()
                    .id("right-dock-resize-handle")
                    .w(px(5.0))
                    .h_full()
                    .flex_shrink_0()
                    .cursor_col_resize()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(if is_resizing {
                        p.accent.opacity(0.22)
                    } else {
                        hsla(0.0, 0.0, 0.0, 0.0)
                    })
                    .hover(move |d| d.bg(p.accent.opacity(0.14)))
                    .tooltip(|w, cx| {
                        Tooltip::new("Drag to resize workspace panel (double-click to reset)")
                            .build(w, cx)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &gpui_kit::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            if ev.click_count >= 2 {
                                this.diff_drawer_width = 420.0;
                                this.right_dock_expanded = false;
                                this.diff_resizing = None;
                            } else {
                                this.right_dock_expanded = false;
                                this.diff_resizing = Some((ev.position.x.as_f32(), drawer_w));
                            }
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .w(px(1.0))
                            .h_full()
                            .bg(if is_resizing {
                                p.accent
                            } else {
                                p.line.opacity(0.7)
                            }),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .h_full()
                    .bg(p.panel)
                    // Calm unified tab header
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .w_full()
                            .h(px(36.0))
                            .px_2()
                            .gap_1()
                            .items_center()
                            .justify_between()
                            .border_b_1()
                            .border_color(p.line.opacity(0.65))
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .items_center()
                                    .overflow_hidden()
                                    .child(make_tab(
                                        RightDockTab::Workspace,
                                        IconName::LayoutGrid,
                                        None,
                                    ))
                                    .child(make_tab(
                                        RightDockTab::Diff,
                                        IconName::FileDiff,
                                        diff_badge,
                                    ))
                                    .child(make_tab(
                                        RightDockTab::Files,
                                        IconName::FileCode,
                                        None,
                                    ))
                                    .child(make_tab(
                                        RightDockTab::Preview,
                                        IconName::Globe,
                                        None,
                                    ))
                                    .when(has_side_chat, |row| {
                                        row.child(make_tab(
                                            RightDockTab::SideChat,
                                            IconName::MessageSquare,
                                            None,
                                        ))
                                    })
                                    .when(has_subagent, |row| {
                                        row.child(make_tab(
                                            RightDockTab::Subagent,
                                            IconName::Bot,
                                            None,
                                        ))
                                    }),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .gap_0p5()
                                    .items_center()
                                    .child(
                                        Button::new("right-dock-expand")
                                            .ghost()
                                            .xsmall()
                                            .icon(if self.right_dock_expanded {
                                                IconName::Minimize2
                                            } else {
                                                IconName::Maximize2
                                            })
                                            .tooltip(if self.right_dock_expanded {
                                                "Restore panel width"
                                            } else {
                                                "Expand panel width"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.right_dock_expanded =
                                                    !this.right_dock_expanded;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("right-dock-close")
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Close)
                                            .tooltip("Close workspace panel (Esc)")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.close_right_dock(window, cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(div().flex_1().min_h_0().w_full().child(body)),
            )
    }

    /// Renders the in-app Files & Code Viewer tab inside the unified right dock.
    pub(super) fn render_files_viewer_body(
        &self,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let query = self.files_filter_input.read(cx).value().trim().to_lowercase();
        let dirty_paths: HashSet<&str> = self
            .diff_report
            .as_ref()
            .map(|r| r.files.iter().map(|f| f.path.as_str()).collect())
            .unwrap_or_default();

        if let Some(ref viewed) = self.viewed_file {
            let lang = detect_syntax_lang(&viewed.path);
            let path_copy = viewed.path.clone();
            let path_ask = viewed.path.clone();
            let path_ed = viewed.path.clone();
            let path_finder = viewed.path.clone();
            let ed_lbl = self.effective_editor_label();
            let line_count = viewed.lines.len();
            let highlight_line = viewed.highlight_line;
            const MAX_RENDER_LINES: usize = 600;
            let show_all = self.file_viewer_untruncated;
            let min_needed = highlight_line
                .unwrap_or(0)
                .saturating_add(40)
                .min(line_count);
            let visible_count = if show_all {
                line_count
            } else {
                line_count.min(MAX_RENDER_LINES.max(min_needed))
            };
            let sel_range = self.file_viewer_selection.map(|(a, b)| (a.min(b), a.max(b)));
            let sel_snippet = sel_range.map(|(s, e)| {
                extract_file_lines_snippet(&viewed.lines, s, e)
            });
            let path_for_sel = viewed.path.clone();
            let path_for_sel_cite = viewed.path.clone();
            let mono_font = crate::design::font::mono();

            return v_flex()
                .size_full()
                .min_h_0()
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .w_full()
                        .px_2p5()
                        .py_1p5()
                        .gap_1p5()
                        .items_center()
                        .justify_between()
                        .border_b_1()
                        .border_color(p.line.opacity(0.6))
                        .bg(p.surface_subtle)
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .items_center()
                                .child(
                                    Button::new("file-viewer-back")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::ArrowLeft)
                                        .tooltip("Back to file tree")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.viewed_file = None;
                                            this.file_viewer_error = None;
                                            this.file_viewer_untruncated = false;
                                            this.file_viewer_selection = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .font_family(mono_font)
                                        .text_size(px(11.5))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.text)
                                        .truncate()
                                        .child(viewed.path.clone()),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(10.5))
                                        .text_color(p.muted)
                                        .child(format!("{line_count}L")),
                                ),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_0p5()
                                .items_center()
                                .child(
                                    Button::new("file-viewer-ask")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::MessageSquareDiff)
                                        .label("Ask")
                                        .tooltip("Mention this file in the composer")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            let cur = this.composer.read(cx).value().to_string();
                                            let mention = format!("@{path_ask} ");
                                            let next = if cur.trim().is_empty() {
                                                mention
                                            } else if cur.ends_with(char::is_whitespace) {
                                                format!("{cur}{mention}")
                                            } else {
                                                format!("{cur} {mention}")
                                            };
                                            this.composer.update(cx, |s, cx| {
                                                s.set_value(next, window, cx);
                                                s.focus(window, cx);
                                            });
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("file-viewer-copy-path")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Copy)
                                        .tooltip("Copy relative path")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                path_copy.clone(),
                                            ));
                                            this.show_toast(
                                                format!("Copied `{path_copy}`."),
                                                None,
                                                cx,
                                            );
                                        })),
                                )
                                .when_some(ed_lbl, |row, ed| {
                                    row.child(
                                        Button::new("file-viewer-open-editor")
                                            .ghost()
                                            .xsmall()
                                            .label(ed.clone())
                                            .tooltip(format!("Open in {ed}"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.open_project_file(path_ed.clone(), "editor", cx);
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("file-viewer-open-finder")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::FolderOpen)
                                        .tooltip("Reveal in Finder")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.open_project_file(
                                                path_finder.clone(),
                                                "finder",
                                                cx,
                                            );
                                        })),
                                ),
                        ),
                )
                .when_some(sel_range, |col, (sel_start, sel_end)| {
                    let count = sel_end.saturating_sub(sel_start) + 1;
                    let range_label = if sel_start == sel_end {
                        format!("L{sel_start} selected")
                    } else {
                        format!("L{sel_start}–L{sel_end} ({count} lines)")
                    };
                    let cite_tag = if sel_start == sel_end {
                        format!("@{path_for_sel_cite}:{sel_start}")
                    } else {
                        format!("@{path_for_sel_cite}:{sel_start}-{sel_end}")
                    };
                    let quote_path = path_for_sel.clone();
                    let quote_snippet = sel_snippet.clone().unwrap_or_default();
                    col.child(
                        h_flex()
                            .flex_shrink_0()
                            .w_full()
                            .px_2p5()
                            .py_1()
                            .gap_1p5()
                            .items_center()
                            .justify_between()
                            .bg(p.accent.opacity(if is_dark { 0.14 } else { 0.10 }))
                            .border_b_1()
                            .border_color(p.accent.opacity(0.32))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                    .text_color(p.accent)
                                    .child(range_label),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        Button::new("file-viewer-quote-selection")
                                            .primary()
                                            .xsmall()
                                            .label("Quote in chat")
                                            .tooltip("Attach selected lines as a quote chip in the composer")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                let id = this.alloc_image_id();
                                                this.pending_quotes.push(
                                                    side_chat::AssistantQuote::from_file_selection(
                                                        id,
                                                        &quote_path,
                                                        sel_start,
                                                        sel_end,
                                                        &quote_snippet,
                                                    ),
                                                );
                                                this.file_viewer_selection = None;
                                                this.focus_composer(window, cx);
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("file-viewer-cite-selection")
                                            .ghost()
                                            .xsmall()
                                            .label("Cite")
                                            .tooltip(format!("Insert {cite_tag} in composer"))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                let cur = this.composer.read(cx).value().to_string();
                                                let mention = format!("{cite_tag} ");
                                                let next = if cur.trim().is_empty() {
                                                    mention
                                                } else if cur.ends_with(char::is_whitespace) {
                                                    format!("{cur}{mention}")
                                                } else {
                                                    format!("{cur} {mention}")
                                                };
                                                this.composer.update(cx, |s, cx| {
                                                    s.set_value(next, window, cx);
                                                    s.focus(window, cx);
                                                });
                                                this.file_viewer_selection = None;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("file-viewer-clear-selection")
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Close)
                                            .tooltip("Clear line selection")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.file_viewer_selection = None;
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                })
                .when_some(self.file_viewer_loading.clone(), |col, loading_path| {
                    col.child(
                        div()
                            .flex_shrink_0()
                            .w_full()
                            .px_3()
                            .py_1()
                            .bg(p.surface_subtle)
                            .border_b_1()
                            .border_color(p.line.opacity(0.5))
                            .text_xs()
                            .text_color(p.muted)
                            .child(format!("Loading `{loading_path}`…")),
                    )
                })
                .when_some(self.file_viewer_error.clone(), |col, err| {
                    col.child(
                        div()
                            .flex_shrink_0()
                            .w_full()
                            .px_3()
                            .py_1()
                            .bg(p.bad.opacity(0.10))
                            .border_b_1()
                            .border_color(p.bad.opacity(0.35))
                            .text_xs()
                            .text_color(p.bad)
                            .child(err),
                    )
                })
                .child(if viewed.is_binary {
                    div()
                        .p_4()
                        .text_xs()
                        .text_color(p.muted)
                        .child(format!(
                            "Binary file ({}) — open in an external app or Finder to inspect.",
                            attachments::format_bytes(viewed.byte_len as usize)
                        ))
                        .into_any_element()
                } else {
                    div()
                        .id("file-viewer-code-scroll")
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_y_scroll()
                        .child(
                            v_flex()
                                .w_full()
                                .py_1p5()
                                .children(viewed.lines.iter().take(visible_count).enumerate().map(
                                    |(idx, line)| {
                                        let line_no = idx + 1;
                                        let is_selected = sel_range
                                            .is_some_and(|(s, e)| line_no >= s && line_no <= e);
                                        let is_target = highlight_line == Some(line_no);
                                        h_flex()
                                            .id(("fv-line", idx))
                                            .w_full()
                                            .min_w_0()
                                            .items_start()
                                            .px_2()
                                            .py(px(0.5))
                                            .bg(if is_selected {
                                                p.accent.opacity(if is_dark { 0.22 } else { 0.16 })
                                            } else if is_target {
                                                p.accent.opacity(if is_dark { 0.14 } else { 0.10 })
                                            } else {
                                                hsla(0.0, 0.0, 0.0, 0.0)
                                            })
                                            .hover(move |d| d.bg(p.hover))
                                            .child(
                                                div()
                                                    .id(("fv-lno", idx))
                                                    .w(px(40.0))
                                                    .flex_shrink_0()
                                                    .pr_2p5()
                                                    .text_right()
                                                    .cursor_pointer()
                                                    .font_family(mono_font)
                                                    .text_size(px(10.5))
                                                    .line_height(px(17.0))
                                                    .text_color(if is_selected || is_target {
                                                        p.accent
                                                    } else {
                                                        p.muted.opacity(0.65)
                                                    })
                                                    .tooltip(move |w, cx| {
                                                        Tooltip::new(
                                                            "Click to select line · Shift+click to select a range to quote in chat",
                                                        )
                                                        .build(w, cx)
                                                    })
                                                    .on_click(cx.listener(
                                                        move |this, ev: &gpui_kit::ClickEvent, _, cx| {
                                                            let shift = ev.modifiers().shift;
                                                            this.file_viewer_selection =
                                                                match (shift, this.file_viewer_selection) {
                                                                    (true, Some((anchor, _))) => {
                                                                        Some((anchor, line_no))
                                                                    }
                                                                    (false, Some((a, b)))
                                                                        if a == line_no && b == line_no =>
                                                                    {
                                                                        None
                                                                    }
                                                                    _ => Some((line_no, line_no)),
                                                                };
                                                            cx.notify();
                                                        },
                                                    ))
                                                    .child(line_no.to_string()),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .font_family(mono_font)
                                                    .text_size(px(11.5))
                                                    .line_height(px(17.0))
                                                    .child(if line.is_empty() {
                                                        div().child(" ")
                                                    } else {
                                                        render_syntax_line(line, lang, p, is_dark)
                                                    }),
                                            )
                                    },
                                ))
                                .when(line_count > visible_count, |col| {
                                    let rem = line_count - visible_count;
                                    col.child(
                                        h_flex()
                                            .w_full()
                                            .px_3()
                                            .py_2()
                                            .justify_between()
                                            .items_center()
                                            .border_t_1()
                                            .border_color(p.line.opacity(0.5))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child(format!("… {rem} more lines")),
                                            )
                                            .child(
                                                Button::new("fv-show-all-lines")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Show all lines")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.file_viewer_untruncated = true;
                                                        cx.notify();
                                                    })),
                                            ),
                                    )
                                })
                                .when(viewed.truncated, |col| {
                                    col.child(
                                        div()
                                            .px_3()
                                            .py_2()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .child("File truncated at 512 KiB for fast preview."),
                                    )
                                }),
                        )
                        .into_any_element()
                })
                .into_any_element();
        }

        // File browser tree/list view
        let matches: Vec<&String> = if query.is_empty() {
            self.workspace_files.iter().take(300).collect()
        } else {
            self.workspace_files
                .iter()
                .filter(|f| f.to_lowercase().contains(&query))
                .take(300)
                .collect()
        };
        let total = self.workspace_files.len();
        let mono_font = crate::design::font::mono();

        v_flex()
            .size_full()
            .min_h_0()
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
                            .child(Input::new(&self.files_filter_input).small()),
                    )
                    .child(
                        Button::new("files-viewer-refresh")
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .tooltip("Refresh workspace file list")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.workspace_files_project = None;
                                this.refresh_workspace_files(cx);
                            })),
                    ),
            )
            .when_some(self.file_viewer_loading.clone(), |col, path| {
                col.child(
                    div()
                        .px_3()
                        .py_1p5()
                        .text_xs()
                        .text_color(p.accent)
                        .child(format!("Opening {path}…")),
                )
            })
            .when_some(self.file_viewer_error.clone(), |col, err| {
                col.child(
                    div()
                        .px_3()
                        .py_1p5()
                        .text_xs()
                        .text_color(p.bad)
                        .child(err),
                )
            })
            .child(
                div()
                    .id("files-viewer-tree-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .child(
                        v_flex()
                            .w_full()
                            .p_1p5()
                            .gap_0p5()
                            .when(matches.is_empty(), |col| {
                                col.child(
                                    div()
                                        .px_2()
                                        .py_4()
                                        .text_xs()
                                        .text_color(p.muted)
                                        .child(if total == 0 {
                                            "No workspace files indexed yet."
                                        } else {
                                            "No files match that filter."
                                        }),
                                )
                            })
                            .children(matches.into_iter().enumerate().map(|(fi, rel_path)| {
                                let is_dirty = dirty_paths.contains(rel_path.as_str());
                                let open_path = rel_path.clone();
                                let (dir_part, file_part) = match rel_path.rsplit_once('/') {
                                    Some((d, f)) => (Some(d.to_string()), f.to_string()),
                                    None => (None, rel_path.clone()),
                                };
                                h_flex()
                                    .id(("fv-tree-row", fi))
                                    .w_full()
                                    .cursor_pointer()
                                    .px_2()
                                    .py(px(4.5))
                                    .gap_1p5()
                                    .items_center()
                                    .justify_between()
                                    .rounded(crate::design::radius::SM)
                                    .hover(move |d| d.bg(p.hover))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_file_in_viewer(open_path.clone(), None, cx);
                                    }))
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_1p5()
                                            .items_center()
                                            .child(
                                                Icon::new(IconName::FileCode)
                                                    .size(px(12.0))
                                                    .flex_shrink_0()
                                                    .text_color(if is_dirty {
                                                        p.accent
                                                    } else {
                                                        p.muted.opacity(0.8)
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .font_family(mono_font)
                                                    .text_size(px(11.5))
                                                    .text_color(p.text)
                                                    .child(file_part),
                                            )
                                            .when_some(dir_part, |row, dir| {
                                                row.child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .font_family(mono_font)
                                                        .text_size(px(10.5))
                                                        .text_color(p.muted.opacity(0.72))
                                                        .truncate()
                                                        .child(dir),
                                                )
                                            }),
                                    )
                                    .when(is_dirty, |row| {
                                        row.child(
                                            div()
                                                .size(px(6.0))
                                                .flex_shrink_0()
                                                .rounded_full()
                                                .bg(p.accent),
                                        )
                                    })
                            })),
                    ),
            )
            .into_any_element()
    }
}

/// Extracts 1-based inclusive `[start_line..=end_line]` lines for quoting into the composer.
pub(super) fn extract_file_lines_snippet(
    lines: &[String],
    start_line: usize,
    end_line: usize,
) -> String {
    if lines.is_empty() || start_line == 0 {
        return String::new();
    }
    let s = start_line.min(end_line).saturating_sub(1);
    let e = start_line.max(end_line).min(lines.len());
    if s >= e {
        return String::new();
    }
    lines[s..e].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_clamped_file_line_ranges() {
        let lines = vec!["a".into(), "b".into(), "c".into(), "d".into()];
        assert_eq!(extract_file_lines_snippet(&lines, 2, 3), "b\nc");
        assert_eq!(extract_file_lines_snippet(&lines, 4, 2), "b\nc\nd");
        assert_eq!(extract_file_lines_snippet(&lines, 3, 99), "c\nd");
        assert_eq!(extract_file_lines_snippet(&lines, 0, 2), "");
    }

    #[test]
    fn detects_languages_and_tokenizes_rust_and_json() {
        assert_eq!(detect_syntax_lang("src/main.rs"), SyntaxLang::Rust);
        assert_eq!(detect_syntax_lang("app/page.tsx"), SyntaxLang::JsTs);
        assert_eq!(detect_syntax_lang("config.toml"), SyntaxLang::Data);

        let rs = highlight_code_line("pub fn answer() -> usize { 42 } // ok", SyntaxLang::Rust);
        assert!(rs.iter().any(|(t, k)| t == "pub" && *k == SyntaxKind::Keyword));
        assert!(rs.iter().any(|(t, k)| t == "fn" && *k == SyntaxKind::Keyword));
        assert!(rs.iter().any(|(t, k)| t == "42" && *k == SyntaxKind::Number));
        assert!(rs.iter().any(|(t, k)| t.contains("// ok") && *k == SyntaxKind::Comment));

        let json = highlight_code_line(r#"  "name": "superviser""#, SyntaxLang::Data);
        assert!(json.iter().any(|(t, k)| t == "\"name\"" && *k == SyntaxKind::Key));
        assert!(json.iter().any(|(t, k)| t == "\"superviser\"" && *k == SyntaxKind::StringLit));
    }
}
