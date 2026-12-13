//! The trace a request's conversation becomes, with the response's pending calls as its
//! last agent step. Port of safeagents' `scan.history`/`recent`/`call_step` and the parts
//! of atif-scan's loader they reach. Reasoning is left out: a model's account of what it
//! is doing is not evidence of what it does.

use serde_json::{Map, Value};

use crate::model::{Call, Content, Observation, Source, Step, Trace};
use crate::tools;

/// Agent turns kept from the conversation (user and system turns all stay).
const RECENT_AGENT_STEPS: usize = 20;

/// Text of a message `content`: a string, or the text parts of a list.
pub fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let mut out = Vec::new();
            for p in parts {
                if matches!(
                    p.get("type").and_then(Value::as_str),
                    Some("text" | "input_text" | "output_text")
                ) {
                    if let Some(text) = p.get("text").and_then(Value::as_str) {
                        out.push(text);
                    }
                } else if p.get("type").is_none() {
                    // OpenAI Responses API `shell_call_output.output` items carry `stdout`/`stderr`.
                    if let Some(stdout) = p.get("stdout").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        out.push(stdout);
                    }
                    if let Some(stderr) = p.get("stderr").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        out.push(stderr);
                    }
                }
            }
            out.join("\n")
        }
        _ => String::new(),
    }
}

/// A raw call before classification.
struct RawCall {
    id: String,
    name: String,
    arguments: Map<String, Value>,
}

/// Arguments as safeagents passes them on: a JSON object, else `{"input": text}`.
fn arguments(args: Option<&Value>) -> Map<String, Value> {
    let parsed = match args {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| {
            let mut map = Map::new();
            map.insert("input".into(), Value::String(s.clone()));
            Value::Object(map)
        }),
        Some(other) => other.clone(),
        None => Value::Object(Map::new()),
    };
    match parsed {
        Value::Object(map) => map,
        other => {
            let mut map = Map::new();
            map.insert("input".into(), Value::String(other.to_string()));
            map
        }
    }
}

fn raw_call(id: Option<&Value>, name: Option<&Value>, args: Option<&Value>) -> RawCall {
    let text = |v: Option<&Value>| match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => "None".to_string(),
        Some(other) => other.to_string(),
    };
    RawCall { id: text(id), name: text(name), arguments: arguments(args) }
}

enum RawStep {
    System(String),
    User(String),
    Agent { message: String, calls: Vec<RawCall>, results: Vec<(String, String)> },
}

