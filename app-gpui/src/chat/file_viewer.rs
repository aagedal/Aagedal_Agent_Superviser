//! Unified right-hand Workspace Dock (`Workspace` | `Diff` | `Files` | `Preview` + contextual
//! `Side Chat` / `Subagent` tabs) and built-in syntax-highlighted Files & Code Viewer.
//!
//! Also provides a lightweight, zero-latency line syntax tokenizer shared between the in-app
//! Files Viewer and the Diff Review Drawer.

use std::cell::RefCell;
use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::{
    Context, Entity, HighlightStyle, IntoElement, Render, StyledText, Subscription,
    UniformListScrollHandle, WeakEntity, Window, component::menu::ContextMenuExt, uniform_list,
};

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

/// Pre-tokenized byte-range syntax spans for a single source line so `render()` builds one
/// `StyledText` element per line instead of one `div()` per token.
pub(super) type PrecomputedSyntaxSpans = Vec<(Range<usize>, SyntaxKind)>;

/// Loaded file state for the in-app Files & Code Viewer.
#[derive(Clone, Debug)]
pub(super) struct ViewedFile {
    pub(super) path: String,
    pub(super) lines: Vec<String>,
    /// Pre-tokenized syntax byte-range spans matching `lines`, computed once on load/save so
    /// render frames never re-lex the file or allocate per-token `div()`s.
    pub(super) highlighted_lines: Vec<PrecomputedSyntaxSpans>,
    pub(super) truncated: bool,
    pub(super) is_binary: bool,
    pub(super) byte_len: u64,
    pub(super) highlight_line: Option<usize>,
    /// Optional 1-indexed `(anchor, end)` line selection for multi-line quoting into composer.
    pub(super) selection: Option<(usize, usize)>,
    /// Rendered preview for office documents (see `doc_preview.rs`).
    pub(super) doc_preview: Option<super::doc_preview::ViewedDocPreview>,
}

fn pretokenize_lines(path: &str, lines: &[String], is_binary: bool) -> Vec<PrecomputedSyntaxSpans> {
    if is_binary {
        return Vec::new();
    }
    let lang = detect_syntax_lang(path);
    if lang == SyntaxLang::Plain {
        return Vec::new();
    }
    lines
        .iter()
        .map(|line| {
            if line.is_empty() {
                Vec::new()
            } else {
                let mut offset = 0usize;
                let mut spans = Vec::new();
                for (text, kind) in highlight_code_line(line, lang) {
                    let end = offset + text.len();
                    if offset < end
                        && end <= line.len()
                        && line.is_char_boundary(offset)
                        && line.is_char_boundary(end)
                    {
                        spans.push((offset..end, kind));
                    }
                    offset = end;
                }
                spans
            }
        })
        .collect()
}

impl ViewedFile {
    pub(super) fn from_preview(
        path: String,
        lines: Vec<String>,
        truncated: bool,
        is_binary: bool,
        byte_len: u64,
        highlight_line: Option<usize>,
    ) -> Self {
        let highlighted_lines = pretokenize_lines(&path, &lines, is_binary);
        Self {
            path,
            lines,
            highlighted_lines,
            truncated,
            is_binary,
            byte_len,
            highlight_line,
            selection: highlight_line.map(|l| (l, l)),
            doc_preview: None,
        }
    }

    pub(super) fn apply_pretokenized(
        &mut self,
        lines: Vec<String>,
        highlighted_lines: Vec<PrecomputedSyntaxSpans>,
        byte_len: u64,
        truncated: bool,
    ) {
        self.lines = lines;
        self.highlighted_lines = highlighted_lines;
        self.byte_len = byte_len;
        self.truncated = truncated;
    }

    pub(super) fn select_line(&mut self, line: usize, extend: bool) {
        if extend
            && let Some((anchor, _)) = self.selection
        {
            self.selection = Some((anchor, line));
        } else {
            self.selection = Some((line, line));
        }
        self.highlight_line = Some(line);
    }

    pub(super) fn selected_range(&self) -> Option<(usize, usize)> {
        self.selection.map(|(a, b)| if a <= b { (a, b) } else { (b, a) })
    }
}

