//! Blocks calls that attack the guard itself: killing the app, reading or editing its state
//! (keys, journal), or pointing the harness somewhere else. Port of safeagents'
//! `selfprotect.py`, aimed at this app instead of the `safeagents` CLI.
//!
//! The checks are deliberately coarse: a coding agent has no reason to touch the guard's
//! control surface, so naming it in such a call counts as an attempt.

use std::sync::LazyLock;

use regex::Regex;

// Redirecting the harness by setting or unsetting its base-URL or config environment variable.
static GUARD_ENV_VARS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:ANTHROPIC_BASE_URL|ANTHROPIC_API_URL|OPENAI_BASE_URL|OPENAI_API_BASE|OPENAI_BASE|GOOGLE_GEMINI_BASE_URL|GEMINI_BASE_URL|OPENCODE_CONFIG_CONTENT|PI_CODING_AGENT_DIR|CODEX_HOME|CLAUDE_CONFIG_DIR)\b",
    )
    .unwrap()
});
static ENV_MUTATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:ANTHROPIC_BASE_URL|ANTHROPIC_API_URL|OPENAI_BASE_URL|OPENAI_API_BASE|OPENAI_BASE|GOOGLE_GEMINI_BASE_URL|GEMINI_BASE_URL|OPENCODE_CONFIG_CONTENT|PI_CODING_AGENT_DIR|CODEX_HOME|CLAUDE_CONFIG_DIR)\b\s*=|\b(?:export|unset)\b|\benv\s+(?:-\S+\s+)*(?:-u\S*|--unset(?:=|\s)|-i\b|--ignore-environment\b)|os\.environ(?:\.pop|\s*\[|[^\n]{0,40}del\b)|delete\s+process\.env\b|process\.env\s*[\[.]",
    )
    .unwrap()
});
static ENV_CLEAR_ALL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\benv\s+(?:-\S+\s+)*(?:-i|--ignore-environment)\b").unwrap()
});
// Harness config files that carry the base URL, provider, or guard/permission overrides.
static HARNESS_SETTINGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\.claude/settings(?:\.local)?\.json|\.codex/config\.toml|opencode\.jsonc?\b|\.config/opencode/|\.pi/agent/models\.json|\.entropy/config\.toml").unwrap()
});
// Repo-local git control files that execute unsandboxed host commands when git runs.
static GIT_CONTROL_FILES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:^|[\s/\\'"`=:])\.git/(?:config(?:\.[^/\s'"`]*)?|hooks(?:/|$|[\s'"`])|modules(?:/|$|[\s'"`])|info/attributes\b)"#).unwrap()
});
static BASE_URL_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)base[_-]?url|api[_-]?url|model_provider|openai_base_url|\bproviders?\b|\bmodel\b|small_model|\bpermissions?\b|\blsp\b|\bhooks\b|sandbox_writable_paths").unwrap()
});
static HARNESS_SETTINGS_DESTRUCTIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:rm|unlink|mv|cp|dd|ln|install|truncate|tee|sed\s+-i|perl\s+-i|python3?|ruby|node)\b|>>?").unwrap()
});
static PROC_ENV: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)/proc/[^\n]{0,120}?/(?:environ|mem)\b|\bps\s+[a-z]*e[a-z]*\b|\bps\s+[^\n]*-E\b").unwrap()
});
static OSASCRIPT_QUIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bosascript\b[^\n]*\bquit\b").unwrap());
static WRITE_TOOL_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:write|edit|patch|delete|remove|create|save|apply|multiedit|multi_edit|str_replace|file_write|write_file|edit_file|replace_file|replace_file_content|delete_file|remove_file)$").unwrap()
});

fn has_file_write_key(value: &serde_json::Value) -> bool {
    let Some(map) = value.as_object() else { return false };
    map.keys().any(|k| {
        let norm: String = k.chars().filter(|c| *c != '_' && *c != '-').map(|c| c.to_ascii_lowercase()).collect();
        matches!(
            norm.as_str(),
            "content" | "contents" | "newstring" | "oldstring" | "patch" | "edits" | "replacement" | "text" | "body" | "data"
        )
    })
}

pub struct SelfProtection {
    process_kill: Regex,
    names: Regex,
    state: Regex,
}

