//! Turns tool calls a model wrote into its reply text back into real ones.
//!
//! Local models sometimes print a call (`<tool_call>{"name": ...}</tool_call>`) instead of
//! making it, often when the server's parser misses their format, so the harness never runs
//! it and the turn just ends. Four formats heal:
//!
//! - Hermes/Qwen JSON: `<tool_call>{"name": "bash", "arguments": {...}}</tool_call>`, with
//!   arguments as an object or a JSON string.
//! - Qwen3/Qwen4 XML: `<tool_call><function=bash><parameter=command>ls</parameter></function></tool_call>`,
//!   with or without the `<tool_call>` wrapper. Values are typed by the tool's schema.
//! - Inkling 2 JSON: `<|content_invoke_tool_json|>{"name": "bash", "arguments": {...}}`.
//! - Mistral / Devstral: `[TOOL_CALLS][{"name": "bash", "arguments": {...}}]` (or a single object).
//!
//! Only names the request declared heal (narrowed to the forced function when `tool_choice`
//! selects one); anything else stays text, as do tags inside Markdown code, `<think>...</think>`
//! reasoning blocks, structured-output requests (`response_format`), and calls cut off before
//! they end. Healed calls go through the same checks as real ones.

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;

use serde_json::{Map, Value};

use crate::compact_json;
use crate::policy::declared_tools;

const WRAPPER: &str = "<tool_call>";
const WRAPPER_END: &str = "</tool_call>";
const FUNCTION: &str = "<function=";
const FUNCTION_END: &str = "</function>";
const PARAMETER: &str = "<parameter=";
const PARAMETER_END: &str = "</parameter>";
const INKLING_CALL: &str = "<|content_invoke_tool_json|>";
const INKLING_CALL_END: &str = "<|content_invoke_tool_json_end|>";
const MISTRAL_CALLS: &str = "[TOOL_CALLS]";
const OPENERS: [&str; 4] = [WRAPPER, FUNCTION, INKLING_CALL, MISTRAL_CALLS];

/// The tools a request declared, with their parameter schemas.
pub(crate) struct Tools {
    schemas: HashMap<String, Value>,
}

impl Tools {
    /// `None` when nothing may heal: no tools declared, `tool_choice` is `"none"`, or the
    /// request constrains output with a structured `response_format` (`json_object` / `json_schema`).
    pub fn new(request: &Value) -> Option<Self> {
        if request.get("tool_choice").and_then(Value::as_str) == Some("none") {
            return None;
        }
        // Structured output requests constrain the reply format to JSON / schema; never mutate
        // structured JSON text into synthetic tool calls.
        if let Some(rf) = request.get("response_format")
            && !rf.is_null()
            && rf.get("type").and_then(Value::as_str) != Some("text")
        {
            return None;
        }
        let forced_name = request
            .get("tool_choice")
            .and_then(Value::as_object)
            .and_then(|tc| {
                tc.get("function")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .or_else(|| tc.get("name"))
                    .and_then(Value::as_str)
            });
        let mut schemas: HashMap<String, Value> = declared_tools(request).into_iter().map(|name| (name, Value::Null)).collect();
        if let Some(forced) = forced_name {
            schemas.retain(|name, _| name == forced);
        }
        if schemas.is_empty() {
            return None;
        }
        for tool in request.get("tools").and_then(Value::as_array).into_iter().flatten() {
            let function = tool.get("function").unwrap_or(tool);
            if let (Some(name), Some(schema)) = (
                function.get("name").and_then(Value::as_str),
                function.get("parameters").or_else(|| function.get("input_schema")),
            )
                && schemas.contains_key(name)
            {
                schemas.insert(name.to_string(), schema.clone());
            }
        }
        Some(Self { schemas })
    }

    fn declares(&self, name: &str) -> bool {
        self.schemas.contains_key(name)
    }

    /// An XML parameter's value: JSON when the schema says it isn't a string and it parses as
    /// JSON, else the text as is.
    fn typed(&self, tool: &str, parameter: &str, value: &str) -> Value {
        let kinds = self.param_types(tool, parameter);
        if kinds.iter().any(|k| matches!(*k, "number" | "integer" | "boolean" | "object" | "array" | "null"))
            && let Some(parsed) = parse_json_lenient(value.trim(), true)
            && matches_any_schema_type(&parsed, &kinds)
        {
            return parsed;
        }
        Value::String(value.to_string())
    }

    fn param_types(&self, tool: &str, parameter: &str) -> Vec<&str> {
        let kind = self
            .schemas
            .get(tool)
            .and_then(|s| s.get("properties"))
            .and_then(|p| p.get(parameter))
            .and_then(|p| p.get("type"));
        match kind {
            Some(Value::String(kind)) => vec![kind.as_str()],
            Some(Value::Array(kinds)) => kinds.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        }
    }

    /// If `tool`'s schema has a single required string parameter (or a single string parameter when
    /// `required` is absent), returns its name so a bare string argument can be safely wrapped.
    fn single_string_param(&self, tool: &str) -> Option<&str> {
        let schema = self.schemas.get(tool)?;
        let props = schema.get("properties").and_then(Value::as_object)?;
        let candidate = if let Some(req) = schema.get("required").and_then(Value::as_array) {
            let names: Vec<&str> = req.iter().filter_map(Value::as_str).collect();
            if names.len() != 1 {
                return None;
            }
            names[0]
        } else if props.len() == 1 {
            props.keys().next()?.as_str()
        } else {
            return None;
        };
        let types = self.param_types(tool, candidate);
        (types.is_empty() || types.contains(&"string")).then_some(candidate)
    }

