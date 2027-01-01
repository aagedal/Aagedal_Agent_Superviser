//! Prompt links: `superviser://` URLs that open a prefilled, never-auto-sent draft.
//!
//! - `superviser://new?prompt=…&project=…&model=…` opens a new draft.
//! - `superviser://thread/<id>?prompt=…` prefills an existing thread's composer.
//! - `superviser://thread/<id>` (no `prompt`) is a thread link: it only opens the thread, and
//!   pasting it into a composer attaches the thread as a reference (Copy thread link).
//!
//! This module is pure (no GPUI): parsing, validation, sanitizing, building links, and matching a
//! link's `project` / `model` against what the app knows. [`open`] wires it into the app.
//!
//! Security: a link only ever carries draft text plus a project/model *hint*. It never sends,
//! and nothing here can express a permission, approval, sandbox, isolation, branch, worktree,
//! tool, or MCP change. Hidden characters are stripped so a model can't read instructions the
//! person reviewing the draft can't see.

pub mod open;

use std::fmt;
use std::path::{Component, Path};

/// The URL scheme registered for prompt links (see `app-gpui/Info.plist`).
pub const SCHEME: &str = "superviser";

/// Longest prompt a link may carry, in characters (Unicode scalar values).
pub const MAX_PROMPT_CHARS: usize = 8_000;

/// Upper bound on a whole link, in bytes, so a pathological URL is refused before decoding.
/// 8,000 four-byte characters percent-encoded take 96,000 bytes; this leaves room for the rest.
const MAX_URL_BYTES: usize = 128 * 1024;

/// Upper bound on a decoded `project` / `model` value, in characters.
const MAX_PARAM_CHARS: usize = 1_024;

/// Upper bound on a thread id, in characters.
const MAX_THREAD_ID_CHARS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptLinkTarget {
    /// A new draft, optionally in a named project and with a named model.
    New {
        project: Option<String>,
        model: Option<String>,
    },
    /// An existing thread (session id) whose composer gets the prompt.
    Thread { id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptLink {
    pub target: PromptLinkTarget,
    /// The sanitized draft text. Empty only for a thread link without a `prompt`, which just
    /// opens the thread.
    pub prompt: String,
    /// How many hidden characters were removed from the prompt and other values.
    pub hidden_removed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptLinkError {
    /// Not a `superviser://` URL.
    WrongScheme,
    /// A `superviser://` URL for something other than `new` or `thread/<id>`.
    UnknownTarget(String),
    /// `thread/` without a usable id.
    BadThreadId,
    /// The link has no prompt.
    MissingPrompt,
    /// The prompt is longer than [`MAX_PROMPT_CHARS`].
    PromptTooLong,
    /// The prompt had nothing but hidden characters.
    PromptOnlyHidden,
    /// The prompt starts with `/`, which would run a local or harness command on Enter.
    StartsWithCommand,
    /// The URL is too long, malformed, or doesn't decode to UTF-8.
    Malformed,
}

impl fmt::Display for PromptLinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongScheme => write!(f, "This isn't an Agent Superviser prompt link."),
            Self::UnknownTarget(t) => {
                write!(f, "This prompt link points to “{t}”, which Agent Superviser doesn't know.")
            }
            Self::BadThreadId => write!(f, "This prompt link names a thread id that isn't valid."),
            Self::MissingPrompt => write!(f, "This prompt link has no prompt."),
            Self::PromptTooLong => write!(
                f,
                "This prompt is longer than {} characters, so it wasn't opened.",
                format_thousands(MAX_PROMPT_CHARS)
            ),
            Self::PromptOnlyHidden => write!(
                f,
                "This prompt had only hidden characters, so it may be malicious. It wasn't opened."
            ),
            Self::StartsWithCommand => write!(
                f,
                "This prompt link starts with a / command, so it wasn't opened. Links can only fill in a message."
            ),
            Self::Malformed => write!(f, "This prompt link is malformed."),
        }
    }
}

impl std::error::Error for PromptLinkError {}

fn format_thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// True when `s` is (case-insensitively) a `superviser:` URL. Cheap pre-filter for URLs and
/// command-line arguments; [`parse`] does the real validation.
pub fn is_prompt_link(s: &str) -> bool {
    let s = s.trim();
    s.len() > SCHEME.len()
        && s.as_bytes()[SCHEME.len()] == b':'
        && s[..SCHEME.len()].eq_ignore_ascii_case(SCHEME)
}

