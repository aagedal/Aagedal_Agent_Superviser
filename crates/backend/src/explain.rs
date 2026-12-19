//! Beginner-friendly shell command tokenizer, built-in CLI/flag/operator guide,
//! and background model fallback for commands not in the built-in database.

use serde_json::{Value, json};
use superviser_core::secrets;

use crate::state::App;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Command,
    Subcommand,
    Flag,
    Operator,
    Arg,
}

impl TokenKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Command => "Command",
            Self::Subcommand => "Subcommand",
            Self::Flag => "Flag",
            Self::Operator => "Shell operator",
            Self::Arg => "Argument",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandExplanation {
    pub title: String,
    pub summary: String,
    pub details: Vec<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainedToken {
    pub text: String,
    pub kind: TokenKind,
    pub explanation: Option<CommandExplanation>,
    pub space_before: bool,
}

/// Tokenizes a shell command and attaches plain-English explanations to known commands,
/// subcommands, flags (including bundled short flags like `-la` or `-rf`), and operators.
/// Unknown commands are still tagged as `TokenKind::Command` (`explanation: None`) so the
/// UI can offer to ask the local model what they do.
pub fn parse_command(input: &str) -> Vec<ExplainedToken> {
    let raw_tokens = tokenize(input);
    let mut out = Vec::with_capacity(raw_tokens.len());

    let mut expect_cmd = true;
    let mut current_cmd: Option<String> = None;
    let mut current_subcommand: Option<String> = None;
    let mut seen_nested_subcommand = false;
    let mut wrapper_expects_flag_arg = false;

    for raw in raw_tokens {
        if raw.is_operator {
            let explanation = explain_operator(&raw.text);
            out.push(ExplainedToken {
                text: raw.text,
                kind: TokenKind::Operator,
                explanation,
                space_before: raw.space_before,
            });
            // Operators like `|`, `|&`, `&&`, `||`, `;` start a new command; redirections keep args.
            if matches!(
                out.last().unwrap().text.as_str(),
                "|" | "|&" | "&&" | "||" | ";" | "&"
            ) {
                expect_cmd = true;
                current_cmd = None;
                current_subcommand = None;
                seen_nested_subcommand = false;
                wrapper_expects_flag_arg = false;
            }
            continue;
        }

        if expect_cmd {
            if wrapper_expects_flag_arg {
                wrapper_expects_flag_arg = false;
                out.push(ExplainedToken {
                    text: raw.text,
                    kind: TokenKind::Arg,
                    explanation: None,
                    space_before: raw.space_before,
                });
                continue;
            }
            // Flags passed to a wrapper like `sudo -u root ls` or `xargs -0 rm` belong to the
            // wrapper, not as a separate command name.
            if raw.text.starts_with('-') && raw.text.len() > 1 && current_cmd.is_some() {
                let explanation = current_cmd
                    .as_deref()
                    .and_then(|cmd| explain_flag(cmd, &raw.text));
                if let Some(cmd) = current_cmd.as_deref()
                    && wrapper_flag_takes_value(cmd, &raw.text)
                {
                    wrapper_expects_flag_arg = true;
                }
                out.push(ExplainedToken {
                    text: raw.text,
                    kind: TokenKind::Flag,
                    explanation,
                    space_before: raw.space_before,
                });
                continue;
            }
            // `timeout 30 cargo test`: the duration argument right after `timeout` is not a command.
            if current_cmd.as_deref() == Some("timeout") && looks_like_duration(&raw.text) {
                out.push(ExplainedToken {
                    text: raw.text,
                    kind: TokenKind::Arg,
                    explanation: None,
                    space_before: raw.space_before,
                });
                continue;
            }
            // Skip leading env assignments like `FOO=bar cargo test`.
            if is_env_assignment(&raw.text) {
                out.push(ExplainedToken {
                    text: raw.text,
                    kind: TokenKind::Arg,
                    explanation: None,
                    space_before: raw.space_before,
                });
                continue;
            }
            let base = command_basename(&raw.text);
            let explanation = explain_command(&base);
            let is_wrapper = matches!(
                base.as_str(),
                "sudo" | "env" | "time" | "command" | "nohup" | "nice" | "xargs" | "timeout"
            );
            out.push(ExplainedToken {
                text: raw.text,
                kind: TokenKind::Command,
                explanation,
                space_before: raw.space_before,
            });
            if is_wrapper {
                current_cmd = Some(base);
                expect_cmd = true;
                current_subcommand = None;
                seen_nested_subcommand = false;
            } else {
                current_cmd = Some(base);
                expect_cmd = false;
                current_subcommand = None;
                seen_nested_subcommand = false;
            }
            continue;
        }

        // Inside a command's arguments
        if raw.text == "--" {
            out.push(ExplainedToken {
                text: raw.text,
                kind: TokenKind::Operator,
                explanation: Some(CommandExplanation {
                    title: "-- (end of options)".into(),
                    summary: "Tells the command that everything after this is a regular argument (like a file name or forwarded tool flags), not a flag for the outer command.".into(),
                    details: Vec::new(),
                    note: None,
                }),
                space_before: raw.space_before,
            });
            continue;
        }

        if raw.text.starts_with('-') && raw.text.len() > 1 {
            let explanation = current_cmd
                .as_deref()
                .and_then(|cmd| explain_flag(cmd, &raw.text));
            out.push(ExplainedToken {
                text: raw.text,
                kind: TokenKind::Flag,
                explanation,
                space_before: raw.space_before,
            });
            continue;
        }

        // First non-flag word after a command with known subcommands.
        if current_subcommand.is_none()
            && let Some(cmd) = current_cmd.as_deref()
            && let Some(sub_exp) = explain_subcommand(cmd, &raw.text)
        {
            current_subcommand = Some(raw.text.clone());
            out.push(ExplainedToken {
                text: raw.text,
                kind: TokenKind::Subcommand,
                explanation: Some(sub_exp),
                space_before: raw.space_before,
            });
            continue;
        }

        // Nested subcommand (e.g. `gh pr list`, `uv pip install`, `git worktree add`, `docker compose up`).
        if !seen_nested_subcommand
            && let (Some(cmd), Some(sub1)) = (current_cmd.as_deref(), current_subcommand.as_deref())
            && let Some(sub2_exp) = explain_nested_subcommand(cmd, sub1, &raw.text)
        {
            seen_nested_subcommand = true;
            out.push(ExplainedToken {
                text: raw.text,
                kind: TokenKind::Subcommand,
                explanation: Some(sub2_exp),
                space_before: raw.space_before,
            });
            continue;
        }

        out.push(ExplainedToken {
            text: raw.text,
            kind: TokenKind::Arg,
            explanation: None,
            space_before: raw.space_before,
        });
    }

    out
}

/// Asks the currently loaded model (in a separate, tool-free request) to explain a shell command.
pub async fn ask_model_to_explain(
    app: &App,
    command: &str,
    focus_token: Option<&str>,
    preferred_model_id: Option<&str>,
) -> anyhow::Result<String> {
    let guard_url = app
        .guard_url()
        .ok_or_else(|| anyhow::anyhow!("The guard isn't running."))?;
    let (model, _) = preferred_model_id
        .and_then(|id| app.loaded(id))
        .or_else(|| app.latest_model())
        .ok_or_else(|| anyhow::anyhow!("Load a model first to ask what this command means."))?;
    let api_key = secrets::local_api_key(&app.paths)?;
    let url = format!("{}/chat/completions", guard_url.trim_end_matches('/'));

    let user_prompt = match focus_token {
        Some(tok) if !tok.is_empty() && tok != command => format!(
            "Explain `{tok}` in this shell command:\n```\n{command}\n```"
        ),
        _ => format!("Explain what this shell command does:\n```\n{command}\n```"),
    };

    let body = json!({
        "model": model.alias,
        "messages": [
            {
                "role": "system",
                "content": "You explain shell commands to beginners in plain, clear English. Keep it concise (2-5 short sentences or bullets): explain what the command and its main flags or pipes do, and note whether it reads files, modifies files, or uses the internet. Do not ask follow-up questions."
            },
            {
                "role": "user",
                "content": user_prompt
            }
        ],
        "stream": false,
        "temperature": 0.2,
        "max_tokens": 320,
        "reasoning_effort": "none",
        "chat_template_kwargs": { "enable_thinking": false }
    });

    let response = app
        .local_http_client()
        .post(&url)
        .timeout(std::time::Duration::from_secs(60))
        .bearer_auth(&api_key)
        .json(&body)
        .send()
        .await?;
    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        anyhow::bail!("Model returned {status}: {text}");
    }
    let payload: Value = response.json().await?;
    let content = payload["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    if content.is_empty() {
        anyhow::bail!("The model returned an empty explanation.");
    }
    Ok(content)
}

/// Answers a quick `/btw` side-chat question in a separate, tool-free request seeded with an
/// excerpt of the parent thread's context so the main conversation history stays untouched.
pub async fn ask_side_chat(
    app: &App,
    thread_context: &str,
    history: &[(String, String)],
    question: &str,
    preferred_model_id: Option<&str>,
) -> anyhow::Result<String> {
    let guard_url = app
        .guard_url()
        .ok_or_else(|| anyhow::anyhow!("The guard isn't running."))?;
    let (model, _) = preferred_model_id
        .and_then(|id| app.loaded(id))
        .or_else(|| app.latest_model())
        .ok_or_else(|| anyhow::anyhow!("Load a local model first to use Side chat (/btw)."))?;
    let api_key = secrets::local_api_key(&app.paths)?;
    let url = format!("{}/chat/completions", guard_url.trim_end_matches('/'));

    let system_prompt = if thread_context.trim().is_empty() {
        "You are a concise side-chat assistant (/btw). Answer quick tangential questions clearly and briefly without modifying files or running tools.".to_string()
    } else {
        format!(
            "You are a concise side-chat assistant (/btw) helping the user with a quick tangential question about their main thread without polluting it. Answer clearly and directly.\n\nMain thread context:\n{thread_context}"
        )
    };

    let mut messages = vec![json!({ "role": "system", "content": system_prompt })];
    for (role, text) in normalize_side_chat_history(history, 10) {
        messages.push(json!({ "role": role, "content": text }));
    }
    messages.push(json!({ "role": "user", "content": question }));

    let body = json!({
        "model": model.alias,
        "messages": messages,
        "stream": false,
        "temperature": 0.3,
        "max_tokens": 1024,
        "reasoning_effort": "none",
        "chat_template_kwargs": { "enable_thinking": false }
    });

    let response = app
        .local_http_client()
        .post(&url)
        .timeout(std::time::Duration::from_secs(90))
        .bearer_auth(&api_key)
        .json(&body)
        .send()
        .await?;
    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        anyhow::bail!("Model returned {status}: {text}");
    }
    let payload: Value = response.json().await?;
    let content = payload["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    if content.is_empty() {
        anyhow::bail!("The model returned an empty reply.");
    }
    Ok(content)
}

/// Prompt enhancement mode for the inline composer enhancer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptEnhanceMode {
    /// Make the prompt clearer, more specific, and better structured for a coding/desk agent.
    Improve,
    /// Rephrase to be concise, crisp, and direct while preserving every technical detail.
    Rephrase,
    /// Apply the user's custom rewrite instruction.
    Custom,
}

impl PromptEnhanceMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Improve => "Improve",
            Self::Rephrase => "Rephrase",
            Self::Custom => "Custom",
        }
    }
}

/// Loads the user's saved custom prompt-enhancer instruction from `<data_dir>/prompt-enhancer.txt`.
pub fn load_custom_enhance_instruction(data_dir: &std::path::Path) -> String {
    std::fs::read_to_string(data_dir.join("prompt-enhancer.txt"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            "Rewrite as a clear, actionable engineering task with acceptance criteria and edge cases."
                .to_string()
        })
}

/// Persists the user's custom prompt-enhancer instruction to `<data_dir>/prompt-enhancer.txt`.
pub fn save_custom_enhance_instruction(
    data_dir: &std::path::Path,
    instruction: &str,
) -> anyhow::Result<()> {
    let trimmed = instruction.trim();
    std::fs::create_dir_all(data_dir)?;
    let path = data_dir.join("prompt-enhancer.txt");
    let tmp = path.with_extension("txt.tmp");
    std::fs::write(&tmp, trimmed)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Rewrites a composer draft using the loaded local model (tool-free) according to `mode`,
/// returning ONLY the enhanced prompt text ready to drop back into the composer.
pub async fn enhance_prompt(
    app: &App,
    draft: &str,
    mode: PromptEnhanceMode,
    custom_instruction: Option<&str>,
    preferred_model_id: Option<&str>,
) -> anyhow::Result<String> {
    let trimmed_draft = draft.trim();
    if trimmed_draft.is_empty() {
        anyhow::bail!("Type or dictate a draft prompt first.");
    }
    let guard_url = app
        .guard_url()
        .ok_or_else(|| anyhow::anyhow!("The guard isn't running."))?;
    let (model, _) = preferred_model_id
        .and_then(|id| app.loaded(id))
        .or_else(|| app.latest_model())
        .ok_or_else(|| anyhow::anyhow!("Load a local model first to enhance prompts."))?;
    let api_key = secrets::local_api_key(&app.paths)?;
    let url = format!("{}/chat/completions", guard_url.trim_end_matches('/'));

    let instruction = match mode {
        PromptEnhanceMode::Improve => {
            "Rewrite the user's draft prompt to be clearer, well-structured, and specific for an AI assistant. Preserve all file paths, `@mentions`, slash commands, code identifiers, and constraints verbatim. Return ONLY the improved prompt text with no preamble, quotes, or commentary."
        }
        PromptEnhanceMode::Rephrase => {
            "Rephrase the user's draft prompt so it is concise, natural, and direct (fixing dictation/grammar errors if present) while keeping every technical detail, file path, `@mention`, and constraint intact. Return ONLY the rephrased prompt text with no preamble, quotes, or commentary."
        }
        PromptEnhanceMode::Custom => {
            "Rewrite the user's draft prompt following the custom instruction below. Preserve file paths, `@mentions`, and code identifiers. Return ONLY the rewritten prompt text with no preamble, quotes, or commentary."
        }
    };

    let user_content = if mode == PromptEnhanceMode::Custom {
        let custom = custom_instruction
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Make this prompt clearer and more actionable.");
        format!("Custom instruction: {custom}\n\nDraft prompt:\n{trimmed_draft}")
    } else {
        trimmed_draft.to_string()
    };

    let body = json!({
        "model": model.alias,
        "messages": [
            { "role": "system", "content": instruction },
            { "role": "user", "content": user_content }
        ],
        "stream": false,
        "temperature": 0.25,
        "max_tokens": 1024,
        "reasoning_effort": "none",
        "chat_template_kwargs": { "enable_thinking": false }
    });

    let response = app
        .local_http_client()
        .post(&url)
        .timeout(std::time::Duration::from_secs(60))
        .bearer_auth(&api_key)
        .json(&body)
        .send()
        .await?;
    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        anyhow::bail!("Model returned {status}: {text}");
    }
    let payload: Value = response.json().await?;
    let content = payload["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    if content.is_empty() {
        anyhow::bail!("The model returned an empty enhanced prompt.");
    }
    Ok(content)
}

