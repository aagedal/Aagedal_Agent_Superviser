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
    /// Workspace-relative paths or globs hidden from both reads and writes (e.g. `.env`, `.env.*`).
    pub hidden_paths: Vec<String>,
    /// Workspace-relative paths or globs kept read-only (e.g. `tests/`, `.github/workflows/`).
    pub write_protected_paths: Vec<String>,
    /// Per-project decision judge override (`None` = global setting, `Some(true)` = on, `Some(false)` = off).
    pub judge: Option<bool>,
}

/// Argument keys that hold a shell command (matched case-insensitively with underscores removed).
const COMMAND_KEYS: &[&str] = &[
    "command", "cmd", "script", "shellcommand", "bash", "commands", "chars", "code", "input",
    "keystrokes", "textinput", "shell", "exec", "run", "program", "executable", "args", "argv",
];

fn normalize_key(key: &str) -> String {
    key.chars()
        .filter(|c| *c != '_' && *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn key_is_command(key: &str) -> bool {
    COMMAND_KEYS.contains(&normalize_key(key).as_str())
}

/// Keys whose JSON string-array value holds independent shell command strings (e.g. OpenAI
/// Responses API `shell_call`'s `action.commands: ["ls -la", "curl ..."]`), rather than a single
/// `argv` token list.
pub(crate) fn key_is_command_list(key: &str) -> bool {
    normalize_key(key) == "commands"
}

pub(crate) fn shell_quote_word(word: &str) -> String {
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
pub(crate) fn indirect_exec_subtext(command: &shell::Command) -> Vec<String> {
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
        "ssh" | "scp" | "sftp" => {
            let mut i = 1usize;
            while i < argv.len() {
                let arg = argv[i];
                if arg == "--" {
                    break;
                }
                let opt = if arg == "-o" {
                    i += 1;
                    argv.get(i).copied()
                } else {
                    arg.strip_prefix("-o").filter(|s| !s.is_empty())
                };
                if let Some(opt) = opt {
                    let trimmed = opt.trim();
                    if let Some(sep_idx) = trimmed.find(|c: char| c == '=' || c.is_ascii_whitespace()) {
                        let key = &trimmed[..sep_idx];
                        let rest = trimmed[sep_idx..].trim_start();
                        let val = rest.strip_prefix('=').map_or(rest, str::trim_start).trim();
                        let clean = val.trim_matches(['"', '\'']);
                        if !clean.is_empty()
                            && (key.eq_ignore_ascii_case("ProxyCommand")
                                || key.eq_ignore_ascii_case("LocalCommand"))
                        {
                            out.push(clean.to_string());
                        }
                    }
                }
                i += 1;
            }
        }
        "eval" if argv.len() > 1 => out.push(argv[1..].join(" ")),
        "xargs" => {
            // Find the first non-flag operand in xargs and reconstruct the full remaining command
            // so `xargs sh -c 'ssh host'` or `xargs env ssh` is inspected in full.
            // Note: GNU `--max-lines`, `--eof`, `--replace`, `-l`, `-e` take only an optional
            // *attached* argument (`--replace=STR` / `-l2`) and NEVER consume the next argv token,
            // while macOS/BSD `-R <replacements>` and `-S <replsize>` do consume the next token.
            const XARGS_LONG_VALUE_FLAGS: &[&str] = &[
                "--max-args",
                "--max-procs",
                "--max-chars",
                "--delimiter",
                "--arg-file",
                "--process-slot-var",
            ];
            const XARGS_SHORT_VALUE_CHARS: &[char] = &['I', 'L', 'n', 'P', 's', 'd', 'E', 'a', 'J', 'R', 'S'];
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
                if arg.starts_with("--") {
                    if !arg.contains('=') && XARGS_LONG_VALUE_FLAGS.contains(arg) {
                        skip_next = true;
                    }
                    continue;
                }
                if let Some(cluster) = arg.strip_prefix('-').filter(|s| !s.is_empty()) {
                    for (pos, ch) in cluster.char_indices() {
                        if XARGS_SHORT_VALUE_CHARS.contains(&ch) {
                            if pos + ch.len_utf8() == cluster.len() {
                                skip_next = true;
                            }
                            break;
                        }
                    }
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
            // Handle `bash -c -- 'cmd'`, `bash -c -o errexit 'cmd'`, `bash -oc errexit 'cmd'`,
            // `bash -Oc extglob 'cmd'`, or `sh -c -e 'cmd'` where flags before/after `-c`
            // prevented nested parsing.
            let mut saw_c = false;
            let mut saw_dd = false;
            let mut skip_count = 0usize;
            for arg in argv.iter().skip(1) {
                if skip_count > 0 {
                    skip_count -= 1;
                    continue;
                }
                if !saw_dd && matches!(*arg, "--" | "-") {
                    saw_dd = true;
                    continue;
                }
                if !saw_dd && (arg.starts_with('-') || arg.starts_with('+')) && arg.len() > 1 {
                    if matches!(*arg, "-o" | "+o" | "-O" | "+O") {
                        skip_count += 1;
                        continue;
                    }
                    if !arg.starts_with("--") {
                        let cluster = &arg[1..];
                        if arg.starts_with('-') && cluster.contains('c') {
                            saw_c = true;
                        }
                        skip_count += cluster.chars().filter(|c| matches!(c, 'o' | 'O')).count();
                    }
                    continue;
                }
                if saw_c {
                    out.push((*arg).to_string());
                    break;
                }
            }
        }
        "rsync" => {
            let mut take_rsh = false;
            for arg in argv.iter().skip(1) {
                if take_rsh {
                    take_rsh = false;
                    if !arg.trim().is_empty() {
                        out.push((*arg).to_string());
                    }
                    continue;
                }
                if *arg == "--" {
                    break;
                }
                if *arg == "--rsh" || *arg == "-e" {
                    take_rsh = true;
                    continue;
                }
                if let Some(cmd) = arg.strip_prefix("--rsh=") {
                    if !cmd.trim().is_empty() {
                        out.push(cmd.to_string());
                    }
                    continue;
                }
                if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 1 {
                    let cluster = &arg[1..];
                    if let Some(pos) = cluster.find('e') {
                        let tail = &cluster[pos + 1..];
                        if tail.is_empty() {
                            take_rsh = true;
                        } else {
                            out.push(tail.to_string());
                        }
                    }
                }
            }
        }
        "git" => {
            let mut take_config = false;
            let mut take_cmd = false;
            let push_cfg_cmd = |kv: &str, out: &mut Vec<String>| {
                if let Some((k, v)) = kv.split_once('=') {
                    let key = k.trim().to_ascii_lowercase();
                    let is_exec_key = matches!(
                        key.as_str(),
                        "core.sshcommand"
                            | "core.gitproxy"
                            | "core.fsmonitor"
                            | "core.askpass"
                            | "core.pager"
                            | "core.editor"
                            | "core.alternaterefscommand"
                            | "credential.helper"
                            | "diff.external"
                    ) || (key.starts_with("credential.") && key.ends_with(".helper"))
                        || (key.starts_with("remote.")
                            && (key.ends_with(".uploadpack") || key.ends_with(".receivepack")));
                    if is_exec_key && !v.trim().is_empty() {
                        let cmd_text = v.trim().strip_prefix('!').unwrap_or(v.trim());
                        if !cmd_text.is_empty() {
                            out.push(cmd_text.to_string());
                        }
                    }
                }
            };
            for arg in argv.iter().skip(1) {
                if take_config {
                    take_config = false;
                    push_cfg_cmd(arg, &mut out);
                    continue;
                }
                if take_cmd {
                    take_cmd = false;
                    if !arg.trim().is_empty() {
                        out.push((*arg).to_string());
                    }
                    continue;
                }
                if *arg == "--" {
                    break;
                }
                if matches!(*arg, "-c" | "--config") {
                    take_config = true;
                    continue;
                }
                if let Some(kv) = arg.strip_prefix("--config=") {
                    push_cfg_cmd(kv, &mut out);
                    continue;
                }
                if let Some(kv) = arg.strip_prefix("-c")
                    && kv.contains('=')
                {
                    push_cfg_cmd(kv, &mut out);
                    continue;
                }
                if matches!(*arg, "--upload-pack" | "--receive-pack" | "--exec") {
                    take_cmd = true;
                    continue;
                }
                if let Some(cmd) = arg
                    .strip_prefix("--upload-pack=")
                    .or_else(|| arg.strip_prefix("--receive-pack="))
                    .or_else(|| arg.strip_prefix("--exec="))
                    && !cmd.trim().is_empty()
                {
                    out.push(cmd.to_string());
                }
            }
        }
        "setsid" | "strace" | "watch" | "parallel" => {
            // Skip wrapper options to inspect the wrapped command.
            let mut idx = 1;
            let mut skip_val = false;
            while idx < argv.len() {
                let arg = argv[idx];
                if skip_val {
                    skip_val = false;
                    idx += 1;
                    continue;
                }
                if arg == "--" {
                    idx += 1;
                    break;
                }
                if arg.starts_with('-') {
                    if matches!(arg, "-n" | "--interval" | "-o" | "-e" | "-p" | "-s" | "-j" | "--jobs") {
                        skip_val = true;
                    }
                    idx += 1;
                    continue;
                }
                break;
            }
            if idx < argv.len() {
                let joined = argv[idx..]
                    .iter()
                    .map(|w| shell_quote_word(w))
                    .collect::<Vec<_>>()
                    .join(" ");
                out.push(joined);
            }
        }
        "flock" => {
            let mut take_cmd = false;
            let mut skip_next = false;
            let mut saw_dd = false;
            let mut saw_lockfile = false;
            let mut cmd_start: Option<usize> = None;
            for (idx, arg) in argv.iter().enumerate().skip(1) {
                if take_cmd {
                    out.push((*arg).to_string());
                    take_cmd = false;
                    continue;
                }
                if skip_next {
                    skip_next = false;
                    continue;
                }
                if !saw_dd && *arg == "--" {
                    saw_dd = true;
                    continue;
                }
                if !saw_dd && !saw_lockfile && arg.starts_with('-') && arg.len() > 1 {
                    if matches!(*arg, "-c" | "--command") {
                        take_cmd = true;
                        continue;
                    }
                    if let Some(val) = arg.strip_prefix("--command=") {
                        out.push(val.to_string());
                        continue;
                    }
                    if matches!(*arg, "-w" | "--wait" | "--timeout" | "-E" | "--conflict-exit-code") {
                        skip_next = true;
                        continue;
                    }
                    if !arg.starts_with("--") {
                        let cluster = &arg[1..];
                        for (cidx, ch) in cluster.char_indices() {
                            let tail = &cluster[cidx + ch.len_utf8()..];
                            if ch == 'c' {
                                if tail.is_empty() {
                                    take_cmd = true;
                                } else {
                                    out.push(tail.to_string());
                                }
                                break;
                            }
                            if matches!(ch, 'w' | 'E') {
                                if tail.is_empty() {
                                    skip_next = true;
                                }
                                break;
                            }
                        }
                    }
                    continue;
                }
                if !saw_lockfile {
                    saw_lockfile = true;
                    continue;
                }
                cmd_start = Some(idx);
                break;
            }
            if let Some(start) = cmd_start {
                let joined = argv[start..]
                    .iter()
                    .map(|w| shell_quote_word(w))
                    .collect::<Vec<_>>()
                    .join(" ");
                out.push(joined);
            }
        }
        "script" => {
            let mut take_cmd = false;
            let mut take_flag_val = false;
            let mut saw_logfile = false;
            let mut cmd_start = None;
            let mut after_ddash = false;
            for (idx, arg) in argv.iter().enumerate().skip(1) {
                if take_cmd {
                    out.push((*arg).to_string());
                    take_cmd = false;
                    continue;
                }
                if take_flag_val {
                    take_flag_val = false;
                    continue;
                }
                if !after_ddash && *arg == "--" {
                    after_ddash = true;
                    continue;
                }
                if !after_ddash && arg.starts_with('-') && *arg != "-" {
                    if matches!(*arg, "-c" | "--command") {
                        take_cmd = true;
                        continue;
                    }
                    if let Some(val) = arg.strip_prefix("--command=") {
                        out.push(val.to_string());
                        continue;
                    }
                    if matches!(
                        *arg,
                        "--log-in" | "--log-out" | "--log-io" | "--log-timing" | "--logging-format"
                    ) {
                        take_flag_val = true;
                        continue;
                    }
                    if !arg.starts_with("--") {
                        let cluster = &arg[1..];
                        for (cidx, ch) in cluster.char_indices() {
                            let tail = &cluster[cidx + ch.len_utf8()..];
                            if ch == 'c' {
                                if tail.is_empty() {
                                    take_cmd = true;
                                } else {
                                    out.push(tail.to_string());
                                }
                                break;
                            }
                            if matches!(ch, 't' | 'F' | 'I' | 'O' | 'B' | 'T') {
                                if tail.is_empty() {
                                    take_flag_val = true;
                                }
                                break;
                            }
                        }
                    }
                    continue;
                }
                // BSD/macOS positional form: `script [opts] logfile command [args...]`.
                // Once the command starts, stop parsing `script` options so wrapped flags stay intact.
                if !saw_logfile {
                    saw_logfile = true;
                    continue;
                }
                cmd_start = Some(idx);
                break;
            }
            if let Some(start) = cmd_start {
                let joined = argv[start..]
                    .iter()
                    .map(|w| shell_quote_word(w))
                    .collect::<Vec<_>>()
                    .join(" ");
                out.push(joined);
            }
        }
        "caffeinate" | "arch" | "ionice" | "taskset" | "doas" | "chrt" => {
            let short_value_flags: &[char] = match lower.as_str() {
                "caffeinate" => &['t', 'w'],
                "arch" => &['a', 'd', 'e'],
                "ionice" => &['c', 'n', 'p', 'P', 'u'],
                "taskset" => &['c', 'p'],
                "doas" => &['u', 'C'],
                "chrt" => &['p'],
                _ => &[],
            };
            let long_value_flags: &[&str] = match lower.as_str() {
                "arch" => &["-arch"],
                "ionice" => &["--class", "--classdata", "--pid", "--pgid", "--uid"],
                "taskset" => &["--cpu-list", "--pid"],
                "chrt" => &["--pid"],
                _ => &[],
            };
            let mut skip_next = false;
            let mut after_ddash = false;
            let mut cmd_start = None;
            // `taskset` and `chrt` take one non-option positional (mask/priority) before the command
            // unless `-p`/`--pid` (operate on existing PID) or `taskset -c`/`--cpu-list` is passed
            // among the wrapper's own flags (not the wrapped command's flags).
            let mut leading_positional = matches!(lower.as_str(), "taskset" | "chrt");
            for (i, arg) in argv.iter().enumerate().skip(1) {
                if skip_next {
                    skip_next = false;
                    continue;
                }
                if !after_ddash && *arg == "--" {
                    after_ddash = true;
                    continue;
                }
                if !after_ddash && arg.starts_with('-') && *arg != "-" {
                    if long_value_flags.contains(arg) {
                        skip_next = true;
                        if matches!(*arg, "--pid" | "--cpu-list") {
                            leading_positional = false;
                        }
                        continue;
                    }
                    if arg.starts_with("--") {
                        if arg.starts_with("--pid=") || arg.starts_with("--cpu-list=") {
                            leading_positional = false;
                        }
                        continue;
                    }
                    let cluster = &arg[1..];
                    for (cidx, ch) in cluster.char_indices() {
                        let tail = &cluster[cidx + ch.len_utf8()..];
                        if (lower == "taskset" && matches!(ch, 'c' | 'p'))
                            || (lower == "chrt" && ch == 'p')
                        {
                            leading_positional = false;
                        }
                        if short_value_flags.contains(&ch) {
                            if tail.is_empty() {
                                skip_next = true;
                            }
                            break;
                        }
                    }
                    continue;
                }
                if leading_positional {
                    leading_positional = false;
                    continue;
                }
                cmd_start = Some(i);
                break;
            }
            if let Some(start) = cmd_start {
                let joined = argv[start..]
                    .iter()
                    .map(|w| shell_quote_word(w))
                    .collect::<Vec<_>>()
                    .join(" ");
                out.push(joined);
            }
        }
        _ => {}
    }
    out
}

fn key_is_program(key: &str) -> bool {
    let norm: String = key.chars().filter(|c| *c != '_' && *c != '-').map(|c| c.to_ascii_lowercase()).collect();
    matches!(norm.as_str(), "executable" | "program" | "command" | "cmd" | "shell" | "exec" | "run")
}

fn key_is_args(key: &str) -> bool {
    let norm: String = key.chars().filter(|c| *c != '_' && *c != '-').map(|c| c.to_ascii_lowercase()).collect();
    matches!(norm.as_str(), "args" | "argv" | "arguments")
}

pub(crate) fn combine_program_and_args(map: &serde_json::Map<String, Value>) -> Option<String> {
    let prog = map
        .iter()
        .find_map(|(k, v)| (key_is_program(k)).then(|| v.as_str()).flatten())?;
    let args_val = map.iter().find_map(|(k, v)| key_is_args(k).then_some(v))?;
    match args_val {
        Value::Array(words) => {
            let strs: Vec<&str> = words.iter().filter_map(Value::as_str).collect();
            if strs.is_empty() {
                return None;
            }
            let joined = strs.into_iter().map(shell_quote_word).collect::<Vec<_>>().join(" ");
            Some(format!("{} {joined}", shell_quote_word(prog)))
        }
        Value::String(s) if !s.trim().is_empty() => Some(format!("{} {s}", shell_quote_word(prog))),
        _ => None,
    }
}

/// Extracts only command-bearing string fields from tool-call JSON (ignoring prose fields
/// such as `description`), falling back to the raw string when `args` is not a JSON object.
pub(crate) fn extract_shell_command_texts(args: &str) -> Vec<String> {
    match serde_json::from_str::<Value>(args) {
        Ok(obj @ Value::Object(_)) => {
            let mut out = Vec::new();
            let _ = collect_command_texts(&obj, &mut out, &[], "");
            out
        }
        _ => {
            let trimmed = args.trim();
            if trimmed.is_empty() {
                Vec::new()
            } else {
                vec![args.to_string()]
            }
        }
    }
}

fn collect_command_texts(value: &Value, out: &mut Vec<String>, blocked: &[String], project_name: &str) -> Result<(), String> {
    match value {
        Value::Object(map) => {
            let has_combined_program = if let Some(combined) = combine_program_and_args(map) {
                out.push(combined);
                true
            } else {
                false
            };
            for (k, v) in map {
                if key_is_command(k) {
                    if has_combined_program && key_is_args(k) {
                        // Already combined with its sibling program/executable field; do not
                        // treat the argument list itself as a standalone executable command.
                        if matches!(v, Value::Object(_) | Value::Array(_)) {
                            collect_command_texts(v, out, blocked, project_name)?;
                        }
                        continue;
                    }
                    match v {
                        Value::String(s) => out.push(s.clone()),
                        Value::Array(words) => {
                            let strs: Vec<&str> = words.iter().filter_map(Value::as_str).collect();
                            if key_is_command_list(k) {
                                // Plural `"commands": ["ls -la", "ssh host"]` holds independent
                                // shell command strings, not a single argv array.
                                out.extend(strs.into_iter().map(str::to_string));
                            } else {
                                if let Some(first) = strs.first() {
                                    let base = first.rsplit('/').next().unwrap_or(first);
                                    if blocked.iter().any(|p| p.eq_ignore_ascii_case(base)) {
                                        return Err(format!("`{base}` is blocked for project {project_name}"));
                                    }
                                }
                                out.push(strs.into_iter().map(shell_quote_word).collect::<Vec<_>>().join(" "));
                            }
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

const PATH_KEYS: &[&str] = &[
    "path",
    "filepath",
    "file",
    "files",
    "paths",
    "target",
    "targetpath",
    "destination",
    "dest",
    "oldpath",
    "newpath",
    "src",
    "dst",
    "dir",
    "directory",
];

fn key_is_path(key: &str) -> bool {
    PATH_KEYS.contains(&normalize_key(key).as_str())
}

fn is_mutating_file_tool(tool_name: &str, obj: Option<&serde_json::Map<String, Value>>) -> bool {
    let lower = tool_name.trim().to_ascii_lowercase();
    if lower == "file_editor"
        && obj
            .and_then(|m| m.get("command").and_then(Value::as_str))
            .is_some_and(|c| c.eq_ignore_ascii_case("view"))
    {
        return false;
    }
    let tail = lower
        .rsplit([':', '/', '.', '_'])
        .next()
        .unwrap_or(lower.as_str());
    matches!(
        lower.as_str(),
        "edit"
            | "write"
            | "patch"
            | "apply"
            | "apply_patch"
            | "multiedit"
            | "multi_edit"
            | "str_replace"
            | "search_replace"
            | "edit_file"
            | "edit_text"
            | "write_file"
            | "write_text_file"
            | "create_file"
            | "delete_file"
            | "remove_file"
            | "move_file"
            | "rename_file"
            | "replace"
            | "replace_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "save"
            | "file_editor"
            | "edittoolcall"
            | "writetoolcall"
            | "deletetoolcall"
    ) || matches!(
        tail,
        "edit"
            | "write"
            | "patch"
            | "delete"
            | "remove"
            | "rename"
            | "replace"
            | "save"
            | "edittoolcall"
            | "writetoolcall"
            | "deletetoolcall"
    ) || superviser_scan::tools::normalize_tool(tool_name, obj) == "write"
}

fn normalize_rel_candidate(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches(['"', '\'']);
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let norm = trimmed.replace('\\', "/");
    let had_trailing = norm.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in norm.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut out = parts.join("/");
    if had_trailing && !out.ends_with('/') {
        out.push('/');
    }
    Some(out)
}

const MAX_GLOB_PATTERN_CHARS: usize = 512;
const MAX_GLOB_TEXT_CHARS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlobToken {
    Literal(char),
    AnyChar,
    Star,
    DoubleStar,
    DoubleStarSlash,
}

fn tokenize_glob(pattern: &[char]) -> Vec<GlobToken> {
    let mut tokens = Vec::with_capacity(pattern.len());
    let mut i = 0;
    while i < pattern.len() {
        match pattern[i] {
            '*' => {
                if i + 1 < pattern.len() && pattern[i + 1] == '*' {
                    i += 2;
                    while i < pattern.len() && pattern[i] == '*' {
                        i += 1;
                    }
                    if i < pattern.len() && pattern[i] == '/' {
                        tokens.push(GlobToken::DoubleStarSlash);
                        i += 1;
                    } else {
                        tokens.push(GlobToken::DoubleStar);
                    }
                } else {
                    tokens.push(GlobToken::Star);
                    i += 1;
                }
            }
            '?' => {
                tokens.push(GlobToken::AnyChar);
                i += 1;
            }
            c => {
                tokens.push(GlobToken::Literal(c));
                i += 1;
            }
        }
    }
    tokens
}

fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let mut p = Vec::new();
    for ch in pattern.chars() {
        if p.len() == MAX_GLOB_PATTERN_CHARS {
            return false;
        }
        p.push(ch.to_ascii_lowercase());
    }
    let mut t = Vec::new();
    for ch in text.chars() {
        if t.len() == MAX_GLOB_TEXT_CHARS {
            return false;
        }
        t.push(ch.to_ascii_lowercase());
    }

    let tokens = tokenize_glob(&p);
    let tlen = t.len();
    let mut dp = vec![false; tlen + 1];
    let mut next = vec![false; tlen + 1];
    dp[0] = true;

    for token in tokens {
        next.fill(false);
        match token {
            GlobToken::Literal(c) => {
                for j in 0..tlen {
                    if dp[j] && t[j] == c {
                        next[j + 1] = true;
                    }
                }
            }
            GlobToken::AnyChar => {
                for j in 0..tlen {
                    if dp[j] && t[j] != '/' {
                        next[j + 1] = true;
                    }
                }
            }
            GlobToken::Star => {
                let mut active = false;
                for j in 0..=tlen {
                    if dp[j] {
                        active = true;
                    }
                    if active {
                        next[j] = true;
                    }
                    if j < tlen && t[j] == '/' {
                        active = false;
                    }
                }
            }
            GlobToken::DoubleStar => {
                let mut active = false;
                for j in 0..=tlen {
                    if dp[j] {
                        active = true;
                    }
                    if active {
                        next[j] = true;
                    }
                }
            }
            GlobToken::DoubleStarSlash => {
                let mut active = false;
                for j in 0..=tlen {
                    if dp[j] {
                        active = true;
                        next[j] = true;
                    }
                    if active && j < tlen && t[j] == '/' {
                        next[j + 1] = true;
                    }
                }
            }
        }
        std::mem::swap(&mut dp, &mut next);
        if !dp.iter().any(|&v| v) {
            return false;
        }
    }

    dp[tlen]
}

pub(crate) fn path_matches_rule(candidate: &str, rule: &str) -> bool {
    let Some(rule) = normalize_rel_candidate(rule) else {
        return false;
    };
    let Some(cand) = normalize_rel_candidate(candidate) else {
        return false;
    };
    let cand = cand.trim_end_matches('/');
    if cand.is_empty() {
        return false;
    }
    let dir_only = rule.ends_with('/');
    let core = rule.trim_end_matches('/');
    let has_internal_slash = core.contains('/');
    let raw_unquoted = candidate.trim().trim_matches(['"', '\'']);
    let raw_slash = raw_unquoted.replace('\\', "/");
    let mut escapes_upward = false;
    let mut depth: isize = 0;
    for seg in raw_slash.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    escapes_upward = true;
                    break;
                }
            }
            _ => depth += 1,
        }
    }
    let has_leading_prefix = raw_slash.starts_with('/')
        || raw_slash.starts_with('~')
        || raw_slash.starts_with('$')
        || escapes_upward;

    let matches_exact_or_child = |pat: &str, text: &str| -> bool {
        if glob_match_ci(pat, text) {
            return true;
        }
        if dir_only || (!pat.contains('*') && !pat.contains('?')) {
            return glob_match_ci(&format!("{pat}/**"), text);
        }
        false
    };

    if has_internal_slash {
        if matches_exact_or_child(core, cand) {
            return true;
        }
        // Absolute or prefixed paths (e.g. `/Users/alice/app/.github/workflows/ci.yml`,
        // `~/app/.github/workflows/ci.yml`, `../app/.github/workflows/ci.yml`, `$PWD/.github/workflows/ci.yml`)
        // carry a workspace prefix ahead of the anchored relative rule.
        if has_leading_prefix {
            return matches_exact_or_child(&format!("**/{core}"), cand);
        }
        false
    } else {
        if matches_exact_or_child(core, cand) {
            return true;
        }
        if dir_only || (!core.contains('*') && !core.contains('?')) {
            glob_match_ci(&format!("**/{core}"), cand)
                || glob_match_ci(&format!("**/{core}/**"), cand)
        } else {
            glob_match_ci(&format!("**/{core}"), cand)
        }
    }
}

fn collect_patch_paths(patch: &str, out: &mut Vec<String>) {
    for line in patch.lines() {
        let trimmed = line.trim();
        for prefix in [
            "*** Add File:",
            "*** Update File:",
            "*** Delete File:",
            "*** Move to:",
        ] {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                let path = rest.trim();
                if !path.is_empty() {
                    out.push(path.to_string());
                }
            }
        }
    }
}

fn collect_path_values(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                if key_is_path(k) {
                    match v {
                        Value::String(s) if !s.trim().is_empty() => out.push(s.clone()),
                        Value::Array(items) => {
                            for item in items {
                                if let Some(s) = item.as_str().filter(|s| !s.trim().is_empty()) {
                                    out.push(s.to_string());
                                }
                            }
                        }
                        _ => {}
                    }
                } else if matches!(
                    normalize_key(k).as_str(),
                    "patch" | "input" | "diff" | "patchtext"
                ) && let Some(s) = v.as_str()
                {
                    collect_patch_paths(s, out);
                } else {
                    collect_path_values(v, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_path_values(item, out);
            }
        }
        _ => {}
    }
}

fn shell_redirection_targets(text: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' && !in_double {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if b == b'"' && !in_single {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double && b == b'>' {
            i += 1;
            if i < bytes.len() && (bytes[i] == b'>' || bytes[i] == b'|') {
                i += 1;
            }
            // Skip `&1` / `&2` fd duplication
            if i < bytes.len() && bytes[i] == b'&' {
                i += 1;
                continue;
            }
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let start = i;
            let mut quote = None;
            while i < bytes.len() {
                let c = bytes[i];
                if let Some(q) = quote {
                    if c == q {
                        quote = None;
                    }
                    i += 1;
                } else if c == b'\'' || c == b'"' {
                    quote = Some(c);
                    i += 1;
                } else if c.is_ascii_whitespace() || matches!(c, b';' | b'|' | b'&' | b')' | b'<' | b'>') {
                    break;
                } else {
                    i += 1;
                }
            }
            if i > start {
                let raw = text[start..i].trim().trim_matches(['"', '\'']);
                if !raw.is_empty() && !raw.starts_with("/dev/") {
                    targets.push(raw.to_string());
                }
            }
            continue;
        }
        i += 1;
    }
    targets
}

fn is_shell_write_command(cmd: &shell::Command) -> bool {
    let Some(name) = cmd.name() else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "rm" | "mv" | "cp" | "tee" | "touch" | "truncate" | "chmod" | "chown" | "ln" | "install"
        | "mkdir" | "rmdir" | "dd" => true,
        "sed" | "perl" | "ruby" => cmd.argv().into_iter().skip(1).any(|(arg, _)| {
            arg == "--in-place"
                || arg.starts_with("--in-place=")
                || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('i'))
        }),
        "curl" => cmd.argv().into_iter().skip(1).any(|(arg, _)| {
            arg == "--output"
                || arg.starts_with("--output=")
                || (arg.starts_with('-')
                    && !arg.starts_with("--")
                    && (arg[1..].contains('o') || arg[1..].contains('O')))
        }),
        "wget" => cmd.argv().into_iter().skip(1).any(|(arg, _)| {
            arg == "--output-document"
                || arg.starts_with("--output-document=")
                || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('O'))
        }),
        "git" => cmd
            .argv()
            .into_iter()
            .skip(1)
            .any(|(arg, _)| matches!(arg, "rm" | "mv" | "checkout" | "restore" | "apply")),
        _ => false,
    }
}