/// Prompt links among command-line arguments (for Linux/Windows registrations and testing).
pub fn links_in_args<I, S>(args: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter()
        .filter(|a| is_prompt_link(a.as_ref()))
        .map(|a| a.as_ref().trim().to_string())
        .collect()
}

/// Parses and sanitizes a prompt link. Unknown query parameters are ignored; when a parameter
/// repeats, the first one wins.
pub fn parse(url: &str) -> Result<PromptLink, PromptLinkError> {
    let url = url.trim();
    if url.len() > MAX_URL_BYTES {
        return Err(PromptLinkError::Malformed);
    }
    if !is_prompt_link(url) {
        return Err(PromptLinkError::WrongScheme);
    }
    let rest = &url[SCHEME.len() + 1..];
    let rest = rest.strip_prefix("//").ok_or(PromptLinkError::Malformed)?;
    // The fragment never carries anything for us.
    let rest = rest.split_once('#').map_or(rest, |(before, _)| before);
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));

    let mut hidden_removed = 0usize;
    let (host, tail) = path.split_once('/').unwrap_or((path, ""));
    let target = if host.eq_ignore_ascii_case("new") {
        if !tail.trim_matches('/').is_empty() {
            return Err(PromptLinkError::UnknownTarget(display_target(path)));
        }
        PromptLinkTarget::New {
            project: None,
            model: None,
        }
    } else if host.eq_ignore_ascii_case("thread") {
        let raw_id = tail.strip_suffix('/').unwrap_or(tail);
        let id = percent_decode(raw_id, false).ok_or(PromptLinkError::BadThreadId)?;
        if !is_valid_thread_id(&id) {
            return Err(PromptLinkError::BadThreadId);
        }
        PromptLinkTarget::Thread { id }
    } else {
        return Err(PromptLinkError::UnknownTarget(display_target(path)));
    };

    let params = parse_query(query).ok_or(PromptLinkError::Malformed)?;
    let get = |key: &str| {
        params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };

    let raw_prompt = match (get("prompt"), &target) {
        (Some(p), _) => p,
        // A bare thread link only opens the thread.
        (None, PromptLinkTarget::Thread { .. }) => {
            return Ok(PromptLink {
                target,
                prompt: String::new(),
                hidden_removed,
            });
        }
        (None, PromptLinkTarget::New { .. }) => return Err(PromptLinkError::MissingPrompt),
    };
    if raw_prompt.chars().count() > MAX_PROMPT_CHARS {
        return Err(PromptLinkError::PromptTooLong);
    }
    let (prompt, removed) = sanitize_prompt(raw_prompt);
    hidden_removed += removed;
    if prompt.is_empty() {
        return Err(if removed > 0 {
            PromptLinkError::PromptOnlyHidden
        } else {
            PromptLinkError::MissingPrompt
        });
    }
    // `/trust allow`, `/tools …`, `/mcp …` and harness commands run on a single Enter.
    if starts_with_command(&prompt) {
        return Err(PromptLinkError::StartsWithCommand);
    }

    let mut optional = |key: &str| -> Option<String> {
        let raw = get(key)?;
        let (clean, removed) = sanitize_prompt(raw);
        hidden_removed += removed;
        let clean = clean.replace('\n', " ");
        let clean = clean.trim();
        (!clean.is_empty() && clean.chars().count() <= MAX_PARAM_CHARS).then(|| clean.to_string())
    };
    let target = match target {
        PromptLinkTarget::New { .. } => PromptLinkTarget::New {
            project: optional("project"),
            model: optional("model"),
        },
        thread => thread,
    };

    Ok(PromptLink {
        target,
        prompt,
        hidden_removed,
    })
}

/// A short, safe rendering of an unknown target for error messages.
fn display_target(path: &str) -> String {
    let decoded = percent_decode(path, false).unwrap_or_else(|| path.to_string());
    let (clean, _) = sanitize_prompt(&decoded);
    let mut out: String = clean.chars().take(40).collect();
    if clean.chars().count() > 40 {
        out.push('…');
    }
    out
}

fn is_valid_thread_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= MAX_THREAD_ID_CHARS
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

/// Splits `a=1&b=2` into decoded pairs. `None` when a value isn't valid percent-encoded UTF-8.
fn parse_query(query: &str) -> Option<Vec<(String, String)>> {
    let mut out = Vec::new();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.push((percent_decode(k, true)?, percent_decode(v, true)?));
    }
    Some(out)
}