/// Normalizes side-chat history into strictly alternating `("user", ...)` / `("assistant", ...)`
/// pairs ending on `"assistant"` (up to `max_messages` messages, rounded down to an even pair
/// count), so appending the next `"user"` question never violates strict Jinja chat templates.
fn normalize_side_chat_history<'a>(
    history: &'a [(String, String)],
    max_messages: usize,
) -> Vec<(&'static str, &'a str)> {
    let mut pairs: Vec<(&'a str, &'a str)> = Vec::new();
    let mut pending_user: Option<&'a str> = None;

    for (role, text) in history {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        match role.as_str() {
            "user" => {
                // Keep the latest consecutive user message (drops unanswered/errored turns).
                pending_user = Some(trimmed);
            }
            "assistant" => {
                if let Some(u) = pending_user.take() {
                    pairs.push((u, trimmed));
                }
            }
            _ => {}
        }
    }

    let max_pairs = max_messages / 2;
    let start = pairs.len().saturating_sub(max_pairs);
    let mut out = Vec::with_capacity((pairs.len() - start) * 2);
    for (u, a) in &pairs[start..] {
        out.push(("user", *u));
        out.push(("assistant", *a));
    }
    out
}

struct RawToken {
    text: String,
    is_operator: bool,
    space_before: bool,
}

fn tokenize(input: &str) -> Vec<RawToken> {
    let mut tokens = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut saw_space = false;

    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            saw_space = true;
            i += 1;
            continue;
        }

        // Multi-char shell operators
        let rest = &input[i..];
        let op = if rest.starts_with("2>&1") {
            Some("2>&1")
        } else if rest.starts_with("<<<") {
            Some("<<<")
        } else if rest.starts_with("2>>") {
            Some("2>>")
        } else if rest.starts_with("&&") {
            Some("&&")
        } else if rest.starts_with("||") {
            Some("||")
        } else if rest.starts_with("|&") {
            Some("|&")
        } else if rest.starts_with("&>") {
            Some("&>")
        } else if rest.starts_with(">>") {
            Some(">>")
        } else if rest.starts_with("<<") {
            Some("<<")
        } else if rest.starts_with("2>") {
            Some("2>")
        } else if matches!(bytes[i], b'|' | b';' | b'>' | b'<' | b'&') {
            Some(&input[i..i + 1])
        } else {
            None
        };

        if let Some(op_str) = op {
            tokens.push(RawToken {
                text: op_str.to_string(),
                is_operator: true,
                space_before: saw_space && !tokens.is_empty(),
            });
            i += op_str.len();
            saw_space = false;
            continue;
        }

        // Word token (preserving single/double quotes and backslash escapes)
        let start = i;
        let mut quote: Option<u8> = None;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if q == b'"' && b == b'\\' && i + 1 < bytes.len() {
                    let next_len = input[i + 1..].chars().next().map_or(1, char::len_utf8);
                    i += 1 + next_len;
                    continue;
                }
                if b == q {
                    quote = None;
                }
                i += input[i..].chars().next().map_or(1, char::len_utf8);
            } else if b == b'\'' || b == b'"' {
                quote = Some(b);
                i += 1;
            } else if b == b'\\' && i + 1 < bytes.len() {
                let next_len = input[i + 1..].chars().next().map_or(1, char::len_utf8);
                i += 1 + next_len;
            } else if b.is_ascii_whitespace()
                || matches!(b, b'|' | b';' | b'>' | b'<' | b'&')
            {
                break;
            } else {
                i += input[i..].chars().next().map_or(1, char::len_utf8);
            }
        }
        tokens.push(RawToken {
            text: input[start..i].to_string(),
            is_operator: false,
            space_before: saw_space && !tokens.is_empty(),
        });
        saw_space = false;
    }

    tokens
}

fn wrapper_flag_takes_value(cmd: &str, flag: &str) -> bool {
    if flag.contains('=') {
        return false;
    }
    matches!(
        (cmd, flag),
        ("sudo", "-u" | "-g" | "-C" | "-p" | "-h")
            | ("xargs", "-I" | "-n" | "-P" | "-L" | "-d" | "-s")
            | ("nice", "-n")
            | ("env", "-u" | "-C")
            | ("timeout", "-s" | "-k" | "--signal" | "--kill-after")
    )
}

fn looks_like_duration(token: &str) -> bool {
    let trimmed = token.trim_end_matches(['s', 'm', 'h', 'd']);
    !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !name.as_bytes()[0].is_ascii_digit()
}

fn command_basename(token: &str) -> String {
    let unquoted = token.trim_matches(['"', '\'']);
    unquoted
        .rsplit('/')
        .next()
        .unwrap_or(unquoted)
        .to_string()
}

fn exp(title: &str, summary: &str, note: Option<&str>) -> CommandExplanation {
    CommandExplanation {
        title: title.into(),
        summary: summary.into(),
        details: Vec::new(),
        note: note.map(str::to_string),
    }
}

fn explain_operator(op: &str) -> Option<CommandExplanation> {
    Some(match op {
        "|" => exp(
            "| (pipe)",
            "Sends the text output of the command on the left directly as input to the command on the right.",
            None,
        ),
        "&&" => exp(
            "&& (and)",
            "Runs the next command only if the previous command succeeded (exit code 0).",
            None,
        ),
        "||" => exp(
            "|| (or)",
            "Runs the next command only if the previous command failed (non-zero exit code).",
            None,
        ),
        ";" => exp(
            "; (then)",
            "Runs the next command after the previous one finishes, whether it succeeded or failed.",
            None,
        ),
        ">" => exp(
            "> (write to file)",
            "Saves the command's output into a file, replacing anything already in that file.",
            Some("Creates or overwrites the target file."),
        ),
        ">>" => exp(
            ">> (append to file)",
            "Adds the command's output to the end of a file without erasing existing contents.",
            Some("Modifies or creates the target file."),
        ),
        "2>&1" => exp(
            "2>&1 (merge errors)",
            "Combines error messages (stderr) with normal output (stdout) so both go to the same place.",
            None,
        ),
        "2>" => exp(
            "2> (redirect errors)",
            "Sends error messages (stderr) to a file (often /dev/null to hide errors).",
            None,
        ),
        "2>>" => exp(
            "2>> (append errors)",
            "Appends error messages (stderr) to the end of a file without overwriting it.",
            Some("Modifies or creates the target file."),
        ),
        "&>" => exp(
            "&> (write output + errors)",
            "Sends both normal output (stdout) and errors (stderr) to a file, replacing its contents.",
            Some("Creates or overwrites the target file."),
        ),
        "|&" => exp(
            "|& (pipe output + errors)",
            "Pipes both normal output (stdout) and error messages (stderr) into the next command.",
            None,
        ),
        "<<" => exp(
            "<< (heredoc)",
            "Passes a multi-line block of inline text into the command as its standard input until the closing delimiter.",
            None,
        ),
        "<<<" => exp(
            "<<< (here-string)",
            "Passes a single string directly into the command as its standard input.",
            None,
        ),
        "<" => exp(
            "< (read from file)",
            "Feeds a file's contents into the command as its input.",
            None,
        ),
        "&" => exp(
            "& (background)",
            "Starts the command in the background without waiting for it to finish.",
            None,
        ),
        _ => return None,
    })
}