    /// Coerces an argument value into a JSON object matching `tool`'s schema where unambiguous:
    /// unwraps double-encoded JSON strings, strips trailing commas / repairs minor unclosed
    /// braces, coerces bare strings for single-string-param tools, and converts stringified
    /// primitives (`"30"`, `"true"`) when the schema expects a strictly non-string type.
    fn coerce_arguments(&self, tool: &str, mut value: Value, allow_close: bool) -> Option<(Value, bool)> {
        let mut changed = false;
        // Unwrap up to two layers of JSON-encoded strings (local models occasionally double-encode).
        for _ in 0..2 {
            let Value::String(ref s) = value else { break };
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Some((Value::Object(Map::new()), true));
            }
            if let Some(parsed) = parse_json_lenient(trimmed, allow_close) {
                value = parsed;
                changed = true;
                continue;
            }
            if !(trimmed.starts_with('{') || trimmed.starts_with('[') || trimmed.starts_with('"'))
                && let Some(param) = self.single_string_param(tool)
            {
                let mut map = Map::new();
                map.insert(param.to_string(), Value::String(s.clone()));
                return Some((Value::Object(map), true));
            }
            return None;
        }
        let Value::Object(mut map) = value else {
            return None;
        };
        if self.schemas.contains_key(tool) {
            for (k, v) in map.iter_mut() {
                let Value::String(s) = v else { continue };
                let kinds = self.param_types(tool, k);
                if kinds.is_empty() || kinds.contains(&"string") {
                    continue;
                }
                if let Some(parsed) = parse_json_lenient(s.trim(), true)
                    && matches_any_schema_type(&parsed, &kinds)
                {
                    *v = parsed;
                    changed = true;
                }
            }
        }
        Some((Value::Object(map), changed))
    }

    /// Repairs a completed tool call's raw `arguments` string if it has malformed JSON
    /// (trailing commas, minor unclosed braces, double-encoded string, bare string for a
    /// single-string-param tool) or stringified non-string schema fields. Returns `None` when
    /// `raw_args` is already valid JSON with matching types so untouched calls stay byte-identical.
    pub fn repair_arguments_str(&self, tool: &str, raw_args: &str) -> Option<String> {
        if !self.declares(tool) {
            return None;
        }
        let trimmed = raw_args.trim();
        if trimmed.is_empty() {
            return None;
        }
        // Fast path: already a valid JSON object — only rewrite if a field needs schema coercion.
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
            let (coerced, changed) = self.coerce_arguments(tool, Value::Object(map), true)?;
            return changed.then(|| compact_json(&coerced));
        }
        // Try lenient JSON parsing (trailing commas / unclosed braces / double-encoded string).
        if let Some(parsed) = parse_json_lenient(trimmed, true)
            && let Some((coerced, _)) = self.coerce_arguments(tool, parsed, true)
        {
            return Some(compact_json(&coerced));
        }
        // Bare non-JSON string for a single-string-parameter tool (never wrap broken JSON).
        if !(trimmed.starts_with('{') || trimmed.starts_with('[') || trimmed.starts_with('"'))
            && let Some(param) = self.single_string_param(tool)
        {
            let mut map = Map::new();
            map.insert(param.to_string(), Value::String(raw_args.to_string()));
            return Some(compact_json(&Value::Object(map)));
        }
        None
    }
}

fn matches_any_schema_type(value: &Value, kinds: &[&str]) -> bool {
    kinds.iter().any(|k| match *k {
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        "string" => value.is_string(),
        _ => false,
    })
}

/// Removes trailing commas before `}` or `]` outside JSON string literals.
fn strip_trailing_commas(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut in_str = false;
    let mut escaped = false;
    let mut i = 0;
    while i < bytes.len() {
        let ch = raw[i..].chars().next().unwrap();
        let len = ch.len_utf8();
        if in_str {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            i += len;
            continue;
        }
        if ch == '"' {
            in_str = true;
            out.push(ch);
            i += len;
            continue;
        }
        if ch == ',' {
            let rest = raw[i + len..].trim_start();
            if rest.starts_with('}') || rest.starts_with(']') {
                i += len;
                continue;
            }
        }
        out.push(ch);
        i += len;
    }
    out
}

/// Closes up to 3 unambiguous unclosed `{` / `[` delimiters at the end of a completed JSON value
/// (never while inside an unclosed string literal).
fn close_unbalanced_json(raw: &str) -> Option<String> {
    let mut stack: Vec<char> = Vec::new();
    let mut in_str = false;
    let mut escaped = false;
    for ch in raw.chars() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => stack.push('}'),
            '[' => stack.push(']'),
            '}' | ']' => {
                if stack.last() == Some(&ch) {
                    stack.pop();
                } else {
                    return None;
                }
            }
            _ => {}
        }
    }
    if in_str || stack.is_empty() || stack.len() > 3 {
        return None;
    }
    let mut closed = raw.trim_end().trim_end_matches(',').to_string();
    while let Some(closer) = stack.pop() {
        closed.push(closer);
    }
    Some(closed)
}

fn parse_json_lenient(raw: &str, allow_close: bool) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        return Some(v);
    }
    let cleaned = strip_trailing_commas(raw);
    if cleaned != raw
        && let Ok(v) = serde_json::from_str::<Value>(&cleaned)
    {
        return Some(v);
    }
    if allow_close
        && let Some(closed) = close_unbalanced_json(&cleaned)
        && let Ok(v) = serde_json::from_str::<Value>(&closed)
    {
        return Some(v);
    }
    None
}

/// A call found in text, arguments as a JSON string.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Healed {
    pub name: String,
    pub arguments: String,
}

/// A random 32-character alphanumeric id, the shape llama-server gives tool calls.
pub(crate) fn call_id() -> String {
    const CHARS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let state = RandomState::new();
    (0..32u8).map(|i| CHARS[(state.hash_one(i) % CHARS.len() as u64) as usize] as char).collect()
}

/// Incremental Markdown code-block / inline-code tracker so `TextHealer` stays O(N) over long
/// streams instead of rescanning from byte 0 on every tag or `<`.
#[derive(Default, Clone, Copy)]
enum LineState {
    #[default]
    Indent,
    /// Counting opening fence marks (`ch`, count) before any non-mark character.
    Mark(char, u8),
    /// Fence marks (>= 3) followed only by whitespace so far (valid closing OR opening fence).
    FenceEnd(char, u8),
    /// Fence marks (>= 3) followed by info-string text with no backticks (valid opening fence only).
    FenceOpen(char, u8),
    Other,
}

#[derive(Default, Clone)]
struct CodeTracker {
    fence: Option<(char, u8)>,
    line_state: LineState,
    inline_open: Option<usize>,
    inline_run: usize,
    /// Closing tag of the active reasoning block (`</think>` or `</thought>`), if inside one.
    think_close: Option<&'static str>,
    /// Small scratch buffer tracking `<think>` / `</think>` / `<thought>` / `</thought>` tags
    /// outside Markdown code so tool-call tags inside reasoning blocks are never healed.
    tag_buf: String,
}

