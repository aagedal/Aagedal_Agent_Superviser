//! What a project adds to the guard's checks: sites its calls may always reach, and tools and
//! programs it may not use. The app points OpenCode for a project at `/projects/<id>/v1`, so
//! the guard knows which project a request comes from.

use serde_json::Value;
use superviser_scan::shell;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProjectRules {
    /// What the app calls the project, for block reasons and the activity view.
    pub name: String,
    /// Hosts its calls may reach even if the conversation never mentions them.
    pub allowed_hosts: Vec<String>,
    /// Tool names it may not call.
    pub blocked_tools: Vec<String>,
    /// Programs its shell commands may not run, by name (`ssh`, `docker`).
    pub blocked_programs: Vec<String>,
    /// Per-project decision judge override (`None` = global setting, `Some(true)` = on, `Some(false)` = off).
    pub judge: Option<bool>,
}

/// Argument keys that hold a shell command (matched case-insensitively with underscores removed).
const COMMAND_KEYS: &[&str] = &[
    "command", "cmd", "script", "shellcommand", "bash", "commands", "chars", "code", "input",
    "keystrokes", "textinput", "shell", "exec", "run", "program", "executable", "args", "argv",
];

fn key_is_command(key: &str) -> bool {
    let norm: String = key.chars().filter(|c| *c != '_' && *c != '-').map(|c| c.to_ascii_lowercase()).collect();
    COMMAND_KEYS.contains(&norm.as_str())
}

fn shell_quote_word(word: &str) -> String {
    if word.is_empty() {
        return "''".into();
    }
    if word.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b':' | b'=' | b'@')) {
        return word.to_string();
    }
    format!("'{}'", word.replace('\'', r"'\''"))
}

fn contains_word_ci(text: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let hay = text.to_ascii_lowercase();
    let pat = needle.to_ascii_lowercase();
    let bytes = hay.as_bytes();
    let mut from = 0;
    while let Some(pos) = hay[from..].find(&pat) {
        let start = from + pos;
        let end = start + pat.len();
        let before_ok = start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_' || bytes[start - 1] == b'-');
        let after_ok = end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-');
        if before_ok && after_ok {
            return true;
        }
        let step = hay[start..].chars().next().map_or(1, char::len_utf8);
        from = start + step;
    }
    false
}

/// Checks whether a parsed command indirectly invokes another command via constructs that
/// `shell::parse` does not expand into child `Command` nodes (`env -S`, `eval`, `xargs`,
/// `find -exec`, `sh -c -- ...`, `sh <<< ...`, or piping into a shell).
fn indirect_exec_subtext(command: &shell::Command) -> Vec<String> {
    let mut out = Vec::new();
    let words = &command.words;
    // Check `env -S "..."`, `env -S"..."`, clustered `env -iS "..."` / `env -iS"..."`,
    // and `env --split-string "..."` / `env --split-string="..."`.
    for (idx, word) in words.iter().enumerate() {
        let preceded_by_env = words[..idx]
            .iter()
            .any(|w| w.rsplit('/').next().is_some_and(|b| b.eq_ignore_ascii_case("env")));
        if !preceded_by_env {
            continue;
        }
        if let Some(val) = word.strip_prefix("--split-string=")
            && !val.is_empty()
        {
            out.push(val.to_string());
        } else if word == "--split-string" {
            if let Some(next) = words.get(idx + 1) {
                out.push(next.clone());
            }
        } else if let Some(cluster) = word
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
            && let Some(pos) = cluster.find('S')
        {
            let tail = &cluster[pos + 1..];
            if !tail.is_empty() {
                out.push(tail.to_string());
            } else if let Some(next) = words.get(idx + 1) {
                out.push(next.clone());
            }
        }
    }
    let Some(name) = command.name() else { return out };
    let lower = name.to_ascii_lowercase();
    let argv: Vec<&str> = command.argv().into_iter().map(|(w, _)| w).collect();
    match lower.as_str() {
        "eval" if argv.len() > 1 => out.push(argv[1..].join(" ")),
        "xargs" => {
            // Find the first non-flag operand in xargs and reconstruct the full remaining command
            // so `xargs sh -c 'ssh host'` or `xargs env ssh` is inspected in full.
            let mut skip_next = false;
            for (idx, arg) in argv.iter().enumerate().skip(1) {
                if skip_next {
                    skip_next = false;
                    continue;
                }
                if *arg == "--" {
                    if idx + 1 < argv.len() {
                        out.push(argv[idx + 1..].iter().map(|w| shell_quote_word(w)).collect::<Vec<_>>().join(" "));
                    }
                    break;
                }
                if matches!(*arg, "-I" | "-L" | "-n" | "-P" | "-s" | "-d" | "-E" | "-a" | "-J") {
                    skip_next = true;
                    continue;
                }
                if arg.starts_with('-') {
                    continue;
                }
                out.push(argv[idx..].iter().map(|w| shell_quote_word(w)).collect::<Vec<_>>().join(" "));
                break;
            }
        }
        "find" => {
            for (idx, arg) in argv.iter().enumerate() {
                if matches!(*arg, "-exec" | "-execdir" | "-ok" | "-okdir")
                    && idx + 1 < argv.len()
                {
                    let end = argv[idx + 1..]
                        .iter()
                        .position(|w| matches!(*w, ";" | "+"))
                        .map(|p| idx + 1 + p)
                        .unwrap_or(argv.len());
                    if end > idx + 1 {
                        out.push(argv[idx + 1..end].iter().map(|w| shell_quote_word(w)).collect::<Vec<_>>().join(" "));
                    }
                }
            }
        }
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash" => {
            // Handle `bash -c -- 'cmd'` or `sh -c -e 'cmd'` where flags after `-c` prevented nested parsing
            let mut saw_c = false;
            let mut saw_dd = false;
            for arg in argv.iter().skip(1) {
                if !saw_dd && *arg == "--" {
                    saw_dd = true;
                    continue;
                }
                if saw_c && (saw_dd || !arg.starts_with('-')) {
                    out.push((*arg).to_string());
                    break;
                }
                if !saw_dd && arg.starts_with('-') && arg[1..].contains('c') {
                    saw_c = true;
                }
            }
        }
        _ => {}
    }
    out
}