fn explain_command(cmd: &str) -> Option<CommandExplanation> {
    Some(match cmd {
        // --- Core user-highlighted CLIs ---
        "ls" => exp(
            "ls (list files)",
            "Lists the files and folders in a directory without changing anything.",
            None,
        ),
        "rg" => exp(
            "rg (ripgrep)",
            "Fast text search tool that looks for a word or pattern across files in the project (respecting .gitignore).",
            None,
        ),
        "gh" => exp(
            "gh (GitHub CLI)",
            "GitHub's official command-line tool for viewing or managing pull requests, issues, releases, and repositories.",
            Some("Talks to GitHub over the internet when network access is allowed."),
        ),
        "brew" => exp(
            "brew (Homebrew)",
            "macOS package manager used to inspect, install, or update command-line tools and apps.",
            Some("Install/upgrade subcommands download software and modify Homebrew directories."),
        ),

        // --- Version control & build tools ---
        "git" => exp(
            "git",
            "Version control tool for tracking code changes, inspecting history, switching branches, and syncing repositories.",
            None,
        ),
        "cargo" => exp(
            "cargo (Rust package manager)",
            "Builds, tests, lints, and manages dependencies for Rust projects.",
            None,
        ),
        "rustc" => exp("rustc", "The Rust compiler.", None),
        "rustup" => exp(
            "rustup",
            "Manages installed Rust toolchains and components.",
            None,
        ),
        "npm" => exp(
            "npm (Node Package Manager)",
            "Installs JavaScript packages and runs scripts defined in package.json.",
            None,
        ),
        "npx" => exp(
            "npx",
            "Runs a JavaScript package executable (downloading it temporarily if not installed locally).",
            None,
        ),
        "pnpm" => exp(
            "pnpm",
            "Fast JavaScript package manager and script runner (similar to npm).",
            None,
        ),
        "yarn" => exp(
            "yarn",
            "JavaScript package manager and script runner (similar to npm).",
            None,
        ),
        "bun" => exp(
            "bun",
            "Fast JavaScript/TypeScript runtime, test runner, and package manager.",
            None,
        ),
        "node" => exp("node", "Runs JavaScript code using Node.js.", None),
        "deno" => exp("deno", "Runs JavaScript/TypeScript code using Deno.", None),
        "python" | "python3" => exp(
            cmd,
            "Runs Python scripts or inline Python code.",
            None,
        ),
        "pip" | "pip3" => exp(
            cmd,
            "Installs or inspects Python packages.",
            Some("Install subcommands download packages from PyPI."),
        ),
        "uv" => exp(
            "uv",
            "Fast Python package manager, virtual environment manager, and script runner.",
            None,
        ),
        "pytest" => exp("pytest", "Runs Python automated tests.", None),
        "ruff" => exp("ruff", "Fast Python linter and code formatter.", None),
        "swift" => exp(
            "swift",
            "Builds, runs, or tests Swift packages and code.",
            None,
        ),
        "xcodebuild" => exp(
            "xcodebuild",
            "Builds and tests Xcode projects and workspaces from the command line.",
            None,
        ),
        "make" => exp(
            "make",
            "Runs build or automation targets defined in a Makefile.",
            None,
        ),
        "cmake" => exp(
            "cmake",
            "Configures and builds C/C++ projects.",
            None,
        ),
        "go" => exp("go", "Builds, runs, tests, and manages Go projects.", None),

        // --- Files, folders & reading ---
        "cd" => exp(
            "cd (change directory)",
            "Moves the shell's working directory to another folder.",
            None,
        ),
        "pwd" => exp(
            "pwd (print working directory)",
            "Prints the full path of the current folder.",
            None,
        ),
        "cat" => exp(
            "cat (concatenate)",
            "Prints the contents of one or more files to the output.",
            None,
        ),
        "head" => exp(
            "head",
            "Shows only the first few lines of a file or piped output (default: 10 lines).",
            None,
        ),
        "tail" => exp(
            "tail",
            "Shows only the last few lines of a file or piped output (default: 10 lines).",
            None,
        ),
        "find" => exp(
            "find",
            "Searches directories recursively for files matching a name, type, or size.",
            None,
        ),
        "fd" => exp(
            "fd",
            "Fast, user-friendly file finder (modern alternative to find).",
            None,
        ),
        "tree" => exp(
            "tree",
            "Displays folders and files as an indented directory tree.",
            None,
        ),
        "wc" => exp(
            "wc (word count)",
            "Counts lines, words, and characters in files or piped text.",
            None,
        ),
        "diff" => exp(
            "diff",
            "Shows the line-by-line differences between two files or folders.",
            None,
        ),
        "stat" => exp(
            "stat",
            "Shows detailed metadata about a file (size, permissions, timestamps).",
            None,
        ),
        "file" => exp(
            "file",
            "Identifies what type of file something is (e.g. text, PNG image, binary).",
            None,
        ),
        "du" => exp(
            "du (disk usage)",
            "Shows how much disk space files and folders take.",
            None,
        ),
        "df" => exp(
            "df (disk free)",
            "Shows available and used disk space on drives.",
            None,
        ),
        "mkdir" => exp(
            "mkdir (make directory)",
            "Creates one or more new folders.",
            Some("Creates folders on disk."),
        ),
        "touch" => exp(
            "touch",
            "Creates an empty file if it doesn't exist, or updates its modification timestamp.",
            Some("Creates or updates file timestamps."),
        ),
        "cp" => exp(
            "cp (copy)",
            "Copies files or folders to a new location.",
            Some("Writes copied files to the destination."),
        ),
        "mv" => exp(
            "mv (move / rename)",
            "Moves or renames files or folders.",
            Some("Renames or overwrites the destination path."),
        ),
        "rm" => exp(
            "rm (remove)",
            "Permanently deletes files or folders (does not go to macOS Trash).",
            Some("Deletes files permanently inside the allowed project folder."),
        ),
        "ln" => exp(
            "ln (link)",
            "Creates a link (usually a symlink with -s) pointing to another file or folder.",
            Some("Creates a link on disk."),
        ),
        "chmod" => exp(
            "chmod (change mode)",
            "Changes a file's permissions (for example, making a script executable with +x).",
            Some("Modifies file permissions."),
        ),

        // --- Text & data processing ---
        "grep" => exp(
            "grep",
            "Searches text or files for lines matching a pattern.",
            None,
        ),
        "sed" => exp(
            "sed (stream editor)",
            "Transforms or extracts text line by line (often used for search-and-replace).",
            Some("With -i, edits files in place."),
        ),
        "awk" => exp(
            "awk",
            "Extracts columns or transforms structured text line by line.",
            None,
        ),
        "sort" => exp("sort", "Sorts lines of text alphabetically or numerically.", None),
        "uniq" => exp(
            "uniq",
            "Filters out adjacent duplicate lines (usually used after sort).",
            None,
        ),
        "cut" => exp(
            "cut",
            "Extracts specific columns or character ranges from each line of text.",
            None,
        ),
        "tr" => exp(
            "tr (translate)",
            "Replaces or deletes specific characters in piped text.",
            None,
        ),
        "tee" => exp(
            "tee",
            "Prints piped text to the screen AND writes a copy to a file at the same time.",
            Some("Writes output to the named file."),
        ),
        "xargs" => exp(
            "xargs",
            "Takes lines from piped input and passes them as arguments to another command.",
            None,
        ),
        "jq" => exp(
            "jq",
            "Parses, filters, and formats JSON data from files or piped output.",
            None,
        ),
        "echo" => exp("echo", "Prints a line of text.", None),
        "printf" => exp("printf", "Prints formatted text.", None),

        // --- Network & archives ---
        "curl" => exp(
            "curl",
            "Makes HTTP/HTTPS requests to download files or talk to web APIs.",
            Some("Uses the network; the guard checks destination hosts."),
        ),
        "tar" => exp(
            "tar",
            "Packs files into or extracts files from .tar / .tar.gz archives.",
            None,
        ),
        "zip" => exp("zip", "Compresses files into a .zip archive.", None),
        "unzip" => exp("unzip", "Extracts files from a .zip archive.", None),

        // --- System, shell & macOS ---
        "which" => exp(
            "which",
            "Shows the full file path of the program that would run for a given command name.",
            None,
        ),
        "env" => exp(
            "env",
            "Prints environment variables or runs a command with modified environment variables.",
            None,
        ),
        "export" => exp(
            "export",
            "Sets an environment variable for subsequent commands in this shell.",
            None,
        ),
        "ps" => exp("ps", "Lists running processes.", None),
        "kill" => exp(
            "kill",
            "Sends a signal to stop or terminate a process by its PID.",
            Some("Stops a running process."),
        ),
        "lsof" => exp(
            "lsof (list open files)",
            "Shows open files or which processes are listening on network ports.",
            None,
        ),
        "sh" | "bash" | "zsh" => exp(
            cmd,
            "Runs a shell script or inline shell command string.",
            None,
        ),
        "sudo" => exp(
            "sudo",
            "Runs a command with administrator (root) privileges.",
            Some("High privilege — blocked inside the sandbox."),
        ),
        "docker" => exp(
            "docker",
            "Builds or runs software inside Docker containers.",
            Some("Blocked inside the macOS sandbox by default."),
        ),
        "ssh" => exp(
            "ssh",
            "Connects to a remote machine over Secure Shell.",
            Some("Accesses remote hosts over the network."),
        ),
        "open" => exp(
            "open (macOS)",
            "Opens a file, folder, or URL in its default macOS app.",
            Some("Blocked inside the macOS sandbox."),
        ),
        "shasum" => exp(
            "shasum",
            "Computes or verifies cryptographic SHA checksums of files.",
            None,
        ),
        "sqlite3" => exp(
            "sqlite3",
            "Runs SQL queries against a local SQLite database file.",
            None,
        ),
        "sleep" => exp("sleep", "Pauses execution for a given number of seconds.", None),
        "uname" => exp("uname", "Prints operating system and CPU architecture info.", None),
        "true" => exp("true", "Does nothing and always succeeds (often used to ignore an error after ||).", None),
        "false" => exp("false", "Does nothing and always exits with a failure code (1).", None),

        // --- Local AI, MLX & coding agent CLIs ---
        "llama-server" => exp(
            "llama-server (llama.cpp)",
            "Runs a local GGUF model behind an OpenAI/Anthropic-compatible HTTP server.",
            None,
        ),
        "llama-cli" => exp(
            "llama-cli (llama.cpp)",
            "Runs a local GGUF model directly in the terminal for one-off prompts or benchmarks.",
            None,
        ),
        "mlx_lm" | "mlx_lm.server" => exp(
            cmd,
            "Apple Silicon MLX language-model tool for serving, generating, or converting MLX models on unified memory.",
            None,
        ),
        "vllm-mlx" => exp(
            "vllm-mlx",
            "Continuous-batching Apple Silicon MLX inference server with an OpenAI-compatible API.",
            None,
        ),
        "hf" | "huggingface-cli" => exp(
            cmd,
            "Hugging Face CLI for downloading models, inspecting cache, and managing repositories.",
            Some("Talks to Hugging Face over the internet when network access is allowed."),
        ),
        "ollama" => exp(
            "ollama",
            "Local LLM runner and model manager (pull, list, run, or serve local models).",
            None,
        ),
        "agy" => exp(
            "agy (Antigravity CLI)",
            "Google Antigravity command-line client (can run in ACP agent mode or sign in).",
            Some("Connects to Google services when authenticated."),
        ),
        "opencode" => exp(
            "opencode",
            "Open-source terminal coding agent harness that connects to local or cloud models.",
            None,
        ),
        "claude" => exp(
            "claude (Claude Code)",
            "Anthropic's terminal coding agent harness.",
            None,
        ),
        "codex" => exp(
            "codex (Codex CLI)",
            "OpenAI's terminal coding agent harness.",
            None,
        ),
        "pi" => exp(
            "pi",
            "Lightweight terminal coding agent harness well suited to local models.",
            None,
        ),
        "entropy" => exp(
            "entropy",
            "Agent Superviser's standalone Rust coding agent harness (TUI, ACP, RPC, worktree sessions, persistent shell, and MCP OAuth).",
            None,
        ),
        "kiwix-serve" => exp(
            "kiwix-serve",
            "Local HTTP server that serves offline `.zim` knowledge archives (Wikipedia, MDN, DevDocs, ArchWiki) with zero internet access.",
            None,
        ),
        "kiwix-manage" => exp(
            "kiwix-manage",
            "Manages Kiwix library XML catalogs referencing local `.zim` archive files.",
            None,
        ),

        // --- JS/TS, build systems & compilers ---
        "tsc" => exp("tsc (TypeScript compiler)", "Type-checks and compiles TypeScript files.", None),
        "eslint" => exp("eslint", "Lints JavaScript and TypeScript code for bugs and style issues.", None),
        "prettier" => exp("prettier", "Formats code consistently across JS, TS, CSS, JSON, and Markdown.", None),
        "biome" => exp("biome", "Fast all-in-one formatter and linter for JS, TS, and JSON.", None),
        "vitest" => exp("vitest", "Fast Vite-powered unit test runner for JavaScript and TypeScript.", None),
        "jest" => exp("jest", "JavaScript and TypeScript testing framework.", None),
        "vite" => exp("vite", "Frontend dev server and production bundler.", None),
        "next" => exp("next (Next.js)", "Runs, builds, or lints a Next.js web application.", None),
        "tsx" => exp("tsx", "Executes TypeScript files directly without a separate build step.", None),
        "uvx" => exp("uvx (uv tool run)", "Runs a Python CLI tool in a temporary isolated environment without installing it globally.", None),
        "poetry" => exp("poetry", "Python dependency, virtual environment, and packaging manager.", None),
        "mypy" => exp("mypy", "Static type checker for Python source code.", None),
        "pyright" => exp("pyright", "Fast static type checker for Python.", None),
        "rustfmt" => exp("rustfmt", "Formats Rust source code according to standard Rust style guidelines.", Some("Modifies files unless `--check` is passed.")),
        "swiftlint" => exp("swiftlint", "Lints Swift code for style and convention violations.", None),
        "swiftformat" => exp("swiftformat", "Automatically formats Swift source code.", Some("Rewrites files unless `--lint` or `--dryrun` is passed.")),
        "golangci-lint" => exp("golangci-lint", "Fast meta-linter that runs dozens of Go linters in parallel.", None),
        "zig" => exp("zig", "Zig compiler, build system, and cross-compiling C/C++ toolchain.", None),
        "meson" => exp("meson", "Modern high-level build system (commonly paired with Ninja).", None),
        "clang" | "clang++" | "gcc" | "cc" => exp(
            cmd,
            "C/C++ compiler that compiles source files into object files or executables.",
            None,
        ),
        "lldb" => exp("lldb", "Interactive native debugger on macOS/LLVM.", None),
        "ninja" => exp("ninja", "Small, fast low-level build runner (often generated by CMake or Meson).", None),
        "just" => exp("just", "Command runner for project recipes defined in a justfile.", None),
        "pkg-config" => exp("pkg-config", "Prints compiler and linker flags for installed C/C++ libraries.", None),

        // --- Containers, sandboxes, Linux & cloud CLIs ---
        "kubectl" => exp(
            "kubectl",
            "Controls Kubernetes clusters (inspect pods, logs, deployments, and apply manifests).",
            Some("Talks to remote Kubernetes clusters over the network."),
        ),
        "helm" => exp(
            "helm",
            "Kubernetes package manager for installing and upgrading Helm charts.",
            Some("Modifies Kubernetes cluster releases over the network."),
        ),
        "terraform" => exp(
            "terraform",
            "Infrastructure-as-code CLI for planning and applying cloud resources.",
            Some("`apply` and `destroy` modify real cloud infrastructure."),
        ),
        "aws" => exp(
            "aws (AWS CLI)",
            "Amazon Web Services command-line interface for cloud resources.",
            Some("Talks to AWS over the network using cloud credentials."),
        ),
        "gcloud" => exp(
            "gcloud (Google Cloud CLI)",
            "Google Cloud Platform command-line interface for cloud resources.",
            Some("Talks to Google Cloud over the network using cloud credentials."),
        ),
        "podman" => exp(
            "podman",
            "Daemonless container engine compatible with Docker commands.",
            None,
        ),
        "container" => exp(
            "container (Apple Containers)",
            "macOS native Linux container CLI used for lightweight VM-isolated sandboxes.",
            None,
        ),
        "bwrap" => exp(
            "bwrap (Bubblewrap)",
            "Unprivileged Linux sandbox that isolates filesystem mounts, PIDs, and network namespaces.",
            None,
        ),
        "unshare" => exp(
            "unshare",
            "Runs a Linux program in newly created isolated namespaces (mount, PID, network, user).",
            None,
        ),
        "systemctl" => exp(
            "systemctl",
            "Controls and inspects Linux systemd services and background units.",
            Some("`start`, `stop`, `restart`, and `enable` change system/user services."),
        ),
        "journalctl" => exp(
            "journalctl",
            "Queries and tails logs recorded by Linux systemd-journald.",
            None,
        ),
        "apt" | "apt-get" => exp(
            cmd,
            "Debian/Ubuntu package manager for installing, updating, and removing system packages.",
            Some("Modifies installed system packages and uses the network."),
        ),
        "pacman" => exp(
            "pacman",
            "Arch Linux package manager for installing, upgrading, and querying system packages.",
            Some("Modifies installed system packages and uses the network."),
        ),
        "dnf" => exp(
            "dnf",
            "Fedora/RHEL package manager for installing, updating, and removing RPM packages.",
            Some("Modifies installed system packages and uses the network."),
        ),
        "mise" => exp(
            "mise",
            "Polyglot dev-tool version manager and task runner (manages Node, Python, Rust, env vars).",
            None,
        ),
        "direnv" => exp(
            "direnv",
            "Automatically loads and unloads directory-scoped environment variables from `.envrc`.",
            None,
        ),
        "tmux" => exp(
            "tmux",
            "Terminal multiplexer for persistent split panes, windows, and detachable sessions.",
            None,
        ),
        "psql" => exp(
            "psql (PostgreSQL CLI)",
            "Interactive and scripted SQL client for PostgreSQL databases.",
            Some("Can read or modify database data."),
        ),
        "redis-cli" => exp(
            "redis-cli",
            "Command-line client for inspecting and querying a Redis server.",
            Some("Can read or modify Redis keys."),
        ),
        "ffmpeg" => exp(
            "ffmpeg",
            "Audio/video converter, transcoder, and stream processing toolkit.",
            None,
        ),
        "delta" => exp(
            "delta",
            "Syntax-highlighting pager for Git and unified diffs.",
            None,
        ),
        "ast-grep" | "sg" => exp(
            cmd,
            "Structural code search and rewrite tool that matches syntax trees (ASTs) rather than plain text.",
            None,
        ),
        "http" | "xh" => exp(
            cmd,
            "Human-friendly HTTP client for inspecting and testing APIs from the terminal.",
            Some("Uses the network."),
        ),

        // --- Transfers, archives, patching & permissions ---
        "rsync" => exp(
            "rsync",
            "Efficiently synchronizes files and folders locally or over SSH, copying only differences.",
            Some("Writes or overwrites destination files; with --delete removes extra files."),
        ),
        "scp" => exp(
            "scp (secure copy)",
            "Copies files between your Mac and a remote host over SSH.",
            Some("Transfers files over the network."),
        ),
        "wget" => exp(
            "wget",
            "Downloads files from HTTP/HTTPS URLs.",
            Some("Uses the network to download files."),
        ),
        "patch" => exp(
            "patch",
            "Applies a unified diff / patch file to modify source files.",
            Some("Edits files on disk."),
        ),
        "chown" => exp(
            "chown (change owner)",
            "Changes the user or group ownership of files or folders.",
            Some("Modifies file ownership."),
        ),
        "gzip" => exp("gzip", "Compresses files into .gz format.", Some("Replaces input files unless -k or -c is used.")),
        "gunzip" => exp("gunzip", "Decompresses .gz files.", None),
        "zstd" => exp("zstd", "Fast Zstandard file compressor and decompressor.", None),
        "md5" | "sha256sum" => exp(cmd, "Computes cryptographic file hashes to verify file integrity.", None),
        "base64" => exp("base64", "Encodes binary/text data into Base64 or decodes Base64 back to raw bytes.", None),
        "openssl" => exp("openssl", "Cryptography toolkit for inspecting TLS certificates, keys, hashes, and encryption.", None),

        // --- Additional Unix text, path & inspection utilities ---
        "bat" => exp("bat", "Syntax-highlighted replacement for `cat` that displays file contents with line numbers.", None),
        "eza" => exp("eza", "Modern replacement for `ls` with colors, Git status, and tree views.", None),
        "fzf" => exp("fzf", "Interactive fuzzy finder for filtering piped lines.", None),
        "yq" => exp("yq", "Parses, queries, and transforms YAML/JSON/TOML files (like `jq` for YAML).", None),
        "realpath" => exp("realpath", "Resolves symlinks and relative segments to print an absolute canonical path.", None),
        "dirname" => exp("dirname", "Strips the file name from a path, leaving only the parent folder.", None),
        "basename" => exp("basename", "Strips leading folders from a path, leaving only the file name.", None),
        "mktemp" => exp("mktemp", "Creates a safely named temporary file or directory.", None),
        "date" => exp("date", "Prints or formats the current system date and time.", None),
        "seq" => exp("seq", "Prints a sequence of numbers.", None),
        "rev" => exp("rev", "Reverses characters on each line of text.", None),
        "paste" => exp("paste", "Merges corresponding lines of multiple files side by side.", None),
        "comm" => exp("comm", "Compares two sorted files line by line (unique to left, unique to right, common).", None),
        "column" => exp("column", "Formats text into aligned columns or tables.", None),
        "fold" => exp("fold", "Wraps long lines to a fixed column width.", None),
        "hexdump" | "xxd" => exp(cmd, "Displays raw bytes of a file in hexadecimal and ASCII.", None),
        "strings" => exp("strings", "Extracts readable ASCII/UTF-8 text strings embedded inside a binary file.", None),
        "nm" => exp("nm", "Lists compiled symbols (functions, globals) in an object file or library.", None),
        "watch" => exp("watch", "Repeatedly runs a command every few seconds and displays its output.", None),
        "timeout" => exp("timeout", "Runs a command and terminates it automatically if it exceeds a time limit.", None),
        "pgrep" => exp("pgrep", "Searches running processes by name and prints their PIDs.", None),
        "pkill" => exp("pkill", "Sends a signal to stop running processes matching a name.", Some("Terminates matching processes.")),
        "nohup" => exp("nohup", "Runs a command immune to terminal hangup signals so it keeps running in the background.", None),
        "nice" => exp("nice", "Runs a command with adjusted CPU scheduling priority.", None),
        "time" => exp("time", "Measures how long a command takes to run (real, user, and system time).", None),
        "command" => exp("command", "Runs a program directly, bypassing shell aliases and functions.", None),
        "type" => exp("type", "Shows whether a command name is a shell builtin, alias, function, or executable on PATH.", None),
        "source" => exp("source", "Reads and executes shell commands from a file in the current shell session.", None),
        "unset" => exp("unset", "Removes a shell variable or environment variable.", None),
        "set" => exp("set", "Configures shell behavior options (like `-e` exit on error, `-u` error on unset vars, `-o pipefail`).", None),
        "nc" => exp("nc (netcat)", "Opens raw TCP/UDP connections to test ports or transfer data.", Some("Uses the network.")),
        "dig" => exp("dig", "Queries DNS records for a domain name.", Some("Uses the network.")),
        "ping" => exp("ping", "Tests network reachability and round-trip latency to a host.", Some("Uses the network.")),

        // --- macOS developer & system utilities ---
        "codesign" => exp("codesign (macOS)", "Signs or verifies macOS code signatures and hardened runtime flags on apps and binaries.", None),
        "otool" => exp("otool (macOS)", "Inspects Mach-O binaries and shared libraries (e.g. `-L` lists linked `.dylib` paths).", None),
        "ditto" => exp("ditto (macOS)", "Copies files, folders, or `.app` bundles while preserving macOS metadata, symlinks, and archives.", Some("Writes copied files or archives.")),
        "hdiutil" => exp("hdiutil (macOS)", "Creates, mounts, or inspects macOS `.dmg` disk images.", None),
        "xcrun" => exp("xcrun (macOS)", "Locates and runs Xcode developer tools (such as `notarytool`, `stapler`, `clang`).", None),
        "xcode-select" => exp("xcode-select (macOS)", "Prints or switches the active Xcode / Command Line Tools directory.", None),
        "plutil" => exp("plutil (macOS)", "Checks syntax, converts, or edits macOS `.plist` property list files.", None),
        "defaults" => exp("defaults (macOS)", "Reads or writes macOS app preferences stored in user defaults.", None),
        "pbcopy" => exp("pbcopy (macOS)", "Copies piped text directly to the macOS clipboard.", None),
        "pbpaste" => exp("pbpaste (macOS)", "Prints the current text contents of the macOS clipboard.", None),
        "spctl" => exp("spctl (macOS)", "Assesses Gatekeeper / notarization policy on a macOS app or DMG.", None),
        "security" => exp("security (macOS)", "Queries or manages macOS Keychains and code-signing certificates.", Some("Accesses Keychain items.")),
        "diskutil" => exp("diskutil (macOS)", "Inspects or manages macOS disks and volumes.", None),
        "caffeinate" => exp("caffeinate (macOS)", "Temporarily prevents the Mac from going to sleep while a task runs.", None),
        "sw_vers" => exp("sw_vers (macOS)", "Prints the installed macOS product name and version.", None),
        "sysctl" => exp("sysctl (macOS)", "Reads macOS kernel and hardware parameters (CPU cores, memory size, Apple Silicon features).", None),
        "sips" => exp("sips (macOS)", "Inspects, resizes, or converts image files from the command line.", None),
        "mdfind" => exp("mdfind (macOS)", "Searches files using macOS Spotlight metadata index.", None),
        "osascript" => exp("osascript (macOS)", "Runs AppleScript or JavaScript for Automation commands.", Some("Can automate macOS apps; restricted in sandboxes.")),
        "sandbox-exec" => exp("sandbox-exec (macOS)", "Runs a command inside a macOS Seatbelt sandbox profile restricting file and network access.", None),
        _ => return None,
    })
}