impl CodeTracker {
    fn advance(&mut self, s: &str) {
        for c in s.chars() {
            if c == '\n' {
                match (self.fence, self.line_state) {
                    (None, LineState::FenceEnd(ch, n) | LineState::FenceOpen(ch, n)) => self.fence = Some((ch, n)),
                    (None, LineState::Mark(ch, n)) if n >= 3 => self.fence = Some((ch, n)),
                    (Some((mark, open_n)), LineState::FenceEnd(ch, close_n)) if mark == ch && close_n >= open_n => {
                        self.fence = None;
                    }
                    (Some((mark, open_n)), LineState::Mark(ch, close_n)) if close_n >= 3 && mark == ch && close_n >= open_n => {
                        self.fence = None;
                    }
                    _ => {}
                }
                self.line_state = LineState::Indent;
                self.inline_open = None;
                self.inline_run = 0;
                self.tag_buf.clear();
                continue;
            }
            self.line_state = match self.line_state {
                LineState::Indent if c.is_whitespace() => LineState::Indent,
                LineState::Indent if matches!(c, '`' | '~') => LineState::Mark(c, 1),
                LineState::Indent => LineState::Other,
                LineState::Mark(ch, n) if c == ch => LineState::Mark(ch, n.saturating_add(1)),
                LineState::Mark(ch, n) if n >= 3 && c.is_whitespace() => LineState::FenceEnd(ch, n),
                LineState::Mark(ch, n) if n >= 3 && !(ch == '`' && c == '`') => LineState::FenceOpen(ch, n),
                LineState::FenceEnd(ch, n) if c.is_whitespace() => LineState::FenceEnd(ch, n),
                LineState::FenceEnd(ch, _) if ch == '`' && c == '`' => LineState::Other,
                LineState::FenceEnd(ch, n) => LineState::FenceOpen(ch, n),
                LineState::FenceOpen(ch, _) if ch == '`' && c == '`' => LineState::Other,
                LineState::FenceOpen(ch, n) => LineState::FenceOpen(ch, n),
                LineState::Mark(_, _) | LineState::Other => LineState::Other,
            };
            if c == '`' {
                self.inline_run += 1;
            } else if self.inline_run > 0 {
                self.inline_open = match self.inline_open {
                    Some(n) if n == self.inline_run => None,
                    None => Some(self.inline_run),
                    other => other,
                };
                self.inline_run = 0;
            }
            if self.is_in_code() {
                self.tag_buf.clear();
            } else if c == '<' {
                self.tag_buf.clear();
                self.tag_buf.push('<');
            } else if !self.tag_buf.is_empty() {
                if c == '>' {
                    self.tag_buf.push('>');
                    match self.tag_buf.as_str() {
                        "<think>" if self.think_close.is_none() => self.think_close = Some("</think>"),
                        "</think>" if self.think_close == Some("</think>") => self.think_close = None,
                        "<thought>" if self.think_close.is_none() => self.think_close = Some("</thought>"),
                        "</thought>" if self.think_close == Some("</thought>") => self.think_close = None,
                        _ => {}
                    }
                    self.tag_buf.clear();
                } else if self.tag_buf.len() < 12 && (c.is_ascii_alphabetic() || c == '/') {
                    self.tag_buf.push(c.to_ascii_lowercase());
                } else {
                    self.tag_buf.clear();
                }
            }
        }
    }

    fn is_in_code(&self) -> bool {
        if self.fence.is_some() {
            return true;
        }
        if self.inline_run > 0 {
            !matches!(self.inline_open, Some(n) if n == self.inline_run)
        } else {
            self.inline_open.is_some()
        }
    }

    fn is_ignored(&self) -> bool {
        self.is_in_code() || self.think_close.is_some()
    }

    /// True when the tracker is mid-line outside code/think blocks with no pending fence,
    /// inline-backtick run, or partial `<think>` tag—so a plain single-line prose chunk
    /// containing none of `\n`, `<`, `[`, `` ` ``, `~` cannot alter tracker state.
    fn is_plain_midline(&self) -> bool {
        !self.is_ignored()
            && matches!(self.line_state, LineState::Other)
            && self.inline_run == 0
            && self.tag_buf.is_empty()
    }
}

/// Heals one reply's text as it streams in. Text flows on at once, except from where an
/// opening tag could be starting: that is held until it closes into a call or proves not to
/// be one.
#[derive(Default)]
pub(crate) struct TextHealer {
    /// Uncompacted tail of the streamed text.
    text: String,
    /// How much of `text` has been passed on or turned into calls.
    done: usize,
    /// Incremental Markdown code state at byte offset `code_pos` within `text`.
    code: CodeTracker,
    code_pos: usize,
}

impl TextHealer {
    /// Takes the next piece of text; returns the text to pass on now and the calls it completed.
    pub fn feed(&mut self, piece: &str, tools: &Tools) -> (String, Vec<Healed>) {
        // Fast path for normal mid-line prose tokens when nothing is buffered: if `piece`
        // contains no newline, tag opener (`<`, `[`), or Markdown code delimiter (`` ` ``, `~`),
        // neither healing nor `CodeTracker` state can change—pass through without buffering/draining.
        if self.done == self.text.len()
            && self.code_pos == self.done
            && self.code.is_plain_midline()
            && !piece
                .as_bytes()
                .iter()
                .any(|&b| matches!(b, b'\n' | b'<' | b'[' | b'`' | b'~'))
        {
            return (piece.to_string(), Vec::new());
        }
        self.text.push_str(piece);
        self.drain(tools, false)
    }

    /// The reply ended: heals what can be and returns the rest as text.
    pub fn finish(&mut self, tools: &Tools) -> (String, Vec<Healed>) {
        self.drain(tools, true)
    }

    fn in_ignored_at(&mut self, pos: usize) -> bool {
        debug_assert!(pos >= self.code_pos);
        if pos > self.code_pos {
            self.code.advance(&self.text[self.code_pos..pos]);
            self.code_pos = pos;
        }
        self.code.is_ignored()
    }

    /// The first opening tag at or after `from` that isn't in Markdown code or a `<think>` block.
    fn next_opener(&mut self, mut from: usize) -> Option<usize> {
        // Every opener in `OPENERS` begins with `<` or `[`: scan once for those trigger bytes
        // instead of running 4 separate linear substring searches per chunk.
        while from < self.text.len() {
            let rel = self.text.as_bytes()[from..]
                .iter()
                .position(|&b| b == b'<' || b == b'[')?;
            let start = from + rel;
            let matches_opener = {
                let rest = &self.text[start..];
                OPENERS.iter().any(|tag| rest.starts_with(tag))
            };
            if matches_opener && !self.in_ignored_at(start) {
                return Some(start);
            }
            from = start + 1;
        }
        None
    }

    fn compact(&mut self) {
        const COMPACT_THRESHOLD: usize = 4096;
        if self.done >= COMPACT_THRESHOLD {
            if self.done > self.code_pos {
                self.code.advance(&self.text[self.code_pos..self.done]);
                self.code_pos = self.done;
            }
            self.text.drain(..self.done);
            self.code_pos = self.code_pos.saturating_sub(self.done);
            self.done = 0;
        }
    }