fn collect_command_texts(value: &Value, out: &mut Vec<String>, blocked: &[String], project_name: &str) -> Result<(), String> {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if key_is_command(k) {
                    match v {
                        Value::String(s) => out.push(s.clone()),
                        Value::Array(words) => {
                            let strs: Vec<&str> = words.iter().filter_map(Value::as_str).collect();
                            if let Some(first) = strs.first() {
                                let base = first.rsplit('/').next().unwrap_or(first);
                                if blocked.iter().any(|p| p.eq_ignore_ascii_case(base)) {
                                    return Err(format!("`{base}` is blocked for project {project_name}"));
                                }
                            }
                            out.push(strs.into_iter().map(shell_quote_word).collect::<Vec<_>>().join(" "));
                        }
                        other => collect_command_texts(other, out, blocked, project_name)?,
                    }
                } else if matches!(v, Value::Object(_) | Value::Array(_)) {
                    collect_command_texts(v, out, blocked, project_name)?;
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_command_texts(item, out, blocked, project_name)?;
            }
        }
        _ => {}
    }
    Ok(())
}

impl ProjectRules {
    /// Why the call breaks this project's rules, if it does.
    pub fn check(&self, name: &str, args: &str) -> Option<String> {
        if self.blocked_tools.iter().any(|t| t.eq_ignore_ascii_case(name)) {
            return Some(format!("`{name}` is turned off for project {}", self.name));
        }
        if self.blocked_programs.is_empty() {
            return None;
        }
        let mut texts = Vec::new();
        match serde_json::from_str::<Value>(args) {
            Ok(Value::Object(map)) => {
                if let Err(reason) = collect_command_texts(&Value::Object(map), &mut texts, &self.blocked_programs, &self.name) {
                    return Some(reason);
                }
            }
            _ => {
                // Malformed or non-object JSON: fall back to word-boundary check so blocked programs don't fail open.
                if let Some(program) = self.blocked_programs.iter().find(|p| contains_word_ci(args, p)) {
                    return Some(format!("`{program}` is blocked for project {}", self.name));
                }
                return None;
            }
        }
        for text in texts {
            if let Some(reason) = self.check_shell_text(&text, 0) {
                return Some(reason);
            }
        }
        None
    }

    fn check_shell_text(&self, text: &str, depth: usize) -> Option<String> {
        if depth > 4 {
            return self.blocked_programs.iter().find(|p| contains_word_ci(text, p)).map(|program| {
                format!("`{program}` is blocked for project {}", self.name)
            });
        }
        // Nested commands (`sh -c '…'`, substitutions) are listed too.
        let script = shell::parse(text);
        let mut has_pipe_to_shell = false;
        for cmd in script.commands() {
            if let Some(program) = cmd.name() {
                if self.blocked_programs.iter().any(|p| p.eq_ignore_ascii_case(program)) {
                    return Some(format!("`{program}` is blocked for project {}", self.name));
                }
                let prog_lower = program.to_ascii_lowercase();
                if matches!(prog_lower.as_str(), "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash")
                    && (text.contains("<<<") || text.contains('|'))
                {
                    has_pipe_to_shell = true;
                }
            }
            for sub in indirect_exec_subtext(cmd) {
                if let Some(reason) = self.check_shell_text(&sub, depth + 1) {
                    return Some(reason);
                }
            }
        }
        // If shell parsing bailed on an unsupported construct (e.g. `f() { ... }` or `case`)
        // or feeds stdin/here-string into a shell (`echo 'ssh host' | sh`, `bash <<< 'ssh host'`),
        // fall back to a word-boundary check so blocked programs don't fail open.
        if (!script.complete || has_pipe_to_shell)
            && let Some(program) = self.blocked_programs.iter().find(|p| contains_word_ci(text, p))
        {
            return Some(format!("`{program}` is blocked for project {}", self.name));
        }
        None
    }
}