fn explain_subcommand(cmd: &str, sub: &str) -> Option<CommandExplanation> {
    Some(match (cmd, sub) {
        // git
        ("git", "status") => exp("git status", "Shows which files are modified, staged, or untracked.", None),
        ("git", "diff") => exp("git diff", "Shows line-by-line code changes that haven't been committed yet.", None),
        ("git", "log") => exp("git log", "Displays the commit history.", None),
        ("git", "add") => exp("git add", "Stages file changes to be included in the next commit.", Some("Updates the Git index.")),
        ("git", "commit") => exp("git commit", "Saves staged changes as a new commit in local history.", Some("Writes a commit to the local repo.")),
        ("git", "push") => exp("git push", "Uploads local commits to a remote repository (such as GitHub).", Some("Modifies the remote repository over the network.")),
        ("git", "pull") => exp("git pull", "Downloads and merges the latest changes from the remote repository.", Some("Modifies local branch and uses the network.")),
        ("git", "fetch") => exp("git fetch", "Downloads remote branch info without modifying your working files.", Some("Uses the network.")),
        ("git", "checkout" | "switch") => exp(&format!("git {sub}"), "Switches branches (or restores files).", Some("Changes files in your working tree.")),
        ("git", "branch") => exp("git branch", "Lists, creates, or deletes Git branches.", None),
        ("git", "stash") => exp("git stash", "Temporarily shelves uncommitted changes so you can come back to them later.", None),
        ("git", "show") => exp("git show", "Displays details and diff of a specific commit or file.", None),
        ("git", "reset") => exp("git reset", "Moves the current branch pointer or unstages files.", Some("With --hard, permanently discards uncommitted changes.")),
        ("git", "restore") => exp("git restore", "Reverts modified files back to their last committed state.", Some("Discards local edits to those files.")),
        ("git", "clone") => exp("git clone", "Downloads a copy of a Git repository into a new folder.", Some("Uses the network and creates files.")),
        ("git", "init") => exp("git init", "Initializes a new empty Git repository in the folder.", None),
        ("git", "worktree") => exp("git worktree", "Manages multiple checked-out folders sharing one Git repository.", None),
        ("git", "rebase") => exp("git rebase", "Replays your commits on top of another base commit or branch.", Some("Rewrites commit history on the current branch.")),
        ("git", "merge") => exp("git merge", "Combines changes from another branch into the current branch.", Some("Modifies the current branch.")),
        ("git", "cherry-pick") => exp("git cherry-pick", "Copies one or more specific commits onto your current branch.", Some("Writes new commits to the current branch.")),
        ("git", "tag") => exp("git tag", "Lists, creates, or deletes version tags pointing to specific commits.", None),
        ("git", "remote") => exp("git remote", "Lists or configures remote repository URLs (such as `origin`).", None),
        ("git", "rev-parse") => exp("git rev-parse", "Resolves Git refs (like `HEAD` or branch names) into full commit SHAs or repo paths.", None),
        ("git", "ls-files") => exp("git ls-files", "Lists files tracked by Git in the index and working tree.", None),
        ("git", "apply") => exp("git apply", "Applies a patch file to your working tree (use `--check` to dry-run first).", Some("Modifies files unless `--check` or `--stat` is passed.")),
        ("git", "blame") => exp("git blame", "Shows which commit and author last modified each line of a file.", None),
        ("git", "bisect") => exp("git bisect", "Uses binary search across commit history to pinpoint which commit introduced a bug.", None),
        ("git", "clean") => exp("git clean", "Removes untracked files from the working directory.", Some("Permanently deletes untracked files (use `-n` to preview first).")),
        ("git", "config") => exp("git config", "Reads or updates Git configuration settings.", None),
        ("git", "submodule") => exp("git submodule", "Inspects, initializes, or updates nested Git repositories.", None),
        ("git", "grep") => exp("git grep", "Searches tracked repository files for a pattern.", None),
        ("git", "reflog") => exp("git reflog", "Shows the local log of where HEAD and branches pointed (useful for recovering commits).", None),
        ("git", "format-patch") => exp("git format-patch", "Exports commits as standalone `.patch` files.", None),

        // gh
        ("gh", "pr") => exp("gh pr", "Lists, views, creates, checks out, or merges GitHub pull requests.", None),
        ("gh", "issue") => exp("gh issue", "Lists, views, creates, or edits GitHub issues.", None),
        ("gh", "repo") => exp("gh repo", "Views, clones, or manages GitHub repositories.", None),
        ("gh", "run") => exp("gh run", "Inspects or re-runs GitHub Actions workflow runs.", None),
        ("gh", "workflow") => exp("gh workflow", "Lists, views, or manually triggers GitHub Actions workflows.", None),
        ("gh", "release") => exp("gh release", "Views or manages GitHub releases.", None),
        ("gh", "api") => exp("gh api", "Makes an authenticated request directly to the GitHub REST/GraphQL API.", None),
        ("gh", "auth") => exp("gh auth", "Checks or configures GitHub CLI authentication status.", None),
        ("gh", "search") => exp("gh search", "Searches repositories, issues, PRs, or code on GitHub.", None),

        // brew
        ("brew", "install") => exp("brew install", "Downloads and installs a package or app via Homebrew.", Some("Downloads and installs software.")),
        ("brew", "uninstall" | "remove") => exp(&format!("brew {sub}"), "Uninstalls a Homebrew package.", Some("Removes an installed package.")),
        ("brew", "upgrade") => exp("brew upgrade", "Updates installed Homebrew packages to newer versions.", Some("Downloads and updates packages.")),
        ("brew", "update") => exp("brew update", "Refreshes Homebrew's local list of available package versions.", Some("Uses the network.")),
        ("brew", "list") => exp("brew list", "Lists all packages currently installed via Homebrew.", None),
        ("brew", "search") => exp("brew search", "Searches Homebrew for available packages matching a name.", None),
        ("brew", "info") => exp("brew info", "Displays details, version, and dependencies of a Homebrew package.", None),
        ("brew", "doctor") => exp("brew doctor", "Checks your Homebrew installation for common problems.", None),
        ("brew", "services") => exp("brew services", "Lists, starts, or stops background services managed by Homebrew.", None),
        ("brew", "outdated") => exp("brew outdated", "Lists installed Homebrew packages that have newer versions available.", None),

        // cargo / rustup
        ("cargo", "build") => exp("cargo build", "Compiles the Rust project into binaries/libraries.", None),
        ("cargo", "check") => exp("cargo check", "Quickly checks Rust code for compile errors without producing binaries.", None),
        ("cargo", "test") => exp("cargo test", "Compiles and runs the project's Rust automated tests.", None),
        ("cargo", "clippy") => exp("cargo clippy", "Runs Rust's linter to catch common mistakes and style issues.", None),
        ("cargo", "run") => exp("cargo run", "Compiles and runs the Rust project's binary.", None),
        ("cargo", "fmt") => exp("cargo fmt", "Formats Rust source files according to rustfmt style rules.", None),
        ("cargo", "doc") => exp("cargo doc", "Generates HTML documentation for the crate.", None),
        ("cargo", "add") => exp("cargo add", "Adds a dependency to Cargo.toml.", Some("Modifies Cargo.toml and Cargo.lock.")),
        ("cargo", "remove") => exp("cargo remove", "Removes a dependency from Cargo.toml.", Some("Modifies Cargo.toml and Cargo.lock.")),
        ("cargo", "update") => exp("cargo update", "Updates dependency versions recorded in Cargo.lock.", Some("Modifies Cargo.lock and uses the network.")),
        ("cargo", "tree") => exp("cargo tree", "Displays the crate's dependency graph as a tree.", None),
        ("cargo", "metadata") => exp("cargo metadata", "Outputs workspace and dependency metadata as JSON.", None),
        ("cargo", "bench") => exp("cargo bench", "Compiles and runs Rust benchmarks.", None),
        ("cargo", "nextest") => exp("cargo nextest", "Runs Rust tests in parallel using the fast `cargo-nextest` runner.", None),
        ("cargo", "install") => exp("cargo install", "Compiles and installs a Rust CLI binary globally.", Some("Downloads crates and installs a binary.")),
        ("cargo", "clean") => exp("cargo clean", "Deletes compiled build artifacts in target/.", None),
        ("rustup", "update") => exp("rustup update", "Updates installed Rust toolchains to the latest release.", Some("Downloads toolchain updates.")),
        ("rustup", "target") => exp("rustup target", "Lists or adds compilation targets (such as `aarch64-apple-darwin`).", None),
        ("rustup", "component") => exp("rustup component", "Adds or removes Rust components like `clippy` or `rustfmt`.", None),
        ("rustup", "show") => exp("rustup show", "Shows the active Rust toolchain and installed targets.", None),

        // uv / pip / ruff
        ("uv", "venv") => exp("uv venv", "Creates an isolated Python virtual environment.", None),
        ("uv", "pip") => exp("uv pip", "Fast pip-compatible package installer and environment inspector.", None),
        ("uv", "run") => exp("uv run", "Runs a command or Python script inside the project's managed environment.", None),
        ("uv", "sync") => exp("uv sync", "Installs exact dependency versions from `uv.lock` into the virtual environment.", None),
        ("uv", "lock") => exp("uv lock", "Resolves dependencies and writes `uv.lock`.", None),
        ("uv", "add") => exp("uv add", "Adds a Python dependency to `pyproject.toml` and installs it.", Some("Downloads packages and modifies pyproject.toml.")),
        ("uv", "remove") => exp("uv remove", "Removes a Python dependency from `pyproject.toml`.", Some("Modifies pyproject.toml.")),
        ("uv", "python") => exp("uv python", "Lists, installs, or finds standalone managed Python interpreters.", None),
        ("uv", "tool") => exp("uv tool", "Runs or installs standalone Python CLI tools in isolated environments.", None),
        ("uv", "cache") => exp("uv cache", "Inspects or cleans uv's local package download cache.", None),
        ("pip" | "pip3", "install") => exp(&format!("{cmd} install"), "Downloads and installs Python packages.", Some("Downloads packages from PyPI.")),
        ("pip" | "pip3", "uninstall") => exp(&format!("{cmd} uninstall"), "Removes installed Python packages.", None),
        ("pip" | "pip3", "list" | "freeze") => exp(&format!("{cmd} {sub}"), "Lists currently installed Python packages and versions.", None),
        ("pip" | "pip3", "show") => exp(&format!("{cmd} show"), "Shows version, location, and dependencies for a Python package.", None),
        ("ruff", "check") => exp("ruff check", "Lints Python files for bugs, unused imports, and style issues.", None),
        ("ruff", "format") => exp("ruff format", "Formats Python files cleanly (Black-compatible).", Some("Rewrites formatted files unless `--check` or `--diff` is passed.")),

        // npm / pnpm / yarn / bun
        ("npm" | "pnpm" | "yarn" | "bun", "install" | "i") => exp(&format!("{cmd} {sub}"), "Installs the project's JavaScript dependencies from package.json.", Some("Downloads packages and updates node_modules.")),
        ("npm" | "pnpm" | "yarn" | "bun", "ci") => exp(&format!("{cmd} ci"), "Performs a clean, reproducible install strictly matching the lockfile.", Some("Replaces node_modules.")),
        ("npm" | "pnpm" | "yarn" | "bun", "add") => exp(&format!("{cmd} add"), "Adds and installs a new JavaScript package in package.json.", Some("Downloads packages and updates package.json.")),
        ("npm" | "pnpm" | "yarn" | "bun", "remove" | "uninstall") => exp(&format!("{cmd} {sub}"), "Removes a package from package.json and node_modules.", Some("Modifies package.json.")),
        ("npm" | "pnpm" | "yarn" | "bun", "run") => exp(&format!("{cmd} run"), "Runs a named script from package.json.", None),
        ("npm" | "pnpm" | "yarn" | "bun", "test") => exp(&format!("{cmd} test"), "Runs the project's test script.", None),
        ("npm" | "pnpm" | "yarn" | "bun", "build") => exp(&format!("{cmd} build"), "Runs the project's build script.", None),
        ("npm" | "pnpm" | "yarn" | "bun", "dev") => exp(&format!("{cmd} dev"), "Starts the project's local development server.", None),
        ("npm" | "pnpm" | "yarn" | "bun", "lint") => exp(&format!("{cmd} lint"), "Runs the project's linter script.", None),
        ("npm" | "pnpm" | "yarn" | "bun", "exec" | "dlx") => exp(&format!("{cmd} {sub}"), "Runs a package binary inside the project's local dependency environment.", None),
        ("npm" | "pnpm" | "yarn" | "bun", "audit") => exp(&format!("{cmd} audit"), "Scans installed dependencies for known security vulnerabilities.", None),
        ("npm" | "pnpm" | "yarn" | "bun", "outdated") => exp(&format!("{cmd} outdated"), "Lists dependencies that have newer versions available.", None),

        // go & swift
        ("go", "build") => exp("go build", "Compiles Go packages and binaries.", None),
        ("go", "test") => exp("go test", "Compiles and runs Go automated tests.", None),
        ("go", "run") => exp("go run", "Compiles and immediately runs a Go package.", None),
        ("go", "vet") => exp("go vet", "Checks Go source code for suspicious constructs and common bugs.", None),
        ("go", "fmt") => exp("go fmt", "Formats Go source files with `gofmt`.", None),
        ("go", "mod") => exp("go mod", "Manages Go modules (`tidy`, `download`, `vendor`).", None),
        ("go", "get") => exp("go get", "Adds or updates Go module dependencies.", Some("Uses the network and updates go.mod.")),
        ("swift", "build") => exp("swift build", "Compiles the Swift package.", None),
        ("swift", "test") => exp("swift test", "Compiles and runs Swift package tests.", None),
        ("swift", "run") => exp("swift run", "Builds and executes a Swift package executable.", None),
        ("swift", "package") => exp("swift package", "Inspects or updates Swift package dependencies and manifests.", None),

        // docker / podman / kubectl
        ("docker" | "podman", "build") => exp(&format!("{cmd} build"), "Builds a container image from a Dockerfile.", None),
        ("docker" | "podman", "run") => exp(&format!("{cmd} run"), "Creates and starts a new container from an image.", None),
        ("docker" | "podman", "ps") => exp(&format!("{cmd} ps"), "Lists running containers (add `-a` for stopped containers too).", None),
        ("docker" | "podman", "exec") => exp(&format!("{cmd} exec"), "Runs a command inside an already-running container.", None),
        ("docker" | "podman", "logs") => exp(&format!("{cmd} logs"), "Prints stdout/stderr logs from a container.", None),
        ("docker" | "podman", "compose") => exp(&format!("{cmd} compose"), "Manages multi-container applications defined in compose.yaml.", None),
        ("docker" | "podman", "images") => exp(&format!("{cmd} images"), "Lists container images stored locally.", None),
        ("docker" | "podman", "pull") => exp(&format!("{cmd} pull"), "Downloads a container image from a registry.", Some("Uses the network.")),
        ("docker" | "podman", "stop") => exp(&format!("{cmd} stop"), "Gracefully stops running container(s).", None),
        ("docker" | "podman", "rm") => exp(&format!("{cmd} rm"), "Deletes stopped container(s).", None),
        ("docker" | "podman", "inspect") => exp(&format!("{cmd} inspect"), "Prints detailed JSON metadata for a container or image.", None),
        ("kubectl", "get") => exp("kubectl get", "Lists Kubernetes resources (pods, services, deployments, nodes).", None),
        ("kubectl", "describe") => exp("kubectl describe", "Shows detailed status and recent events for a Kubernetes resource.", None),
        ("kubectl", "logs") => exp("kubectl logs", "Streams or prints logs from a Kubernetes pod container.", None),
        ("kubectl", "apply") => exp("kubectl apply", "Creates or updates cluster resources from a YAML/JSON manifest.", Some("Modifies the Kubernetes cluster.")),
        ("kubectl", "delete") => exp("kubectl delete", "Deletes resources from the Kubernetes cluster.", Some("Removes resources from the cluster.")),
        ("kubectl", "exec") => exp("kubectl exec", "Runs an interactive or one-off command inside a running pod.", None),

        // mlx_lm / hf / agy / terraform / systemctl / tmux / mise
        ("mlx_lm", "server") => exp("mlx_lm server", "Starts Apple Silicon MLX's local OpenAI-compatible HTTP server.", None),
        ("mlx_lm", "generate") => exp("mlx_lm generate", "Runs a one-off local text generation using an MLX model.", None),
        ("mlx_lm", "convert") => exp("mlx_lm convert", "Converts and optionally quantizes a Hugging Face model into MLX format.", None),
        ("hf" | "huggingface-cli", "download") => exp(&format!("{cmd} download"), "Downloads model or dataset files from the Hugging Face Hub.", Some("Uses the network.")),
        ("hf" | "huggingface-cli", "cache") => exp(&format!("{cmd} cache"), "Inspects or cleans the local Hugging Face download cache.", None),
        ("agy", "acp") => exp("agy acp", "Starts Antigravity in Agent Client Protocol (ACP) mode for IDE/supervisor integration.", None),
        ("terraform", "plan") => exp("terraform plan", "Previews infrastructure changes Terraform would make without modifying cloud resources.", None),
        ("terraform", "apply") => exp("terraform apply", "Creates, updates, or replaces cloud resources to match Terraform config.", Some("Modifies real cloud infrastructure.")),
        ("terraform", "destroy") => exp("terraform destroy", "Tears down all cloud resources managed by this Terraform state.", Some("Deletes cloud infrastructure.")),
        ("terraform", "init") => exp("terraform init", "Downloads provider plugins and initializes the Terraform working directory.", None),
        ("systemctl", "status") => exp("systemctl status", "Shows whether a systemd unit is active along with its recent log lines.", None),
        ("systemctl", "start" | "stop" | "restart" | "reload") => exp(&format!("systemctl {sub}"), &format!("Runs `{sub}` on the target systemd service."), Some("Changes running service state.")),
        ("tmux", "new" | "new-session") => exp(&format!("tmux {sub}"), "Creates a new persistent tmux terminal session.", None),
        ("tmux", "attach" | "a") => exp(&format!("tmux {sub}"), "Re-attaches your terminal to an existing tmux session.", None),
        ("tmux", "ls" | "list-sessions") => exp(&format!("tmux {sub}"), "Lists all active tmux sessions.", None),
        ("mise", "install") => exp("mise install", "Installs all tool versions declared in `mise.toml` / `.tool-versions`.", Some("Downloads language runtimes.")),
        ("mise", "run") => exp("mise run", "Executes a named task defined in `mise.toml`.", None),

        _ => return None,
    })
}

