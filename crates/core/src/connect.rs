//! Setup instructions, ready-to-paste config snippets, and one-click automatic configuration
//! for external coding harnesses (Pi, OpenCode, Codex CLI, Claude Code, and any OpenAI/Anthropic-
//! compatible client) connecting to Agent Superviser's guarded local API.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use jsonc_parser::ParseOptions;
use jsonc_parser::cst::{CstInputValue, CstObject, CstRootNode};
use serde::Serialize;
use serde_json::{Value, json};

use crate::opencode;
use crate::paths::write_private;

/// External harnesses that Agent Superviser can configure automatically on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AutoSetupHarness {
    Pi,
    OpenCode,
    Codex,
    ClaudeCode,
}

impl AutoSetupHarness {
    pub const ALL: &'static [Self] = &[Self::Pi, Self::OpenCode, Self::Codex, Self::ClaudeCode];

    pub fn from_guide_id(id: &str) -> Option<Self> {
        match id {
            "pi" => Some(Self::Pi),
            "opencode" => Some(Self::OpenCode),
            "codex" => Some(Self::Codex),
            "claude-code" => Some(Self::ClaudeCode),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::OpenCode => "opencode",
            Self::Codex => "codex",
            Self::ClaudeCode => "claude-code",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pi => "Pi",
            Self::OpenCode => "OpenCode",
            Self::Codex => "Codex CLI",
            Self::ClaudeCode => "Claude Code",
        }
    }

    /// Primary config file that [`install_harness`] creates or updates.
    pub fn config_path(self) -> Option<PathBuf> {
        match self {
            Self::Pi => pi_config_dir().map(|d| d.join("models.json")),
            Self::OpenCode => opencode::config_path(),
            Self::Codex => codex_config_dir().map(|d| d.join("config.toml")),
            Self::ClaudeCode => claude_config_dir().map(|d| d.join("settings.json")),
        }
    }
}

/// One loaded model written into an auto-configured harness.
#[derive(Debug, Clone)]
pub struct AutoSetupModel {
    pub alias: String,
    pub name: String,
    pub context: u64,
}

/// Live server details used by [`install_harness`].
#[derive(Debug, Clone)]
pub struct AutoSetupParams {
    /// Guard OpenAI-compatible base URL (ending in `/v1`).
    pub base_url: String,
    pub api_key: String,
    pub api_key_file: PathBuf,
    pub models: Vec<AutoSetupModel>,
    pub default_model: String,
}

/// What [`install_harness`] wrote and backed up.
#[derive(Debug, Clone, Serialize)]
pub struct AutoSetupResult {
    pub harness: AutoSetupHarness,
    pub files: Vec<PathBuf>,
    pub backups: Vec<PathBuf>,
    pub summary: String,
}

/// One ready-to-paste setup guide shown in the Connect tab.
#[derive(Debug, Clone, Serialize)]
pub struct HarnessGuide {
    pub id: &'static str,
    pub name: &'static str,
    pub subtitle: &'static str,
    pub file_path: &'static str,
    pub snippet: String,
    pub notes: String,
    pub auto_setup: Option<AutoSetupHarness>,
}

/// Parameters describing the live guarded local API endpoint.
#[derive(Debug, Clone)]
pub struct ConnectParams<'a> {
    pub base_url: &'a str,
    pub api_key: &'a str,
    pub model_alias: &'a str,
    pub model_name: &'a str,
    pub context_window: u64,
    /// When set, the `base_url` is scoped to `/projects/<id>/v1` and enforces that project's rules.
    pub project_name: Option<&'a str>,
}