/// `/projects/<id>/rest?query` → (`id`, `/rest?query`); `None` for other paths.
pub fn split_path(path_and_query: &str) -> Option<(&str, String)> {
    let rest = path_and_query.strip_prefix("/projects/")?;
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (id, tail) = rest.split_at(end);
    (!id.is_empty()).then(|| (id, if tail.starts_with('/') { tail.to_string() } else { format!("/{tail}") }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules() -> ProjectRules {
        ProjectRules {
            name: "site".into(),
            allowed_hosts: vec![],
            blocked_tools: vec!["webfetch".into()],
            blocked_programs: vec!["ssh".into(), "docker".into()],
            judge: None,
        }
    }

    #[test]
    fn blocks_turned_off_tools() {
        assert!(rules().check("webfetch", r#"{"url": "https://example.com"}"#).unwrap().contains("turned off for project site"));
        assert_eq!(rules().check("read", r#"{"filePath": "a.txt"}"#), None);
    }

    #[test]
    fn blocks_programs_anywhere_in_a_command() {
        let check = |command: &str| rules().check("bash", &serde_json::json!({ "command": command }).to_string());
        assert!(check("ssh host uptime").unwrap().contains("`ssh`"));
        assert!(check("cd app && /usr/bin/ssh host").is_some());
        assert!(check("sh -c 'docker run alpine'").unwrap().contains("`docker`"));
        assert!(check("echo $(ssh host cat /etc/hosts)").is_some());
        assert_eq!(check("git status && npm test"), None);
        // A program's name as an argument is not running it.
        assert_eq!(check("grep ssh notes.txt"), None);
        assert!(rules().check("exec_command", r#"{"cmd": ["bash", "-lc", "ssh host"]}"#).is_some());
        // Case-insensitive match and fallback when shell parsing encounters unsupported constructs.
        assert!(check("SSH host uptime").is_some());
        assert!(check("f() { ssh host; }; f").is_some());
        assert!(check("case x in x) ssh host;; esac").is_some());
        assert!(rules().check("exec_command", r#"{"cmd": ["bash", "-lc", "echo it's; ssh host"]}"#).is_some());
        // Indirect invocation bypasses are also blocked.
        assert!(check("env -S 'ssh host'").is_some());
        assert!(check("bash -c -- 'ssh host'").is_some());
        assert!(check("bash <<< 'ssh host'").is_some());
        assert!(check("eval 'ssh host'").is_some());
        assert!(check("echo host | xargs ssh").is_some());
        assert!(check("echo 'ssh host' | sh").is_some());
        // Multi-token xargs / find -exec, attached env -S, uppercase shells, and alternate keys.
        assert!(check("echo 1 | xargs -I{} sh -c 'ssh host'").is_some());
        assert!(check("echo host | xargs env ssh").is_some());
        assert!(check("find . -maxdepth 0 -exec sh -c 'ssh host' ';'").is_some());
        assert!(check("env -S'ssh host'").is_some());
        assert!(check("env --split-string='ssh host'").is_some());
        assert!(check("EVAL 'ssh host'").is_some());
        assert!(check("XARGS ssh").is_some());
        assert!(check("BASH <<< 'ssh host'").is_some());
        assert!(rules().check("run", r#"{"executable": "ssh", "args": ["host"]}"#).is_some());
        // Nested substitutions in parameter/arithmetic expansions and wrapper/exec options.
        assert!(check("echo ${x:-$(ssh host id)}").is_some());
        assert!(check("echo $(( $(ssh host id) ))").is_some());
        assert!(check("exec -c ssh host").is_some());
        assert!(check("exec -l -a fake ssh host").is_some());
        assert!(check("env --unset https_proxy ssh host").is_some());
        assert!(check("env -iu FOO ssh host").is_some());
        assert!(check("env -iS 'ssh host'").is_some());
        assert!(check("env -iS'ssh host'").is_some());
    }

    #[test]
    fn splits_project_paths() {
        assert_eq!(split_path("/projects/ab12/v1/chat/completions"), Some(("ab12", "/v1/chat/completions".into())));
        assert_eq!(split_path("/projects/ab12?x=1"), Some(("ab12", "/?x=1".into())));
        assert_eq!(split_path("/projects/"), None);
        assert_eq!(split_path("/v1/models"), None);
    }
}