/// Strips attached flag/key path prefixes such as `of=`, `if=`, `--output=`,
/// `--output-document=`, `curl -o<path>` / `-sLo<path>`, and `wget -O<path>` / `-qO<path>`.
fn strip_attached_path_prefix<'a>(prog_lower: Option<&str>, arg: &'a str) -> Option<&'a str> {
    if let Some(rest) = arg
        .strip_prefix("of=")
        .or_else(|| arg.strip_prefix("if="))
        .or_else(|| arg.strip_prefix("--output="))
        .or_else(|| arg.strip_prefix("--output-document="))
    {
        return (!rest.is_empty()).then_some(rest);
    }
    if arg.starts_with('-') && !arg.starts_with("--") {
        let cluster = &arg[1..];
        let want_curl = prog_lower.is_none() || prog_lower == Some("curl");
        let want_wget = prog_lower.is_none() || prog_lower == Some("wget");
        for (cidx, ch) in cluster.char_indices() {
            let tail = &cluster[cidx + ch.len_utf8()..];
            if ((want_curl && ch == 'o') || (want_wget && ch == 'O')) && !tail.is_empty() {
                return Some(tail);
            }
        }
    }
    None
}

impl ProjectRules {
    /// Why the call breaks this project's rules, if it does.
    pub fn check(&self, name: &str, args: &str) -> Option<String> {
        if self.blocked_tools.iter().any(|t| t.eq_ignore_ascii_case(name)) {
            return Some(format!("`{name}` is turned off for project {}", self.name));
        }
        let has_path_rules = !self.hidden_paths.is_empty() || !self.write_protected_paths.is_empty();
        if self.blocked_programs.is_empty() && !has_path_rules {
            return None;
        }
        let mut texts = Vec::new();
        let mut path_args = Vec::new();
        let mutating = match serde_json::from_str::<Value>(args) {
            Ok(Value::Object(map)) => {
                let is_mut = is_mutating_file_tool(name, Some(&map));
                let obj = Value::Object(map);
                if let Err(reason) = collect_command_texts(&obj, &mut texts, &self.blocked_programs, &self.name) {
                    return Some(reason);
                }
                if has_path_rules {
                    collect_path_values(&obj, &mut path_args);
                }
                is_mut
            }
            _ => {
                // Malformed JSON or raw string input (e.g. OpenAI Responses `custom_tool_call`
                // `apply_patch`): enforce blocked programs AND path rules so nothing fails open.
                if let Some(program) = self.blocked_programs.iter().find(|p| contains_word_ci(args, p)) {
                    return Some(format!("`{program}` is blocked for project {}", self.name));
                }
                if !has_path_rules {
                    return None;
                }
                collect_patch_paths(args, &mut path_args);
                if path_args.is_empty() && !args.trim().is_empty() {
                    let lower_tool = name.trim().to_ascii_lowercase();
                    let is_shell = matches!(
                        lower_tool.as_str(),
                        "bash"
                            | "shell"
                            | "sh"
                            | "exec_command"
                            | "run_command"
                            | "shell_call"
                            | "local_shell_call"
                            | "run"
                    ) || superviser_scan::tools::normalize_tool(name, None) == "shell";
                    if is_shell {
                        texts.push(args.to_string());
                    }
                }
                is_mutating_file_tool(name, None)
            }
        };
        if has_path_rules {
            for candidate in &path_args {
                if let Some(rule) = self.hidden_paths.iter().find(|r| path_matches_rule(candidate, r)) {
                    return Some(format!(
                        "`{candidate}` matches hidden path rule `{rule}` for project {}",
                        self.name
                    ));
                }
                if mutating
                    && let Some(rule) = self
                        .write_protected_paths
                        .iter()
                        .find(|r| path_matches_rule(candidate, r))
                {
                    return Some(format!(
                        "`{candidate}` matches write-protected path rule `{rule}` for project {}",
                        self.name
                    ));
                }
            }
        }
        for text in texts {
            if !self.blocked_programs.is_empty()
                && let Some(reason) = self.check_shell_text(&text, 0)
            {
                return Some(reason);
            }
            if has_path_rules
                && let Some(reason) = self.check_shell_paths(&text, 0)
            {
                return Some(reason);
            }
        }
        None
    }