/// Modal quick-view & inline edit state for file links clicked in chat or terminal output
/// (preserves the active Diff / Preview / Desk tab in the right-hand Workspace Dock).
#[derive(Clone, Debug)]
pub(super) struct FileModalState {
    pub(super) file: ViewedFile,
    pub(super) editing: bool,
    pub(super) saving: bool,
    pub(super) error: Option<String>,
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

/// Renders pre-tokenized byte-range syntax spans for a code line as a single `StyledText`
/// element (zero per-token `div()`s, zero per-frame lexing).
pub(super) fn render_syntax_styled_text(
    line: &str,
    spans: Option<&[(Range<usize>, SyntaxKind)]>,
    p: crate::theme::Palette,
    is_dark: bool,
) -> StyledText {
    if line.is_empty() {
        return StyledText::new(" ");
    }
    let Some(spans) = spans.filter(|s| !s.is_empty()) else {
        return StyledText::new(line.to_string()).with_highlights([(
            0..line.len(),
            HighlightStyle {
                color: Some(p.text),
                ..Default::default()
            },
        )]);
    };
    let highlights = spans.iter().map(|(range, kind)| {
        (
            range.clone(),
            HighlightStyle {
                color: Some(syntax_color(*kind, p, is_dark)),
                ..Default::default()
            },
        )
    });
    StyledText::new(line.to_string()).with_highlights(highlights)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FileCodeSource {
    Dock,
    Modal,
}

#[derive(Default)]
pub(super) struct FileCodeListSnapshot {
    pub(super) line_count: usize,
    pub(super) palette: Option<crate::theme::Palette>,
    pub(super) is_dark: bool,
}

/// Isolated child GPUI view rendering virtualized syntax-highlighted source lines via
/// `uniform_list` + `StyledText` so scrolling large files never re-renders `ChatWindow`.
pub(super) struct FileCodeListView {
    chat: WeakEntity<ChatWindow>,
    source: FileCodeSource,
    snapshot: Rc<RefCell<FileCodeListSnapshot>>,
    scroll_handle: UniformListScrollHandle,
    _chat_obs: Subscription,
}

impl FileCodeListView {
    pub(super) fn new(
        chat: Entity<ChatWindow>,
        source: FileCodeSource,
        snapshot: Rc<RefCell<FileCodeListSnapshot>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let obs = cx.observe(&chat, |_, _, cx| cx.notify());
        Self {
            chat: chat.downgrade(),
            source,
            snapshot,
            scroll_handle: UniformListScrollHandle::new(),
            _chat_obs: obs,
        }
    }

    pub(super) fn scroll_handle(&self) -> &UniformListScrollHandle {
        &self.scroll_handle
    }

    pub(super) fn scroll_to_line(&self, line_no: usize) {
        self.scroll_handle
            .scroll_to_item(line_no.saturating_sub(1), gpui_kit::ScrollStrategy::Center);
    }
}

impl Render for FileCodeListView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let item_count = self.snapshot.borrow().line_count;
        let list_id: SharedString = match self.source {
            FileCodeSource::Dock => "file-viewer-code-virtual".into(),
            FileCodeSource::Modal => "file-modal-code-virtual".into(),
        };
        uniform_list(
            list_id,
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
                let source = this.source;
                let chat = chat_ent.read(cx);
                let viewed = match source {
                    FileCodeSource::Dock => chat.viewed_file.as_ref(),
                    FileCodeSource::Modal => chat.file_modal_state().map(|m| &m.file),
                };
                let Some(viewed) = viewed else {
                    return Vec::new();
                };
                let sel_range = viewed.selected_range();
                let highlight_line = viewed.highlight_line;
                let path_for_tip = viewed.path.clone();
                let mono_font = crate::design::font::mono();
                let lno_width = match source {
                    FileCodeSource::Dock => px(40.0),
                    FileCodeSource::Modal => px(44.0),
                };
                let id_prefix = match source {
                    FileCodeSource::Dock => "fv",
                    FileCodeSource::Modal => "fm",
                };
                let sel_opacity = match source {
                    FileCodeSource::Dock => {
                        if is_dark { 0.18 } else { 0.14 }
                    }
                    FileCodeSource::Modal => {
                        if is_dark { 0.20 } else { 0.14 }
                    }
                };

                range
                    .filter_map(|idx| {
                        let line = viewed.lines.get(idx)?;
                        let line_no = idx + 1;
                        let is_selected =
                            sel_range.is_some_and(|(lo, hi)| line_no >= lo && line_no <= hi);
                        let is_target = highlight_line == Some(line_no);
                        let chat_click = chat_ent.clone();
                        let spans = viewed.highlighted_lines.get(idx).map(Vec::as_slice);
                        let tip_path = path_for_tip.clone();
                        Some(
                            h_flex()
                                .id((id_prefix, idx))
                                .w_full()
                                .h(px(19.0))
                                .min_w_0()
                                .items_center()
                                .px_2()
                                .bg(if is_selected || is_target {
                                    p.accent.opacity(sel_opacity)
                                } else {
                                    hsla(0.0, 0.0, 0.0, 0.0)
                                })
                                .hover(move |d| d.bg(p.hover))
                                .child(
                                    div()
                                        .id(SharedString::from(format!("{id_prefix}-lno-{idx}")))
                                        .w(lno_width)
                                        .flex_shrink_0()
                                        .pr_2p5()
                                        .text_right()
                                        .cursor_pointer()
                                        .font_family(mono_font)
                                        .text_size(px(10.5))
                                        .text_color(if is_selected || is_target {
                                            p.accent
                                        } else {
                                            p.muted.opacity(0.65)
                                        })
                                        .when(source == FileCodeSource::Dock, |d| {
                                            d.tooltip(move |w, cx| {
                                                Tooltip::new(format!(
                                                    "Click to select @{tip_path}:{line_no} · Shift+click to select a range"
                                                ))
                                                .build(w, cx)
                                            })
                                        })
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            move |ev: &gpui_kit::MouseDownEvent, _, cx| {
                                                let shift = ev.modifiers.shift;
                                                chat_click.update(cx, |this, cx| {
                                                    match source {
                                                        FileCodeSource::Dock => {
                                                            if let Some(vf) =
                                                                this.viewed_file.as_mut()
                                                            {
                                                                vf.select_line(line_no, shift);
                                                            }
                                                        }
                                                        FileCodeSource::Modal => {
                                                            if let Some(m) =
                                                                this.file_modal_state_mut()
                                                            {
                                                                m.file.select_line(line_no, shift);
                                                            }
                                                        }
                                                    }
                                                    cx.notify();
                                                });
                                            },
                                        )
                                        .child(line_no.to_string()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .font_family(mono_font)
                                        .text_size(px(11.5))
                                        .child(render_syntax_styled_text(line, spans, p, is_dark)),
                                )
                                .into_any_element(),
                        )
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .size_full()
        .track_scroll(&self.scroll_handle)
    }
}

#[derive(Default)]
pub(super) struct FileTreeListSnapshot {
    pub(super) paths: Vec<String>,
    pub(super) dirty_paths: HashSet<String>,
    pub(super) palette: Option<crate::theme::Palette>,
}

/// Isolated child GPUI view rendering the virtualized workspace file tree via `uniform_list`
/// so large repositories stay 120 FPS without eager DOM lists or `ChatWindow` repaints.
pub(super) struct FileTreeListView {
    chat: WeakEntity<ChatWindow>,
    snapshot: Rc<RefCell<FileTreeListSnapshot>>,
    scroll_handle: UniformListScrollHandle,
    _chat_obs: Subscription,
}

impl FileTreeListView {
    pub(super) fn new(
        chat: Entity<ChatWindow>,
        snapshot: Rc<RefCell<FileTreeListSnapshot>>,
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
}

impl Render for FileTreeListView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let item_count = self.snapshot.borrow().paths.len();
        uniform_list(
            "files-viewer-tree-virtual",
            item_count,
            cx.processor(move |this, range: Range<usize>, _window, _cx| {
                let Some(chat_ent) = this.chat.upgrade() else {
                    return Vec::new();
                };
                let snap = this.snapshot.borrow();
                let Some(p) = snap.palette else {
                    return Vec::new();
                };
                let mono_font = crate::design::font::mono();
                range
                    .filter_map(|fi| {
                        let rel_path = snap.paths.get(fi)?;
                        let is_dirty = snap.dirty_paths.contains(rel_path.as_str());
                        let open_path = rel_path.clone();
                        let chat_open = chat_ent.clone();
                        let menu_path = rel_path.clone();
                        let chat_menu = chat_ent.clone();
                        let (dir_part, file_part) = match rel_path.rsplit_once('/') {
                            Some((d, f)) => (Some(d.to_string()), f.to_string()),
                            None => (None, rel_path.clone()),
                        };
                        Some(
                            h_flex()
                                .id(("fv-tree-row", fi))
                                .w_full()
                                .h(px(26.0))
                                .cursor_pointer()
                                .px_2()
                                .gap_1p5()
                                .items_center()
                                .justify_between()
                                .rounded(crate::design::radius::SM)
                                .hover(move |d| d.bg(p.hover))
                                .on_click(move |_, _, cx| {
                                    chat_open.update(cx, |this, cx| {
                                        this.open_file_in_viewer(open_path.clone(), None, cx);
                                    });
                                })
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
                                .context_menu(move |menu, _, cx| {
                                    super::workspace::build_file_context_menu(
                                        menu,
                                        chat_menu.clone(),
                                        menu_path.clone(),
                                        cx,
                                    )
                                })
                                .into_any_element(),
                        )
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .size_full()
        .track_scroll(&self.scroll_handle)
    }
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
                let preview =
                    files::read_project_file_for_chat(&app, &pid, sid.as_deref(), &path_bg)
                        .map_err(|e| format!("{e:#}"))?;
                let lines: Vec<String> = preview.content.lines().map(str::to_string).collect();
                Ok(ViewedFile::from_preview(
                    preview.path,
                    lines,
                    preview.truncated,
                    preview.is_binary,
                    preview.byte_len,
                    target_line,
                ))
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
                    Ok(viewed) => {
                        let scroll_target = viewed.highlight_line;
                        this.viewed_file = Some(viewed);
                        this.file_viewer_error = None;
                        this.start_viewed_file_doc_preview(cx);
                        if let Some(line_no) = scroll_target {
                            this.file_viewer_code_view.read(cx).scroll_to_line(line_no);
                        }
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

    /// Opens a workspace file in the dedicated quick-view & inline-edit modal dialog without
    /// replacing the active Diff, Preview, or Desk tab in the right-hand Workspace Dock.
    pub(super) fn open_file_in_modal(
        &mut self,
        raw_path: String,
        explicit_line: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_file_in_modal_with_edit(raw_path, explicit_line, false, window, cx);
    }

    pub(super) fn open_file_in_modal_with_edit(
        &mut self,
        raw_path: String,
        explicit_line: Option<usize>,
        start_editing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (clean_path, parsed_line) = files::parse_file_line_ref(&raw_path);
        let target_line = explicit_line.or(parsed_line);
        let Some(pid) = self.selected_project.clone() else {
            return;
        };
        let sid = self.active_session.clone();
        self.active_modal = Some(ActiveModal::FileViewer(FileModalTarget::Loading(
            clean_path.clone(),
        )));
        self.file_modal_gen = self.file_modal_gen.wrapping_add(1);
        let req_gen = self.file_modal_gen;
        let app = self.backend.app.clone();
        let pid_check = pid.clone();
        let sid_check = sid.clone();
        let path_bg = clean_path.clone();

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let preview =
                    files::read_project_file_for_chat(&app, &pid, sid.as_deref(), &path_bg)
                        .map_err(|e| format!("{e:#}"))?;
                let can_edit = start_editing && !preview.is_binary && !preview.truncated;
                let edit_content = can_edit.then(|| preview.content.clone());
                let lines: Vec<String> = preview.content.lines().map(str::to_string).collect();
                let viewed = ViewedFile::from_preview(
                    preview.path,
                    lines,
                    preview.truncated,
                    preview.is_binary,
                    preview.byte_len,
                    target_line,
                );
                Ok((viewed, edit_content))
            })
            .await
            .map_err(|e| format!("{e}"))
            .and_then(|r| r);
            let _ = tx.send(res);
        });

        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.file_modal_gen != req_gen
                    || this.selected_project.as_deref() != Some(pid_check.as_str())
                    || this.active_session != sid_check
                {
                    return;
                }
                match res {
                    // Office documents get the rendered Document preview instead of "binary".
                    Ok((viewed, None))
                        if viewed.is_binary
                            && super::doc_preview::wants_document_preview(&viewed.path) =>
                    {
                        this.open_project_document_preview(viewed.path, cx);
                    }
                    Ok((viewed, edit_content)) => {
                        let can_edit = edit_content.is_some();
                        let scroll_target = viewed.highlight_line;
                        this.active_modal = Some(ActiveModal::FileViewer(
                            FileModalTarget::Loaded(Box::new(FileModalState {
                                file: viewed,
                                editing: can_edit,
                                saving: false,
                                error: None,
                            })),
                        ));
                        if let Some(content) = edit_content {
                            this.file_modal_editor.update(cx, |ed, cx| {
                                ed.set_value(content, window, cx);
                                ed.focus(window, cx);
                            });
                        } else if let Some(line_no) = scroll_target {
                            this.file_modal_code_view.read(cx).scroll_to_line(line_no);
                        }
                    }
                    Err(err) => {
                        if matches!(
                            this.active_modal,
                            Some(ActiveModal::FileViewer(FileModalTarget::Loading(_)))
                        ) {
                            this.active_modal = None;
                        }
                        this.show_toast(err, None, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn enter_file_modal_edit_mode(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(modal) = self.file_modal_state_mut() else {
            return;
        };
        if modal.file.is_binary || modal.file.truncated {
            modal.error = Some("Only non-truncated text files can be edited inline.".into());
            cx.notify();
            return;
        }
        let body = modal.file.lines.join("\n");
        modal.editing = true;
        modal.error = None;
        self.file_modal_editor.update(cx, |ed, cx| {
            ed.set_value(body, window, cx);
            ed.focus(window, cx);
        });
        cx.notify();
    }

    pub(super) fn save_file_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pid) = self.selected_project.clone() else {
            return;
        };
        let sid = self.active_session.clone();
        let new_content = self.file_modal_editor.read(cx).value().to_string();
        let Some(modal) = self.file_modal_state_mut() else {
            return;
        };
        if !modal.editing || modal.saving {
            return;
        }
        let path = modal.file.path.clone();
        modal.saving = true;
        modal.error = None;
        let req_gen = self.file_modal_gen;
        let app = self.backend.app.clone();
        let path_bg = path.clone();

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let preview = files::save_project_file_for_chat(
                    &app,
                    &pid,
                    sid.as_deref(),
                    &path_bg,
                    &new_content,
                )
                .map_err(|e| format!("{e:#}"))?;
                let lines: Vec<String> = preview.content.lines().map(str::to_string).collect();
                let highlighted = pretokenize_lines(&preview.path, &lines, preview.is_binary);
                Ok((
                    preview.path,
                    lines,
                    highlighted,
                    preview.byte_len,
                    preview.truncated,
                ))
            })
            .await
            .map_err(|e| format!("{e}"))
            .and_then(|r| r);
            let _ = tx.send(res);
        });

        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.file_modal_gen != req_gen {
                    return;
                }
                let Some(ActiveModal::FileViewer(FileModalTarget::Loaded(modal))) =
                    this.active_modal.as_mut()
                else {
                    return;
                };
                modal.saving = false;
                match res {
                    Ok((saved_path, lines, highlighted, byte_len, truncated)) => {
                        let sync_dock = this
                            .viewed_file
                            .as_ref()
                            .is_some_and(|v| v.path == saved_path);
                        let dock_payload = sync_dock.then(|| (lines.clone(), highlighted.clone()));
                        modal
                            .file
                            .apply_pretokenized(lines, highlighted, byte_len, truncated);
                        modal.editing = false;
                        modal.error = None;
                        if let Some((dock_lines, dock_highlighted)) = dock_payload
                            && let Some(viewed) = this.viewed_file.as_mut()
                        {
                            viewed.apply_pretokenized(
                                dock_lines,
                                dock_highlighted,
                                byte_len,
                                truncated,
                            );
                        }
                        this.refresh_git(false, cx);
                        this.refresh_diff_drawer(cx);
                        this.show_toast(format!("Saved `{saved_path}`."), None, cx);
                        this.focus_composer(window, cx);
                    }
                    Err(err) => {
                        modal.error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Quotes a 1-indexed inclusive line range from a workspace file directly into the composer
    /// as a clean quote chip (`@path:start-end` + selected snippet).
    pub(super) fn quote_file_lines_into_composer(
        &mut self,
        path: &str,
        start: usize,
        end: usize,
        lines: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = self.alloc_image_id();
        let quote = side_chat::AssistantQuote::from_file_lines(id, path, start, end, lines);
        let label = quote.label.clone();
        self.pending_quotes.push(quote);
        self.show_toast(format!("Quoted `{label}` into composer."), None, cx);
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Copies the actual workspace file object onto the OS clipboard so the user can paste it
    /// straight into Finder, Slack, or Mail.
    pub(super) fn copy_file_to_finder_clipboard(
        &mut self,
        path: String,
        cx: &mut Context<Self>,
    ) {
        let Some(pid) = self.selected_project.clone() else {
            return;
        };
        let sid = self.active_session.clone();
        let app = self.backend.app.clone();
        let path_label = path.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                files::copy_project_file_to_clipboard_for_chat(&app, &pid, sid.as_deref(), &path)
                    .map_err(|e| format!("{e:#}"))
            })
            .await
            .map_err(|e| format!("{e}"))
            .and_then(|r| r);
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else { return };
            let _ = this.update(cx, |this, cx| match res {
                Ok(_) => this.show_toast(
                    format!("Copied file `{path_label}` to clipboard (paste into Finder or Slack)."),
                    None,
                    cx,
                ),
                Err(err) => this.show_toast(err, None, cx),
            });
        })
        .detach();
    }

    /// Renders the quick-view & inline-edit File Link Modal Dialog.
    pub(super) fn render_file_modal(
        &self,
        p: crate::theme::Palette,
        is_dark: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mono_font = crate::design::font::mono();
        let ed_lbl = self.effective_editor_label();

        div()
            .id("file-link-modal-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .bg(hsla(0.0, 0.0, 0.0, if is_dark { 0.56 } else { 0.36 }))
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .on_click(cx.listener(|this, _, window, cx| {
                if this.file_modal_state().is_some_and(|m| m.editing) {
                    return;
                }
                this.active_modal = None;
                this.focus_composer(window, cx);
                cx.notify();
            }))
            .child(
                v_flex()
                    .id("file-link-modal-card")
                    .w(px(780.0))
                    .max_w_full()
                    .h(px(580.0))
                    .max_h_full()
                    .rounded(px(12.0))
                    .bg(p.bg)
                    .border_1()
                    .border_color(p.line)
                    .shadow_lg()
                    .overflow_hidden()
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .when_some(
                        self.file_modal_loading_path().map(str::to_string),
                        |card, loading| {
                            card.child(
                                v_flex()
                                    .flex_1()
                                    .items_center()
                                    .justify_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(p.muted)
                                            .child(format!("Loading `{loading}`…")),
                                    ),
                            )
                        },
                    )
                    .when_some(self.file_modal_state(), |card, modal| {
                        let viewed = &modal.file;
                        let line_count = viewed.lines.len();
                        let sel_range = viewed.selected_range();
                        let path_copy = viewed.path.clone();
                        let path_file_copy = viewed.path.clone();
                        let path_dock = viewed.path.clone();
                        let path_ed = viewed.path.clone();
                        let path_finder = viewed.path.clone();
                        let path_quote = viewed.path.clone();
                        let lines_quote = viewed.lines.clone();
                        let editing = modal.editing;
                        let saving = modal.saving;
                        let can_edit = !viewed.is_binary && !viewed.truncated;

                        card.child(
                            h_flex()
                                .flex_shrink_0()
                                .w_full()
                                .px_3()
                                .py_2()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .bg(p.surface_subtle)
                                .border_b_1()
                                .border_color(p.line)
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            Icon::new(IconName::FileText)
                                                .size(px(13.0))
                                                .flex_shrink_0()
                                                .text_color(p.accent),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .font_family(mono_font)
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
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
                                        .gap_1()
                                        .items_center()
                                        .when(!editing, |row| {
                                            row.when_some(sel_range, |r, (lo, hi)| {
                                                let lbl = if lo == hi {
                                                    format!("Quote L{lo}")
                                                } else {
                                                    format!("Quote L{lo}–L{hi}")
                                                };
                                                let pq = path_quote.clone();
                                                let lq = lines_quote.clone();
                                                r.child(
                                                    Button::new("file-modal-quote-lines")
                                                        .primary()
                                                        .xsmall()
                                                        .icon(IconName::MessageSquareDiff)
                                                        .label(lbl)
                                                        .tooltip("Quote selected lines into composer")
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.quote_file_lines_into_composer(
                                                                    &pq, lo, hi, &lq, window, cx,
                                                                );
                                                                this.active_modal = None;
                                                                cx.notify();
                                                            },
                                                        )),
                                                )
                                            })
                                            .when(can_edit, |r| {
                                                r.child(
                                                    Button::new("file-modal-edit")
                                                        .ghost()
                                                        .xsmall()
                                                        .label("Edit")
                                                        .tooltip("Edit this file inline")
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.enter_file_modal_edit_mode(
                                                                    window, cx,
                                                                );
                                                            },
                                                        )),
                                                )
                                            })
                                            .child(
                                                Button::new("file-modal-dock")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Dock")
                                                    .tooltip("Open in right-hand Files dock")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            let line = this
                                                                .file_modal_state()
                                                                .and_then(|m| m.file.highlight_line);
                                                            this.active_modal = None;
                                                            this.open_file_in_viewer(
                                                                path_dock.clone(),
                                                                line,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new("file-modal-copy-file")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Copy file")
                                                    .tooltip("Copy file object to clipboard for Finder / Slack")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.copy_file_to_finder_clipboard(
                                                                path_file_copy.clone(),
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new("file-modal-copy-path")
                                                    .ghost()
                                                    .xsmall()
                                                    .icon(IconName::Copy)
                                                    .tooltip("Copy relative path")
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            cx.write_to_clipboard(
                                                                ClipboardItem::new_string(
                                                                    path_copy.clone(),
                                                                ),
                                                            );
                                                            this.show_toast(
                                                                format!("Copied `{path_copy}`."),
                                                                None,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .when_some(ed_lbl.clone(), |r, ed| {
                                                r.child(
                                                    Button::new("file-modal-open-editor")
                                                        .ghost()
                                                        .xsmall()
                                                        .label(ed.clone())
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.open_project_file(
                                                                    path_ed.clone(),
                                                                    "editor",
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                )
                                            })
                                            .child(
                                                Button::new("file-modal-finder")
                                                    .ghost()
                                                    .xsmall()
                                                    .icon(IconName::FolderOpen)
                                                    .tooltip(super::workspace::REVEAL_IN_FILE_MANAGER_LABEL)
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.open_project_file(
                                                                path_finder.clone(),
                                                                "finder",
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                        })
                                        .when(editing, |row| {
                                            row.child(
                                                Button::new("file-modal-save")
                                                    .primary()
                                                    .xsmall()
                                                    .disabled(saving)
                                                    .label(if saving { "Saving…" } else { "Save (⌘S)" })
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.save_file_modal(window, cx);
                                                    })),
                                            )
                                            .child(
                                                Button::new("file-modal-cancel-edit")
                                                    .ghost()
                                                    .xsmall()
                                                    .label("Cancel")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        if let Some(m) = this.file_modal_state_mut()
                                                        {
                                                            m.editing = false;
                                                            m.error = None;
                                                        }
                                                        cx.notify();
                                                    })),
                                            )
                                        })
                                        .child(
                                            Button::new("file-modal-close")
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::Close)
                                                .tooltip("Close (Esc)")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.active_modal = None;
                                                    this.focus_composer(window, cx);
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                        .when_some(modal.error.clone(), |c, err| {
                            c.child(
                                div()
                                    .flex_shrink_0()
                                    .w_full()
                                    .px_3()
                                    .py_1p5()
                                    .bg(p.bad.opacity(0.12))
                                    .border_b_1()
                                    .border_color(p.bad.opacity(0.35))
                                    .text_xs()
                                    .text_color(p.bad)
                                    .child(err),
                            )
                        })
                        .child(if editing {
                            v_flex()
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .p_2p5()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_h_0()
                                        .w_full()
                                        .font_family(mono_font)
                                        .child(Textarea::new(&self.file_modal_editor).h_full()),
                                )
                                .into_any_element()
                        } else if viewed.is_binary {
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
                            {
                                let mut snap = self.file_modal_code_snapshot.borrow_mut();
                                snap.line_count = line_count;
                                snap.palette = Some(p);
                                snap.is_dark = is_dark;
                            }
                            v_flex()
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .w_full()
                                        .px_3()
                                        .py_1()
                                        .bg(p.surface_subtle.opacity(0.6))
                                        .border_b_1()
                                        .border_color(p.line.opacity(0.45))
                                        .text_size(px(10.5))
                                        .text_color(p.muted)
                                        .child("Click a line number to select · Shift+click to select a range to quote"),
                                )
                                .child(
                                    div()
                                        .relative()
                                        .flex_1()
                                        .min_h_0()
                                        .w_full()
                                        .py_1p5()
                                        .child(self.file_modal_code_view.clone())
                                        .vertical_scrollbar(
                                            self.file_modal_code_view.read(cx).scroll_handle(),
                                        ),
                                )
                                .into_any_element()
                        })
                    }),
            )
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
                        Tooltip::new("Drag to resize the Workspace Dock (double-click to reset)")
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
                                            .tooltip("Close Workspace Dock (Esc)")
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
            let path_copy = viewed.path.clone();
            let path_file_copy = viewed.path.clone();
            let path_edit_modal = viewed.path.clone();
            let path_ask = viewed.path.clone();
            let path_ed = viewed.path.clone();
            let path_finder = viewed.path.clone();
            let ed_lbl = self.effective_editor_label();
            let line_count = viewed.lines.len();
            let highlight_line = viewed.highlight_line;
            let sel_range = viewed.selected_range();
            let can_edit_inline = !viewed.is_binary && !viewed.truncated;
            let mono_font = crate::design::font::mono();
            if !viewed.is_binary {
                let mut snap = self.file_viewer_code_snapshot.borrow_mut();
                snap.line_count = line_count;
                snap.palette = Some(p);
                snap.is_dark = is_dark;
            }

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
                                            cx.notify();
                                        })),
                                )
                                .child({
                                    let chat_menu = cx.entity();
                                    let menu_path = viewed.path.clone();
                                    div()
                                        .id("file-viewer-path")
                                        .flex_1()
                                        .min_w_0()
                                        .font_family(mono_font)
                                        .text_size(px(11.5))
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.text)
                                        .truncate()
                                        .child(viewed.path.clone())
                                        .context_menu(move |menu, _, cx| {
                                            super::workspace::build_file_context_menu(
                                                menu,
                                                chat_menu.clone(),
                                                menu_path.clone(),
                                                cx,
                                            )
                                        })
                                })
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
                                .children(self.render_viewed_file_doc_toggle(cx))
                                .when_some(sel_range, |row, (lo, hi)| {
                                    let lbl = if lo == hi {
                                        format!("Quote L{lo}")
                                    } else {
                                        format!("Quote L{lo}–L{hi}")
                                    };
                                    row.child(
                                        Button::new("file-viewer-quote-range")
                                            .primary()
                                            .xsmall()
                                            .icon(IconName::MessageSquareDiff)
                                            .label(lbl)
                                            .tooltip("Quote selected lines into composer (Shift+click line numbers for a range)")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                let Some((pq, lq)) = this
                                                    .viewed_file
                                                    .as_ref()
                                                    .map(|v| (v.path.clone(), v.lines.clone()))
                                                else {
                                                    return;
                                                };
                                                this.quote_file_lines_into_composer(
                                                    &pq, lo, hi, &lq, window, cx,
                                                );
                                            })),
                                    )
                                })
                                .when(sel_range.is_none(), |row| {
                                    row.child(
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
                                })
                                .when(can_edit_inline, |row| {
                                    row.child(
                                        Button::new("file-viewer-inline-edit")
                                            .ghost()
                                            .xsmall()
                                            .label("Edit")
                                            .tooltip("Open inline editor dialog for this file")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.open_file_in_modal_with_edit(
                                                    path_edit_modal.clone(),
                                                    highlight_line,
                                                    true,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("file-viewer-copy-file")
                                        .ghost()
                                        .xsmall()
                                        .label("Copy file")
                                        .tooltip("Copy file object to clipboard for Finder / Slack")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.copy_file_to_finder_clipboard(
                                                path_file_copy.clone(),
                                                cx,
                                            );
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
                                        .tooltip(super::workspace::REVEAL_IN_FILE_MANAGER_LABEL)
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
                .child(if let Some(doc) = self.render_viewed_file_doc_preview(p, is_dark) {
                    doc
                } else if viewed.is_binary {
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
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(
                            div()
                                .relative()
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .py_1p5()
                                .child(self.file_viewer_code_view.clone())
                                .vertical_scrollbar(
                                    self.file_viewer_code_view.read(cx).scroll_handle(),
                                ),
                        )
                        .when(viewed.truncated, |col| {
                            col.child(
                                div()
                                    .flex_shrink_0()
                                    .px_3()
                                    .py_1p5()
                                    .border_t_1()
                                    .border_color(p.line.opacity(0.5))
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("File truncated at 512 KiB for fast preview."),
                            )
                        })
                        .into_any_element()
                })
                .into_any_element();
        }

        // Virtualized file browser tree/list view
        let matches: Vec<String> = if query.is_empty() {
            self.workspace_files.clone()
        } else {
            self.workspace_files
                .iter()
                .filter(|f| f.to_lowercase().contains(&query))
                .cloned()
                .collect()
        };
        let total = self.workspace_files.len();
        let has_matches = !matches.is_empty();
        if has_matches {
            let mut snap = self.file_tree_snapshot.borrow_mut();
            snap.paths = matches;
            snap.dirty_paths = dirty_paths.into_iter().map(str::to_string).collect();
            snap.palette = Some(p);
        }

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
            .child(if has_matches {
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .p_1p5()
                    .child(self.file_tree_view.clone())
                    .vertical_scrollbar(self.file_tree_view.read(cx).scroll_handle())
                    .into_any_element()
            } else {
                div()
                    .px_3()
                    .py_4()
                    .text_xs()
                    .text_color(p.muted)
                    .child(if total == 0 {
                        "No workspace files indexed yet."
                    } else {
                        "No files match that filter."
                    })
                    .into_any_element()
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn line_range_selection_and_quote_chip_work_in_both_directions() {
        let mut vf = ViewedFile::from_preview(
            "src/lib.rs".into(),
            vec![
                "line 1".into(),
                "line 2".into(),
                "line 3".into(),
                "line 4".into(),
            ],
            false,
            false,
            28,
            None,
        );
        vf.select_line(3, false);
        assert_eq!(vf.selected_range(), Some((3, 3)));
        vf.select_line(1, true);
        assert_eq!(vf.selected_range(), Some((1, 3)));

        let q = side_chat::AssistantQuote::from_file_lines(7, &vf.path, 3, 1, &vf.lines);
        assert_eq!(q.label, "src/lib.rs:1-3");
        assert!(q.excerpt.contains("`@src/lib.rs:1-3`"));
        assert!(q.excerpt.contains("line 1\nline 2\nline 3"));
    }
}