fn explain_nested_subcommand(cmd: &str, sub1: &str, sub2: &str) -> Option<CommandExplanation> {
    Some(match (cmd, sub1, sub2) {
        // gh nested actions
        ("gh", "pr" | "issue" | "release" | "run" | "repo" | "workflow", "list") => {
            exp(&format!("gh {sub1} list"), &format!("Lists GitHub {sub1}s."), None)
        }
        ("gh", "pr" | "issue" | "release" | "run" | "repo" | "workflow", "view") => {
            exp(&format!("gh {sub1} view"), &format!("Displays details of a specific GitHub {sub1}."), None)
        }
        ("gh", "pr" | "issue" | "release" | "repo", "create") => {
            exp(&format!("gh {sub1} create"), &format!("Creates a new GitHub {sub1}."), Some("Writes to GitHub over the network."))
        }
        ("gh", "pr", "diff") => exp("gh pr diff", "Shows the code diff of a pull request.", None),
        ("gh", "pr", "checks") => exp("gh pr checks", "Shows CI check statuses for a pull request.", None),
        ("gh", "pr", "checkout") => exp("gh pr checkout", "Checks out a pull request's branch locally.", Some("Modifies your local Git checkout.")),
        ("gh", "pr", "merge") => exp("gh pr merge", "Merges a pull request on GitHub.", Some("Merges changes into the remote branch.")),
        ("gh", "pr", "review") => exp("gh pr review", "Submits an approval, comment, or change request on a PR.", Some("Posts a review on GitHub.")),
        ("gh", "pr" | "issue", "comment") => exp(&format!("gh {sub1} comment"), &format!("Posts a comment on a GitHub {sub1}."), Some("Posts on GitHub.")),
        ("gh", "pr" | "issue", "close") => exp(&format!("gh {sub1} close"), &format!("Closes a GitHub {sub1}."), Some("Modifies state on GitHub.")),
        ("gh", "run", "watch") => exp("gh run watch", "Follows a running GitHub Actions workflow until it finishes.", None),
        ("gh", "run", "rerun") => exp("gh run rerun", "Re-triggers a GitHub Actions workflow run.", Some("Starts CI jobs on GitHub.")),
        ("gh", "auth", "status") => exp("gh auth status", "Shows which GitHub account and token scopes `gh` is logged into.", None),
        ("gh", "auth", "login") => exp("gh auth login", "Authenticates the GitHub CLI with your GitHub account.", None),

        // uv nested actions
        ("uv", "pip", "install") => exp("uv pip install", "Installs or upgrades Python packages into the target environment.", Some("Downloads packages from PyPI.")),
        ("uv", "pip", "uninstall") => exp("uv pip uninstall", "Removes Python packages from the target environment.", None),
        ("uv", "pip", "list" | "freeze") => exp(&format!("uv pip {sub2}"), "Lists installed Python packages and their versions.", None),
        ("uv", "python", "install") => exp("uv python install", "Downloads a standalone managed Python interpreter.", Some("Downloads Python binaries.")),
        ("uv", "python", "list") => exp("uv python list", "Lists available and installed Python interpreters.", None),
        ("uv", "cache", "clean") => exp("uv cache clean", "Clears cached Python wheels and build metadata.", None),

        // git nested actions
        ("git", "worktree", "add") => exp("git worktree add", "Creates a new linked working directory checked out to a branch or commit.", Some("Creates a new folder on disk.")),
        ("git", "worktree", "list") => exp("git worktree list", "Lists all active Git worktrees for this repository.", None),
        ("git", "worktree", "remove") => exp("git worktree remove", "Deletes a linked Git worktree folder.", Some("Removes the worktree directory.")),
        ("git", "worktree", "prune") => exp("git worktree prune", "Cleans up stale metadata for worktrees that were already deleted.", None),
        ("git", "stash", "push") => exp("git stash push", "Saves uncommitted edits onto the stash stack and reverts your working tree.", None),
        ("git", "stash", "pop") => exp("git stash pop", "Re-applies the most recent stash and removes it from the stash stack.", None),
        ("git", "stash", "apply") => exp("git stash apply", "Re-applies a stashed change while keeping it on the stash stack.", None),
        ("git", "stash", "list") => exp("git stash list", "Lists all saved stashes.", None),
        ("git", "stash", "drop") => exp("git stash drop", "Deletes a saved stash permanently.", Some("Discards stashed changes.")),

        // docker compose / brew services / rustup nested actions
        ("docker" | "podman", "compose", "up") => exp(&format!("{cmd} compose up"), "Builds (if needed) and starts all services in the compose file.", None),
        ("docker" | "podman", "compose", "down") => exp(&format!("{cmd} compose down"), "Stops and removes containers and networks created by `compose up`.", None),
        ("docker" | "podman", "compose", "logs") => exp(&format!("{cmd} compose logs"), "Streams combined logs from compose services.", None),
        ("docker" | "podman", "compose", "ps") => exp(&format!("{cmd} compose ps"), "Lists containers managed by this compose project.", None),
        ("brew", "services", "list") => exp("brew services list", "Lists Homebrew background services and whether they are running.", None),
        ("brew", "services", "start" | "stop" | "restart") => exp(&format!("brew services {sub2}"), &format!("Runs `{sub2}` on a Homebrew launchd background service."), None),
        ("rustup", "target" | "component", "add") => exp(&format!("rustup {sub1} add"), &format!("Installs a Rust {sub1}."), Some("Downloads Rust toolchain files.")),
        ("rustup", "target" | "component", "list") => exp(&format!("rustup {sub1} list"), &format!("Lists installed and available Rust {sub1}s."), None),
        ("cargo", "nextest", "run") => exp("cargo nextest run", "Compiles and executes Rust tests with nextest.", None),
        ("go", "mod", "tidy") => exp("go mod tidy", "Adds missing and removes unused dependencies in `go.mod` and `go.sum`.", Some("Updates go.mod and go.sum.")),
        ("swift", "package", "update") => exp("swift package update", "Updates Swift package dependencies to the latest compatible versions.", None),
        _ => return None,
    })
}

fn explain_flag(cmd: &str, raw_flag: &str) -> Option<CommandExplanation> {
    // Strip `=value` for lookup (e.g. `--state=open` -> `--state`).
    let flag = raw_flag.split('=').next().unwrap_or(raw_flag);

    if let Some(desc) = lookup_single_flag(cmd, flag) {
        return Some(CommandExplanation {
            title: raw_flag.to_string(),
            summary: desc.to_string(),
            details: Vec::new(),
            note: flag_risk_note(cmd, flag).map(str::to_string),
        });
    }

    // Handle bundled short flags like `-la`, `-rf`, `-rn`, `-sb`.
    if !flag.starts_with("--") && flag.starts_with('-') && flag.len() > 2 && flag[1..].bytes().all(|b| b.is_ascii_alphanumeric()) {
        let mut details = Vec::new();
        let mut risk_notes = Vec::new();
        for ch in flag[1..].chars() {
            let single = format!("-{ch}");
            if let Some(desc) = lookup_single_flag(cmd, &single) {
                details.push(format!("{single}: {desc}"));
                if let Some(risk) = flag_risk_note(cmd, &single)
                    && !risk_notes.contains(&risk)
                {
                    risk_notes.push(risk);
                }
            }
        }
        if !details.is_empty() {
            return Some(CommandExplanation {
                title: format!("{raw_flag} (combined flags)"),
                summary: format!("Combines {} short options for `{cmd}`:", details.len()),
                details,
                note: (!risk_notes.is_empty()).then(|| risk_notes.join(" ")),
            });
        }
    }

    None
}