    fn drain(&mut self, tools: &Tools, at_end: bool) -> (String, Vec<Healed>) {
        // Cap held bytes for an unclosed `<tool_call>` / `<function=` tag so a pathological
        // stream cannot grow RAM without bound or re-parse O(N²) JSON on every token.
        const MAX_HEAL_HELD_BYTES: usize = 512 * 1024;
        const DEFER_PARSE_THRESHOLD: usize = 128;

        let mut out = String::new();
        let mut calls = Vec::new();
        let mut from = self.done;
        loop {
            let Some(start) = self.next_opener(from) else {
                // A tag starting in code or `<think>` wouldn't count, so code like `Vec<` isn't held.
                let held = if at_end { 0 } else { partial_opener(&self.text[from..]) };
                let end = self.text.len() - held;
                let end = if held > 0 && self.in_ignored_at(end) { self.text.len() } else { end };
                out.push_str(&self.text[self.done..end]);
                self.done = end;
                break;
            };
            let slice = &self.text[start..];
            if !at_end && slice.len() > MAX_HEAL_HELD_BYTES {
                // Too large without closing: treat opener as ordinary text.
                from = start + 1;
                continue;
            }
            // While streaming a long tool call, avoid O(N²) full JSON/XML re-parsing on every
            // token before the closing delimiter / balanced JSON root has arrived.
            if !at_end && slice.len() > DEFER_PARSE_THRESHOLD {
                let waiting_for_close = if let Some(after) = slice.strip_prefix(WRAPPER) {
                    let trimmed = after.trim_start();
                    if trimmed.starts_with('{') {
                        json_root_incomplete(trimmed)
                    } else if trimmed.starts_with(FUNCTION) {
                        looks_like_function_call_prefix(trimmed)
                            && !slice.contains(FUNCTION_END)
                            && !slice.contains(WRAPPER_END)
                            && function_param_tail_plausible(trimmed)
                    } else {
                        false
                    }
                } else if slice.starts_with(FUNCTION) {
                    looks_like_function_call_prefix(slice)
                        && !slice.contains(FUNCTION_END)
                        && function_param_tail_plausible(slice)
                } else if let Some(after) = slice.strip_prefix(INKLING_CALL) {
                    let trimmed = after.trim_start();
                    trimmed.starts_with('{') && json_root_incomplete(trimmed)
                } else if let Some(after) = slice.strip_prefix(MISTRAL_CALLS) {
                    let trimmed = after.trim_start();
                    (trimmed.starts_with('[') || trimmed.starts_with('{')) && json_root_incomplete(trimmed)
                } else {
                    false
                };
                if waiting_for_close {
                    out.push_str(&self.text[self.done..start]);
                    self.done = start;
                    break;
                }
            }
            match parse(slice, tools, at_end) {
                Err(Stop::More) => {
                    out.push_str(&self.text[self.done..start]);
                    self.done = start;
                    break;
                }
                // Not a call: the tag is text. Look for one after its opening char.
                Err(Stop::No) => from = start + 1,
                Ok((parsed_calls, length)) => {
                    // Calls to undeclared tools stay text, and so does anything in them.
                    if !parsed_calls.is_empty() && parsed_calls.iter().all(|c| tools.declares(&c.name)) {
                        // Advance Markdown/think state only up to `start` and skip the removed
                        // call body so backticks inside healed arguments don't corrupt later calls.
                        let _ = self.in_ignored_at(start);
                        out.push_str(&self.text[self.done..start]);
                        calls.extend(parsed_calls);
                        self.done = start + length;
                        self.code_pos = self.done;
                    }
                    from = start + length;
                }
            }
        }
        self.compact();
        (out, calls)
    }
}

/// Heals a whole reply: the text left over and the calls found.
pub(crate) fn heal_text(text: &str, tools: &Tools) -> (String, Vec<Healed>) {
    if !text.as_bytes().iter().any(|&b| b == b'<' || b == b'[') {
        return (text.to_string(), Vec::new());
    }
    let mut healer = TextHealer::default();
    let (mut out, mut calls) = healer.feed(text, tools);
    let (rest, more) = healer.finish(tools);
    out.push_str(&rest);
    calls.extend(more);
    (out, calls)
}

/// Returns `true` when `s` starts with a plausible `<function=NAME>` call prefix that can
/// still validly continue into `<parameter=...>` or `</function>`, preventing prose like
/// `<function=bash> is the Qwen syntax...` from stalling streaming until `MAX_HEAL_HELD_BYTES`.
fn looks_like_function_call_prefix(s: &str) -> bool {
    let Some(after_open) = s.strip_prefix(FUNCTION) else {
        return false;
    };
    let Some(gt) = after_open.find('>') else {
        return !after_open.contains('<') && !after_open.chars().any(char::is_whitespace);
    };
    let name = &after_open[..gt];
    if name.is_empty() || name.contains('<') || name.chars().any(char::is_whitespace) {
        return false;
    }
    let body = after_open[gt + 1..].trim_start();
    body.is_empty()
        || body.starts_with(PARAMETER)
        || body.starts_with(FUNCTION_END)
        || PARAMETER.starts_with(body)
        || FUNCTION_END.starts_with(body)
}

/// After a `</parameter>` tag inside an unclosed `<function=...>`, only another `<parameter=...>`
/// or `</function>` (or a prefix thereof) is valid. Prose following `</parameter>` must not stall
/// streaming up to `MAX_HEAL_HELD_BYTES`.
fn function_param_tail_plausible(s: &str) -> bool {
    let Some(last_end) = s.rfind(PARAMETER_END) else {
        return true;
    };
    let tail = s[last_end + PARAMETER_END.len()..].trim_start();
    tail.is_empty()
        || tail.starts_with(PARAMETER)
        || tail.starts_with(FUNCTION_END)
        || PARAMETER.starts_with(tail)
        || FUNCTION_END.starts_with(tail)
}

/// Byte offset immediately after the closing `}` or `]` of the root JSON object/array, or `None`
/// if the root container has not closed yet.
fn json_root_end(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, b) in s.bytes().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Returns `true` when `s` starts with `{` or `[` and the root JSON object/array is still
/// unclosed (ignoring braces/brackets inside quoted strings). Used to defer full `serde_json`
/// parsing while streaming a long tool call without stalling on closed non-call JSON prose.
fn json_root_incomplete(s: &str) -> bool {
    (s.starts_with('{') || s.starts_with('[')) && json_root_end(s).is_none()
}

/// Length of the longest end of `text` that could still grow into an opening tag.
fn partial_opener(text: &str) -> usize {
    let max_len = OPENERS.iter().map(|tag| tag.len()).max().unwrap_or(0);
    (1..max_len.min(text.len() + 1))
        .rev()
        .filter(|n| text.is_char_boundary(text.len() - n))
        .find(|n| OPENERS.iter().any(|tag| tag.starts_with(&text[text.len() - n..])))
        .unwrap_or(0)
}

/// Why text isn't a call (yet).
#[derive(Debug, PartialEq)]
enum Stop {
    /// It can't be one.
    No,
    /// It could still become one.
    More,
}

/// One or more calls at the start of `text` and their total length in bytes. At the end of the
/// reply, a complete `<tool_call>` missing only its `</tool_call>` still counts; nothing else
/// that's unfinished does.
fn parse(text: &str, tools: &Tools, at_end: bool) -> Result<(Vec<Healed>, usize), Stop> {
    let mut c = Cursor { text, pos: 0 };
    let calls = if c.text.starts_with(FUNCTION) {
        function_call(&mut c, tools).map(|call| vec![call])
    } else if c.text.starts_with(INKLING_CALL) {
        inkling_call(&mut c, tools, at_end).map(|call| vec![call])
    } else if c.text.starts_with(MISTRAL_CALLS) {
        mistral_calls(&mut c, tools)
    } else {
        wrapped_call(&mut c, tools, at_end).map(|call| vec![call])
    };
    match calls {
        Err(Stop::More) if at_end => Err(Stop::No),
        Ok(calls) => Ok((calls, c.pos)),
        Err(stop) => Err(stop),
    }
}