/// Generates copyable setup guides for popular external harnesses.
pub fn guides(params: &ConnectParams<'_>) -> Vec<HarnessGuide> {
    let base_url = if params.base_url.is_empty() {
        "http://127.0.0.1:8787/v1"
    } else {
        params.base_url
    };
    let anthropic_base_url = base_url.strip_suffix("/v1").unwrap_or(base_url);
    let model = if params.model_alias.is_empty() {
        "<loaded-model>"
    } else {
        params.model_alias
    };
    let display_name = if params.model_name.is_empty() {
        model
    } else {
        params.model_name
    };
    let ctx = params.context_window.max(32_768);
    let max_out = 16_384u64.min(ctx / 4);
    let scope_note = match params.project_name {
        Some(project) => format!(
            " Scoped to project “{project}”: its blocked tools, blocked programs, and allowed hosts are enforced by the guard."
        ),
        None => String::new(),
    };

    let pi_models = serde_json::to_string_pretty(&json!({
        "providers": {
            "superviser": {
                "baseUrl": base_url,
                "api": "openai-completions",
                "apiKey": params.api_key,
                "models": [
                    {
                        "id": model,
                        "name": display_name,
                        "contextWindow": ctx,
                        "maxTokens": max_out
                    }
                ]
            }
        }
    }))
    .unwrap_or_default();

    let pi_roam_json = serde_json::to_string_pretty(&json!({
        "name": "Agent Superviser (local, guarded)",
        "api": "openai-completions",
        "baseUrl": base_url,
        "apiKey": params.api_key,
        "model": model,
        "contextWindow": ctx,
        "maxTokens": max_out
    }))
    .unwrap_or_default();

    let opencode_json = serde_json::to_string_pretty(&json!({
        "$schema": "https://opencode.ai/config.json",
        "provider": {
            "superviser": {
                "npm": "@ai-sdk/openai-compatible",
                "name": "Agent Superviser (local, guarded)",
                "options": {
                    "baseURL": base_url,
                    "apiKey": params.api_key
                },
                "models": {
                    model: {
                        "name": display_name,
                        "limit": { "context": ctx, "output": max_out }
                    }
                }
            }
        },
        "model": format!("superviser/{model}"),
        "small_model": format!("superviser/{model}")
    }))
    .unwrap_or_default();

    let codex_toml = format!(
        "model_provider = \"superviser\"\n\
         model = \"{}\"\n\n\
         [model_providers.superviser]\n\
         name = \"Agent Superviser (local, guarded)\"\n\
         base_url = \"{}\"\n\
         env_key = \"SUPERVISER_API_KEY\"\n\
         wire_api = \"chat\"\n",
        toml_escape(model),
        toml_escape(base_url),
    );

    let sh_anthropic_base = shell_quote(anthropic_base_url);
    let sh_base = shell_quote(base_url);
    let sh_key = shell_quote(params.api_key);
    let sh_model = shell_quote(model);

    let claude_snippet = format!(
        "export ANTHROPIC_BASE_URL={sh_anthropic_base}\n\
         export ANTHROPIC_AUTH_TOKEN={sh_key}\n\
         export ANTHROPIC_API_KEY={sh_key}\n\
         export CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1\n\
         claude --model {sh_model}",
    );

    let env_snippet = format!(
        "export OPENAI_BASE_URL={sh_base}\n\
         export OPENAI_API_KEY={sh_key}\n\
         export SUPERVISER_API_KEY={sh_key}\n\
         export ANTHROPIC_BASE_URL={sh_anthropic_base}\n\
         export ANTHROPIC_API_KEY={sh_key}\n\
         # Model id: {}",
        model.replace(['\r', '\n'], " "),
    );

    vec![
        HarnessGuide {
            id: "pi",
            name: "Pi (pi-coding-agent)",
            subtitle: "Minimalist terminal harness (~1k-token prompt, great for local models)",
            file_path: "~/.pi/agent/models.json",
            snippet: pi_models,
            notes: format!(
                "Auto set up writes ~/.pi/agent/models.json and sets the default model in ~/.pi/agent/settings.json (backing up existing files first). Or save manually, then run `pi` and pick `{model}` via /model.{scope_note}"
            ),
            auto_setup: Some(AutoSetupHarness::Pi),
        },
        HarnessGuide {
            id: "pi-roam",
            name: "Pi Roam",
            subtitle: "Route Pi Roam's custom OpenAI-compatible provider through the local guard",
            file_path: "Pi Roam → Place Settings → Model Provider",
            snippet: pi_roam_json,
            notes: format!(
                "Add a custom OpenAI-compatible provider in Pi Roam (or reuse `~/.pi/agent/models.json` via Pi Auto set up above) with Base URL `{base_url}` and model `{model}`. Every tool call passes through Agent Superviser's guard & scanner, adding a safety layer even though Pi Roam alpha has no host sandbox yet.{scope_note}"
            ),
            auto_setup: None,
        },
        HarnessGuide {
            id: "opencode",
            name: "OpenCode",
            subtitle: "Full-featured terminal coding agent (uses ~24k tokens for its system prompt)",
            file_path: "~/.config/opencode/opencode.json",
            snippet: opencode_json,
            notes: format!(
                "Auto set up merges the `superviser` provider into ~/.config/opencode/opencode.json (or opencode.jsonc) while preserving your comments and other providers (with a .bak backup). Every tool call passes through Agent Superviser's guard.{scope_note}"
            ),
            auto_setup: Some(AutoSetupHarness::OpenCode),
        },
        HarnessGuide {
            id: "codex",
            name: "Codex CLI",
            subtitle: "OpenAI Codex CLI pointed at your local guarded endpoint",
            file_path: "~/.codex/config.toml",
            snippet: codex_toml,
            notes: format!(
                "Auto set up updates ~/.codex/config.toml with a guarded `superviser` provider and Authorization header (0600 permissions, .bak backup) so `codex` works without shell exports. For manual setup, add the snippet above and export SUPERVISER_API_KEY.{scope_note}"
            ),
            auto_setup: Some(AutoSetupHarness::Codex),
        },
        HarnessGuide {
            id: "claude-code",
            name: "Claude Code",
            subtitle: "Anthropic Messages API (/v1/messages) routed through the local guard",
            file_path: "~/.claude/settings.json (or shell env)",
            snippet: claude_snippet,
            notes: format!(
                "Auto set up merges ANTHROPIC_BASE_URL, ANTHROPIC_AUTH_TOKEN, and the active model into ~/.claude/settings.json (0600 permissions, .bak backup). If you were previously signed in with claude.ai, run `/logout` inside Claude Code once. Works with llama.cpp models via llama-server's native Anthropic Messages endpoint.{scope_note}"
            ),
            auto_setup: Some(AutoSetupHarness::ClaudeCode),
        },
        HarnessGuide {
            id: "openai",
            name: "Any OpenAI / Anthropic-compatible tool",
            subtitle: "Standard environment variables for CLIs, editors, and scripts",
            file_path: "Shell environment",
            snippet: env_snippet,
            notes: format!(
                "Works with any tool supporting OpenAI Chat Completions (/v1/chat/completions), Anthropic Messages (/v1/messages), /v1/models, and live guard policy discovery at GET {base_url}/superviser/policy.{scope_note}"
            ),
            auto_setup: None,
        },
    ]
}

