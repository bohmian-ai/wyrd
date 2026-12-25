//! MCP writes and wrong-target refusal checks of the `WYRD_TARGET` cases.

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};
use wyrd_testing::WyrdTestServer;

/// Call one on-demand write `operation` through the `wyrd.write` tool of
/// `/mcp` as `jwt` and return its JSON-RPC answer.
///
/// # Panics
/// Panics when the request cannot be built, the transport does not answer
/// `200 OK`, or the answer is not JSON.
pub(super) async fn mcp_call(
    server: &WyrdTestServer,
    jwt: &str,
    operation: &str,
    arguments: &Value,
) -> Value {
    mcp_tool(server, jwt, "wyrd.write", operation, arguments).await
}

/// Call one on-demand `operation` through the discovery tool `tool`,
/// `wyrd.read` or `wyrd.write`, of `/mcp` as `jwt` and return its JSON-RPC
/// answer.
///
/// # Panics
/// Panics when the request cannot be built, the transport does not answer
/// `200 OK`, or the answer is not JSON.
pub(super) async fn mcp_tool(
    server: &WyrdTestServer,
    jwt: &str,
    tool: &str,
    operation: &str,
    arguments: &Value,
) -> Value {
    let version = "2026-07-28";
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": {"operation": operation, "arguments": arguments},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": version,
                "io.modelcontextprotocol/clientInfo": {"name": "target-journey", "version": "1"},
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        },
    });
    let request = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", version)
        .header("mcp-method", "tools/call")
        .header("mcp-name", tool)
        .body(Body::from(body.to_string()))
        .expect("MCP request builds");
    let response = server
        .oneshot_authenticated(jwt, request)
        .await
        .expect("MCP responds");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 22)
        .await
        .expect("body reads");
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(status, StatusCode::OK, "{text}");
    let message = text
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .unwrap_or(&text);
    serde_json::from_str(message.trim()).expect("JSON-RPC answer")
}

/// Assert an HTTP answer is the wrong-target refusal naming `target`.
///
/// # Panics
/// Panics when the status, code, or named target differs.
pub(super) fn assert_wrong_target_http(target: &str, (status, body): &(StatusCode, Value)) {
    assert_eq!(*status, StatusCode::MISDIRECTED_REQUEST, "{body}");
    assert_eq!(body["code"], "WYRD_VERIFICATION_421_WRONG_TARGET", "{body}");
    assert_eq!(body["details"]["target"], target, "{body}");
}

/// Assert an MCP answer is the wrong-target refusal naming `target`.
///
/// # Panics
/// Panics when the answer is not a JSON-RPC error carrying that refusal.
pub(super) fn assert_wrong_target_mcp(target: &str, answer: &Value) {
    let problem = &answer["error"]["data"];
    assert_eq!(
        problem["code"], "WYRD_VERIFICATION_421_WRONG_TARGET",
        "{answer}"
    );
    assert_eq!(problem["details"]["target"], target, "{answer}");
}