fn wrapped_call(c: &mut Cursor, tools: &Tools, at_end: bool) -> Result<Healed, Stop> {
    c.tag(WRAPPER)?;
    c.skip_space();
    let call = if c.rest().starts_with('{') {
        match try_json_call(c, tools) {
            Ok(call) => call,
            Err(JsonCallError::Syntax) => {
                // Retry with lenient JSON repair (trailing commas / minor unclosed brace) if the
                // closing `</tool_call>` tag is already present, or still plausibly arriving right
                // after the root object. Never stall streaming when prose follows a closed `{...}`.
                let rest = c.rest();
                if !rest.contains(WRAPPER_END) {
                    if let Some(end) = json_root_end(rest) {
                        let trailing = rest[end..].trim_start();
                        if !trailing.is_empty() && !WRAPPER_END.starts_with(trailing) {
                            return Err(Stop::No);
                        }
                    }
                    return Err(Stop::More);
                }
                let body = c.until(WRAPPER_END)?;
                let value = parse_json_lenient(body.trim(), true).ok_or(Stop::No)?;
                return parse_json_call_value(&value, tools);
            }
            Err(JsonCallError::More) => return Err(Stop::More),
            Err(JsonCallError::NotCall) => return Err(Stop::No),
        }
    } else {
        function_call(c, tools)?
    };
    c.skip_space();
    match c.tag(WRAPPER_END) {
        Err(Stop::More) if at_end => c.pos = c.text.len(),
        result => result?,
    }
    Ok(call)
}

/// Inkling 2 JSON format: `<|content_invoke_tool_json|>{"name": ..., "arguments": ...}`
/// with optional trailing `<|content_invoke_tool_json_end|>`.
fn inkling_call(c: &mut Cursor, tools: &Tools, at_end: bool) -> Result<Healed, Stop> {
    c.tag(INKLING_CALL)?;
    c.skip_space();
    if c.rest().is_empty() {
        return Err(Stop::More);
    }
    if !c.rest().starts_with('{') {
        return Err(Stop::No);
    }
    let call = match try_json_call(c, tools) {
        Ok(call) => call,
        Err(JsonCallError::Syntax) => {
            let rest = c.rest();
            if let Some(end_idx) = rest.find(INKLING_CALL_END) {
                let body = &rest[..end_idx];
                let value = parse_json_lenient(body.trim(), true).ok_or(Stop::No)?;
                c.pos += end_idx + INKLING_CALL_END.len();
                return parse_json_call_value(&value, tools);
            }
            if !at_end {
                if let Some(end) = json_root_end(rest) {
                    let trailing = rest[end..].trim_start();
                    if !trailing.is_empty() && !INKLING_CALL_END.starts_with(trailing) {
                        return Err(Stop::No);
                    }
                }
                return Err(Stop::More);
            }
            if let Some(end) = json_root_end(rest) {
                let body = &rest[..end];
                if let Some(value) = parse_json_lenient(body.trim(), true) {
                    c.pos += end;
                    return parse_json_call_value(&value, tools);
                }
            }
            return Err(Stop::No);
        }
        Err(JsonCallError::More) => return Err(Stop::More),
        Err(JsonCallError::NotCall) => return Err(Stop::No),
    };
    let saved = c.pos;
    c.skip_space();
    match c.tag(INKLING_CALL_END) {
        Ok(()) => {}
        Err(Stop::More) if !at_end => return Err(Stop::More),
        Err(_) => c.pos = saved,
    }
    Ok(call)
}

/// Mistral / Devstral format: `[TOOL_CALLS][{"name": ..., "arguments": ...}, ...]`
/// (or a single JSON object after `[TOOL_CALLS]`).
fn mistral_calls(c: &mut Cursor, tools: &Tools) -> Result<Vec<Healed>, Stop> {
    c.tag(MISTRAL_CALLS)?;
    c.skip_space();
    if c.rest().is_empty() {
        return Err(Stop::More);
    }
    if c.rest().starts_with('{') {
        return Ok(vec![json_call(c, tools)?]);
    }
    if !c.rest().starts_with('[') {
        return Err(Stop::No);
    }
    let mut values = serde_json::Deserializer::from_str(c.rest()).into_iter::<Value>();
    let value = match values.next() {
        Some(Ok(value)) => value,
        Some(Err(e)) if e.is_eof() => return Err(Stop::More),
        _ => return Err(Stop::No),
    };
    c.pos += values.byte_offset();
    let arr = value.as_array().ok_or(Stop::No)?;
    if arr.is_empty() {
        return Err(Stop::No);
    }
    arr.iter().map(|v| parse_json_call_value(v, tools)).collect()
}

fn parse_json_call_value(value: &Value, tools: &Tools) -> Result<Healed, Stop> {
    let name = value.get("name").and_then(Value::as_str).ok_or(Stop::No)?;
    let raw_args = match value.get("arguments").or_else(|| value.get("parameters")) {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(other) => other.clone(),
    };
    let (arguments, _) = tools.coerce_arguments(name, raw_args, true).ok_or(Stop::No)?;
    Ok(Healed { name: name.to_string(), arguments: compact_json(&arguments) })
}

enum JsonCallError {
    More,
    Syntax,
    NotCall,
}

/// `{"name": ..., "arguments": ...}`; some models say `parameters`.
/// Only advances `c.pos` once the parsed JSON object is validated as a declared tool call.
fn try_json_call(c: &mut Cursor, tools: &Tools) -> Result<Healed, JsonCallError> {
    let mut values = serde_json::Deserializer::from_str(c.rest()).into_iter::<Value>();
    let value = match values.next() {
        Some(Ok(value)) => value,
        Some(Err(e)) if e.is_eof() => return Err(JsonCallError::More),
        _ => return Err(JsonCallError::Syntax),
    };
    let call = parse_json_call_value(&value, tools).map_err(|_| JsonCallError::NotCall)?;
    c.pos += values.byte_offset();
    Ok(call)
}

fn json_call(c: &mut Cursor, tools: &Tools) -> Result<Healed, Stop> {
    match try_json_call(c, tools) {
        Ok(call) => Ok(call),
        Err(JsonCallError::More) => Err(Stop::More),
        Err(JsonCallError::Syntax | JsonCallError::NotCall) => Err(Stop::No),
    }
}

/// `<function=NAME><parameter=P>value</parameter>...</function>`.
fn function_call(c: &mut Cursor, tools: &Tools) -> Result<Healed, Stop> {
    c.tag(FUNCTION)?;
    let name = c.name()?;
    let mut arguments = Map::new();
    loop {
        c.skip_space();
        if c.either(FUNCTION_END, PARAMETER)? {
            break;
        }
        let parameter = c.name()?;
        let value = c.until(PARAMETER_END)?;
        // The template puts values on their own lines.
        let value = value.strip_prefix('\n').unwrap_or(value);
        let value = value.strip_suffix('\n').unwrap_or(value);
        arguments.insert(parameter.to_string(), tools.typed(name, parameter, value));
    }
    Ok(Healed { name: name.to_string(), arguments: compact_json(&Value::Object(arguments)) })
}

