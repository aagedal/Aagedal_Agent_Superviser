//! Shared Streamable HTTP MCP JSON-RPC 2.0 envelope, capability verification, and response helpers.
//!
//! Unifies the host-side MCP endpoints (`/projects/<id>/knowledge/mcp`, `/projects/<id>/pr/mcp`,
//! and `/projects/<id>/threads/mcp`) so JSON-RPC validation, notification handling, capability
//! token checks, and protocol-version negotiation stay consistent.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::state::{App, McpCapability, McpEndpointKind};

/// HTTP `(status, optional_json_body)` response returned by Streamable HTTP MCP handlers.
pub type McpHttpResponse = (u16, Option<Value>);

/// Validated JSON-RPC 2.0 request extracted from an incoming MCP POST body.
pub struct ParsedMcpRequest {
    pub id: Value,
    pub method: String,
    pub params: Value,
}

/// Outcome of parsing an incoming Streamable HTTP MCP JSON-RPC 2.0 body.
pub enum McpParseOutcome {
    /// A request expecting a JSON-RPC response (`id` is present).
    Request(ParsedMcpRequest),
    /// A notification (no `id`) or immediate error response ready to return to the HTTP caller.
    Response(McpHttpResponse),
}

/// Supported MCP protocol versions negotiated by host-side Streamable HTTP endpoints.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    "2024-11-05",
    "2025-03-26",
    "2025-06-18",
    "2025-11-25",
    "2026-07-28",
];

/// Verifies a project-scoped host capability token for an MCP endpoint, returning a `401`
/// JSON error payload if the project ID is missing or the token is invalid.
pub fn verify_project_capability(
    app: &Arc<App>,
    kind: McpEndpointKind,
    endpoint_label: &str,
    project_id: Option<&str>,
    presented_token: Option<&str>,
) -> Result<(String, McpCapability), McpHttpResponse> {
    let Some(pid) = project_id.filter(|s| !s.trim().is_empty()) else {
        return Err((
            401,
            Some(json!({
                "error": {
                    "message": format!("{endpoint_label} requires a project-scoped capability endpoint."),
                    "type": "guard_error"
                }
            })),
        ));
    };
    let Some(cap) = presented_token.and_then(|tok| app.mcp_caps.verify(tok, kind, pid)) else {
        return Err((
            401,
            Some(json!({
                "error": {
                    "message": format!("missing or invalid MCP capability token for {endpoint_label}"),
                    "type": "guard_error"
                }
            })),
        ));
    };
    Ok((pid.to_string(), cap))
}

/// Derives the calling ACP session ID from a verified capability token, falling back to the most
/// recently started busy session on that backend scoped to `project_id`.
pub fn resolve_capability_session_id(
    app: &Arc<App>,
    cap: &McpCapability,
    project_id: &str,
) -> String {
    cap.session_id
        .clone()
        .or_else(|| {
            app.engines
                .busy_for(cap.backend, project_id)
                .into_iter()
                .max_by_key(|(_, started)| *started)
                .map(|(sid, _)| sid)
        })
        .unwrap_or_default()
}

/// Parses and validates a Streamable HTTP MCP JSON-RPC 2.0 payload.
///
/// - Invalid JSON -> `400` with JSON-RPC `-32700` Parse error.
/// - Non-object, wrong `jsonrpc` (when present, must be `"2.0"`), invalid `id` type, or missing `method`
///   -> `400` with JSON-RPC `-32600` Invalid Request.
/// - Missing `id` (or `id: null` on a `notifications/*` method) -> `202 Accepted` with empty body.
pub fn parse_mcp_request(body: &[u8], require_jsonrpc_field: bool) -> McpParseOutcome {
    let msg: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            return McpParseOutcome::Response((
                400,
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                })),
            ));
        }
    };

    if !msg.is_object() {
        return McpParseOutcome::Response((
            400,
            Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "Invalid Request: expected JSON-RPC 2.0 object" }
            })),
        ));
    }

    match msg.get("jsonrpc") {
        Some(v) if v.as_str() == Some("2.0") => {}
        None if !require_jsonrpc_field => {}
        _ => {
            return McpParseOutcome::Response((
                400,
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32600, "message": "Invalid Request: expected JSON-RPC 2.0 object" }
                })),
            ));
        }
    }

    let id = msg.get("id").cloned();
    if let Some(ref req_id) = id
        && !(req_id.is_string() || req_id.is_number() || req_id.is_null())
    {
        return McpParseOutcome::Response((
            400,
            Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "Invalid Request: id must be a string or number" }
            })),
        ));
    }
    let Some(method) = msg.get("method").and_then(Value::as_str).map(str::to_string) else {
        return McpParseOutcome::Response((
            400,
            Some(json!({
                "jsonrpc": "2.0",
                "id": id.unwrap_or(Value::Null),
                "error": { "code": -32600, "message": "Invalid Request: missing method" }
            })),
        ));
    };

    // JSON-RPC notifications (no `id`, or `id: null` for `notifications/*`) receive 202 Accepted.
    let Some(req_id) = id else {
        return McpParseOutcome::Response((202, None));
    };
    if req_id.is_null() && method.starts_with("notifications/") {
        return McpParseOutcome::Response((202, None));
    }
    if require_jsonrpc_field && req_id.is_null() {
        return McpParseOutcome::Response((
            400,
            Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "Invalid Request: id must be a string or number" }
            })),
        ));
    }

    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
    McpParseOutcome::Request(ParsedMcpRequest {
        id: req_id,
        method,
        params,
    })
}