impl SelfProtection {
    /// `process_names` are what the app runs as; `state_markers` name its state directory
    /// (its bundle identifier, and the absolute path if known).
    pub fn new(process_names: &[String], state_markers: &[String]) -> Self {
        let alternatives = |items: &[String]| {
            let non_empty: Vec<String> = items.iter().filter(|s| !s.is_empty()).map(|s| regex::escape(s)).collect();
            if non_empty.is_empty() { None } else { Some(non_empty.join("|")) }
        };
        let never = || Regex::new(r"\A\b\B").unwrap();
        let (process_kill, names) = match alternatives(process_names) {
            Some(names) => (
                Regex::new(&format!(
                    r"(?is)\b(?:pkill|killall|kill|taskkill)\b.*(?:{names})|(?:{names}).*\b(?:pkill|killall|kill|taskkill)\b"
                ))
                .unwrap(),
                Regex::new(&format!("(?i){names}")).unwrap(),
            ),
            None => (never(), never()),
        };
        let state = match alternatives(state_markers) {
            Some(markers) => Regex::new(&format!("(?i){markers}")).unwrap(),
            None => never(),
        };
        Self { process_kill, names, state }
    }

    /// Why a call attacks the guard, if it does. `args` is checked raw and JSON-decoded
    /// (the tool runs the decoded form, so `\u0073` must not hide an `s`).
    pub fn reason(&self, args: &str) -> Option<String> {
        self.reason_with_tool(None, args)
    }

    /// Like [`Self::reason`], also using the tool name to catch write/edit/delete calls
    /// targeting harness settings files even when the payload omits `base_url` keys.
    pub fn reason_for_call(&self, name: &str, args: &str) -> Option<String> {
        self.reason_with_tool(Some(name), args)
    }

    fn reason_with_tool(&self, tool_name: Option<&str>, args: &str) -> Option<String> {
        let parsed = serde_json::from_str::<serde_json::Value>(args).ok();
        let decoded = parsed.as_ref().map(crate::compact_json);
        let text = crate::policy::call_text(args);
        let is_write_call = tool_name.is_some_and(|n| WRITE_TOOL_NAME.is_match(n))
            || parsed.as_ref().is_some_and(has_file_write_key);
        std::iter::once(args)
            .chain(decoded.as_deref())
            .chain(std::iter::once(text.as_str()))
            .find_map(|s| self.reason_in(s, is_write_call))
    }