fn pi_config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("PI_CODING_AGENT_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    directories::BaseDirs::new().map(|d| d.home_dir().join(".pi").join("agent"))
}

fn codex_config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    directories::BaseDirs::new().map(|d| d.home_dir().join(".codex"))
}

fn claude_config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    directories::BaseDirs::new().map(|d| d.home_dir().join(".claude"))
}

fn set_cst(object: &CstObject, key: &str, value: Value) {
    let value = to_cst(value);
    match object.get(key) {
        Some(prop) => prop.set_value(value),
        None => {
            object.append(key, value);
        }
    }
}

fn to_cst(value: Value) -> CstInputValue {
    match value {
        Value::Null => CstInputValue::Null,
        Value::Bool(b) => CstInputValue::Bool(b),
        Value::Number(n) => CstInputValue::Number(n.to_string()),
        Value::String(s) => CstInputValue::String(s),
        Value::Array(items) => CstInputValue::Array(items.into_iter().map(to_cst).collect()),
        Value::Object(map) => {
            CstInputValue::Object(map.into_iter().map(|(k, v)| (k, to_cst(v))).collect())
        }
    }
}

fn read_or_empty(path: &Path) -> anyhow::Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn backup_path(path: &Path) -> PathBuf {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!("{e}.bak"))
        .unwrap_or_else(|| "bak".into());
    path.with_extension(ext)
}