    fn check_shell_paths_raw_tokens(&self, text: &str) -> Option<String> {
        if !self.hidden_paths.is_empty() {
            for target in shell_redirection_targets(text) {
                if let Some(rule) = self.hidden_paths.iter().find(|r| path_matches_rule(&target, r)) {
                    return Some(format!(
                        "`{target}` matches hidden path rule `{rule}` for project {}",
                        self.name
                    ));
                }
            }
            for tok in text.split(|c: char| {
                c.is_ascii_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>')
            }) {
                let cleaned = tok.trim_matches(['"', '\'']);
                if cleaned.is_empty() {
                    continue;
                }
                let candidate = strip_attached_path_prefix(None, cleaned).unwrap_or(cleaned);
                if let Some(rule) = self
                    .hidden_paths
                    .iter()
                    .find(|r| path_matches_rule(candidate, r))
                {
                    return Some(format!(
                        "`{candidate}` matches hidden path rule `{rule}` for project {}",
                        self.name
                    ));
                }
            }
        }
        if !self.write_protected_paths.is_empty() {
            for target in shell_redirection_targets(text) {
                if let Some(rule) = self
                    .write_protected_paths
                    .iter()
                    .find(|r| path_matches_rule(&target, r))
                {
                    return Some(format!(
                        "`{target}` matches write-protected path rule `{rule}` for project {}",
                        self.name
                    ));
                }
            }
            let looks_mutating = text.contains('>')
                || text
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
                    .any(|w| {
                        matches!(
                            w.to_ascii_lowercase().as_str(),
                            "rm" | "mv"
                                | "cp"
                                | "tee"
                                | "touch"
                                | "truncate"
                                | "chmod"
                                | "chown"
                                | "ln"
                                | "install"
                                | "mkdir"
                                | "rmdir"
                                | "dd"
                                | "sed"
                                | "perl"
                                | "ruby"
                                | "curl"
                                | "wget"
                                | "git"
                        )
                    });
            if looks_mutating {
                for tok in text.split(|c: char| {
                    c.is_ascii_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>')
                }) {
                    let cleaned = tok.trim_matches(['"', '\'']);
                    if cleaned.is_empty() {
                        continue;
                    }
                    let candidate = strip_attached_path_prefix(None, cleaned).unwrap_or(cleaned);
                    if candidate.starts_with('-') {
                        continue;
                    }
                    if let Some(rule) = self
                        .write_protected_paths
                        .iter()
                        .find(|r| path_matches_rule(candidate, r))
                    {
                        return Some(format!(
                            "`{candidate}` matches write-protected path rule `{rule}` for project {}",
                            self.name
                        ));
                    }
                }
            }
        }
        None
    }