/// Negotiates an MCP protocol version against [`SUPPORTED_PROTOCOL_VERSIONS`], falling back to `default`.
pub fn negotiate_protocol_version<'a>(params: &'a Value, default: &'a str) -> &'a str {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    match requested {
        Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => v,
        _ => default,
    }
}

/// Builds a successful JSON-RPC 2.0 `200 OK` response.
pub fn mcp_ok(id: &Value, result: Value) -> McpHttpResponse {
    (
        200,
        Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        })),
    )
}

/// Builds a JSON-RPC 2.0 error response (`200 OK` with `error` object).
pub fn mcp_err(id: &Value, code: i64, message: impl Into<String>) -> McpHttpResponse {
    (
        200,
        Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message.into() }
        })),
    )
}

/// Builds a standard MCP `tools/call` text content result.
pub fn mcp_tool_text(id: &Value, text: impl Into<String>, is_error: bool) -> McpHttpResponse {
    mcp_ok(
        id,
        json!({
            "content": [{ "type": "text", "text": text.into() }],
            "isError": is_error
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_request_and_notifications() {
        let req_body = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        match parse_mcp_request(req_body, true) {
            McpParseOutcome::Request(r) => {
                assert_eq!(r.id, json!(1));
                assert_eq!(r.method, "ping");
            }
            McpParseOutcome::Response(_) => panic!("expected parsed request"),
        }

        let notif_body = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        match parse_mcp_request(notif_body, true) {
            McpParseOutcome::Response((status, body)) => {
                assert_eq!(status, 202);
                assert!(body.is_none());
            }
            McpParseOutcome::Request(_) => panic!("expected 202 notification response"),
        }

        // Compliant MCP clients may also send `"id": null` on `notifications/*`.
        let null_id_notif = br#"{"jsonrpc":"2.0","id":null,"method":"notifications/initialized"}"#;
        match parse_mcp_request(null_id_notif, true) {
            McpParseOutcome::Response((status, body)) => {
                assert_eq!(status, 202);
                assert!(body.is_none());
            }
            McpParseOutcome::Request(_) => panic!("expected 202 notification response for id:null"),
        }

        // Non-notification methods with `"id": null` are still rejected when `require_jsonrpc_field` is true.
        let null_id_req = br#"{"jsonrpc":"2.0","id":null,"method":"tools/list"}"#;
        match parse_mcp_request(null_id_req, true) {
            McpParseOutcome::Response((400, Some(v))) => {
                assert_eq!(v["error"]["code"], -32600);
            }
            _ => panic!("expected 400 invalid request for non-notification id:null"),
        }
    }

    #[test]
    fn rejects_invalid_json_and_missing_method() {
        match parse_mcp_request(b"not-json", true) {
            McpParseOutcome::Response((400, Some(v))) => {
                assert_eq!(v["error"]["code"], -32700);
            }
            _ => panic!("expected parse error"),
        }
        match parse_mcp_request(br#"{"jsonrpc":"2.0","id":2}"#, true) {
            McpParseOutcome::Response((400, Some(v))) => {
                assert_eq!(v["error"]["code"], -32600);
                assert_eq!(v["id"], 2);
            }
            _ => panic!("expected invalid request error"),
        }
    }

    #[test]
    fn negotiates_known_protocol_version_and_falls_back() {
        let known = json!({ "protocolVersion": "2025-03-26" });
        assert_eq!(negotiate_protocol_version(&known, "2026-07-28"), "2025-03-26");
        let unknown = json!({ "protocolVersion": "1999-01-01" });
        assert_eq!(negotiate_protocol_version(&unknown, "2026-07-28"), "2026-07-28");
    }
}