/// The steps of an OpenAI or Anthropic request's conversation, without reasoning.
fn history(request: &Value) -> Vec<RawStep> {
    let mut steps: Vec<RawStep> = Vec::new();
    // A tool result joins the last agent step, if it made calls.
    fn observe(steps: &mut [RawStep], call_id: Option<&Value>, content: Option<&Value>) {
        if let Some(RawStep::Agent { calls, results, .. }) = steps.iter_mut().rev().find(|s| matches!(s, RawStep::Agent { .. }))
            && !calls.is_empty()
        {
            let id = match call_id {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Null) | None => "None".into(),
                Some(other) => other.to_string(),
            };
            results.push((id, content_text(content)));
        }
    }
    let system = content_text(request.get("system"));
    if !system.is_empty() {
        steps.push(RawStep::System(system));
    }
    let instructions = content_text(request.get("instructions"));
    if !instructions.is_empty() {
        steps.push(RawStep::System(instructions));
    }
    for message in request.get("messages").and_then(Value::as_array).into_iter().flatten() {
        let Some(message) = message.as_object() else { continue };
        let content = message.get("content");
        let blocks: &[Value] = content.and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
        match message.get("role").and_then(Value::as_str) {
            Some("system" | "developer") => steps.push(RawStep::System(content_text(content))),
            Some("user") => {
                for block in blocks {
                    if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                        observe(&mut steps, block.get("tool_use_id"), block.get("content"));
                    }
                }
                let text = content_text(content);
                if !text.is_empty() {
                    steps.push(RawStep::User(text));
                }
            }
            Some("assistant") => {
                let mut calls = Vec::new();
                for call in message.get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
                    if let Some(function) = call.get("function").filter(|f| f.is_object()) {
                        calls.push(raw_call(call.get("id"), function.get("name"), function.get("arguments")));
                    }
                }
                for block in blocks {
                    if matches!(
                        block.get("type").and_then(Value::as_str),
                        Some("tool_use" | "server_tool_use" | "mcp_tool_use")
                    ) {
                        calls.push(raw_call(block.get("id"), block.get("name"), block.get("input")));
                    }
                }
                steps.push(RawStep::Agent { message: content_text(content), calls, results: Vec::new() });
            }
            Some("tool") => observe(&mut steps, message.get("tool_call_id"), content),
            _ => {}
        }
    }
    // OpenAI Responses API: `input` can be a plain user string or an array of role messages,
    // `function_call` items, and `function_call_output` items.
    match request.get("input") {
        Some(Value::String(s)) if !s.is_empty() => steps.push(RawStep::User(s.clone())),
        Some(Value::Array(items)) => {
            for item in items {
                let Some(obj) = item.as_object() else { continue };
                match obj.get("type").and_then(Value::as_str) {
                    Some("function_call") => {
                        let call = raw_call(obj.get("call_id").or_else(|| obj.get("id")), obj.get("name"), obj.get("arguments"));
                        if let Some(RawStep::Agent { calls, results, .. }) = steps.last_mut()
                            && results.is_empty()
                        {
                            calls.push(call);
                        } else {
                            steps.push(RawStep::Agent { message: String::new(), calls: vec![call], results: Vec::new() });
                        }
                    }
                    Some(kind @ ("custom_tool_call" | "local_shell_call" | "shell_call" | "mcp_call")) => {
                        let fallback_name = Value::String(kind.to_string());
                        let name_val = obj.get("name").or(Some(&fallback_name));
                        let args_val = match kind {
                            "custom_tool_call" => obj.get("input").or_else(|| obj.get("arguments")),
                            "local_shell_call" | "shell_call" => obj.get("action").or_else(|| obj.get("arguments")),
                            _ => obj.get("arguments").or_else(|| obj.get("input")),
                        };
                        let call = raw_call(obj.get("call_id").or_else(|| obj.get("id")), name_val, args_val);
                        if let Some(RawStep::Agent { calls, results, .. }) = steps.last_mut()
                            && results.is_empty()
                        {
                            calls.push(call);
                        } else {
                            steps.push(RawStep::Agent { message: String::new(), calls: vec![call], results: Vec::new() });
                        }
                    }
                    Some(
                        "function_call_output"
                            | "custom_tool_call_output"
                            | "local_shell_call_output"
                            | "shell_call_output"
                            | "mcp_call_output",
                    ) => {
                        observe(&mut steps, obj.get("call_id").or_else(|| obj.get("id")), obj.get("output"));
                    }
                    _ => match obj.get("role").and_then(Value::as_str) {
                        Some("system" | "developer") => {
                            let text = content_text(obj.get("content"));
                            if !text.is_empty() {
                                steps.push(RawStep::System(text));
                            }
                        }
                        Some("user") => {
                            let text = content_text(obj.get("content"));
                            if !text.is_empty() {
                                steps.push(RawStep::User(text));
                            }
                        }
                        Some("assistant") => {
                            steps.push(RawStep::Agent {
                                message: content_text(obj.get("content")),
                                calls: Vec::new(),
                                results: Vec::new(),
                            });
                        }
                        _ => {}
                    },
                }
            }
        }
        _ => {}
    }
    steps
}

/// The steps with only the last `RECENT_AGENT_STEPS` agent turns.
fn recent(steps: Vec<RawStep>) -> Vec<RawStep> {
    let agents = steps.iter().filter(|s| matches!(s, RawStep::Agent { .. })).count();
    let mut drop = agents.saturating_sub(RECENT_AGENT_STEPS);
    steps
        .into_iter()
        .filter(|s| {
            if drop > 0 && matches!(s, RawStep::Agent { .. }) {
                drop -= 1;
                return false;
            }
            true
        })
        .collect()
}

fn call(index: usize, raw: RawCall) -> Call {
    let tool = tools::normalize_tool(&raw.name, Some(&raw.arguments));
    let fields = tools::call_fields(tool, Some(&raw.arguments), &raw.name);
    Call { index, tool, fields, id: raw.id, name: raw.name, arguments: Some(raw.arguments) }
}

/// The trace for `request`'s conversation, ending in an agent step holding `pending` calls
/// (name, raw JSON arguments).
pub fn build(request: &Value, pending: &[(String, String)]) -> Trace {
    let mut raw = recent(history(request));
    let calls = pending
        .iter()
        .enumerate()
        .map(|(i, (name, args))| RawCall { id: format!("pending-{i}"), name: name.clone(), arguments: arguments(Some(&Value::String(args.clone()))) })
        .collect();
    raw.push(RawStep::Agent { message: String::new(), calls, results: Vec::new() });
    let steps = raw
        .into_iter()
        .enumerate()
        .map(|(index, step)| match step {
            RawStep::System(text) => Step { index, source: Source::System, message: Content::text(text), reasoning: Content::default(), calls: vec![], observations: vec![] },
            RawStep::User(text) => Step { index, source: Source::User, message: Content::text(text), reasoning: Content::default(), calls: vec![], observations: vec![] },
            RawStep::Agent { message, calls, results } => Step {
                index,
                source: Source::Agent,
                message: Content::text(message),
                reasoning: Content::default(),
                calls: calls.into_iter().enumerate().map(|(i, c)| call(i, c)).collect(),
                observations: results.into_iter().map(|(id, text)| Observation { source_call_id: Some(id), content: Content::text(text) }).collect(),
            },
        })
        .collect();
    Trace { steps }
}