fn write_atomic(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|e| std::io::Error::other(e.to_string()))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), hex::encode(nonce)));
    if let Err(e) = std::fs::write(&tmp, contents) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn write_with_backup(path: &Path, original: &str, updated: &str, private: bool) -> anyhow::Result<Option<PathBuf>> {
    if updated == original {
        return Ok(None);
    }
    let mut backup = None;
    if !original.is_empty() {
        let bak = backup_path(path);
        // Preserve the original pre-Superviser backup if one already exists.
        if !bak.exists() {
            write_private(&bak, original.as_bytes())
                .with_context(|| format!("backing up {}", path.display()))?;
        }
        backup = Some(bak);
    }
    if private {
        write_private(path, updated.as_bytes())
            .with_context(|| format!("writing {}", path.display()))?;
    } else {
        write_atomic(path, updated.as_bytes())
            .with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(backup)
}

/// Pure JSON/JSONC merger for Pi's `models.json`. Preserves comments and other providers.
pub fn apply_pi_models(original: &str, params: &AutoSetupParams) -> anyhow::Result<String> {
    let text = if original.trim().is_empty() { "{}\n" } else { original };
    let root = CstRootNode::parse(text, &ParseOptions::default())
        .map_err(|e| anyhow::anyhow!("parsing Pi models.json: {e}"))?;
    let Some(config) = root.object_value() else {
        bail!("Pi models.json is not a JSON object");
    };
    let models: Vec<Value> = params
        .models
        .iter()
        .map(|m| {
            let ctx = m.context.max(32_768);
            let max_out = 16_384u64.min(ctx / 4);
            json!({
                "id": m.alias,
                "name": m.name,
                "contextWindow": ctx,
                "maxTokens": max_out,
            })
        })
        .collect();
    let provider = json!({
        "baseUrl": params.base_url,
        "api": "openai-completions",
        "apiKey": params.api_key,
        "models": models,
    });
    let providers = config.object_value_or_set("providers");
    set_cst(&providers, opencode::PROVIDER_ID, provider);
    Ok(root.to_string())
}

/// Pure JSON/JSONC merger for Pi's `settings.json`. Preserves comments and other settings.
pub fn apply_pi_settings(original: &str, default_model: &str) -> anyhow::Result<String> {
    let text = if original.trim().is_empty() { "{}\n" } else { original };
    let root = CstRootNode::parse(text, &ParseOptions::default())
        .map_err(|e| anyhow::anyhow!("parsing Pi settings.json: {e}"))?;
    let Some(config) = root.object_value() else {
        bail!("Pi settings.json is not a JSON object");
    };
    set_cst(&config, "defaultProvider", Value::String(opencode::PROVIDER_ID.into()));
    set_cst(&config, "defaultModel", Value::String(default_model.into()));
    Ok(root.to_string())
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

pub(crate) fn toml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7F => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Splits a TOML table header like `[model_providers."superviser"]` into normalized unquoted key segments.
fn toml_table_segments(trimmed: &str) -> Option<Vec<String>> {
    if !trimmed.starts_with('[') {
        return None;
    }
    let is_array = trimmed.starts_with("[[");
    let mut inner = if is_array { &trimmed[2..] } else { &trimmed[1..] };
    // Strip trailing comment outside quotes and match closing `]` or `]]`.
    let mut in_double = false;
    let mut in_single = false;
    let mut escape = false;
    let mut end_idx = None;
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' => break,
                b']' => {
                    if is_array {
                        if bytes.get(i + 1) == Some(&b']') {
                            let rest = inner[i + 2..].trim();
                            if rest.is_empty() || rest.starts_with('#') {
                                end_idx = Some(i);
                            }
                            break;
                        }
                    } else {
                        let rest = inner[i + 1..].trim();
                        if rest.is_empty() || rest.starts_with('#') {
                            end_idx = Some(i);
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    inner = inner[..end_idx?].trim();
    if inner.is_empty() {
        return None;
    }
    let mut segs = Vec::new();
    let mut cur = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '.' => {
                segs.push(cur.trim().to_string());
                cur.clear();
            }
            '"' => {
                while let Some(q) = chars.next() {
                    if q == '\\' {
                        if let Some(esc) = chars.next() {
                            cur.push(esc);
                        }
                    } else if q == '"' {
                        break;
                    } else {
                        cur.push(q);
                    }
                }
            }
            '\'' => {
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    cur.push(q);
                }
            }
            other => cur.push(other),
        }
    }
    segs.push(cur.trim().to_string());
    if segs.iter().any(|s| s.is_empty()) {
        None
    } else {
        Some(segs)
    }
}

/// Tracks multi-line TOML constructs (`"""`, `'''`, `[`..`]`) across lines so lines inside a
/// multi-line string or array are never mistaken for `[table]` headers or top-level assignments.
#[derive(Default)]
struct TomlLineState {
    in_triple_double: bool,
    in_triple_single: bool,
    bracket_depth: usize,
}

impl TomlLineState {
    fn at_top_level(&self) -> bool {
        !self.in_triple_double && !self.in_triple_single && self.bracket_depth == 0
    }

    fn feed_line(&mut self, line: &str) {
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut in_double = false;
        let mut in_single = false;
        let mut escape = false;
        while i < bytes.len() {
            if self.in_triple_double {
                if escape {
                    escape = false;
                    i += 1;
                } else if bytes[i] == b'\\' {
                    escape = true;
                    i += 1;
                } else if bytes[i..].starts_with(b"\"\"\"") {
                    self.in_triple_double = false;
                    i += 3;
                } else {
                    i += 1;
                }
                continue;
            }
            if self.in_triple_single {
                if bytes[i..].starts_with(b"'''") {
                    self.in_triple_single = false;
                    i += 3;
                } else {
                    i += 1;
                }
                continue;
            }
            if in_double {
                if escape {
                    escape = false;
                } else if bytes[i] == b'\\' {
                    escape = true;
                } else if bytes[i] == b'"' {
                    in_double = false;
                }
                i += 1;
                continue;
            }
            if in_single {
                if bytes[i] == b'\'' {
                    in_single = false;
                }
                i += 1;
                continue;
            }
            if bytes[i] == b'#' {
                break;
            }
            if bytes[i..].starts_with(b"\"\"\"") {
                self.in_triple_double = true;
                i += 3;
            } else if bytes[i..].starts_with(b"'''") {
                self.in_triple_single = true;
                i += 3;
            } else if bytes[i] == b'"' {
                in_double = true;
                i += 1;
            } else if bytes[i] == b'\'' {
                in_single = true;
                i += 1;
            } else if bytes[i] == b'[' {
                self.bracket_depth += 1;
                i += 1;
            } else if bytes[i] == b']' {
                self.bracket_depth = self.bracket_depth.saturating_sub(1);
                i += 1;
            } else {
                i += 1;
            }
        }
    }
}

fn toml_assignment_key(trimmed: &str) -> Option<String> {
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('[') {
        return None;
    }
    let (lhs, _) = trimmed.split_once('=')?;
    let key = lhs.trim();
    if let Some(inner) = key.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Some(inner.to_string());
    }
    if let Some(inner) = key.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return Some(out);
    }
    Some(key.to_string())
}