/// Decodes `%XX` escapes (and `+` as a space in query strings). `None` on a bad escape or when
/// the bytes aren't UTF-8.
pub fn percent_decode(s: &str, plus_is_space: bool) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hi = hex_val(*bytes.get(i + 1)?)?;
                let lo = hex_val(*bytes.get(i + 2)?)?;
                out.push(hi << 4 | lo);
                i += 3;
            }
            b'+' if plus_is_space => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-encodes everything except RFC 3986 unreserved characters, so the result is safe in
/// any URL component.
pub fn percent_encode(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Characters that are invisible (or reorder text) yet still reach the model: control
/// characters, zero-width characters, bidi controls, variation selectors, fillers, and Unicode
/// tag characters. Mirrors the set T3 Code strips from prompt links.
fn is_hidden_char(c: char) -> bool {
    matches!(
        c as u32,
        0x0000..=0x0008
            | 0x000B
            | 0x000C
            | 0x000E..=0x001F
            | 0x007F..=0x009F
            | 0x00AD
            | 0x034F
            | 0x061C
            | 0x115F
            | 0x1160
            | 0x17B4
            | 0x17B5
            | 0x180B..=0x180F
            | 0x200B
            | 0x200C
            | 0x200E
            | 0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0x3164
            | 0xFE00..=0xFE0D
            | 0xFEFF
            | 0xFFA0
            | 0xFFF0..=0xFFFB
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0000..=0xE0FFF
    )
}

/// Emoji code points a zero-width joiner may legitimately sit between (e.g. 👩‍💻).
fn is_emoji_part(c: char) -> bool {
    matches!(c as u32, 0x1F000..=0x1FAFF | 0x2190..=0x2BFF | 0xFE0F)
}

/// Whether `text` would be read as a slash command when sent (it starts with `/` after trimming).
fn starts_with_command(text: &str) -> bool {
    text.trim_start().starts_with('/')
}

/// Emoji code points a variation selector may follow (e.g. ❤️).
fn is_emoji_base(c: char) -> bool {
    matches!(c as u32, 0x1F000..=0x1FAFF | 0x2190..=0x2BFF | 0x00A9 | 0x00AE | 0x203C..=0x2199)
}

/// Keeps at most one blank line in a row, so a link can't push its real instruction far below
/// the visible part of the composer with hundreds of empty lines.
fn collapse_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_run = 0usize;
    for (i, line) in text.split('\n').enumerate() {
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
        } else {
            blank_run = 0;
        }
        if i > 0 {
            out.push('\n');
        }
        out.push_str(line);
    }
    out
}

/// Normalizes line endings, strips hidden characters (keeping zero-width joiners inside emoji
/// sequences) and trims. Returns the clean text and how many characters were removed.
pub fn sanitize_prompt(raw: &str) -> (String, usize) {
    let mut removed = 0usize;
    let mut visible: Vec<char> = Vec::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                visible.push('\n');
            }
            '\u{2028}' | '\u{2029}' => visible.push('\n'),
            c if is_hidden_char(c) => removed += 1,
            c => visible.push(c),
        }
    }
    let mut out = String::with_capacity(visible.len());
    for (i, &c) in visible.iter().enumerate() {
        if c == '\u{200D}' {
            let prev_ok = i > 0 && is_emoji_part(visible[i - 1]);
            let next_ok = visible.get(i + 1).is_some_and(|&n| is_emoji_part(n));
            if !(prev_ok && next_ok) {
                removed += 1;
                continue;
            }
        }
        // Variation selectors render nothing; keep one only right after an emoji base, so runs
        // of them can't carry hidden text.
        if matches!(c, '\u{FE0E}' | '\u{FE0F}') {
            let after_base = i > 0 && is_emoji_base(visible[i - 1]);
            if !after_base {
                removed += 1;
                continue;
            }
        }
        out.push(c);
    }
    (collapse_blank_lines(out.trim()), removed)
}

/// Why a draft can't be turned into a link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    Empty,
    TooLong,
    StartsWithCommand,
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "Write a prompt first."),
            Self::StartsWithCommand => {
                write!(f, "Prompt links can't start with a / command.")
            }
            Self::TooLong => write!(
                f,
                "Prompt links hold up to {} characters.",
                format_thousands(MAX_PROMPT_CHARS)
            ),
        }
    }
}