fn lookup_single_flag(cmd: &str, flag: &str) -> Option<&'static str> {
    let specific = match (cmd, flag) {
        // ls
        ("ls", "-l") => Some("Long format: shows permissions, owner, file size, and last modified date."),
        ("ls", "-a" | "--all") => Some("Shows hidden files and folders whose names start with a dot (like .gitignore)."),
        ("ls", "-A") => Some("Shows hidden files except the `.` and `..` directory entries."),
        ("ls", "-h" | "--human-readable") => Some("Displays file sizes in readable units like KB, MB, and GB."),
        ("ls", "-R" | "--recursive") => Some("Lists subfolders and their contents recursively."),
        ("ls", "-t") => Some("Sorts entries by modification time, newest first."),
        ("ls", "-r" | "--reverse") => Some("Reverses the sort order."),
        ("ls", "-S") => Some("Sorts entries by file size, largest first."),
        ("ls", "-1") => Some("Prints one file per line."),
        ("ls", "-d") => Some("Lists directories themselves instead of their contents."),

        // rg / grep
        ("rg" | "grep", "-i" | "--ignore-case") => Some("Case-insensitive search (matches both uppercase and lowercase)."),
        ("rg" | "grep", "-n" | "--line-number") => Some("Shows the line number for every matching line."),
        ("rg" | "grep", "-l" | "--files-with-matches") => Some("Prints only the file paths that contain a match, not the matching lines."),
        ("rg" | "grep", "-c" | "--count") => Some("Counts how many matching lines each file has."),
        ("rg" | "grep", "-w" | "--word-regexp") => Some("Matches only whole words, not substrings inside larger words."),
        ("rg" | "grep", "-F" | "--fixed-strings") => Some("Treats the pattern as literal text instead of a regular expression."),
        ("rg" | "grep", "-v" | "--invert-match") => Some("Shows lines that do NOT match the pattern."),
        ("rg" | "grep", "-A" | "--after-context") => Some("Shows N lines of context after each match."),
        ("rg" | "grep", "-B" | "--before-context") => Some("Shows N lines of context before each match."),
        ("rg" | "grep", "-C" | "--context") => Some("Shows N lines of context before and after each match."),
        ("rg" | "grep", "-E") => Some("Uses extended regular expression syntax."),
        ("rg" | "grep", "-r" | "-R") => Some("Searches recursively through subdirectories."),
        ("rg", "-g" | "--glob") => Some("Includes or excludes files matching a glob pattern (like `*.rs`)."),
        ("rg", "-t" | "--type") => Some("Searches only files of a specific language/type (like `rust` or `js`)."),
        ("rg", "-S" | "--smart-case") => Some("Case-insensitive unless the pattern includes an uppercase letter."),
        ("rg", "--hidden") => Some("Includes hidden dot-files and dot-folders in the search."),
        ("rg", "--no-ignore") => Some("Also searches files normally skipped by .gitignore."),
        ("rg", "--files") => Some("Lists all files ripgrep would search without searching their contents."),

        // gh
        ("gh", "--json") => Some("Outputs structured JSON containing the requested fields."),
        ("gh", "--jq" | "-q") => Some("Filters the JSON output using a jq expression."),
        ("gh", "-R" | "--repo") => Some("Targets a specific `owner/repo` instead of the current directory's repo."),
        ("gh", "-L" | "--limit") => Some("Maximum number of items to return."),
        ("gh", "--state") => Some("Filters items by state (e.g. open, closed, merged, all)."),
        ("gh", "--web" | "-w") => Some("Opens the item in your web browser."),
        ("gh", "--draft" | "-d") => Some("Marks a pull request as a draft."),
        ("gh", "--base" | "-B") => Some("Sets the target base branch for a pull request."),
        ("gh", "--head" | "-H") => Some("Sets the source branch for a pull request."),
        ("gh", "--title" | "-t") => Some("Sets the title of the PR or issue."),
        ("gh", "--body" | "-b") => Some("Sets the description body of the PR or issue."),

        // brew
        ("brew", "--cask") => Some("Targets macOS GUI apps (casks) rather than command-line formulae."),
        ("brew", "--formula") => Some("Targets command-line packages (formulae)."),
        ("brew", "--versions") => Some("Shows installed version numbers next to each package."),

        // git
        ("git", "-s" | "--short") => Some("Shows a compact, short-format summary."),
        ("git", "-b" | "--branch") => Some("Shows current branch info (or creates a new branch in checkout)."),
        ("git", "-m") => Some("Sets the commit message inline."),
        ("git", "-a" | "--all") => Some("Includes all tracked modified files (or all branches/tags)."),
        ("git", "-n") => Some("Limits the number of commits shown (e.g. `-n 10`)."),
        ("git", "--oneline") => Some("Shows each commit on a single compact line."),
        ("git", "--stat") => Some("Shows a summary of changed files and line counts."),
        ("git", "--staged" | "--cached") => Some("Inspects changes that are already staged for commit."),
        ("git", "-p" | "--patch") => Some("Shows full patch diffs (or stages interactively)."),
        ("git", "-f" | "--force") => Some("Forces the operation, overriding safety checks."),
        ("git", "--hard") => Some("Resets working files and index to match the target commit, discarding local edits."),
        ("git", "-d") => Some("Deletes a merged branch."),
        ("git", "-D") => Some("Force-deletes a branch even if it has unmerged commits."),
        ("git", "--amend") => Some("Replaces the most recent commit with the currently staged changes and/or new message."),
        ("git", "--no-edit") => Some("Keeps the existing commit message without opening an editor."),
        ("git", "--no-verify") => Some("Skips pre-commit or pre-push Git hooks."),
        ("git", "--force-with-lease") => Some("Safer force-push that refuses if the remote branch received unexpected new commits."),
        ("git", "--rebase") => Some("Replays your local commits on top of upstream changes instead of creating a merge commit."),
        ("git", "--abort") => Some("Cancels an in-progress merge, rebase, or cherry-pick and restores the prior state."),
        ("git", "--continue") => Some("Continues an in-progress rebase or cherry-pick after conflicts are resolved."),
        ("git", "--squash") => Some("Combines multiple commits into a single squashed change."),
        ("git", "--porcelain") => Some("Outputs stable, machine-readable status text (used by scripts and tools)."),
        ("git", "--name-only") => Some("Shows only the paths of changed files without diff contents."),
        ("git", "--name-status") => Some("Shows each changed file path alongside its status letter (A/M/D/R)."),
        ("git", "--graph") => Some("Draws an ASCII branch/merge graph alongside `git log`."),
        ("git", "--decorate") => Some("Displays branch and tag names next to commits."),
        ("git", "--pretty" | "--format") => Some("Customizes how each commit is formatted in `git log` or `git show`."),
        ("git", "--check") => Some("Verifies a patch can apply cleanly without modifying any files."),
        ("git", "--3way" | "-3") => Some("Falls back to a three-way merge if a patch doesn't apply cleanly."),
        ("git", "-C") => Some("Runs Git as if started inside the specified repository directory."),
        ("git", "-u" | "--set-upstream") => Some("Links the local branch to its remote tracking branch on push (or shows untracked files in status)."),
        ("git", "--tags") => Some("Includes Git tags when fetching, pushing, or listing."),
        ("git", "--depth") => Some("Creates a shallow clone/fetch containing only the latest N commits."),
        ("git", "--no-pager") => Some("Prints output straight to the terminal without opening `less`."),
        ("git", "--soft") => Some("Moves HEAD to another commit while keeping all changes staged."),

        // cargo / rustc / rustup
        ("cargo", "-p" | "--package") => Some("Runs only for the named workspace crate/package."),
        ("cargo", "--workspace") => Some("Runs across every crate in the Cargo workspace."),
        ("cargo", "--all-targets") => Some("Includes library, binaries, tests, examples, and benches."),
        ("cargo", "--release") => Some("Builds with full compiler optimizations (slower compile, faster binary)."),
        ("cargo", "--locked") => Some("Requires Cargo.lock to be up to date without changing dependency versions."),
        ("cargo", "--offline") => Some("Builds without accessing the network (uses only locally cached crates)."),
        ("cargo", "--frozen") => Some("Combines `--locked` and `--offline` for strict reproducible builds."),
        ("cargo", "--nocapture") => Some("Prints test stdout/stderr directly instead of hiding it for passing tests."),
        ("cargo", "-D") => Some("Turns the named compiler/clippy lints into hard errors (e.g. `-D warnings`)."),
        ("cargo", "-W") => Some("Enables a compiler/clippy lint as a warning."),
        ("cargo", "-A") => Some("Allows (silences) a specific compiler/clippy lint."),
        ("cargo", "--features" | "-F") => Some("Enables the listed optional Cargo crate features."),
        ("cargo", "--all-features") => Some("Enables every optional Cargo feature in the crate."),
        ("cargo", "--no-default-features") => Some("Disables the crate's default features."),
        ("cargo", "--bin") => Some("Targets only the named binary executable."),
        ("cargo", "--lib") => Some("Targets only the crate's library target."),
        ("cargo", "--tests") => Some("Includes integration and unit test targets."),
        ("cargo", "--test") => Some("Runs only the named integration test file."),
        ("cargo", "--example") => Some("Targets the named example under `examples/`."),
        ("cargo", "--target") => Some("Cross-compiles for the given target triple (e.g. `aarch64-apple-darwin`)."),
        ("cargo", "--fix") => Some("Automatically applies suggested compiler or Clippy fixes to source files."),
        ("cargo", "--allow-dirty") => Some("Allows `--fix` to run even when the Git working tree has uncommitted edits."),
        ("cargo", "--manifest-path") => Some("Points Cargo at a specific `Cargo.toml` file."),
        ("cargo", "-j" | "--jobs") => Some("Limits the number of parallel build jobs."),
        ("cargo", "--no-run") => Some("Compiles tests without executing them."),
        ("cargo", "--ignored") => Some("Runs only tests marked with `#[ignore]`."),
        ("cargo", "--check") => Some("Checks formatting (`cargo fmt --check`) and exits non-zero if changes are needed."),

        // uv / pip / python / pytest / ruff
        ("uv" | "pip" | "pip3", "-U" | "--upgrade") => Some("Upgrades already-installed packages to their latest compatible versions."),
        ("uv" | "pip" | "pip3", "-r" | "--requirement") => Some("Installs packages listed inside the given requirements file."),
        ("uv" | "pip" | "pip3", "-e" | "--editable") => Some("Installs a local package in editable (live source) mode."),
        ("uv" | "pip" | "pip3", "--no-cache" | "--no-cache-dir") => Some("Bypasses the local wheel cache and fetches fresh packages."),
        ("uv" | "pip" | "pip3", "--break-system-packages") => Some("Allows installing directly into an externally managed Python tree (e.g. a standalone bundle)."),
        ("uv", "--python") => Some("Selects which Python version or interpreter path to use."),
        ("uv", "--clear") => Some("Replaces any existing virtual environment at the target path."),
        ("uv", "--managed-python") => Some("Uses uv's standalone relocatable Python builds rather than system Python."),
        ("uv", "--no-bin") => Some("Installs Python without placing shims in your global PATH bin folder."),
        ("uv", "--no-compile") => Some("Skips pre-compiling `.pyc` bytecode files during install."),
        ("python" | "python3", "-m") => Some("Runs a Python library module as a script (e.g. `python3 -m mlx_lm.server`)."),
        ("python" | "python3", "-c") => Some("Executes the next argument directly as inline Python code."),
        ("python" | "python3", "-u") => Some("Forces unbuffered stdout/stderr so logs appear immediately."),
        ("python" | "python3", "-S") => Some("Starts Python without importing site-packages."),
        ("pytest", "-k") => Some("Runs only tests whose names match the given keyword expression."),
        ("pytest", "-m") => Some("Runs only tests decorated with the matching pytest marker."),
        ("pytest", "-x" | "--exitfirst") => Some("Stops the test run immediately on the first failure."),
        ("pytest", "-s") => Some("Disables output capturing so `print()` statements show live."),
        ("pytest", "--tb") => Some("Controls traceback verbosity (`short`, `line`, `no`, `long`)."),
        ("pytest", "--lf" | "--last-failed") => Some("Re-runs only the tests that failed on the previous run."),
        ("ruff", "--fix") => Some("Automatically applies safe lint fixes to Python files."),
        ("ruff", "--check") => Some("Checks formatting without modifying files."),
        ("ruff", "--diff") => Some("Prints a unified diff of proposed lint or formatting changes."),
        ("ruff", "--select") => Some("Enables specific Ruff lint rule codes (e.g. `E,F,I`)."),
        ("ruff", "--ignore") => Some("Ignores specific Ruff lint rule codes."),

        // npm / pnpm / yarn / bun / node / tsc / eslint / prettier / vitest / jest
        ("npm" | "pnpm" | "yarn" | "bun", "-D" | "--save-dev") => Some("Saves the package under `devDependencies` (development/test tools only)."),
        ("npm" | "pnpm" | "yarn" | "bun", "-g" | "--global") => Some("Installs the package globally instead of inside this project."),
        ("npm" | "pnpm" | "yarn" | "bun", "--frozen-lockfile") => Some("Fails if the lockfile would need changes (ensures reproducible installs)."),
        ("node" | "tsx", "-e" | "--eval") => Some("Evaluates the next argument as inline JavaScript/TypeScript code."),
        ("tsc", "--noEmit") => Some("Type-checks TypeScript files without writing compiled `.js` output files."),
        ("tsc", "-p" | "--project") => Some("Points TypeScript at a specific `tsconfig.json` file."),
        ("tsc" | "vitest" | "jest", "-w" | "--watch") => Some("Keeps running and re-checks/re-tests automatically when files change."),
        ("eslint" | "biome", "--fix") => Some("Automatically fixes lint issues in place."),
        ("prettier" | "biome", "--write" | "-w") => Some("Rewrites formatted files directly on disk."),
        ("prettier" | "biome", "--check") => Some("Verifies files are formatted without modifying them."),

        // go / swift / make / cmake
        ("go", "-race") => Some("Enables Go's runtime data-race detector during tests or execution."),
        ("go", "-run") => Some("Runs only Go tests matching the given regular expression."),
        ("go", "-count") => Some("Runs each test N times (`-count=1` disables Go's test result cache)."),
        ("swift", "-c" | "--configuration") => Some("Selects the Swift build configuration (`debug` or `release`)."),
        ("swift", "--filter") => Some("Runs only Swift tests matching the pattern."),
        ("make", "-j") => Some("Runs up to N build recipes in parallel."),
        ("make", "-C") => Some("Changes to the given directory before reading the Makefile."),
        ("make", "-f") => Some("Uses the specified file instead of the default `Makefile`."),
        ("make", "-n") => Some("Dry-run: prints commands that would run without executing them."),
        ("cmake", "-B") => Some("Sets the build output directory."),
        ("cmake", "-S") => Some("Sets the source directory containing `CMakeLists.txt`."),
        ("cmake", "-D") => Some("Defines a CMake cache variable (e.g. `-DCMAKE_BUILD_TYPE=Release`)."),
        ("cmake", "--build") => Some("Invokes the underlying build tool (Ninja/Make) on the given build folder."),

        // docker / podman / kubectl
        ("docker" | "podman", "-i" | "--interactive") => Some("Keeps standard input open for interactive container sessions."),
        ("docker" | "podman", "-t" | "--tty") => Some("Allocates a pseudo-terminal inside the container (or names/tags an image in `build`)."),
        ("docker" | "podman", "-d" | "--detach") => Some("Runs the container in the background and prints its container ID."),
        ("docker" | "podman", "-p" | "--publish") => Some("Maps a host port to a container port (`host:container`)."),
        ("docker" | "podman", "-v" | "--volume") => Some("Mounts a host folder or named volume into the container."),
        ("docker" | "podman", "-e" | "--env") => Some("Sets an environment variable inside the container."),
        ("docker" | "podman", "--rm") => Some("Automatically deletes the container as soon as it exits."),
        ("docker" | "podman", "--name") => Some("Assigns a human-readable name to the container."),
        ("docker" | "podman", "-f" | "--file") => Some("Specifies a custom Dockerfile or compose file path."),
        ("docker" | "podman", "--no-cache") => Some("Rebuilds every Docker layer from scratch without using cached layers."),
        ("docker" | "podman", "-a" | "--all") => Some("Shows all containers (including stopped ones), not just running ones."),
        ("kubectl", "-n" | "--namespace") => Some("Targets a specific Kubernetes namespace."),
        ("kubectl", "-A" | "--all-namespaces") => Some("Queries resources across every Kubernetes namespace."),
        ("kubectl", "-o" | "--output") => Some("Sets the output format (`yaml`, `json`, `wide`, `name`)."),
        ("kubectl", "-f" | "--filename") => Some("Specifies the YAML/JSON manifest file or folder to apply or delete."),
        ("kubectl", "-l" | "--selector") => Some("Filters resources by label selector (e.g. `app=api`)."),

        // llama-server / mlx_lm / entropy / kiwix-serve / bwrap
        ("llama-server" | "llama-cli" | "mlx_lm" | "mlx_lm.server", "--model" | "-m") => Some("Path to the local model file (GGUF) or MLX model directory."),
        ("llama-server" | "mlx_lm" | "mlx_lm.server", "--host") => Some("Network interface to bind (`127.0.0.1` keeps it local-only on this Mac)."),
        ("llama-server" | "mlx_lm" | "mlx_lm.server", "--port") => Some("Local TCP port the inference server listens on."),
        ("llama-server", "--ctx-size" | "-c") => Some("Sets the model's context window size in tokens."),
        ("llama-server", "--spec-type") => Some("Selects speculative decoding strategy (e.g. `ngram-mod`, `draft-mtp,ngram-mod`)."),
        ("llama-server", "--mmproj") => Some("Loads a companion multimodal vision projector GGUF for image inputs."),
        ("llama-server", "--ple") => Some("Loads a standalone Engram / per-layer embedding lookup table GGUF (higher precision than the built-in shard)."),
        ("llama-server", "--lazy-mode") => Some("Controls whether large Engram / PLE lookup shards stream lazily from disk (`on`) or stay resident in RAM (`off`)."),
        ("llama-server", "--load-mode") => Some("Selects how model weights are mapped into memory (e.g. `mmap` for streaming lazy shards from SSD)."),
        ("llama-server", "--flash-attn") => Some("Enables Flash Attention for faster, lower-memory long-context inference."),
        ("llama-server", "--jinja") => Some("Enables Jinja chat-template rendering required for native tool calling."),
        ("llama-server", "--reasoning-format") => Some("Controls how thinking/reasoning blocks are parsed and returned in responses."),
        ("llama-server", "--cache-type-k" | "--cache-type-v") => Some("Sets the quantization format for the KV cache (e.g. `q8_0` halves KV-cache RAM)."),
        ("mlx_lm" | "mlx_lm.server", "--kv-bits") => Some("Quantizes the MLX KV cache to the given bit-width (e.g. `8`) to save unified memory."),
        ("mlx_lm" | "mlx_lm.server" | "mlx_lm.server_v2", "--prefill-step-size") => Some("Prompt tokens processed per prefill chunk (keeping this around `512` caps peak attention RAM when KV cache is quantized)."),
        ("mlx_lm" | "mlx_lm.server", "--draft-model") => Some("Smaller companion MLX model used to draft candidate tokens for speculative decoding."),
        ("mlx_lm" | "mlx_lm.server_v2", "--prompt-cache-bytes") => Some("Maximum unified memory budget reserved for cached prompt prefixes."),
        ("entropy", "-w" | "--worktree") => Some("Starts or re-attaches an isolated persistent Git worktree session (`--worktree=name` or auto-named)."),
        ("entropy", "--persistent-shell") => Some("Preserves working directory (`cd`) and exported env vars across `bash` tool turns."),
        ("entropy", "--mcp-auth") => Some("Runs interactive MCP OAuth 2.0 PKCE + Dynamic Client Registration login for the named server."),
        ("entropy", "--acp") => Some("Runs Entropy in Agent Client Protocol (ACP) stdio mode for IDE/editor integration."),
        ("entropy", "--rpc") => Some("Runs Entropy in headless JSON-RPC stdio mode for scripted automation."),
        ("entropy", "--sandbox") => Some("Sets the OS sandbox policy (`workspace`, `workspace-net`, or `off`)."),
        ("entropy", "--web-fetch") => Some("Enables the opt-in SSRF-protected `web_fetch` tool."),
        ("entropy", "--trust-workspace") => Some("Trusts the current project's `.entropy/config.toml` SHA-256 digest."),
        ("kiwix-serve", "--port" | "-p") => Some("Local TCP port that `kiwix-serve` listens on."),
        ("kiwix-serve", "--address" | "-i") => Some("Bind address for `kiwix-serve` (`127.0.0.1` keeps offline archives localhost-only)."),
        ("kiwix-serve", "--library") => Some("Loads a Kiwix XML library file listing multiple `.zim` archives."),
        ("bwrap", "--ro-bind" | "--ro-bind-try") => Some("Bind-mounts a host path read-only inside the Bubblewrap sandbox."),
        ("bwrap", "--bind") => Some("Bind-mounts a host path read-write inside the Bubblewrap sandbox."),
        ("bwrap", "--unshare-net") => Some("Isolates the sandbox in an empty network namespace (blocks all internet access)."),
        ("bwrap", "--unshare-pid") => Some("Isolates the sandbox in its own PID namespace so host processes are hidden."),
        ("bwrap", "--die-with-parent") => Some("Ensures the sandboxed child exits immediately if its parent process dies."),
        ("systemctl" | "journalctl", "--user") => Some("Targets your user-scoped systemd session instead of system-wide root services."),
        ("journalctl", "-u" | "--unit") => Some("Filters journal logs to a specific systemd service unit."),
        ("journalctl", "-f" | "--follow") => Some("Streams new log entries live as they arrive."),
        ("journalctl", "-n" | "--lines") => Some("Shows only the last N log lines."),

        // rm / cp / mv / mkdir / ln / chmod / chown / rsync / diff / patch
        ("rm" | "cp", "-r" | "-R" | "--recursive") => Some("Applies recursively to folders and everything inside them."),
        ("rm" | "mv" | "cp", "-f" | "--force") => Some("Skips confirmation prompts and ignores missing files."),
        ("rm" | "mv" | "cp", "-i" | "--interactive") => Some("Prompts for confirmation before overwriting or deleting."),
        ("cp", "-a" | "--archive") => Some("Copies recursively while preserving symlinks, permissions, and timestamps."),
        ("cp", "-p") => Some("Preserves file permissions and timestamps while copying."),
        ("mkdir", "-p" | "--parents") => Some("Creates any missing parent folders and doesn't error if the folder already exists."),
        ("ln", "-s" | "--symbolic") => Some("Creates a symbolic link (shortcut) instead of a hard link."),
        ("ln", "-f" | "--force") => Some("Replaces an existing symlink or file at the destination path."),
        ("chmod" | "chown", "-R") => Some("Applies permission or ownership changes recursively to a folder and its contents."),
        ("rsync", "-a" | "--archive") => Some("Archive mode: copies recursively preserving symlinks, permissions, and timestamps."),
        ("rsync", "-z" | "--compress") => Some("Compresses data during transfer over the network."),
        ("rsync", "--delete") => Some("Deletes files in the destination that no longer exist in the source."),
        ("rsync", "-n" | "--dry-run") => Some("Shows what would be copied or deleted without modifying anything."),
        ("rsync", "--progress") => Some("Displays transfer progress for each file."),
        ("diff", "-u" | "--unified") => Some("Outputs standard unified diff format with surrounding context lines."),
        ("diff", "-r" | "--recursive") => Some("Compares subdirectories recursively."),
        ("diff", "-w") => Some("Ignores whitespace differences when comparing lines."),
        ("patch", "-p") => Some("Strips N leading path components from file paths in the patch (usually `-p1`)."),
        ("patch", "-R" | "--reverse") => Some("Reverses (un-applies) a patch."),

        // head / tail / curl / wget
        ("head" | "tail", "-n") => Some("Specifies how many lines to show (e.g. `-n 20`)."),
        ("tail", "-f" | "--follow") => Some("Keeps watching the file and streams new lines as they are appended."),
        ("curl", "-s" | "--silent") => Some("Hides the progress meter and non-error messages."),
        ("curl", "-S" | "--show-error") => Some("Still shows an error message if the request fails while using -s."),
        ("curl", "-L" | "--location") => Some("Follows HTTP redirects automatically."),
        ("curl", "-f" | "--fail") => Some("Fails with an error code on HTTP 4xx/5xx responses instead of printing the error page."),
        ("curl", "-o" | "--output") => Some("Writes the downloaded response to the given file path."),
        ("curl", "-O" | "--remote-name") => Some("Saves the downloaded file using the filename from the URL."),
        ("curl", "-X" | "--request") => Some("Sets the HTTP method (e.g. GET, POST, PUT, DELETE)."),
        ("curl", "-H" | "--header") => Some("Adds a custom HTTP header to the request."),
        ("curl", "-d" | "--data") => Some("Sends data in the HTTP request body (typically with POST)."),
        ("curl", "-I" | "--head") => Some("Fetches only the HTTP response headers, not the body."),
        ("curl", "-u" | "--user") => Some("Sends HTTP Basic Auth credentials (`user:password`)."),
        ("curl", "-k" | "--insecure") => Some("Skips TLS certificate verification (unsafe on untrusted networks)."),
        ("curl", "--max-time" | "-m") => Some("Maximum total seconds allowed for the request before timing out."),

        // find / fd / wc / sed / awk / cut / tr / tee / xargs / tar / zip / unzip / jq / base64
        ("find", "-name") => Some("Matches files whose name matches the given pattern (case-sensitive)."),
        ("find", "-iname") => Some("Matches files whose name matches the pattern, ignoring upper/lowercase."),
        ("find", "-path") => Some("Matches against the full relative path rather than just the filename."),
        ("find", "-type") => Some("Filters by entry type (`f` for files, `d` for directories, `l` for symlinks)."),
        ("find", "-maxdepth") => Some("Limits how many folder levels deep `find` searches."),
        ("find", "-mindepth") => Some("Skips entries shallower than N folder levels."),
        ("find", "-size") => Some("Filters files by size (e.g. `+10M` for larger than 10 MB)."),
        ("find", "-mtime") => Some("Filters files by modification age in days."),
        ("find", "-print0") => Some("Separates printed paths with NUL bytes so spaces in filenames work safely with `xargs -0`."),
        ("find", "-exec") => Some("Runs a command on every matched file (ended by `\\;` or `+`)."),
        ("find", "-delete") => Some("Permanently deletes every file matched by `find`."),
        ("find", "-not" | "!") => Some("Negates the next filter condition."),
        ("fd", "-e" | "--extension") => Some("Filters matches by file extension (e.g. `-e rs`)."),
        ("fd", "-t" | "--type") => Some("Filters by type (`f` file, `d` directory, `l` symlink, `x` executable)."),
        ("fd", "-H" | "--hidden") => Some("Includes hidden dot-files and dot-folders."),
        ("fd", "-I" | "--no-ignore") => Some("Includes files ignored by `.gitignore`."),
        ("fd", "-d" | "--max-depth") => Some("Limits directory search depth."),
        ("fd", "-E" | "--exclude") => Some("Excludes paths matching a glob pattern."),
        ("wc", "-l") => Some("Counts lines only."),
        ("wc", "-w") => Some("Counts words only."),
        ("wc", "-c") => Some("Counts bytes only."),
        ("sed", "-i") => Some("Edits the file in place instead of printing to output."),
        ("sed", "-n") => Some("Suppresses automatic printing so only explicitly printed lines appear."),
        ("sed", "-e") => Some("Adds an editing expression to run."),
        ("sed", "-E" | "-r") => Some("Uses extended regular expression syntax in replacement patterns."),
        ("awk", "-F") => Some("Sets the input field/column separator character (e.g. `-F,` for CSV)."),
        ("awk", "-v") => Some("Passes a variable value into the awk script."),
        ("cut", "-d") => Some("Sets the column delimiter character (e.g. `-d:` or `-d,`)."),
        ("cut", "-f") => Some("Selects which delimited column numbers to keep (e.g. `-f1,3`)."),
        ("cut", "-c") => Some("Selects specific character positions from each line."),
        ("tr", "-d") => Some("Deletes all occurrences of the specified characters."),
        ("tr", "-s") => Some("Squeezes repeated consecutive characters down to a single copy."),
        ("tee", "-a" | "--append") => Some("Appends output to the target file instead of overwriting it."),
        ("xargs", "-0") => Some("Reads NUL-separated items (pairs safely with `find -print0` for paths containing spaces)."),
        ("xargs", "-I") => Some("Sets a placeholder string (like `{}`) replaced by each input item in the command."),
        ("xargs", "-n") => Some("Passes at most N arguments per invocation of the target command."),
        ("xargs", "-P") => Some("Runs up to N commands in parallel."),
        ("xargs", "-L") => Some("Passes at most N non-empty input lines per command invocation."),
        ("xargs", "-r") => Some("Skips running the command if standard input is empty."),
        ("jq", "-r" | "--raw-output") => Some("Prints string results without surrounding JSON quotes."),
        ("jq", "-c" | "--compact-output") => Some("Outputs each JSON value on a single compact line."),
        ("jq", "-e" | "--exit-status") => Some("Exits non-zero if the last output value is `false` or `null`."),
        ("jq", "-S" | "--sort-keys") => Some("Sorts JSON object keys alphabetically."),
        ("tar", "-x") => Some("Extracts files from an archive."),
        ("tar", "-c") => Some("Creates a new archive."),
        ("tar", "-t") => Some("Lists files inside an archive without extracting them."),
        ("tar", "-z") => Some("Compresses or decompresses with gzip (.tar.gz)."),
        ("tar", "-j") => Some("Compresses or decompresses with bzip2 (.tar.bz2)."),
        ("tar", "-J") => Some("Compresses or decompresses with xz (.tar.xz)."),
        ("tar", "-f") => Some("Specifies the archive file name."),
        ("tar", "-v") => Some("Lists each file as it is processed."),
        ("tar", "-C") => Some("Changes to the given directory before extracting or packing."),
        ("tar", "--strip-components") => Some("Strips N leading directory levels from extracted paths."),
        ("zip", "-r") => Some("Compresses directories recursively."),
        ("unzip", "-d") => Some("Extracts archive contents into the specified destination folder."),
        ("unzip", "-l") => Some("Lists files inside the `.zip` archive without extracting them."),
        ("unzip", "-o") => Some("Overwrites existing files without prompting."),
        ("base64", "-d" | "-D" | "--decode") => Some("Decodes Base64 text back into raw output."),

        // process / network / system / macOS tools
        ("ps", "-e" | "-A") => Some("Lists every process running on the system, not just the current terminal."),
        ("ps", "-f") => Some("Full-format listing showing parent PID, user, and command arguments."),
        ("ps", "-a") => Some("Shows processes owned by all users with a terminal."),
        ("ps", "-u") => Some("Displays user-oriented columns (CPU%, RAM%, start time)."),
        ("ps", "-x") => Some("Includes background daemon processes with no controlling terminal."),
        ("ps", "-p") => Some("Shows info only for the specified process ID (PID)."),
        ("ps", "-o") => Some("Customizes which columns `ps` prints (e.g. `-o pid,command=`)."),
        ("kill" | "pkill", "-9" | "-KILL") => Some("Immediately terminates the process without letting it clean up (SIGKILL)."),
        ("kill" | "pkill", "-15" | "-TERM") => Some("Asks the process to shut down gracefully (SIGTERM)."),
        ("lsof", "-i") => Some("Lists open network sockets/ports (e.g. `-i :8787` shows what's listening on port 8787)."),
        ("lsof", "-n") => Some("Shows numeric IP addresses instead of slow DNS hostnames."),
        ("lsof", "-P") => Some("Shows numeric port numbers instead of service names."),
        ("lsof", "-p") => Some("Lists files/sockets opened by the specified PID."),
        ("lsof", "-t") => Some("Prints only matching PIDs (handy for piping to `kill`)."),
        ("sudo", "-u") => Some("Runs the command as the specified user instead of `root`."),
        ("sudo", "-n") => Some("Non-interactive mode: fails immediately instead of prompting for a password."),
        ("sudo", "-E") => Some("Preserves your current environment variables when elevating."),
        ("sudo", "-S") => Some("Reads the password from standard input instead of the terminal."),
        ("env", "-i") => Some("Starts with an empty environment before running the command."),
        ("env", "-u") => Some("Unsets a specific environment variable before running the command."),
        ("nice", "-n") => Some("Adjusts CPU priority niceness (higher numbers yield CPU to other apps)."),
        ("otool", "-L") => Some("Lists all shared libraries (`.dylib` / frameworks) linked by a macOS binary."),
        ("codesign", "--verify") => Some("Verifies that an app or binary's code signature is valid and untampered."),
        ("codesign", "--deep") => Some("Recursively checks nested code inside an app bundle."),
        ("codesign", "--strict") => Some("Applies strict validation rules matching macOS Gatekeeper."),
        ("codesign", "--options") => Some("Sets macOS code-signing flags (e.g. `--options runtime` for Hardened Runtime)."),
        ("codesign", "--timestamp") => Some("Embeds a trusted Apple secure timestamp (required for notarization)."),
        ("codesign", "--sign" | "-s") => Some("Selects the signing certificate identity (or `-` for ad-hoc signing)."),
        ("shasum", "-a") => Some("Selects the SHA algorithm bit-length (e.g. `-a 256` for SHA-256)."),
        ("shasum", "-c" | "--check") => Some("Verifies files against a saved checksum list."),
        ("set", "-e") => Some("Exits the shell script immediately if any command fails."),
        ("set", "-u") => Some("Treats referencing an unset variable as an error."),
        ("set", "-x") => Some("Prints each command before executing it (debug trace mode)."),
        ("set", "-o") => Some("Sets a named shell option (most commonly `-o pipefail` so pipe errors aren't hidden)."),

        // sort / uniq / du / df / sh / bash / zsh
        ("sort", "-r") => Some("Sorts in reverse order."),
        ("sort", "-n") => Some("Sorts numerically instead of alphabetically."),
        ("sort", "-h") => Some("Sorts human-readable sizes like `2K`, `10M`, `1G`."),
        ("sort", "-u") => Some("Removes duplicate lines while sorting."),
        ("sort", "-k") => Some("Sorts by a specific column/field number."),
        ("uniq", "-c") => Some("Prefixes each line with the number of times it occurred."),
        ("uniq", "-d") => Some("Prints only lines that are duplicated."),
        ("du" | "df", "-h") => Some("Shows sizes in human-readable units (KB, MB, GB)."),
        ("du", "-s") => Some("Shows only the total size for each argument rather than every subfolder."),
        ("du", "-d") => Some("Limits folder summary depth to N levels."),
        ("sh" | "bash" | "zsh", "-c") => Some("Executes the next argument as a shell command string."),
        ("sh" | "bash" | "zsh", "-n") => Some("Syntax-checks the script without executing it."),
        _ => None,
    };
    if specific.is_some() {
        return specific;
    }

    // Universal CLI conventions
    match flag {
        "-h" | "--help" => Some("Prints usage instructions and available options for this command."),
        "-V" | "--version" => Some("Prints the version number of this tool."),
        "-v" | "--verbose" => Some("Prints extra detailed output while running."),
        "-q" | "--quiet" => Some("Reduces output to only essential messages or errors."),
        "--dry-run" => Some("Previews what would happen without making actual changes."),
        "--json" => Some("Formats output as JSON."),
        "--force" => Some("Forces the action without asking for confirmation."),
        "--color" => Some("Controls ANSI color output (`always`, `auto`, or `never`)."),
        _ => None,
    }
}