/// Pure TOML merger for Codex CLI's `config.toml`. Preserves comments, other top-level keys,
/// and all other `[sections]`, while setting `model_provider`, `model`, and `[model_providers.superviser]`.
pub fn apply_codex_config(original: &str, params: &AutoSetupParams) -> String {
    let provider_line = format!("model_provider = \"{}\"", opencode::PROVIDER_ID);
    let model_line = format!("model = \"{}\"", toml_escape(&params.default_model));
    let section_lines = vec![
        format!("[model_providers.{}]", opencode::PROVIDER_ID),
        "name = \"Agent Superviser (local, guarded)\"".to_string(),
        format!("base_url = \"{}\"", toml_escape(&params.base_url)),
        format!(
            "http_headers = {{ \"Authorization\" = \"Bearer {}\" }}",
            toml_escape(&params.api_key)
        ),
        "wire_api = \"chat\"".to_string(),
    ];

    let lines: Vec<&str> = if original.is_empty() {
        Vec::new()
    } else {
        original.lines().collect()
    };

    // Precompute parsed table headers only for lines that start at top-level (not inside a
    // multi-line string or array value).
    let mut state = TomlLineState::default();
    let mut line_headers: Vec<Option<Vec<String>>> = Vec::with_capacity(lines.len());
    let mut line_top_level: Vec<bool> = Vec::with_capacity(lines.len());
    for &line in &lines {
        let top_level = state.at_top_level();
        line_top_level.push(top_level);
        let header = if top_level { toml_table_segments(line.trim()) } else { None };
        let is_header = header.is_some();
        line_headers.push(header);
        if !is_header {
            state.feed_line(line);
        }
    }

    // Split into top-level lines (before first `[table]`) and table sections.
    let first_table = line_headers.iter().position(|h| h.is_some()).unwrap_or(lines.len());

    let mut top: Vec<String> = Vec::new();
    let mut saw_provider = false;
    let mut saw_model = false;
    for idx in 0..first_table {
        let line = lines[idx];
        let key = if line_top_level[idx] { toml_assignment_key(line.trim()) } else { None };
        match key.as_deref() {
            Some("model_provider") => {
                if !saw_provider {
                    top.push(provider_line.clone());
                    saw_provider = true;
                }
            }
            Some("model") => {
                if !saw_model {
                    top.push(model_line.clone());
                    saw_model = true;
                }
            }
            _ => top.push(line.to_string()),
        }
    }
    // Insert missing top-level keys right before trailing blank lines of the top section.
    let mut insert_at = top.len();
    while insert_at > 0 && top[insert_at - 1].trim().is_empty() {
        insert_at -= 1;
    }
    if !saw_model {
        top.insert(insert_at, model_line);
    }
    if !saw_provider {
        top.insert(insert_at, provider_line);
    }

    // Walk remaining lines, replacing `[model_providers.superviser]` (including quoted forms like
    // `[model_providers."superviser"]`) and any nested subtables so we never leave duplicate keys.
    let mut rest: Vec<String> = Vec::new();
    let mut replaced_section = false;
    let mut i = first_table;
    while i < lines.len() {
        let header = line_headers[i].as_deref();
        let is_target = matches!(header, Some([a, b]) if a == "model_providers" && b == opencode::PROVIDER_ID);
        let is_subtable = matches!(header, Some([a, b, ..]) if header.unwrap().len() > 2 && a == "model_providers" && b == opencode::PROVIDER_ID);
        if is_target || is_subtable {
            // Skip all lines until the next table header.
            i += 1;
            while i < lines.len() && line_headers[i].is_none() {
                i += 1;
            }
            if is_target && !replaced_section {
                rest.extend(section_lines.clone());
                if i < lines.len() {
                    rest.push(String::new());
                }
                replaced_section = true;
            }
        } else {
            rest.push(lines[i].to_string());
            i += 1;
        }
    }

    let mut out = top;
    if !rest.is_empty() {
        if out.last().is_some_and(|l| !l.trim().is_empty()) {
            out.push(String::new());
        }
        out.extend(rest);
    }
    if !replaced_section {
        while out.last().is_some_and(|l| l.trim().is_empty()) {
            out.pop();
        }
        if !out.is_empty() {
            out.push(String::new());
        }
        out.extend(section_lines);
    }

    let mut rendered = out.join("\n");
    rendered.push('\n');
    rendered
}

/// Pure JSON/JSONC merger for Claude Code's `settings.json`. Preserves permissions and other `env` keys.
pub fn apply_claude_settings(original: &str, params: &AutoSetupParams) -> anyhow::Result<String> {
    let text = if original.trim().is_empty() { "{}\n" } else { original };
    let root = CstRootNode::parse(text, &ParseOptions::default())
        .map_err(|e| anyhow::anyhow!("parsing Claude Code settings.json: {e}"))?;
    let Some(config) = root.object_value() else {
        bail!("Claude Code settings.json is not a JSON object");
    };
    let anthropic_base = params
        .base_url
        .strip_suffix("/v1")
        .unwrap_or(&params.base_url)
        .trim_end_matches('/');
    let env = config.object_value_or_set("env");
    set_cst(&env, "ANTHROPIC_BASE_URL", Value::String(anthropic_base.into()));
    set_cst(&env, "ANTHROPIC_AUTH_TOKEN", Value::String(params.api_key.clone()));
    set_cst(&env, "ANTHROPIC_API_KEY", Value::String(params.api_key.clone()));
    set_cst(&env, "ANTHROPIC_MODEL", Value::String(params.default_model.clone()));
    set_cst(
        &env,
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
        Value::String("1".into()),
    );
    set_cst(&config, "model", Value::String(params.default_model.clone()));
    Ok(root.to_string())
}