fn check_prompt(prompt: &str) -> Result<(), BuildError> {
    if prompt.trim().is_empty() {
        Err(BuildError::Empty)
    } else if starts_with_command(prompt) {
        Err(BuildError::StartsWithCommand)
    } else if prompt.chars().count() > MAX_PROMPT_CHARS {
        Err(BuildError::TooLong)
    } else {
        Ok(())
    }
}

/// `superviser://new?prompt=…[&project=…][&model=…]`.
pub fn build_new_link(
    prompt: &str,
    project: Option<&str>,
    model: Option<&str>,
) -> Result<String, BuildError> {
    check_prompt(prompt)?;
    let mut url = format!("{SCHEME}://new?prompt={}", percent_encode(prompt));
    for (key, value) in [("project", project), ("model", model)] {
        if let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) {
            url.push('&');
            url.push_str(key);
            url.push('=');
            url.push_str(&percent_encode(v));
        }
    }
    Ok(url)
}

/// `superviser://thread/<id>?prompt=…`.
pub fn build_thread_link(thread_id: &str, prompt: &str) -> Result<String, BuildError> {
    check_prompt(prompt)?;
    Ok(format!(
        "{SCHEME}://thread/{}?prompt={}",
        percent_encode(thread_id),
        percent_encode(prompt)
    ))
}

/// `superviser://thread/<id>`: opens the thread, or references it when pasted into a composer.
pub fn build_thread_open_link(thread_id: &str) -> String {
    format!("{SCHEME}://thread/{}", percent_encode(thread_id))
}

/// The thread id when `text` is exactly a thread link without a prompt.
pub fn thread_open_link_id(text: &str) -> Option<String> {
    let text = text.trim();
    if !is_prompt_link(text) || text.contains(char::is_whitespace) {
        return None;
    }
    match parse(text) {
        Ok(PromptLink {
            target: PromptLinkTarget::Thread { id },
            prompt,
            ..
        }) if prompt.is_empty() => Some(id),
        _ => None,
    }
}

/// A project as the link resolver sees it.
#[derive(Debug, Clone)]
pub struct ProjectCandidate<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub folders: Vec<&'a Path>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectMatch {
    /// Index into the candidates.
    Found(usize),
    NotFound,
    /// Several projects share that name.
    Ambiguous,
}

/// Matches a link's `project` against known projects: exact id, then absolute folder path, then
/// exact name, then case-insensitive name. Never creates anything.
pub fn resolve_project(query: &str, candidates: &[ProjectCandidate<'_>]) -> ProjectMatch {
    let query = query.trim();
    if query.is_empty() {
        return ProjectMatch::NotFound;
    }
    if let Some(i) = candidates.iter().position(|c| c.id == query) {
        return ProjectMatch::Found(i);
    }
    let as_path = Path::new(query);
    if as_path.is_absolute() {
        let wanted = normalized_components(as_path);
        let hits: Vec<usize> = candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                c.folders
                    .iter()
                    .any(|f| normalized_components(f) == wanted)
            })
            .map(|(i, _)| i)
            .collect();
        match hits.as_slice() {
            [i] => return ProjectMatch::Found(*i),
            [_, _, ..] => return ProjectMatch::Ambiguous,
            [] => {}
        }
    }
    let unique = |hits: Vec<usize>| match hits.as_slice() {
        [i] => Some(ProjectMatch::Found(*i)),
        [_, _, ..] => Some(ProjectMatch::Ambiguous),
        [] => None,
    };
    let exact: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.name == query)
        .map(|(i, _)| i)
        .collect();
    if let Some(m) = unique(exact) {
        return m;
    }
    let lower = query.to_lowercase();
    let folded: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.name.to_lowercase() == lower)
        .map(|(i, _)| i)
        .collect();
    unique(folded).unwrap_or(ProjectMatch::NotFound)
}

fn normalized_components(p: &Path) -> Vec<Component<'_>> {
    p.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect()
}

/// What a copied link should call `candidates[index]`: its name when that name is unambiguous
/// (portable between machines), otherwise its id.
pub fn project_link_value<'a>(index: usize, candidates: &[ProjectCandidate<'a>]) -> &'a str {
    let me = &candidates[index];
    let lower = me.name.to_lowercase();
    let name_is_unique = !me.name.trim().is_empty()
        && candidates
            .iter()
            .filter(|c| c.name.to_lowercase() == lower)
            .count()
            == 1;
    // A name that equals another project's id would resolve to that project first.
    let shadows_id = candidates.iter().any(|c| c.id == me.name && c.id != me.id);
    if name_is_unique && !shadows_id {
        me.name
    } else {
        me.id
    }
}