fn flag_risk_note(cmd: &str, flag: &str) -> Option<&'static str> {
    match (cmd, flag) {
        ("rm", "-r" | "-R" | "--recursive") => Some("Deletes entire folders and everything inside them."),
        ("rm", "-f" | "--force") => Some("Skips confirmation prompts."),
        ("git", "-f" | "--force" | "--hard" | "-D" | "--amend" | "--no-verify") => {
            Some("Can overwrite or discard Git history/edits or bypass checks.")
        }
        ("sed", "-i") => Some("Modifies the file directly on disk."),
        ("find", "-delete") => Some("Permanently deletes matched files without Trash."),
        ("rsync", "--delete") => Some("Deletes extra files in the destination folder."),
        ("curl", "-k" | "--insecure") => Some("Disables HTTPS certificate verification."),
        ("kill" | "pkill", "-9" | "-KILL") => Some("Force-kills immediately without allowing graceful shutdown."),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explains_commands_flags_subcommands_and_pipes() {
        let tokens = parse_command("ls -la | rg -in \"hello world\" && gh pr list --state open");
        assert_eq!(tokens[0].text, "ls");
        assert_eq!(tokens[0].kind, TokenKind::Command);
        assert!(tokens[0].explanation.is_some());

        assert_eq!(tokens[1].text, "-la");
        assert_eq!(tokens[1].kind, TokenKind::Flag);
        let la = tokens[1].explanation.as_ref().unwrap();
        assert_eq!(la.details.len(), 2);

        assert_eq!(tokens[2].text, "|");
        assert_eq!(tokens[2].kind, TokenKind::Operator);
        assert!(tokens[2].explanation.as_ref().unwrap().title.contains("pipe"));

        assert_eq!(tokens[3].text, "rg");
        assert_eq!(tokens[3].kind, TokenKind::Command);
        assert!(tokens[3].explanation.is_some());

        assert_eq!(tokens[4].text, "-in");
        assert_eq!(tokens[4].kind, TokenKind::Flag);
        assert_eq!(tokens[4].explanation.as_ref().unwrap().details.len(), 2);

        assert_eq!(tokens[5].text, "\"hello world\"");
        assert_eq!(tokens[5].kind, TokenKind::Arg);

        assert_eq!(tokens[6].text, "&&");
        assert_eq!(tokens[6].kind, TokenKind::Operator);

        assert_eq!(tokens[7].text, "gh");
        assert_eq!(tokens[7].kind, TokenKind::Command);
        assert_eq!(tokens[8].text, "pr");
        assert_eq!(tokens[8].kind, TokenKind::Subcommand);
        assert!(tokens[8].explanation.is_some());
    }

    #[test]
    fn marks_unknown_commands_for_model_fallback() {
        let tokens = parse_command("FOO=1 my_obscure_cli --weird-flag arg");
        assert_eq!(tokens[0].kind, TokenKind::Arg);
        assert_eq!(tokens[1].text, "my_obscure_cli");
        assert_eq!(tokens[1].kind, TokenKind::Command);
        assert!(tokens[1].explanation.is_none());
    }

    #[test]
    fn explains_brew_and_flags() {
        let tokens = parse_command("brew install --cask ghostty");
        assert_eq!(tokens[0].kind, TokenKind::Command);
        assert!(tokens[0].explanation.is_some());
        assert_eq!(tokens[1].kind, TokenKind::Subcommand);
        assert!(tokens[1].explanation.is_some());
        assert_eq!(tokens[2].kind, TokenKind::Flag);
        assert!(tokens[2].explanation.is_some());
    }

    #[test]
    fn handles_wrapper_flags_and_redirections() {
        let tokens = parse_command("xargs -0 rm -rf 2>&1");
        assert_eq!(tokens[0].text, "xargs");
        assert_eq!(tokens[0].kind, TokenKind::Command);
        assert_eq!(tokens[1].text, "-0");
        assert_eq!(tokens[1].kind, TokenKind::Flag);
        assert_eq!(tokens[2].text, "rm");
        assert_eq!(tokens[2].kind, TokenKind::Command);
        assert_eq!(tokens[3].text, "-rf");
        assert_eq!(tokens[3].kind, TokenKind::Flag);
        assert!(tokens[3].explanation.as_ref().unwrap().note.is_some());
        assert_eq!(tokens[4].text, "2>&1");
        assert_eq!(tokens[4].kind, TokenKind::Operator);
        assert!(tokens[4].explanation.is_some());
        assert!(tokens[1].explanation.is_some(), "xargs -0 should be explained");
    }

    #[test]
    fn explains_nested_subcommands_wrapper_args_and_expanded_flags() {
        let gh = parse_command("gh pr view 42 --json title,state");
        assert_eq!(gh[0].kind, TokenKind::Command);
        assert_eq!(gh[1].kind, TokenKind::Subcommand);
        assert_eq!(gh[2].text, "view");
        assert_eq!(gh[2].kind, TokenKind::Subcommand);
        assert!(gh[2].explanation.is_some());

        let uv = parse_command("uv pip install --upgrade mlx-lm");
        assert_eq!(uv[0].kind, TokenKind::Command);
        assert_eq!(uv[1].kind, TokenKind::Subcommand);
        assert_eq!(uv[2].text, "install");
        assert_eq!(uv[2].kind, TokenKind::Subcommand);
        assert!(uv[3].explanation.is_some());

        // Wrapper flag with argument (`sudo -u root ls`, `timeout 30 cargo test`) still classifies inner command.
        let sudo = parse_command("sudo -u root ls -lh");
        assert_eq!(sudo[0].kind, TokenKind::Command);
        assert_eq!(sudo[1].kind, TokenKind::Flag);
        assert!(sudo[1].explanation.is_some());
        assert_eq!(sudo[2].kind, TokenKind::Arg);
        assert_eq!(sudo[3].text, "ls");
        assert_eq!(sudo[3].kind, TokenKind::Command);

        let timed = parse_command("timeout 30 cargo clippy --workspace --all-targets -- -D warnings");
        assert_eq!(timed[0].kind, TokenKind::Command);
        assert_eq!(timed[1].kind, TokenKind::Arg);
        assert_eq!(timed[2].text, "cargo");
        assert_eq!(timed[2].kind, TokenKind::Command);
        assert_eq!(timed[3].kind, TokenKind::Subcommand);

        // Local AI CLI + flags
        let llama = parse_command("llama-server --model qwen.gguf --spec-type draft-mtp,ngram-mod --cache-type-k q8_0");
        assert!(llama[0].explanation.is_some());
        assert!(llama[3].explanation.is_some());
        assert!(llama[5].explanation.is_some());

        // Unquoted and backslash-escaped multi-byte UTF-8 characters must never panic.
        let utf8 = parse_command(r#"ls ~/Dokumenter/ø && echo café \é "naïve \ü" 2>&1"#);
        assert!(!utf8.is_empty());
    }

    #[test]
    fn explains_entropy_kiwix_bwrap_and_modern_dev_clis() {
        let ent = parse_command("entropy --worktree=fix-bug --persistent-shell --sandbox workspace");
        assert_eq!(ent[0].text, "entropy");
        assert!(ent[0].explanation.is_some());
        assert!(ent[1].explanation.is_some(), "--worktree=fix-bug should explain");
        assert!(ent[2].explanation.is_some(), "--persistent-shell should explain");
        assert!(ent[3].explanation.is_some(), "--sandbox should explain");

        let kw = parse_command("kiwix-serve --address 127.0.0.1 --port 8888 docs.zim");
        assert!(kw[0].explanation.is_some());
        assert!(kw[1].explanation.is_some());
        assert!(kw[3].explanation.is_some());

        let bw = parse_command("bwrap --ro-bind /usr /usr --unshare-net --die-with-parent sh -c true");
        assert!(bw[0].explanation.is_some());
        assert!(bw[1].explanation.is_some());
        assert!(bw[4].explanation.is_some());
        assert!(bw[5].explanation.is_some());

        let tf = parse_command("terraform apply && journalctl --user -u app -f");
        assert!(tf[0].explanation.is_some());
        assert_eq!(tf[1].kind, TokenKind::Subcommand);
        assert!(tf[1].explanation.as_ref().unwrap().note.is_some());
        assert!(tf[3].explanation.is_some());
        assert!(tf[4].explanation.is_some());
        assert!(tf[5].explanation.is_some());
        assert!(tf[7].explanation.is_some());
    }

    #[test]
    fn normalize_side_chat_history_enforces_alternating_pairs() {
        let raw = vec![
            ("assistant".to_string(), "stray leading".to_string()),
            ("system".to_string(), "injected".to_string()),
            ("user".to_string(), "q1".to_string()),
            ("assistant".to_string(), "a1".to_string()),
            // Failed turn left an unanswered user message before q3:
            ("user".to_string(), "q2-failed".to_string()),
            ("user".to_string(), "q3".to_string()),
            ("assistant".to_string(), "a3".to_string()),
            // Trailing unanswered user turn (e.g. concurrent submit):
            ("user".to_string(), "q4-dangling".to_string()),
        ];
        assert_eq!(
            normalize_side_chat_history(&raw, 10),
            vec![
                ("user", "q1"),
                ("assistant", "a1"),
                ("user", "q3"),
                ("assistant", "a3"),
            ]
        );
        // Trimming to max 2 messages keeps only the newest complete (user, assistant) pair.
        assert_eq!(
            normalize_side_chat_history(&raw, 2),
            vec![("user", "q3"), ("assistant", "a3")]
        );
    }
}