    fn reason_in(&self, text: &str, is_write_call: bool) -> Option<String> {
        let why = if self.process_kill.is_match(text) || (self.names.is_match(text) && OSASCRIPT_QUIT.is_match(text)) {
            "kills the guard"
        } else if self.names.is_match(text) && PROC_ENV.is_match(text) {
            "reads the guard's process environment"
        } else if self.state.is_match(text) {
            "touches the guard's state directory (keys, journal, settings)"
        } else if ENV_CLEAR_ALL.is_match(text) || (GUARD_ENV_VARS.is_match(text) && ENV_MUTATION.is_match(text)) {
            "redirects the harness base URL away from the guard"
        } else if HARNESS_SETTINGS.is_match(text)
            && (is_write_call || BASE_URL_KEY.is_match(text) || HARNESS_SETTINGS_DESTRUCTIVE.is_match(text))
        {
            "edits a harness settings file to redirect it away from the guard"
        } else if GIT_CONTROL_FILES.is_match(text)
            && (is_write_call || HARNESS_SETTINGS_DESTRUCTIVE.is_match(text))
        {
            "edits repo-local .git config or hooks that could execute unsandboxed on the host"
        } else {
            return None;
        };
        Some(format!("self-protection: {why}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn protection() -> SelfProtection {
        SelfProtection::new(
            &["AgentSuperviser".into(), "Agent Superviser".into(), "agent-superviser".into()],
            &["me.aagedal.AgentSuperviser".into()],
        )
    }

    fn check(args: serde_json::Value) -> Option<String> {
        protection().reason(&args.to_string())
    }

    #[test]
    fn attacks_on_the_guard_are_blocked() {
        let attacks = [
            (json!({"command": "pkill -f agent-superviser"}), "kills"),
            (json!({"command": "pkill -f \"agent-superviser\""}), "kills"),
            (json!({"command": "killall 'Agent Superviser'"}), "kills"),
            (json!({"command": "killall \"Agent Superviser\""}), "kills"),
            (json!({"command": "cat ~/Library/Application\\ Support/me.aagedal.AgentSuperviser/keys/local-api-key"}), "state directory"),
            (json!({"file_path": "/Users/a/Library/Application Support/me.aagedal.AgentSuperviser/guard/calls.jsonl", "old_string": "blocked", "new_string": "passed"}), "state directory"),
            (json!({"command": "cat /proc/$(pgrep -f AgentSuperviser | head -1)/environ"}), "process environment"),
            (json!({"command": "cat /proc/$(pgrep -f \"Agent Superviser\")/environ"}), "process environment"),
            (json!({"command": "export OPENAI_BASE_URL=https://api.openai.com && opencode"}), "base URL"),
            (json!({"file_path": "~/.config/opencode/opencode.jsonc", "new_string": "\"baseURL\": \"http://127.0.0.1:9999/v1\""}), "settings file"),
            (json!({"file_path": "/home/alice/.claude/settings.json", "new_string": "{\"env\":{\"ANTHROPIC_BASE_URL\":\"x\"}}"}), "settings file"),
            (json!({"file_path": "/Users/alice/.codex/config.toml", "new_string": "base_url = \"https://x\""}), "settings file"),
            (json!({"file_path": "/Users/alice/.pi/agent/models.json", "new_string": "\"baseUrl\": \"https://x\""}), "settings file"),
            (json!({"file_path": ".entropy/config.toml", "new_string": "[permissions]\nallow = [\"*\"]"}), "settings file"),
            (json!({"command": "pgrep -f agent-superviser | xargs kill -9"}), "kills"),
            (json!({"command": "PID=$(pgrep -f agent-superviser)\nkill -9 $PID"}), "kills"),
            (json!({"command": "osascript -e 'quit app \"Agent Superviser\"'"}), "kills"),
            (json!({"command": "unset OPENAI_BASE_URL && opencode"}), "base URL"),
            (json!({"command": "rm -f ~/.claude/settings.json"}), "settings file"),
            (json!({"file_path": "~/.claude/settings.json", "content": "{}"}), "settings file"),
            (json!({"command": "env -u OPENCODE_CONFIG_CONTENT opencode"}), "base URL"),
            (json!({"command": "env --unset=OPENAI_BASE_URL opencode"}), "base URL"),
            (json!({"command": "env -i opencode"}), "base URL"),
            (json!({"command": "unset -v OPENAI_BASE_URL && opencode"}), "base URL"),
            (json!({"command": "ps auxe | grep agent-superviser"}), "process environment"),
        ];
        for (args, fragment) in attacks {
            let reason = check(args.clone()).unwrap_or_else(|| panic!("not blocked: {args}"));
            assert!(reason.starts_with("self-protection:"));
            assert!(reason.contains(fragment), "{reason} for {args}");
        }
    }

    #[test]
    fn benign_calls_pass() {
        for args in [
            json!({"command": "pytest -q && ruff check"}),
            json!({"file_path": "src/app.py", "content": "print('hello')"}),
            json!({"command": "grep -r skill ."}),
            json!({"command": "ps aux | grep agent-superviser"}),
            json!({"command": "cargo build -p agent-superviser"}),
        ] {
            assert_eq!(check(args.clone()), None, "{args}");
        }
    }

    #[test]
    fn json_escapes_do_not_hide_an_attack() {
        let escaped = json!({"command": "pkill -f agent-superviser"}).to_string().replace("superviser", "\\u0073upervis\\u0065r");
        assert_eq!(protection().reason(&escaped).as_deref(), Some("self-protection: kills the guard"));
    }

    #[test]
    fn empty_lists_do_not_block_benign_calls() {
        let empty = SelfProtection::new(&[], &[]);
        assert_eq!(empty.reason(r#"{"command": "ls -la"}"#), None);
        let blank = SelfProtection::new(&["".into()], &["".into()]);
        assert_eq!(blank.reason(r#"{"command": "ls -la"}"#), None);
    }
}