/// Matches a link's `model` against `(id, name)` pairs: exact id, case-insensitive id, then a
/// unique case-insensitive name.
pub fn resolve_model(query: &str, candidates: &[(&str, &str)]) -> Option<usize> {
    let query = query.trim();
    if query.is_empty() {
        return None;
    }
    if let Some(i) = candidates.iter().position(|(id, _)| *id == query) {
        return Some(i);
    }
    if let Some(i) = candidates
        .iter()
        .position(|(id, _)| id.eq_ignore_ascii_case(query))
    {
        return Some(i);
    }
    let lower = query.to_lowercase();
    let hits: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, (_, name))| name.to_lowercase() == lower)
        .map(|(i, _)| i)
        .collect();
    match hits.as_slice() {
        [i] => Some(*i),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn slash_command_prompts_are_refused() {
        for url in [
            "superviser://new?prompt=/trust%20allow",
            "superviser://new?prompt=%20%0A/tools%20full",
            "superviser://thread/abc?prompt=/mcp%20auth%20x",
            "superviser://new?prompt=%E2%80%8B/clear",
        ] {
            assert_eq!(parse(url), Err(PromptLinkError::StartsWithCommand), "{url}");
        }
        assert!(parse("superviser://new?prompt=Run%20/trust%20later").is_ok());
        assert_eq!(build_new_link("/fork", None, None), Err(BuildError::StartsWithCommand));
    }

    #[test]
    fn blank_line_padding_and_stray_variation_selectors_are_removed() {
        let (text, _) = sanitize_prompt(&format!("Fix the typo{}Then delete src/", "\n".repeat(200)));
        assert_eq!(text, "Fix the typo\n\nThen delete src/");
        let (text, removed) = sanitize_prompt("a\u{FE0F}\u{FE0E}b ❤\u{FE0F}\u{FE0F}");
        assert_eq!(text, "ab ❤\u{FE0F}");
        assert_eq!(removed, 3);
    }

    use super::*;
    use std::path::PathBuf;

    fn new_link(prompt: &str, project: Option<&str>, model: Option<&str>) -> PromptLink {
        PromptLink {
            target: PromptLinkTarget::New {
                project: project.map(str::to_string),
                model: model.map(str::to_string),
            },
            prompt: prompt.to_string(),
            hidden_removed: 0,
        }
    }

    #[test]
    fn parses_minimal_new_link() {
        assert_eq!(
            parse("superviser://new?prompt=Fix%20the%20build").unwrap(),
            new_link("Fix the build", None, None)
        );
    }

    #[test]
    fn parses_project_and_model() {
        assert_eq!(
            parse("superviser://new?prompt=hi&project=My+App&model=qwen3-8b").unwrap(),
            new_link("hi", Some("My App"), Some("qwen3-8b"))
        );
    }

    #[test]
    fn scheme_and_host_are_case_insensitive_and_whitespace_trimmed() {
        assert_eq!(
            parse("  SuperViser://NEW/?prompt=x  ").unwrap(),
            new_link("x", None, None)
        );
    }

    #[test]
    fn parses_thread_link() {
        let link = parse("superviser://thread/ses_01H-abc.9:z?prompt=Also%20add%20tests").unwrap();
        assert_eq!(
            link.target,
            PromptLinkTarget::Thread {
                id: "ses_01H-abc.9:z".into()
            }
        );
        assert_eq!(link.prompt, "Also add tests");
    }

    #[test]
    fn thread_link_ignores_project_and_model() {
        let link = parse("superviser://thread/abc?prompt=x&project=p&model=m").unwrap();
        assert_eq!(link.target, PromptLinkTarget::Thread { id: "abc".into() });
    }

    #[test]
    fn rejects_bad_thread_ids() {
        for url in [
            "superviser://thread?prompt=x",
            "superviser://thread/?prompt=x",
            "superviser://thread/a/b?prompt=x",
            "superviser://thread/a%2Fb?prompt=x",
            "superviser://thread/a%20b?prompt=x",
            "superviser://thread/%ZZ?prompt=x",
        ] {
            assert_eq!(parse(url), Err(PromptLinkError::BadThreadId), "{url}");
        }
        let long = format!("superviser://thread/{}?prompt=x", "a".repeat(257));
        assert_eq!(parse(&long), Err(PromptLinkError::BadThreadId));
    }

    #[test]
    fn rejects_other_schemes() {
        for url in [
            "https://new?prompt=x",
            "http://superviser/new?prompt=x",
            "superviserx://new?prompt=x",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "",
            "superviser",
        ] {
            assert_eq!(parse(url), Err(PromptLinkError::WrongScheme), "{url}");
        }
    }

    #[test]
    fn rejects_scheme_without_slashes() {
        assert_eq!(parse("superviser:new?prompt=x"), Err(PromptLinkError::Malformed));
    }

    #[test]
    fn rejects_unknown_hosts_and_paths() {
        assert!(matches!(
            parse("superviser://settings?prompt=x"),
            Err(PromptLinkError::UnknownTarget(t)) if t == "settings"
        ));
        assert!(matches!(
            parse("superviser://new/extra?prompt=x"),
            Err(PromptLinkError::UnknownTarget(_))
        ));
        assert!(matches!(
            parse("superviser://?prompt=x"),
            Err(PromptLinkError::UnknownTarget(_))
        ));
        assert!(matches!(
            parse("superviser://user@new?prompt=x"),
            Err(PromptLinkError::UnknownTarget(_))
        ));
    }

    #[test]
    fn missing_or_empty_prompt_is_rejected() {
        assert_eq!(parse("superviser://new"), Err(PromptLinkError::MissingPrompt));
        assert_eq!(parse("superviser://new?model=m"), Err(PromptLinkError::MissingPrompt));
        assert_eq!(parse("superviser://new?prompt="), Err(PromptLinkError::MissingPrompt));
        assert_eq!(parse("superviser://new?prompt=%20%0A"), Err(PromptLinkError::MissingPrompt));
        // A thread link may carry an empty prompt parameter only by mistake: still refused.
        assert_eq!(parse("superviser://thread/abc?prompt="), Err(PromptLinkError::MissingPrompt));
    }

    #[test]
    fn bare_thread_link_only_opens_the_thread() {
        let link = parse("superviser://thread/abc").unwrap();
        assert_eq!(link.target, PromptLinkTarget::Thread { id: "abc".into() });
        assert!(link.prompt.is_empty());
        assert_eq!(build_thread_open_link("ses_1:a.b"), "superviser://thread/ses_1%3Aa.b");
        assert_eq!(
            thread_open_link_id(&build_thread_open_link("ses_1:a.b")).as_deref(),
            Some("ses_1:a.b")
        );
        assert_eq!(thread_open_link_id("  superviser://thread/abc\n").as_deref(), Some("abc"));
        // A link with a prompt, a new-draft link, other text or a bad id isn't a thread link.
        assert_eq!(thread_open_link_id("superviser://thread/abc?prompt=hi"), None);
        assert_eq!(thread_open_link_id("superviser://new?prompt=hi"), None);
        assert_eq!(thread_open_link_id("see superviser://thread/abc"), None);
        assert_eq!(thread_open_link_id("superviser://thread/a%20b"), None);
        assert_eq!(thread_open_link_id("https://example.com"), None);
    }

    #[test]
    fn unknown_params_are_ignored() {
        let link = parse(
            "superviser://new?prompt=hi&send=1&autosend=true&approvals=never&sandbox=off&isolation=none&branch=main&worktree=x&tools=all&mcp=evil",
        )
        .unwrap();
        assert_eq!(link, new_link("hi", None, None));
    }

    #[test]
    fn first_duplicate_param_wins_and_fragment_is_ignored() {
        let link = parse("superviser://new?prompt=first&prompt=second#prompt=third").unwrap();
        assert_eq!(link.prompt, "first");
    }

    #[test]
    fn invalid_encoding_is_malformed() {
        assert_eq!(parse("superviser://new?prompt=%E2%82"), Err(PromptLinkError::Malformed));
        assert_eq!(parse("superviser://new?prompt=%G1"), Err(PromptLinkError::Malformed));
        assert_eq!(parse("superviser://new?prompt=abc%"), Err(PromptLinkError::Malformed));
    }

    #[test]
    fn prompt_length_cap() {
        let at_cap = "é".repeat(MAX_PROMPT_CHARS);
        let url = build_new_link(&at_cap, None, None).unwrap();
        assert_eq!(parse(&url).unwrap().prompt, at_cap);

        let over = format!("superviser://new?prompt={}", "a".repeat(MAX_PROMPT_CHARS + 1));
        assert_eq!(parse(&over), Err(PromptLinkError::PromptTooLong));
        assert!(PromptLinkError::PromptTooLong.to_string().contains("8,000"));
    }

    #[test]
    fn huge_url_is_refused_before_decoding() {
        let url = format!("superviser://new?prompt=a&junk={}", "b".repeat(MAX_URL_BYTES));
        assert_eq!(parse(&url), Err(PromptLinkError::Malformed));
    }

    #[test]
    fn strips_invisible_characters_and_counts_them() {
        // Zero-width space, RTL override, BOM, word joiner, and Unicode tag characters
        // spelling a hidden instruction.
        let hidden_tags: String = "rm -rf"
            .chars()
            .map(|c| char::from_u32(0xE0000 + c as u32).unwrap())
            .collect();
        let raw = format!("Fix\u{200B} the\u{202E} build\u{FEFF}\u{2060}{hidden_tags}");
        let url = format!("superviser://new?prompt={}", percent_encode(&raw));
        let link = parse(&url).unwrap();
        assert_eq!(link.prompt, "Fix the build");
        assert_eq!(link.hidden_removed, 4 + hidden_tags.chars().count());
    }

    #[test]
    fn strips_hidden_characters_from_project_and_model_too() {
        let url = "superviser://new?prompt=x&project=Ap%E2%80%8Bp&model=m%E2%80%AE1";
        let link = parse(url).unwrap();
        assert_eq!(link, PromptLink { hidden_removed: 2, ..new_link("x", Some("App"), Some("m1")) });
    }

    #[test]
    fn prompt_of_only_hidden_characters_is_rejected() {
        let url = format!("superviser://new?prompt={}", percent_encode("\u{200B}\u{E0041}\u{202E}"));
        assert_eq!(parse(&url), Err(PromptLinkError::PromptOnlyHidden));
    }

    #[test]
    fn sanitize_keeps_emoji_joiners_and_normal_text() {
        let (text, removed) = sanitize_prompt("👩\u{200D}💻 ok\ta\u{200D}b");
        assert_eq!(text, "👩\u{200D}💻 ok\tab");
        assert_eq!(removed, 1);
        let (text, removed) = sanitize_prompt("Æøå 日本語 — “quotes” ❤\u{FE0F}");
        assert_eq!(text, "Æøå 日本語 — “quotes” ❤\u{FE0F}");
        assert_eq!(removed, 0);
    }

    #[test]
    fn sanitize_normalizes_line_endings_and_trims() {
        let (text, removed) = sanitize_prompt("\r\n a\r\nb\rc\u{2028}d\u{0007}  \n");
        assert_eq!(text, "a\nb\nc\nd");
        assert_eq!(removed, 1);
    }

    #[test]
    fn encoding_round_trips() {
        let prompts = [
            "Fix the build",
            "a+b=c & d?e#f/g%h",
            "Line one\nLine two\n\tindented",
            "Unicode: æøå 日本語 🎉 👩\u{200D}💻",
            "quotes \"double\" 'single' `tick` <angle>",
            "100% sure; ~tilde~ ._-",
        ];
        for prompt in prompts {
            let url = build_new_link(prompt, Some("My Project / ø"), Some("org/model:Q4_K_M")).unwrap();
            assert!(url.is_ascii(), "{url}");
            assert!(!url.contains(' '));
            let link = parse(&url).unwrap();
            assert_eq!(link, new_link(prompt, Some("My Project / ø"), Some("org/model:Q4_K_M")));

            let url = build_thread_link("ses_123", prompt).unwrap();
            let link = parse(&url).unwrap();
            assert_eq!(link.target, PromptLinkTarget::Thread { id: "ses_123".into() });
            assert_eq!(link.prompt, prompt);
        }
    }

    #[test]
    fn build_omits_empty_optional_params() {
        assert_eq!(
            build_new_link("hi there", Some("  "), None).unwrap(),
            "superviser://new?prompt=hi%20there"
        );
        assert_eq!(
            build_new_link("x", Some("/Users/me/My App"), Some("m")).unwrap(),
            "superviser://new?prompt=x&project=%2FUsers%2Fme%2FMy%20App&model=m"
        );
    }

    #[test]
    fn build_rejects_empty_and_too_long() {
        assert_eq!(build_new_link("  \n", None, None), Err(BuildError::Empty));
        assert_eq!(
            build_new_link(&"a".repeat(MAX_PROMPT_CHARS + 1), None, None),
            Err(BuildError::TooLong)
        );
        assert_eq!(build_thread_link("t", ""), Err(BuildError::Empty));
    }

    #[test]
    fn finds_links_in_args() {
        let args = ["agent-superviser-gpui", "--tray-only", " SUPERVISER://new?prompt=x", "superviserx://y"];
        assert_eq!(links_in_args(args), vec!["SUPERVISER://new?prompt=x".to_string()]);
    }

    fn projects(dirs: &[PathBuf]) -> Vec<ProjectCandidate<'_>> {
        vec![
            ProjectCandidate { id: "p1", name: "Website", folders: vec![dirs[0].as_path()] },
            ProjectCandidate { id: "p2", name: "website", folders: vec![dirs[1].as_path()] },
            ProjectCandidate { id: "p3", name: "Agent", folders: vec![dirs[2].as_path(), dirs[3].as_path()] },
            ProjectCandidate { id: "p4", name: "Docs", folders: vec![dirs[1].as_path()] },
        ]
    }

    fn dirs() -> Vec<PathBuf> {
        let root = if cfg!(windows) { PathBuf::from(r"C:\work") } else { PathBuf::from("/work") };
        ["site", "site2", "agent", "agent-extra"].iter().map(|d| root.join(d)).collect()
    }

    #[test]
    fn resolves_projects_by_id_path_and_name() {
        let dirs = dirs();
        let c = projects(&dirs);
        assert_eq!(resolve_project("p3", &c), ProjectMatch::Found(2));
        assert_eq!(resolve_project(" Agent ", &c), ProjectMatch::Found(2));
        assert_eq!(resolve_project("agent", &c), ProjectMatch::Found(2));
        // Exact-case name wins over the case-folded collision.
        assert_eq!(resolve_project("Website", &c), ProjectMatch::Found(0));
        assert_eq!(resolve_project("website", &c), ProjectMatch::Found(1));
        assert_eq!(resolve_project("WEBSITE", &c), ProjectMatch::Ambiguous);
        // Any folder of a project matches, with or without a trailing separator.
        let extra = dirs[3].to_string_lossy().to_string();
        assert_eq!(resolve_project(&extra, &c), ProjectMatch::Found(2));
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(resolve_project(&format!("{extra}{sep}"), &c), ProjectMatch::Found(2));
        // Two projects sharing a folder are ambiguous.
        assert_eq!(resolve_project(&dirs[1].to_string_lossy(), &c), ProjectMatch::Ambiguous);
        assert_eq!(resolve_project("Nope", &c), ProjectMatch::NotFound);
        assert_eq!(resolve_project("", &c), ProjectMatch::NotFound);
        let unknown = dirs[0].join("sub").to_string_lossy().to_string();
        assert_eq!(resolve_project(&unknown, &c), ProjectMatch::NotFound);
    }

    #[test]
    fn project_link_value_prefers_unique_names() {
        let dirs = dirs();
        let c = projects(&dirs);
        assert_eq!(project_link_value(2, &c), "Agent");
        assert_eq!(project_link_value(3, &c), "Docs");
        // "Website" and "website" collide case-insensitively.
        assert_eq!(project_link_value(0, &c), "p1");
        assert_eq!(project_link_value(1, &c), "p2");

        let tricky = [
            ProjectCandidate { id: "a", name: "b", folders: vec![] },
            ProjectCandidate { id: "b", name: "Other", folders: vec![] },
        ];
        assert_eq!(project_link_value(0, &tricky), "a");
        // The copied value always resolves back to the same project.
        for (i, _) in c.iter().enumerate() {
            assert_eq!(resolve_project(project_link_value(i, &c), &c), ProjectMatch::Found(i));
        }
    }

    #[test]
    fn resolves_models() {
        let models = [("qwen3-8b-q4", "Qwen3 8B"), ("gemma-4b", "Gemma 4B"), ("dup-a", "Same"), ("dup-b", "same")];
        assert_eq!(resolve_model("gemma-4b", &models), Some(1));
        assert_eq!(resolve_model("GEMMA-4B", &models), Some(1));
        assert_eq!(resolve_model("qwen3 8b", &models), Some(0));
        assert_eq!(resolve_model("same", &models), None);
        assert_eq!(resolve_model("missing", &models), None);
        assert_eq!(resolve_model(" ", &models), None);
    }

    #[test]
    fn formats_thousands() {
        assert_eq!(format_thousands(8_000), "8,000");
        assert_eq!(format_thousands(999), "999");
        assert_eq!(format_thousands(1_234_567), "1,234,567");
    }
}