/// Automatically writes/merges Agent Superviser's guarded configuration into `harness`'s
/// standard config file(s), creating `.bak` backups of any existing files first.
pub fn install_harness(
    harness: AutoSetupHarness,
    params: &AutoSetupParams,
) -> anyhow::Result<AutoSetupResult> {
    match harness {
        AutoSetupHarness::Pi => {
            let dir = pi_config_dir().context("no home directory")?;
            install_pi_in(&dir, params)
        }
        AutoSetupHarness::OpenCode => {
            let setup = opencode::Setup {
                base_url: params.base_url.clone(),
                api_key_file: params.api_key_file.clone(),
                models: params
                    .models
                    .iter()
                    .map(|m| opencode::SetupModel {
                        alias: m.alias.clone(),
                        name: m.name.clone(),
                        context: m.context,
                    })
                    .collect(),
                default_model: Some(params.default_model.clone()),
            };
            let installed = opencode::install(&setup)?;
            let count = params.models.len();
            let mut summary = format!(
                "Configured OpenCode with {count} model{} (default: {}) in {}. Models load automatically on demand.",
                if count == 1 { "" } else { "s" },
                params.default_model,
                installed.path.display()
            );
            if let Some(bak) = &installed.backup {
                summary.push_str(&format!(" Backed up previous config to {}.", bak.display()));
            }
            if installed.restarted_service {
                summary.push_str(" Restarted the OpenCode service.");
            }
            Ok(AutoSetupResult {
                harness,
                files: vec![installed.path],
                backups: installed.backup.into_iter().collect(),
                summary,
            })
        }
        AutoSetupHarness::Codex => {
            let dir = codex_config_dir().context("no home directory")?;
            install_codex_in(&dir, params)
        }
        AutoSetupHarness::ClaudeCode => {
            let dir = claude_config_dir().context("no home directory")?;
            install_claude_in(&dir, params)
        }
    }
}

fn install_pi_in(dir: &Path, params: &AutoSetupParams) -> anyhow::Result<AutoSetupResult> {
    let models_path = dir.join("models.json");
    let settings_path = dir.join("settings.json");
    let orig_models = read_or_empty(&models_path)?;
    let orig_settings = read_or_empty(&settings_path)?;
    let new_models = apply_pi_models(&orig_models, params)?;
    let new_settings = apply_pi_settings(&orig_settings, &params.default_model)?;

    let mut backups = Vec::new();
    if let Some(b) = write_with_backup(&models_path, &orig_models, &new_models, true)? {
        backups.push(b);
    }
    if let Some(b) = write_with_backup(&settings_path, &orig_settings, &new_settings, false)? {
        backups.push(b);
    }
    let count = params.models.len();
    let mut summary = format!(
        "Configured Pi with {count} model{} (default: {}) in {} and {}. Models load automatically on demand when picked via `/model`.",
        if count == 1 { "" } else { "s" },
        params.default_model,
        models_path.display(),
        settings_path.display(),
    );
    if !backups.is_empty() {
        summary.push_str(" Saved .bak backup(s) first.");
    }
    Ok(AutoSetupResult {
        harness: AutoSetupHarness::Pi,
        files: vec![models_path, settings_path],
        backups,
        summary,
    })
}

fn install_codex_in(dir: &Path, params: &AutoSetupParams) -> anyhow::Result<AutoSetupResult> {
    let path = dir.join("config.toml");
    let orig = read_or_empty(&path)?;
    let updated = apply_codex_config(&orig, params);
    let backup = write_with_backup(&path, &orig, &updated, true)?;
    let mut summary = format!(
        "Configured Codex CLI in {} (default: {}). Any installed model loads automatically on demand (or pass `codex -m <alias>`).",
        path.display(),
        params.default_model
    );
    if let Some(bak) = &backup {
        summary.push_str(&format!(" Backed up previous config to {}.", bak.display()));
    }
    Ok(AutoSetupResult {
        harness: AutoSetupHarness::Codex,
        files: vec![path],
        backups: backup.into_iter().collect(),
        summary,
    })
}

fn install_claude_in(dir: &Path, params: &AutoSetupParams) -> anyhow::Result<AutoSetupResult> {
    let path = dir.join("settings.json");
    let orig = read_or_empty(&path)?;
    let updated = apply_claude_settings(&orig, params)?;
    let backup = write_with_backup(&path, &orig, &updated, true)?;
    let mut summary = format!(
        "Configured Claude Code in {} (default: {}). Requested models load automatically on demand (use `/logout` once if previously signed in to claude.ai).",
        path.display(),
        params.default_model
    );
    if let Some(bak) = &backup {
        summary.push_str(&format!(" Backed up previous config to {}.", bak.display()));
    }
    Ok(AutoSetupResult {
        harness: AutoSetupHarness::ClaudeCode,
        files: vec![path],
        backups: backup.into_iter().collect(),
        summary,
    })
}