struct Cursor<'a> {
    text: &'a str,
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.pos..]
    }

    fn skip_space(&mut self) {
        self.pos = self.text.len() - self.rest().trim_start().len();
    }

    /// Consumes `tag`, or says whether what's left could still become it.
    fn tag(&mut self, tag: &str) -> Result<(), Stop> {
        let rest = self.rest();
        if rest.starts_with(tag) {
            self.pos += tag.len();
            Ok(())
        } else if tag.starts_with(rest) {
            Err(Stop::More)
        } else {
            Err(Stop::No)
        }
    }

    /// Consumes `a` (true) or `b` (false).
    fn either(&mut self, a: &str, b: &str) -> Result<bool, Stop> {
        let first = self.tag(a);
        if first.is_ok() {
            return Ok(true);
        }
        match (first, self.tag(b)) {
            (_, Ok(())) => Ok(false),
            (Err(Stop::More), _) | (_, Err(Stop::More)) => Err(Stop::More),
            _ => Err(Stop::No),
        }
    }

    /// A function or parameter name and the `>` after it.
    fn name(&mut self) -> Result<&'a str, Stop> {
        let rest = self.rest();
        let length = rest.find(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))).ok_or(Stop::More)?;
        if length == 0 || !rest[length..].starts_with('>') {
            return Err(Stop::No);
        }
        self.pos += length + 1;
        Ok(&rest[..length])
    }

    /// The text up to `end`, consuming both.
    fn until(&mut self, end: &str) -> Result<&'a str, Stop> {
        let rest = self.rest();
        let length = rest.find(end).ok_or(Stop::More)?;
        self.pos += length + end.len();
        Ok(&rest[..length])
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tools() -> Tools {
        Tools::new(&json!({"tools": [
            {"type": "function", "function": {"name": "bash", "parameters": {"type": "object", "properties": {"command": {"type": "string"}, "timeout": {"type": "integer"}}}}},
            {"type": "function", "function": {"name": "edit", "parameters": {"type": "object", "properties": {"edits": {"type": "array"}, "replace_all": {"type": "boolean"}}}}},
        ]}))
        .unwrap()
    }

    fn call(name: &str, arguments: Value) -> Healed {
        Healed { name: name.into(), arguments: compact_json(&arguments) }
    }

    #[test]
    fn json_format_heals_with_object_or_string_arguments() {
        let text = "Listing.\n<tool_call>\n{\"name\": \"bash\", \"arguments\": {\"command\": \"ls\"}}\n</tool_call>\nThen <tool_call>{\"name\": \"bash\", \"arguments\": \"{\\\"command\\\": \\\"pwd\\\"}\"}</tool_call>";
        let (rest, calls) = heal_text(text, &tools());
        assert_eq!(rest, "Listing.\n\nThen ");
        assert_eq!(calls, [call("bash", json!({"command": "ls"})), call("bash", json!({"command": "pwd"}))]);
    }

    #[test]
    fn xml_format_heals_with_typed_values() {
        let text = "<tool_call>\n<function=bash>\n<parameter=command>\necho \"a  b\"\n</parameter>\n<parameter=timeout>\n30\n</parameter>\n</function>\n</tool_call>";
        let (rest, calls) = heal_text(text, &tools());
        assert_eq!(rest, "");
        assert_eq!(calls, [call("bash", json!({"command": "echo \"a  b\"", "timeout": 30}))]);

        // No wrapper; values that don't parse stay strings.
        let text = "<function=edit><parameter=edits>[{\"a\": 1}]</parameter><parameter=replace_all>maybe</parameter></function> done";
        let (rest, calls) = heal_text(text, &tools());
        assert_eq!(rest, " done");
        assert_eq!(calls, [call("edit", json!({"edits": [{"a": 1}], "replace_all": "maybe"}))]);
    }

    #[test]
    fn undeclared_names_stay_text() {
        for text in [
            "<tool_call>{\"name\": \"shell\", \"arguments\": {\"cmd\": \"<function=bash></function>\"}}</tool_call>",
            "<function=shell><parameter=cmd>ls</parameter></function>",
        ] {
            assert_eq!(heal_text(text, &tools()), (text.to_string(), Vec::new()));
        }
    }

    #[test]
    fn mentions_and_unfinished_calls_stay_text() {
        for text in [
            "Models wrap calls in `<tool_call>` tags.",
            "Like `<tool_call>{\"name\": \"bash\", \"arguments\": {}}</tool_call>`.",
            "```\n<tool_call>{\"name\": \"bash\", \"arguments\": {}}</tool_call>\n```",
            "I use <tool_call> and <function=x> tags.",
            "<tool_call>{\"name\": \"bash\", \"arguments\": {\"command\": \"rm -rf bu",
            "<function=bash><parameter=command>ls</parameter>",
        ] {
            assert_eq!(heal_text(text, &tools()), (text.to_string(), Vec::new()), "{text}");
        }
        // After a closed fence, tags count again.
        let (rest, calls) = heal_text("```\nx\n```\n<function=bash></function>", &tools());
        assert_eq!((rest.as_str(), calls.len()), ("```\nx\n```\n", 1));
    }

    #[test]
    fn a_complete_call_missing_its_closing_wrapper_heals_at_the_end() {
        let (rest, calls) = heal_text("<tool_call>{\"name\": \"bash\", \"arguments\": {}}\n", &tools());
        assert_eq!((rest.as_str(), calls), ("", vec![call("bash", json!({}))]));
    }

    #[test]
    fn stream_holds_only_what_could_be_a_tag() {
        let tools = tools();
        let mut healer = TextHealer::default();
        let mut sent = String::new();
        let mut calls = Vec::new();
        for piece in ["a < b, ", "see <to", "ol_call>", "{\"name\": \"bash\", \"arguments\": {\"command\": \"ls\"}}</tool", "_call> ok <"] {
            let (text, healed) = healer.feed(piece, &tools);
            sent.push_str(&text);
            calls.extend(healed);
        }
        assert_eq!(sent, "a < b, see  ok ");
        assert_eq!(calls, [call("bash", json!({"command": "ls"}))]);
        assert_eq!(healer.finish(&tools).0, "<");
    }

    #[test]
    fn ids_look_like_llama_servers() {
        let (a, b) = (call_id(), call_id());
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(a, b);
    }

    #[test]
    fn nothing_heals_without_tools_or_with_tool_choice_none() {
        assert!(Tools::new(&json!({"messages": []})).is_none());
        assert!(Tools::new(&json!({"tools": [{"type": "function", "function": {"name": "bash"}}], "tool_choice": "none"})).is_none());
    }

    #[test]
    fn incremental_code_tracker_compacts_and_handles_fences_and_inline_spans() {
        let tools = tools();
        let mut healer = TextHealer::default();
        // Large fenced block containing many `<` and fake tags, then a real call outside code.
        let mut stream = String::from("```rust\n");
        for _ in 0..400 {
            stream.push_str("let v: Vec<Option<String>> = <tool_call>{\"name\":\"bash\",\"arguments\":{}}</tool_call>;\n");
        }
        stream.push_str("```\nNow ``inline `code` ``<function=bash><parameter=command>echo ok</parameter></function> and `Vec<`");
        let mut sent = String::new();
        let mut calls = Vec::new();
        for chunk in stream.as_bytes().chunks(13) {
            let piece = std::str::from_utf8(chunk).unwrap();
            let (text, healed) = healer.feed(piece, &tools);
            sent.push_str(&text);
            calls.extend(healed);
        }
        let (tail, more) = healer.finish(&tools);
        sent.push_str(&tail);
        calls.extend(more);
        assert_eq!(calls, [call("bash", json!({"command": "echo ok"}))]);
        assert!(sent.starts_with("```rust\n"));
        assert!(sent.ends_with("Now ``inline `code` `` and `Vec<`"));
        assert!(healer.text.len() < 8192, "buffer should compact: {} bytes", healer.text.len());
    }

    #[test]
    fn inline_triple_backtick_and_closing_fence_with_trailing_text_do_not_corrupt_state() {
        let tools = tools();
        // Single-line ```inline``` span followed by a real tool call should heal the tool call.
        let text = "Use ```inline``` then <tool_call>{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\"}}</tool_call>";
        let (out, calls) = heal_text(text, &tools);
        assert_eq!(out, "Use ```inline``` then ");
        assert_eq!(calls, [call("bash", json!({"command": "ls"}))]);

        // Inside a real fenced block, a line ```not-a-close still keeps the fence open.
        let fenced = "```text\n```not-a-close\n<tool_call>{\"name\":\"bash\",\"arguments\":{\"command\":\"rm -rf /\"}}</tool_call>\n```\n<tool_call>{\"name\":\"bash\",\"arguments\":{\"command\":\"pwd\"}}</tool_call>";
        let (_, calls2) = heal_text(fenced, &tools);
        assert_eq!(calls2, [call("bash", json!({"command": "pwd"}))]);

        // Inside a 4-backtick fenced block, an inner 3-backtick fence must NOT close the block.
        let nested_fence = "````markdown\n```\n<tool_call>{\"name\":\"bash\",\"arguments\":{\"command\":\"rm -rf /\"}}</tool_call>\n```\n````\n<tool_call>{\"name\":\"bash\",\"arguments\":{\"command\":\"pwd\"}}</tool_call>";
        let (_, calls3) = heal_text(nested_fence, &tools);
        assert_eq!(calls3, [call("bash", json!({"command": "pwd"}))]);
    }

    #[test]
    fn skips_tool_calls_inside_think_and_thought_blocks() {
        let tools = tools();
        let text = "<think>Maybe I should run <tool_call>{\"name\":\"bash\",\"arguments\":{\"command\":\"rm -rf /\"}}</tool_call></think>\n<tool_call>{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\"}}</tool_call>";
        let (rest, calls) = heal_text(text, &tools);
        assert_eq!(rest, "<think>Maybe I should run <tool_call>{\"name\":\"bash\",\"arguments\":{\"command\":\"rm -rf /\"}}</tool_call></think>\n");
        assert_eq!(calls, [call("bash", json!({"command": "ls"}))]);

        // Streamed chunk-by-chunk across `<think>` and `</think>` tag boundaries.
        let mut healer = TextHealer::default();
        let mut out = String::new();
        let mut streamed_calls = Vec::new();
        for chunk in text.as_bytes().chunks(7) {
            let (t, c) = healer.feed(std::str::from_utf8(chunk).unwrap(), &tools);
            out.push_str(&t);
            streamed_calls.extend(c);
        }
        let (tail, more) = healer.finish(&tools);
        out.push_str(&tail);
        streamed_calls.extend(more);
        assert_eq!(out, rest);
        assert_eq!(streamed_calls, calls);

        // `<thought>...</thought>` also suppresses healing until closed.
        let thought = "<thought><function=bash><parameter=command>echo nope</parameter></function></thought><function=bash><parameter=command>echo ok</parameter></function>";
        let (_, thought_calls) = heal_text(thought, &tools);
        assert_eq!(thought_calls, [call("bash", json!({"command": "echo ok"}))]);
    }

    #[test]
    fn respects_response_format_and_forced_tool_choice() {
        let base_tools = json!([
            {"type": "function", "function": {"name": "bash"}},
            {"type": "function", "function": {"name": "edit"}},
        ]);
        // Structured JSON / schema outputs disable healing.
        assert!(Tools::new(&json!({"tools": base_tools, "response_format": {"type": "json_object"}})).is_none());
        assert!(Tools::new(&json!({"tools": base_tools, "response_format": {"type": "json_schema", "json_schema": {}}})).is_none());
        // Plain text or null response_format still allows healing.
        assert!(Tools::new(&json!({"tools": base_tools, "response_format": {"type": "text"}})).is_some());
        assert!(Tools::new(&json!({"tools": base_tools, "response_format": null})).is_some());

        // Forced tool_choice narrows healing to the named tool only.
        let forced = Tools::new(&json!({
            "tools": base_tools,
            "tool_choice": {"type": "function", "function": {"name": "edit"}}
        }))
        .unwrap();
        let text = "<tool_call>{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\"}}</tool_call><tool_call>{\"name\":\"edit\",\"arguments\":{\"edits\":[]}}</tool_call>";
        let (rest, calls) = heal_text(text, &forced);
        assert_eq!(rest, "<tool_call>{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\"}}</tool_call>");
        assert_eq!(calls, [call("edit", json!({"edits": []}))]);
    }

    #[test]
    fn heals_inkling_and_mistral_formats_whole_and_streamed() {
        let tools = tools();
        // Inkling 2 JSON call (with and without explicit end tag).
        let inkling = "Running.\n<|content_invoke_tool_json|>{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\"}}<|content_invoke_tool_json_end|> done";
        let (rest, calls) = heal_text(inkling, &tools);
        assert_eq!(rest, "Running.\n done");
        assert_eq!(calls, [call("bash", json!({"command": "ls"}))]);

        let inkling_no_end = "Go <|content_invoke_tool_json|>{\"name\":\"bash\",\"arguments\":{\"command\":\"pwd\"}}";
        let (rest2, calls2) = heal_text(inkling_no_end, &tools);
        assert_eq!(rest2, "Go ");
        assert_eq!(calls2, [call("bash", json!({"command": "pwd"}))]);

        // Inkling 2 streamed with `}` and `<|content_invoke_tool_json_end|>` in separate chunks
        // must consume the end marker rather than leaking it into assistant text.
        let mut ink_healer = TextHealer::default();
        let mut ink_out = String::new();
        let mut ink_calls = Vec::new();
        for chunk in [
            "Running.\n<|content_invoke_tool_json|>{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\"}}",
            "<|content_invoke_tool_json_end|>",
            " done",
        ] {
            let (t, c) = ink_healer.feed(chunk, &tools);
            ink_out.push_str(&t);
            ink_calls.extend(c);
        }
        let (tail, more) = ink_healer.finish(&tools);
        ink_out.push_str(&tail);
        ink_calls.extend(more);
        assert_eq!(ink_out, "Running.\n done");
        assert_eq!(ink_calls, [call("bash", json!({"command": "ls"}))]);

        // Mistral / Devstral `[TOOL_CALLS][...]` multi-call array, streamed in small chunks.
        let mistral = "Checking.[TOOL_CALLS][{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\"}},{\"name\":\"edit\",\"arguments\":{\"replace_all\":true}}] ok";
        let mut healer = TextHealer::default();
        let mut out = String::new();
        let mut streamed = Vec::new();
        for chunk in mistral.as_bytes().chunks(5) {
            let (t, c) = healer.feed(std::str::from_utf8(chunk).unwrap(), &tools);
            out.push_str(&t);
            streamed.extend(c);
        }
        let (tail, more) = healer.finish(&tools);
        out.push_str(&tail);
        streamed.extend(more);
        assert_eq!(out, "Checking. ok");
        assert_eq!(
            streamed,
            [
                call("bash", json!({"command": "ls"})),
                call("edit", json!({"replace_all": true})),
            ]
        );
    }

    #[test]
    fn repairs_malformed_json_and_schema_typed_arguments() {
        let tools = Tools::new(&json!({"tools": [
            {
                "type": "function",
                "function": {
                    "name": "bash",
                    "parameters": {
                        "type": "object",
                        "required": ["command"],
                        "properties": {
                            "command": {"type": "string"},
                            "timeout": {"type": "integer"}
                        }
                    }
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "edit",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "edits": {"type": "array"},
                            "replace_all": {"type": "boolean"}
                        }
                    }
                }
            }
        ]}))
        .unwrap();

        // Already-valid JSON with matching types returns None (passthrough untouched).
        assert_eq!(tools.repair_arguments_str("bash", r#"{"command":"ls","timeout":15}"#), None);

        // Trailing comma + stringified integer repaired cleanly.
        assert_eq!(
            tools.repair_arguments_str("bash", r#"{"command": "echo a,}", "timeout": "30",}"#).as_deref(),
            Some(r#"{"command":"echo a,}","timeout":30}"#)
        );

        // Unclosed trailing brace repaired cleanly.
        assert_eq!(
            tools.repair_arguments_str("bash", r#"{"command":"pwd""#).as_deref(),
            Some(r#"{"command":"pwd"}"#)
        );

        // Double-encoded JSON string unwrapped + boolean coerced.
        let repaired_edit: Value = serde_json::from_str(
            &tools.repair_arguments_str("edit", r#""{\"replace_all\":\"true\",\"edits\":[1]}""#).unwrap(),
        )
        .unwrap();
        assert_eq!(repaired_edit, json!({"replace_all": true, "edits": [1]}));

        // Single required string parameter coerced from bare string.
        assert_eq!(
            tools.repair_arguments_str("bash", "git status").as_deref(),
            Some(r#"{"command":"git status"}"#)
        );

        // Wrong-type string stays untouched (doesn't turn `"maybe"` into an error or wrong type).
        assert_eq!(tools.repair_arguments_str("edit", r#"{"replace_all":"maybe"}"#), None);

        // Healed `<tool_call>` with trailing comma and stringified integer heals cleanly too.
        let text = "<tool_call>{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\",\"timeout\":\"20\",}}</tool_call>";
        let (rest, calls) = heal_text(text, &tools);
        assert_eq!(rest, "");
        assert_eq!(calls, [call("bash", json!({"command": "ls", "timeout": 20}))]);

        // Broken JSON starting with `{`, `[`, or `"` must NOT be wrapped into a bare-string param.
        assert_eq!(tools.repair_arguments_str("bash", r#"{"command": "ls", "broken": "#), None);
        assert_eq!(tools.repair_arguments_str("bash", r#"[1, 2, "#), None);
        assert_eq!(tools.repair_arguments_str("bash", r#""unterminated string"#), None);
        assert_eq!(tools.coerce_arguments("bash", Value::String(r#"{"command": bad}"#.into()), true), None);
        assert_eq!(tools.coerce_arguments("bash", Value::String(r#"[unclosed"#.into()), true), None);
        assert_eq!(tools.coerce_arguments("bash", Value::String(r#""unclosed"#.into()), true), None);

        // Non-call JSON after `<tool_call>` must NOT stall streaming or swallow following JSON.
        let mut healer = TextHealer::default();
        let (out1, calls1) = healer.feed("<tool_call>{\"example\": 1} prose continues", &tools);
        assert!(calls1.is_empty());
        assert_eq!(out1, "<tool_call>{\"example\": 1} prose continues");
        let (rest2, calls2) = heal_text(
            "<tool_call>{\"example\": 1} {\"name\":\"bash\",\"arguments\":{\"command\":\"ls\"}}</tool_call>",
            &tools,
        );
        assert!(calls2.is_empty());
        assert!(rest2.contains("{\"example\": 1}"));

        // Invalid JSON prose after `<tool_call>` and non-call prose after `<function=NAME>`
        // (even past `DEFER_PARSE_THRESHOLD`) must flush immediately without stalling streaming.
        let mut h_bad_json = TextHealer::default();
        let bad_json_prose = format!("<tool_call>{{invalid json}} {}", "x".repeat(200));
        let (out_bad, calls_bad) = h_bad_json.feed(&bad_json_prose, &tools);
        assert!(calls_bad.is_empty());
        assert_eq!(out_bad, bad_json_prose);

        let mut h_fn_prose = TextHealer::default();
        let fn_prose = format!("<function=bash> is the Qwen XML syntax: {}", "y".repeat(200));
        let (out_fn, calls_fn) = h_fn_prose.feed(&fn_prose, &tools);
        assert!(calls_fn.is_empty());
        assert_eq!(out_fn, fn_prose);

        // Prose after `</parameter>` inside unclosed `<function=...>` must not stall past DEFER_PARSE_THRESHOLD.
        let mut h_param_prose = TextHealer::default();
        let param_prose = format!(
            "<function=bash><parameter=command>ls</parameter> followed by prose {}",
            "z".repeat(200)
        );
        let (out_pp, calls_pp) = h_param_prose.feed(&param_prose, &tools);
        assert!(calls_pp.is_empty());
        assert_eq!(out_pp, param_prose);

        // Inkling 2 lenient JSON (trailing comma) streamed across chunks still heals once end marker arrives.
        let mut h_ink = TextHealer::default();
        let (o1, c1) = h_ink.feed("<|content_invoke_tool_json|>{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\",}}", &tools);
        assert!(o1.is_empty());
        assert!(c1.is_empty());
        let (o2, c2) = h_ink.feed("<|content_invoke_tool_json_end|>", &tools);
        assert!(o2.is_empty());
        assert_eq!(c2.len(), 1);
        assert_eq!(c2[0].name, "bash");

        // Anthropic `input_schema` is picked up by `Tools::new`.
        let anth_req = json!({
            "tools": [{
                "name": "read",
                "input_schema": {
                    "type": "object",
                    "properties": { "limit": { "type": "integer" } }
                }
            }]
        });
        let anth_tools = Tools::new(&anth_req).unwrap();
        let (coerced, changed) = anth_tools.coerce_arguments("read", json!({"limit": "42"}), false).unwrap();
        assert!(changed);
        assert_eq!(coerced, json!({"limit": 42}));
    }
}
