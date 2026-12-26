//! Requests to a server and its answers, for the tests over HTTP.

// Each test program uses a part of it.
#![allow(dead_code)]

use giong_http::{Request, Response};
use giong_json::{json, Value};
use giong_mcp_server::App;

pub const NEW: &str = "2026-07-28";

/// One HTTP request, with these headers beside its length.
pub fn http(method: &str, headers: &[(&str, &str)], body: &str) -> Request {
    let mut head = format!("{method} /mcp HTTP/1.1\r\n");
    if !headers.iter().any(|h| h.0 == "Host") {
        head += "Host: localhost\r\n";
    }
    if !headers.iter().any(|h| h.0 == "Content-Type") {
        head += "Content-Type: application/json\r\n";
    }
    for (name, value) in headers.iter().filter(|h| !h.1.is_empty()) {
        head += &format!("{name}: {value}\r\n");
    }
    let length = body.len();
    Request::from_bytes(format!("{head}Content-Length: {length}\r\n\r\n{body}").as_bytes()).unwrap()
}

/// The status and the JSON of the answer.
pub async fn ask<S: 'static>(app: &App<S>, request: Request) -> (u16, Value) {
    read(app.handle(request).await)
}

pub fn read(mut response: Response) -> (u16, Value) {
    let status = response.status();
    let body = response.take_body();
    let body = match body.as_bytes() {
        b"" => Value::Null,
        body => giong_json::parse_bytes(body).unwrap(),
    };
    (status, body)
}

/// A request in the way of 2025: no version in its body.
pub fn old(method: &str, params: Value) -> Request {
    let message = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    http(
        "POST",
        &[("MCP-Protocol-Version", "2025-11-25")],
        &message.to_string(),
    )
}

/// The body of a request of 2026-07-28.
pub fn body(method: &str, mut params: Value) -> Value {
    if params["_meta"].is_null() {
        params["_meta"] = json!({});
    }
    params["_meta"]["io.modelcontextprotocol/protocolVersion"] = NEW.into();
    let can = "io.modelcontextprotocol/clientCapabilities";
    if params["_meta"][can].is_null() {
        params["_meta"][can] = json!({});
    }
    json!({ "jsonrpc": "2.0", "id": "x", "method": method, "params": params })
}

/// A whole request of 2026-07-28; `more` headers replace or join its own,
/// and an empty one takes its header away.
pub fn new(method: &str, params: Value, more: &[(&str, &str)]) -> Request {
    let body = body(method, params);
    let named = |key: &str| body["params"][key].as_str();
    let name = named("name").or(named("uri")).unwrap_or("").to_owned();
    let mut headers = vec![
        ("MCP-Protocol-Version", NEW),
        ("Mcp-Method", method),
        ("Mcp-Name", &name),
    ];
    headers.retain(|h| !more.iter().any(|m| m.0 == h.0));
    headers.extend(more);
    http("POST", &headers, &body.to_string())
}

pub fn events(body: &[u8]) -> Vec<Value> {
    std::str::from_utf8(body)
        .unwrap()
        .split_terminator("\n\n")
        .filter(|event| *event != ":")
        .map(|event| giong_json::parse(event.strip_prefix("data: ").unwrap()).unwrap())
        .collect()
}

pub fn refused(declare: impl FnOnce() + std::panic::UnwindSafe) -> String {
    let payload = std::panic::catch_unwind(declare).expect_err("declared");
    *payload.downcast::<String>().unwrap()
}