/// Best-effort check whether `harness`'s config file already points at Agent Superviser.
pub fn is_configured(harness: AutoSetupHarness) -> bool {
    let Some(path) = harness.config_path() else {
        return false;
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    match harness {
        AutoSetupHarness::Pi => {
            jsonc_parser::parse_to_serde_value::<Value>(&text, &ParseOptions::default())
                .ok()
                .and_then(|v| v.get("providers")?.get(opencode::PROVIDER_ID).cloned())
                .is_some()
        }
        AutoSetupHarness::OpenCode => {
            jsonc_parser::parse_to_serde_value::<Value>(&text, &ParseOptions::default())
                .ok()
                .is_some_and(|v| {
                    v.get("provider").and_then(|p| p.get(opencode::PROVIDER_ID)).is_some()
                        || v.get("providers").and_then(|p| p.get(opencode::PROVIDER_ID)).is_some()
                })
        }
        AutoSetupHarness::Codex => {
            text.lines().any(|l| {
                matches!(
                    toml_table_segments(l.trim()).as_deref(),
                    Some([a, b]) if a == "model_providers" && b == opencode::PROVIDER_ID
                )
            })
        }
        AutoSetupHarness::ClaudeCode => {
            jsonc_parser::parse_to_serde_value::<Value>(&text, &ParseOptions::default())
                .ok()
                .and_then(|v| {
                    let env = v.get("env")?;
                    let base = env.get("ANTHROPIC_BASE_URL")?.as_str()?;
                    let has_key = env.get("ANTHROPIC_AUTH_TOKEN").is_some()
                        || env.get("ANTHROPIC_API_KEY").is_some();
                    Some(has_key && crate::providers::is_localhost_url(base))
                })
                .unwrap_or(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_params() -> AutoSetupParams {
        AutoSetupParams {
            base_url: "http://127.0.0.1:8787/v1".into(),
            api_key: "sk-local-secret".into(),
            api_key_file: PathBuf::from("/tmp/key"),
            models: vec![AutoSetupModel {
                alias: "qwen3-27b".into(),
                name: "Qwen3.8 27B".into(),
                context: 65_536,
            }],
            default_model: "qwen3-27b".into(),
        }
    }

    #[test]
    fn generates_guides_for_pi_opencode_codex_claude_and_openai() {
        let list = guides(&ConnectParams {
            base_url: "http://127.0.0.1:8787/v1",
            api_key: "sk-test",
            model_alias: "qwen3-27b",
            model_name: "Qwen3.8 27B",
            context_window: 65_536,
            project_name: None,
        });
        let ids: Vec<&str> = list.iter().map(|g| g.id).collect();
        assert_eq!(ids, ["pi", "pi-roam", "opencode", "codex", "claude-code", "openai"]);
        assert_eq!(list[0].auto_setup, Some(AutoSetupHarness::Pi));
        assert_eq!(list[1].auto_setup, None);
        assert_eq!(list[2].auto_setup, Some(AutoSetupHarness::OpenCode));
        assert_eq!(list[3].auto_setup, Some(AutoSetupHarness::Codex));
        assert_eq!(list[4].auto_setup, Some(AutoSetupHarness::ClaudeCode));
        assert_eq!(list[5].auto_setup, None);
        assert!(list[0].snippet.contains("\"baseUrl\": \"http://127.0.0.1:8787/v1\""));
        assert!(list[0].snippet.contains("\"qwen3-27b\""));
        assert!(list[1].snippet.contains("\"baseUrl\": \"http://127.0.0.1:8787/v1\""));
        assert!(list[1].snippet.contains("\"model\": \"qwen3-27b\""));
        assert!(list[2].snippet.contains("\"superviser/qwen3-27b\""));
        assert!(list[3].snippet.contains("base_url = \"http://127.0.0.1:8787/v1\""));
        assert!(list[4].snippet.contains("ANTHROPIC_BASE_URL='http://127.0.0.1:8787'"));
        assert!(list[5].snippet.contains("OPENAI_BASE_URL='http://127.0.0.1:8787/v1'"));
    }

    #[test]
    fn project_scoped_guides_use_project_guard_path_and_note() {
        let list = guides(&ConnectParams {
            base_url: "http://127.0.0.1:8787/projects/ab12/v1",
            api_key: "sk-test",
            model_alias: "qwen3-27b",
            model_name: "Qwen3.8 27B",
            context_window: 65_536,
            project_name: Some("my-site"),
        });
        assert!(list[0].snippet.contains("\"baseUrl\": \"http://127.0.0.1:8787/projects/ab12/v1\""));
        assert!(list[1].snippet.contains("\"baseUrl\": \"http://127.0.0.1:8787/projects/ab12/v1\""));
        assert!(list[4].snippet.contains("ANTHROPIC_BASE_URL='http://127.0.0.1:8787/projects/ab12'"));
        assert!(list.iter().all(|g| g.notes.contains("my-site")));
    }

    #[test]
    fn codex_config_handles_quoted_headers_and_multiline_strings() {
        let original = r#"note = """
[model_providers.fake]
model = "stay"
"""

[model_providers."superviser"]
name = "old"
base_url = "http://old"

[other]
enabled = true
"#;
        let updated = apply_codex_config(original, &sample_params());
        assert!(updated.contains("[model_providers.fake]"));
        assert!(updated.contains("model = \"stay\""));
        assert!(!updated.contains("base_url = \"http://old\""));
        assert!(updated.contains("[model_providers.superviser]"));
        assert!(updated.contains("[other]"));
    }

    #[test]
    fn pi_auto_setup_preserves_existing_providers_and_settings() {
        let existing_models = r#"{
  // User comment
  "providers": {
    "other": { "baseUrl": "https://example.com/v1" }
  }
}"#;
        let updated_models = apply_pi_models(existing_models, &sample_params()).unwrap();
        assert!(updated_models.contains("// User comment"));
        assert!(updated_models.contains("\"other\""));
        assert!(updated_models.contains("\"superviser\""));
        assert!(updated_models.contains("\"qwen3-27b\""));

        let existing_settings = r#"{ "theme": "dark" }"#;
        let updated_settings = apply_pi_settings(existing_settings, "qwen3-27b").unwrap();
        let parsed: Value = serde_json::from_str(&updated_settings).unwrap();
        assert_eq!(parsed["theme"], "dark");
        assert_eq!(parsed["defaultProvider"], "superviser");
        assert_eq!(parsed["defaultModel"], "qwen3-27b");
    }

    #[test]
    fn codex_auto_setup_merges_and_updates_without_clobbering_other_sections() {
        let existing = "\
# My Codex config
approval_policy = \"on-request\"
model_provider = \"openai\"
model = \"gpt-5\"

[model_providers.custom]
name = \"Custom\"
base_url = \"https://example.com/v1\"

[model_providers.superviser] # old local entry
name = \"Old\"
base_url = \"http://127.0.0.1:9999/v1\"
env_key = \"OLD_KEY\"

[model_providers.superviser.http_headers]
Authorization = \"Bearer old-token\"

[mcp_servers.docs] # keep me
command = \"npx\"
";
        let updated = apply_codex_config(existing, &sample_params());
        assert!(updated.contains("# My Codex config"));
        assert!(updated.contains("approval_policy = \"on-request\""));
        assert!(updated.contains("model_provider = \"superviser\""));
        assert!(updated.contains("model = \"qwen3-27b\""));
        assert!(updated.contains("[model_providers.custom]"));
        assert!(updated.contains("[mcp_servers.docs]"));
        assert!(updated.contains("base_url = \"http://127.0.0.1:8787/v1\""));
        assert!(updated.contains("Bearer sk-local-secret"));
        assert!(!updated.contains("OLD_KEY"));
        assert!(!updated.contains("[model_providers.superviser.http_headers]"));
        assert!(!updated.contains("old-token"));
        assert_eq!(updated.matches("[model_providers.superviser]").count(), 1);

        // Quoted top-level keys (`"model"` / `'model_provider'`) must be replaced in place rather than duplicated.
        let quoted = "\"model\" = \"gpt-5\"\n'model_provider' = \"openai\"\n";
        let updated_quoted = apply_codex_config(quoted, &sample_params());
        assert!(!updated_quoted.contains("\"model\" ="));
        assert!(!updated_quoted.contains("'model_provider' ="));
        assert_eq!(updated_quoted.matches("model = \"qwen3-27b\"").count(), 1);
        assert_eq!(updated_quoted.matches("model_provider = \"superviser\"").count(), 1);
    }

    #[test]
    fn claude_auto_setup_preserves_existing_permissions_and_env() {
        let existing = r#"{
  "permissions": { "allow": ["Read"] },
  "env": {
    "CUSTOM_VAR": "keep-me"
  }
}"#;
        let updated = apply_claude_settings(existing, &sample_params()).unwrap();
        let parsed: Value = serde_json::from_str(&updated).unwrap();
        assert_eq!(parsed["permissions"]["allow"][0], "Read");
        assert_eq!(parsed["env"]["CUSTOM_VAR"], "keep-me");
        assert_eq!(parsed["env"]["ANTHROPIC_BASE_URL"], "http://127.0.0.1:8787");
        assert_eq!(parsed["env"]["ANTHROPIC_AUTH_TOKEN"], "sk-local-secret");
        assert_eq!(parsed["env"]["ANTHROPIC_MODEL"], "qwen3-27b");
        assert_eq!(parsed["model"], "qwen3-27b");
    }

    #[test]
    fn install_helpers_create_backups_and_write_files() {
        let root = std::env::temp_dir().join(format!("superviser-connect-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let pi_dir = root.join("pi");
        std::fs::create_dir_all(&pi_dir).unwrap();
        std::fs::write(pi_dir.join("models.json"), r#"{"providers":{}}"#).unwrap();

        let pi_res = install_pi_in(&pi_dir, &sample_params()).unwrap();
        assert_eq!(pi_res.files.len(), 2);
        assert_eq!(pi_res.backups.len(), 1);
        assert!(pi_dir.join("models.json.bak").exists());
        // Re-running with updated params preserves the original pre-Superviser backup.
        let mut rotated = sample_params();
        rotated.api_key = "sk-local-rotated".into();
        let _ = install_pi_in(&pi_dir, &rotated).unwrap();
        assert_eq!(
            std::fs::read_to_string(pi_dir.join("models.json.bak")).unwrap(),
            r#"{"providers":{}}"#
        );

        let codex_dir = root.join("codex");
        let codex_res = install_codex_in(&codex_dir, &sample_params()).unwrap();
        assert!(codex_res.files[0].exists());
        assert!(codex_res.backups.is_empty());

        let claude_dir = root.join("claude");
        let claude_res = install_claude_in(&claude_dir, &sample_params()).unwrap();
        assert!(claude_res.files[0].exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