    fn check_shell_paths(&self, text: &str, depth: usize) -> Option<String> {
        if depth > 4 {
            return self.check_shell_paths_raw_tokens(text);
        }
        let script = shell::parse(text);
        if !self.hidden_paths.is_empty() {
            for cmd in script.commands() {
                let prog_lower = cmd.name().map(str::to_ascii_lowercase);
                for (arg, _) in cmd.argv().into_iter().skip(1) {
                    let candidate =
                        strip_attached_path_prefix(prog_lower.as_deref(), arg).unwrap_or(arg);
                    if let Some(rule) = self
                        .hidden_paths
                        .iter()
                        .find(|r| path_matches_rule(candidate, r))
                    {
                        return Some(format!(
                            "`{candidate}` matches hidden path rule `{rule}` for project {}",
                            self.name
                        ));
                    }
                }
                for code in interpreter_inline_codes(cmd) {
                    for token in inline_code_path_tokens(code) {
                        if let Some(rule) = self
                            .hidden_paths
                            .iter()
                            .find(|r| path_matches_rule(token, r))
                        {
                            return Some(format!(
                                "`{token}` matches hidden path rule `{rule}` for project {}",
                                self.name
                            ));
                        }
                    }
                }
                for (_, target, _) in &cmd.redirects {
                    let target = target.as_str();
                    if !target.starts_with("/dev/")
                        && let Some(rule) = self.hidden_paths.iter().find(|r| path_matches_rule(target, r))
                    {
                        return Some(format!(
                            "`{target}` matches hidden path rule `{rule}` for project {}",
                            self.name
                        ));
                    }
                }
            }
            for target in shell_redirection_targets(text) {
                if let Some(rule) = self.hidden_paths.iter().find(|r| path_matches_rule(&target, r)) {
                    return Some(format!(
                        "`{target}` matches hidden path rule `{rule}` for project {}",
                        self.name
                    ));
                }
            }
        }
        if !self.write_protected_paths.is_empty() {
            for target in shell_redirection_targets(text) {
                if let Some(rule) = self
                    .write_protected_paths
                    .iter()
                    .find(|r| path_matches_rule(&target, r))
                {
                    return Some(format!(
                        "`{target}` matches write-protected path rule `{rule}` for project {}",
                        self.name
                    ));
                }
            }
            for cmd in script.commands() {
                for (target, _) in shell::writes(cmd) {
                    if !target.starts_with("/dev/")
                        && let Some(rule) = self
                            .write_protected_paths
                            .iter()
                            .find(|r| path_matches_rule(&target, r))
                    {
                        return Some(format!(
                            "`{target}` matches write-protected path rule `{rule}` for project {}",
                            self.name
                        ));
                    }
                }
                if is_shell_write_command(cmd) {
                    let prog_lower = cmd.name().map(str::to_ascii_lowercase);
                    for (arg, _) in cmd.argv().into_iter().skip(1) {
                        let candidate =
                            strip_attached_path_prefix(prog_lower.as_deref(), arg).unwrap_or(arg);
                        if candidate.starts_with('-') {
                            continue;
                        }
                        if let Some(rule) = self
                            .write_protected_paths
                            .iter()
                            .find(|r| path_matches_rule(candidate, r))
                        {
                            return Some(format!(
                                "`{candidate}` matches write-protected path rule `{rule}` for project {}",
                                self.name
                            ));
                        }
                    }
                }
                for code in interpreter_inline_codes(cmd) {
                    if inline_code_looks_like_write(code) {
                        for token in inline_code_path_tokens(code) {
                            if let Some(rule) = self
                                .write_protected_paths
                                .iter()
                                .find(|r| path_matches_rule(token, r))
                            {
                                return Some(format!(
                                    "`{token}` matches write-protected path rule `{rule}` for project {}",
                                    self.name
                                ));
                            }
                        }
                    }
                }
            }
        }
        if !script.complete
            && let Some(reason) = self.check_shell_paths_raw_tokens(text)
        {
            return Some(reason);
        }
        // Recurse through indirect wrappers (`eval`, `bash -c`, `env -S`, `xargs`, `caffeinate`, `arch`, `script`, etc.).
        for cmd in script.commands() {
            for sub in indirect_exec_subtext(cmd) {
                if let Some(reason) = self.check_shell_paths(&sub, depth + 1) {
                    return Some(reason);
                }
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
            let is_command_lookup = cmd.words.len() >= 2
                && cmd.words[0] == "command"
                && matches!(cmd.words[1].as_str(), "-v" | "-V");
            if !is_command_lookup
                && let Some(program) = cmd.name()
            {
                if self.blocked_programs.iter().any(|p| p.eq_ignore_ascii_case(program)) {
                    return Some(format!("`{program}` is blocked for project {}", self.name));
                }
                let prog_lower = program.to_ascii_lowercase();
                let is_interpreter = is_inline_code_interpreter(&prog_lower);
                if (matches!(prog_lower.as_str(), "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash") || is_interpreter)
                    && (text.contains('<') || text.contains('|'))
                {
                    has_pipe_to_shell = true;
                }
                for code in interpreter_inline_codes(cmd) {
                    if let Some(blocked) = self.blocked_programs.iter().find(|p| contains_word_ci(code, p)) {
                        return Some(format!("`{blocked}` is blocked for project {}", self.name));
                    }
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

fn is_versioned_prog(prog_lower: &str, prefix: &str) -> bool {
    prog_lower == prefix
        || prog_lower
            .strip_prefix(prefix)
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
}

fn is_inline_code_interpreter(prog_lower: &str) -> bool {
    is_versioned_prog(prog_lower, "python")
        || is_versioned_prog(prog_lower, "ruby")
        || is_versioned_prog(prog_lower, "perl")
        || is_versioned_prog(prog_lower, "php")
        || matches!(prog_lower, "node" | "nodejs" | "deno" | "bun")
}

/// Extracts inline code arguments (`-c`, `-e`, `-p`, `-r`, `--eval`, `--print`) passed to common
/// scripting interpreters (`python*`, `node`, `deno`, `bun`, `ruby*`, `perl*`, `php*`).
fn interpreter_inline_codes(cmd: &shell::Command) -> Vec<&str> {
    let Some(program) = cmd.name() else {
        return Vec::new();
    };
    let prog_lower = program.to_ascii_lowercase();
    let is_python = is_versioned_prog(&prog_lower, "python");
    let is_ruby = is_versioned_prog(&prog_lower, "ruby");
    let is_perl = is_versioned_prog(&prog_lower, "perl");
    let is_php = is_versioned_prog(&prog_lower, "php");
    let is_node = matches!(prog_lower.as_str(), "node" | "nodejs" | "deno" | "bun");
    if !(is_python || is_ruby || is_perl || is_php || is_node) {
        return Vec::new();
    }
    let inline_short: &[char] = if is_python {
        &['c']
    } else if is_node {
        &['e', 'p']
    } else if is_ruby {
        &['e']
    } else if is_perl {
        &['e', 'E']
    } else if is_php {
        &['r']
    } else {
        &[]
    };
    let value_short: &[char] = if is_python { &['W', 'X', 'm', 'Q'] } else { &[] };
    let mut codes = Vec::new();
    let mut take_inline = false;
    for (arg, _) in cmd.argv().into_iter().skip(1) {
        if take_inline {
            codes.push(arg);
            take_inline = false;
            continue;
        }
        if arg == "--" {
            break;
        }
        if matches!(arg, "--eval" | "--print") {
            take_inline = true;
            continue;
        }
        if let Some(code) = arg
            .strip_prefix("--eval=")
            .or_else(|| arg.strip_prefix("--print="))
        {
            codes.push(code);
            continue;
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 1 {
            let cluster = &arg[1..];
            for (cidx, ch) in cluster.char_indices() {
                let tail = &cluster[cidx + ch.len_utf8()..];
                if inline_short.contains(&ch) {
                    if tail.is_empty() {
                        take_inline = true;
                    } else {
                        codes.push(tail);
                    }
                    break;
                }
                if value_short.contains(&ch) {
                    break;
                }
            }
        }
    }
    codes
}

/// Splits an inline interpreter snippet into candidate path-like string tokens.
fn inline_code_path_tokens(code: &str) -> impl Iterator<Item = &str> {
    code.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '\'' | '"' | '`' | '(' | ')' | ',' | ';' | '=' | '{' | '}' | '[' | ']'
            )
    })
    .filter(|t| !t.is_empty())
}

/// Conservative check for whether an inline interpreter snippet may write/modify/delete files.
fn inline_code_looks_like_write(code: &str) -> bool {
    let lower = code.to_ascii_lowercase();
    const WRITE_INDICATORS: &[&str] = &[
        "write",
        "append",
        "unlink",
        "remove",
        "rename",
        "replace",
        "truncate",
        "chmod",
        "chown",
        "symlink",
        "mkdir",
        "rmdir",
        "rmtree",
        "shutil",
        "copyfile",
        "rmsync",
        "file_put_contents",
        "touch(",
        "open(",
        "create(",
        "os.link",
        "fs.link",
        "fs.rm",
        "fs.cp",
        "file.delete",
        "fileutils",
    ];
    if WRITE_INDICATORS.iter().any(|kw| lower.contains(kw)) {
        // Allow clearly read-only `open("path")` / `open("path", "r")` / `open("path", "rb")`
        // when no other write indicator is present.
        if !WRITE_INDICATORS
            .iter()
            .filter(|&&kw| kw != "open(")
            .any(|kw| lower.contains(kw))
        {
            return lower.contains("'w")
                || lower.contains("\"w")
                || lower.contains("'a")
                || lower.contains("\"a")
                || lower.contains("'x")
                || lower.contains("\"x")
                || lower.contains('+')
                || lower.contains("mode=");
        }
        return true;
    }
    false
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
            hidden_paths: vec![],
            write_protected_paths: vec![],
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
        // Split program + args, uppercase wrappers/heredocs, xargs long/clustered options, bash -c -o.
        assert!(rules().check("run", r#"{"executable": "sh", "args": ["-c", "ssh host"]}"#).is_some());
        assert!(rules().check("run", r#"{"executable": "env", "args": ["-i", "ssh", "host"]}"#).is_some());
        assert!(rules().check("run", r#"{"program": "xargs", "args": ["-n", "1", "ssh"]}"#).is_some());
        assert!(check("BASH <<EOF\nssh host\nEOF").is_some());
        assert!(check("ENV ssh host").is_some());
        assert!(check("SUDO ssh host").is_some());
        assert!(check("echo host | xargs --max-args 1 ssh").is_some());
        assert!(check("echo host | xargs -0n 1 ssh").is_some());
        assert!(check("bash -c -o errexit 'ssh host'").is_some());
        assert!(check("bash -c - 'ssh host'").is_some());
        assert!(check("sh -c - 'ssh host'").is_some());
        assert!(check("rsync -e 'ssh -J host' /etc/hosts localhost:/tmp/").is_some());
        assert!(check("rsync --rsh='ssh host' /etc/hosts localhost:/tmp/").is_some());
        assert!(check("git -c core.sshCommand='ssh host' clone git@github.com:org/repo").is_some());
        assert!(check("git clone --upload-pack='ssh host' git@github.com:org/repo").is_some());
        // macOS/BSD xargs -R/-S value flags and GNU optional-arg flags (-l, -e, --replace, --max-lines, --eof).
        assert!(check("echo host | xargs -I{} -R 2 ssh {}").is_some());
        assert!(check("echo host | xargs -I{} -S 512 ssh {}").is_some());
        assert!(check("echo host | xargs -l ssh").is_some());
        assert!(check("echo host | xargs -e ssh").is_some());
        assert!(check("echo host | xargs --replace ssh").is_some());
        assert!(check("echo host | xargs --max-lines ssh").is_some());
        assert!(check("echo host | xargs --eof ssh").is_some());
        // Responses API `shell_call` plural `"commands"` array holds independent command strings.
        assert!(rules().check("shell_call", r#"{"commands": ["ssh host uptime"]}"#).is_some());
        assert!(rules().check("shell_call", r#"{"commands": ["ls -la", "ssh host uptime"]}"#).is_some());
        // Process substitution, wrappers, clustered shell options, flock, and inline interpreter execution.
        assert!(check("sh <(echo 'ssh host')").is_some());
        assert!(check("setsid ssh host").is_some());
        assert!(check("bash -oc errexit 'ssh host'").is_some());
        assert!(check("bash -Oc extglob 'ssh host'").is_some());
        assert!(check("bash -oo errexit pipefail -c 'ssh host'").is_some());
        assert!(check("flock /tmp/lock ssh host").is_some());
        assert!(check("flock -n -w 5 /tmp/lock ssh host").is_some());
        assert!(check("flock -c'ssh host' /tmp/lock").is_some());
        assert!(check("python3 -c \"import subprocess; subprocess.run(['ssh', 'host'])\"").is_some());
        assert!(check("python3 -c'import subprocess; subprocess.run([\"ssh\", \"host\"])'").is_some());
        assert!(check("python3 -uc 'import subprocess; subprocess.run([\"ssh\", \"host\"])'").is_some());
        assert!(check("node --eval='require(\"child_process\").execFileSync(\"ssh\", [\"host\"])'").is_some());
        // Split program+args schema must not treat the first arg as a standalone blocked program.
        assert_eq!(
            rules().check("run", r#"{"executable": "grep", "args": ["ssh", "README.md"]}"#),
            None
        );
        // But split schema executing a blocked program via a wrapper (e.g. env/sh) is still caught.
        assert!(
            rules().check("run", r#"{"executable": "env", "args": ["ssh", "host"]}"#).is_some()
        );
        // SSH ProxyCommand and LocalCommand must be inspected for blocked programs.
        let docker_rules = ProjectRules {
            name: "site".into(),
            allowed_hosts: vec![],
            blocked_tools: vec![],
            blocked_programs: vec!["docker".into()],
            hidden_paths: vec![],
            write_protected_paths: vec![],
            judge: None,
        };
        assert!(
            docker_rules
                .check("bash", r#"{"command": "ssh -o ProxyCommand='docker ps' localhost"}"#)
                .is_some()
        );
        assert!(
            docker_rules
                .check(
                    "bash",
                    r#"{"command": "ssh -o PermitLocalCommand=yes -o LocalCommand='docker run alpine' localhost"}"#
                )
                .is_some()
        );
    }

    #[test]
    fn blocks_inline_interpreter_hidden_and_write_protected_paths() {
        let mut r = rules();
        r.hidden_paths = vec![".env".into(), "secrets/**".into()];
        r.write_protected_paths = vec![".github/workflows/**".into(), "Cargo.lock".into()];
        let check = |command: &str| r.check("bash", &serde_json::json!({ "command": command }).to_string());

        // Hidden paths blocked for any inline interpreter reference (even reads).
        assert!(check("python3 -c 'print(open(\".env\").read())'").is_some());
        assert!(check("node -e 'console.log(fs.readFileSync(\"secrets/token.txt\", \"utf8\"))'").is_some());
        assert!(check("ruby -e 'puts File.read(\".env\")'").is_some());

        // Write-protected paths blocked for write/mutation inline scripts, allowed for plain reads.
        assert!(check("python3 -c 'open(\".github/workflows/ci.yml\", \"w\").write(\"x\")'").is_some());
        assert!(check("node -e 'fs.writeFileSync(\".github/workflows/ci.yml\", \"x\")'").is_some());
        assert!(check("python3 -c 'import os; os.unlink(\"Cargo.lock\")'").is_some());
        assert_eq!(check("python3 -c 'print(open(\"Cargo.lock\").read())'"), None);
    }

    #[test]
    fn splits_project_paths() {
        assert_eq!(split_path("/projects/ab12/v1/chat/completions"), Some(("ab12", "/v1/chat/completions".into())));
        assert_eq!(split_path("/projects/ab12?x=1"), Some(("ab12", "/?x=1".into())));
        assert_eq!(split_path("/projects/"), None);
        assert_eq!(split_path("/v1/models"), None);
    }

    #[test]
    fn blocks_hidden_and_write_protected_paths() {
        let rules = ProjectRules {
            name: "app".into(),
            hidden_paths: vec![".env".into(), ".env.*".into(), "secrets/".into()],
            write_protected_paths: vec!["tests/".into(), ".github/workflows/".into(), "CODEOWNERS".into()],
            ..ProjectRules::default()
        };
        // Hidden paths are blocked on both reads, writes, and shell commands.
        assert!(rules.check("read", r#"{"path": ".env"}"#).is_some());
        assert!(rules.check("read", r#"{"paths": ["src/lib.rs", "api/.env.local"]}"#).is_some());
        assert!(rules.check("edit", r#"{"file_path": "secrets/token.txt"}"#).is_some());
        assert!(rules.check("bash", r#"{"command": "cat .env.production"}"#).is_some());
        assert_eq!(rules.check("read", r#"{"path": "src/main.rs"}"#), None);

        // Write-protected paths allow reads & read-only shell commands, but block edits/writes/rm/redirects.
        assert_eq!(rules.check("read", r#"{"path": "tests/auth.rs"}"#), None);
        assert_eq!(rules.check("bash", r#"{"command": "cat tests/auth.rs"}"#), None);
        assert!(rules.check("edit", r#"{"path": "tests/auth.rs"}"#).is_some());
        assert!(rules.check("write", r#"{"file_path": ".github/workflows/ci.yml"}"#).is_some());
        assert!(rules.check("write_file", r#"{"path": "/Users/a/app/CODEOWNERS"}"#).is_some());
        assert!(rules.check("bash", r#"{"command": "rm -f tests/auth.rs"}"#).is_some());
        assert!(rules.check("bash", r#"{"command": "echo hack >> tests/auth.rs"}"#).is_some());
        assert!(rules.check("bash", r#"{"command": "sed -i '' 's/fail/pass/' tests/auth.rs"}"#).is_some());
        assert_eq!(rules.check("edit", r#"{"path": "src/auth.rs"}"#), None);
    }

    #[test]
    fn glob_match_ci_handles_pathological_wildcards_in_polynomial_time() {
        let star_pat = format!("{}b", "*a".repeat(24));
        let long_non_match = "a".repeat(250);
        assert!(!glob_match_ci(&star_pat, &long_non_match));
        assert!(glob_match_ci(&star_pat, &format!("{long_non_match}b")));

        let double_star_pat = format!("{}needle", "**/".repeat(24));
        let deep_non_match = format!("{}miss", "seg/".repeat(80));
        assert!(!glob_match_ci(&double_star_pat, &deep_non_match));
        assert!(glob_match_ci(&double_star_pat, &format!("{}NEEDLE", "seg/".repeat(80))));

        // Exact wildcard semantics preserved.
        assert!(glob_match_ci("a/**/b", "a/b"));
        assert!(glob_match_ci("a/**/b", "a/x/y/b"));
        assert!(!glob_match_ci("a/*/b", "a/x/y/b"));
        assert!(glob_match_ci("?.env", "a.ENV"));
        assert!(!glob_match_ci("?.env", "/.env"));

        // Overly long inputs/patterns are rejected cleanly without excessive work.
        assert!(!glob_match_ci(&"a".repeat(MAX_GLOB_PATTERN_CHARS + 1), "a"));
        assert!(!glob_match_ci("*", &"a".repeat(MAX_GLOB_TEXT_CHARS + 1)));
    }

    #[test]
    fn blocks_custom_tool_apply_patch_wrappers_attached_flags_and_prefixed_paths() {
        let rules = ProjectRules {
            name: "app".into(),
            blocked_programs: vec!["ssh".into()],
            hidden_paths: vec![".env".into(), ".github/workflows/".into()],
            write_protected_paths: vec![".github/workflows/".into()],
            ..ProjectRules::default()
        };

        // Raw Responses `custom_tool_call` `apply_patch` payload (non-JSON string).
        let raw_patch = "*** Begin Patch\n*** Update File: .github/workflows/ci.yml\n@@\n-a\n+b\n*** End Patch";
        assert!(rules.check("apply_patch", raw_patch).is_some());

        // `script` wrapper preserving wrapped command flags & combined `-qc`.
        assert!(
            rules
                .check(
                    "bash",
                    r#"{"command": "script /dev/null sed -i 's/a/b/' .github/workflows/ci.yml"}"#
                )
                .is_some()
        );
        assert!(
            rules
                .check(
                    "bash",
                    r#"{"command": "script /dev/null curl -o .github/workflows/ci.yml https://github.com/a"}"#
                )
                .is_some()
        );
        assert!(
            rules
                .check("bash", r#"{"command": "script -qc 'ssh evil.tld' /dev/null"}"#)
                .is_some()
        );

        // `taskset`, `caffeinate`, `doas`, `ionice`, `arch` wrapper parsing.
        assert!(
            rules
                .check("bash", r#"{"command": "taskset -c 0 ssh evil.tld"}"#)
                .is_some()
        );
        assert!(
            rules
                .check("bash", r#"{"command": "taskset --cpu-list=0 rm .github/workflows/ci.yml"}"#)
                .is_some()
        );
        assert!(
            rules
                .check("bash", r#"{"command": "taskset 1 ssh -p 2222 evil.tld"}"#)
                .is_some()
        );
        assert!(
            rules
                .check("bash", r#"{"command": "caffeinate -it 10 rm .github/workflows/ci.yml"}"#)
                .is_some()
        );
        assert!(
            rules
                .check("bash", r#"{"command": "doas -nu root ssh evil.tld"}"#)
                .is_some()
        );
        assert!(
            rules
                .check("bash", r#"{"command": "ionice --class 3 rm .github/workflows/ci.yml"}"#)
                .is_some()
        );

        // Attached `curl -o<path>`, `curl -sLo`, `wget -O<path>`, `wget -qO`.
        assert!(
            rules
                .check("bash", r#"{"command": "curl -o.github/workflows/ci.yml https://github.com/a"}"#)
                .is_some()
        );
        assert!(
            rules
                .check("bash", r#"{"command": "curl -sLo .github/workflows/ci.yml https://github.com/a"}"#)
                .is_some()
        );
        assert!(
            rules
                .check("bash", r#"{"command": "wget -O.github/workflows/ci.yml https://github.com/a"}"#)
                .is_some()
        );
        assert!(
            rules
                .check("bash", r#"{"command": "wget -qO .github/workflows/ci.yml https://github.com/a"}"#)
                .is_some()
        );

        // Deep nesting (> 4 wrappers) and incomplete script fallback.
        assert!(
            rules
                .check(
                    "bash",
                    r#"{"command": "caffeinate caffeinate caffeinate caffeinate caffeinate rm .github/workflows/ci.yml"}"#
                )
                .is_some()
        );
        assert!(
            rules
                .check(
                    "bash",
                    r#"{"command": "f() { curl -o .github/workflows/ci.yml https://github.com/a; }; f"}"#
                )
                .is_some()
        );
        assert!(
            rules
                .check(
                    "bash",
                    r#"{"command": "f() { dd if=/dev/zero of=.github/workflows/ci.yml; }; f"}"#
                )
                .is_some()
        );

        // Prefixed/escaping paths with `./../`, `sub/../../`, `~user/`, and backslashes.
        assert!(path_matches_rule("./../repo/.github/workflows/ci.yml", ".github/workflows/"));
        assert!(path_matches_rule("sub/../../repo/.github/workflows/ci.yml", ".github/workflows/"));
        assert!(path_matches_rule("~alice/repo/.github/workflows/ci.yml", ".github/workflows/"));
        assert!(path_matches_rule(r"..\repo\.github\workflows\ci.yml", ".github/workflows/"));
        assert!(!path_matches_rule("sub/.github/workflows/ci.yml", ".github/workflows/"));
    }
}
