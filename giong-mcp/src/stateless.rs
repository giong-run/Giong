//! MCP 2026-07-28, which has no `initialize` handshake: every request says
//! its protocol version and the client's capabilities in `params._meta`,
//! and repeats in HTTP headers what a proxy may route on. A server must
//! refuse a request whose headers and body disagree, or the proxy and the
//! server would act on two different requests.

use giong_json::{json, Map, Value};

use crate::rpc::{self, Message};
use crate::tools::{self, State};

/// The protocol version answered here.
pub(crate) const VERSION: &str = "2026-07-28";

const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER: &str = "io.modelcontextprotocol/serverInfo";
const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const HEADER_MISMATCH: i64 = -32020;
const UNSUPPORTED_VERSION: i64 = -32022;

/// How long a client may keep the tool list and what `server/discover`
/// said, in milliseconds. Both are fixed while the process lives; a client
/// that outlives a deploy sees the new ones within this time.
const TTL_MS: u64 = 5 * 60 * 1000;

/// A header that may be there once at most, with a value in visible ASCII.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Header<'a> {
    Absent,
    One(&'a str),
    /// Sent more than once, or not ASCII: a proxy may read it another way.
    Unclear,
}

/// The headers that repeat what the body says.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Headers<'a> {
    /// `MCP-Protocol-Version`
    pub(crate) version: Header<'a>,
    /// `Mcp-Method`
    pub(crate) method: Header<'a>,
    /// `Mcp-Name`
    pub(crate) name: Header<'a>,
}

/// An HTTP answer.
#[derive(Debug)]
pub(crate) struct Reply {
    pub(crate) status: u16,
    /// Empty when there is nothing to say (202).
    pub(crate) body: String,
    /// The body is an event stream, already at its end, not one JSON value.
    pub(crate) events: bool,
}

impl Reply {
    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            body: body.to_string(),
            events: false,
        }
    }
}

/// Who answers a message.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Era<'a> {
    /// [`rpc::handle`], for the version the client named, if it named one.
    Handshake(Option<&'a str>),
    /// [`answer`].
    Stateless,
}

/// Which protocol `message` is sent under, or the refusal to send back.
pub(crate) fn era<'a>(message: &Value, headers: &Headers<'a>) -> Result<Era<'a>, Reply> {
    let id = || message.get("id").cloned();
    let claimed = message
        .get("params")
        .and_then(|p| p.get("_meta"))
        .and_then(|m| m.get(META_VERSION));
    let claimed = match claimed {
        None => None,
        Some(Value::String(v)) => Some(v.as_str()),
        Some(_) => {
            let why = format!("_meta: {META_VERSION} must be a string");
            return Err(refuse(id(), INVALID_PARAMS, &why));
        }
    };
    let version = match (headers.version, claimed) {
        (Header::Unclear, _) => return Err(unclear(id(), "MCP-Protocol-Version")),
        (Header::Absent, None) => return Ok(Era::Handshake(None)),
        (Header::Absent, Some(claimed)) => {
            let why = format!(
                "the MCP-Protocol-Version header is missing, and the body says {claimed:?}"
            );
            return Err(mismatch(id(), &why));
        }
        (Header::One(header), Some(claimed)) if header != claimed => {
            let why =
                format!("the MCP-Protocol-Version header says {header:?}, the body {claimed:?}");
            return Err(mismatch(id(), &why));
        }
        (Header::One(header), _) => header,
    };
    if version == VERSION {
        Ok(Era::Stateless)
    } else if rpc::VERSIONS.contains(&version) {
        Ok(Era::Handshake(Some(version)))
    } else {
        let mut error = error(id(), UNSUPPORTED_VERSION, "unsupported protocol version");
        error["error"]["data"] = json!({ "supported": supported(), "requested": version });
        Err(Reply::json(400, error))
    }
}

/// Every version this server speaks, newest first.
fn supported() -> Vec<&'static str> {
    std::iter::once(VERSION)
        .chain(rpc::VERSIONS.iter().copied())
        .collect()
}

/// An error answer. This version leaves the id out where it is not known,
/// and has no null ids.
pub(crate) fn error(id: Option<Value>, code: i64, message: &str) -> Value {
    let mut out = json!({ "jsonrpc": "2.0", "error": { "code": code, "message": message } });
    if let Some(id @ (Value::String(_) | Value::Number(_))) = id {
        out["id"] = id;
    }
    out
}

fn refuse(id: Option<Value>, code: i64, message: &str) -> Reply {
    Reply::json(400, error(id, code, message))
}

fn mismatch(id: Option<Value>, why: &str) -> Reply {
    refuse(id, HEADER_MISMATCH, &format!("header mismatch: {why}"))
}

fn unclear(id: Option<Value>, header: &str) -> Reply {
    mismatch(
        id,
        &format!("the {header} header must be sent once, in ASCII"),
    )
}

/// Answers one message of a client of [`VERSION`].
pub(crate) async fn answer(state: &State, message: Value, headers: &Headers<'_>) -> Reply {
    answer_within(state, message, headers, rpc::MAX_ANSWER).await
}

async fn answer_within(
    state: &State,
    message: Value,
    headers: &Headers<'_>,
    max_answer: usize,
) -> Reply {
    let (id, method, params) = match rpc::open(message) {
        Ok(Message::Request { id, method, params }) => (id, method, params),
        Ok(Message::Notification { method }) => {
            // The version defines none over HTTP, nor which headers one
            // needs; a header that is there still has to be true.
            return match headers.method {
                Header::Unclear => unclear(None, "Mcp-Method"),
                Header::One(header) if header != method => {
                    mismatch(None, &method_mismatch(header, &method))
                }
                _ => Reply {
                    status: 202,
                    body: String::new(),
                    events: false,
                },
            };
        }
        Ok(Message::Response) => {
            return refuse(
                None,
                INVALID_REQUEST,
                "clients send requests and notifications only: this server asks them nothing",
            )
        }
        Err((id, code, why)) => return refuse(id, code, why),
    };
    if let Err(refusal) = check(&id, &method, &params, headers) {
        return refusal;
    }
    let result = match method.as_str() {
        "server/discover" => Ok(cacheable(json!({
            "supportedVersions": supported(),
            "capabilities": { "tools": { "listChanged": false } },
            "instructions": rpc::INSTRUCTIONS,
        }))),
        "tools/list" => Ok(cacheable(json!({ "tools": tools::list() }))),
        "tools/call" => rpc::call_tool(state, &params, max_answer).await,
        "subscriptions/listen" => return listen(id, &params),
        other => {
            let error = error(
                Some(id),
                METHOD_NOT_FOUND,
                &format!("method not found: {other}"),
            );
            return Reply::json(404, error);
        }
    };
    let reply = match result {
        Ok(result) => rpc::result_response(id.clone(), complete(result)),
        // The request was in order; what it asked for was not.
        Err((code, message)) => error(Some(id.clone()), code, &message),
    };
    let reply = Reply::json(200, reply);
    if reply.body.len() > max_answer {
        let why = rpc::too_large(reply.body.len(), max_answer);
        return Reply::json(200, error(Some(id), -32603, &why));
    }
    reply
}

/// What every request must carry, and that its headers say what it says.
fn check(id: &Value, method: &str, params: &Map, headers: &Headers<'_>) -> Result<(), Reply> {
    let id = || Some(id.clone());
    let meta = params.get("_meta");
    // `era` has checked the version where there is one.
    for (key, there) in [
        (
            META_VERSION,
            meta.is_some_and(|m| m.get(META_VERSION).is_some()),
        ),
        (
            META_CAPABILITIES,
            meta.is_some_and(|m| m.get(META_CAPABILITIES).is_some_and(Value::is_object)),
        ),
    ] {
        if !there {
            let why = format!("every request of MCP {VERSION} needs {key} in params._meta");
            return Err(refuse(id(), INVALID_PARAMS, &why));
        }
    }
    match headers.method {
        Header::One(header) if header == method => {}
        Header::One(header) => return Err(mismatch(id(), &method_mismatch(header, method))),
        Header::Absent => return Err(mismatch(id(), "the Mcp-Method header is missing")),
        Header::Unclear => return Err(unclear(id(), "Mcp-Method")),
    }
    // Of the methods whose name has a header, this server has one.
    let name = match params.get("name").and_then(Value::as_str) {
        Some(name) if method == "tools/call" => name,
        _ => return Ok(()),
    };
    match headers.name {
        Header::One(header) if says(header, name) => Ok(()),
        Header::One(header) => {
            let why = format!("the Mcp-Name header says {header:?}, the body {name:?}");
            Err(mismatch(id(), &why))
        }
        Header::Absent => Err(mismatch(id(), "the Mcp-Name header is missing")),
        Header::Unclear => Err(unclear(id(), "Mcp-Name")),
    }
}

fn method_mismatch(header: &str, method: &str) -> String {
    format!("the Mcp-Method header says {header:?}, the body {method:?}")
}

/// Whether the `Mcp-Name` value `header` stands for `name`: as it is, or as
/// `=?base64?...?=`, the form for names a header cannot carry.
fn says(header: &str, name: &str) -> bool {
    match header
        .strip_prefix("=?base64?")
        .and_then(|h| h.strip_suffix("?="))
    {
        // Encoding what is expected leaves nothing of the client's to decode.
        Some(encoded) => encoded == base64(name.as_bytes()),
        None => header == name,
    }
}

/// Base64 with padding (RFC 4648, section 4).
fn base64(data: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let bits = (0..3).fold(0u32, |bits, i| {
            bits << 8 | u32::from(chunk.get(i).copied().unwrap_or(0))
        });
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                DIGITS[(bits >> (18 - 6 * i)) as usize & 63] as char
            } else {
                '='
            });
        }
    }
    out
}

/// `result` with the fields every result of this version has.
fn complete(mut result: Value) -> Value {
    result["resultType"] = "complete".into();
    result["_meta"] = json!({});
    result["_meta"][META_SERVER] = rpc::server_info();
    result
}

/// `result` with how long and by whom it may be kept: it is the same for
/// every client.
fn cacheable(mut result: Value) -> Value {
    result["ttlMs"] = TTL_MS.into();
    result["cacheScope"] = "public".into();
    result
}

/// Answers `subscriptions/listen`. Nothing a client can listen for ever
/// changes here, so the stream says that it will carry nothing and ends in
/// order, instead of holding one of the few connections for nothing.
fn listen(id: Value, params: &Map) -> Reply {
    if !params.get("notifications").is_some_and(Value::is_object) {
        let why = "subscriptions/listen needs a notifications object";
        return Reply::json(200, error(Some(id), INVALID_PARAMS, why));
    }
    let mut acknowledged = json!({
        "jsonrpc": "2.0",
        "method": "notifications/subscriptions/acknowledged",
        "params": { "_meta": {}, "notifications": {} },
    });
    acknowledged["params"]["_meta"][META_SUBSCRIPTION] = id.clone();
    let mut result = complete(json!({}));
    result["_meta"][META_SUBSCRIPTION] = id.clone();
    let end = rpc::result_response(id, result);
    Reply {
        status: 200,
        body: format!("data: {acknowledged}\n\ndata: {end}\n\n"),
        events: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_as_in_rfc_4648() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
            // From the MCP specification.
            ("Hello, 世界", "SGVsbG8sIOS4lueVjA=="),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
    }

    #[test]
    fn a_name_plain_or_encoded() {
        assert!(says("tasks", "tasks"));
        assert!(says("=?base64?dGFza3M=?=", "tasks"));
        for wrong in [
            "Tasks",
            "",
            "dGFza3M=",
            "=?base64?dGFza3M?=",
            "=?base64?d29ya2Vycw==?=",
            "=?BASE64?dGFza3M=?=",
            "=?base64?",
        ] {
            assert!(!says(wrong, "tasks"), "{wrong}");
        }
    }

    #[test]
    fn who_answers() {
        let message = |claimed: Option<&str>| match claimed {
            Some(v) => {
                let mut message = json!({ "id": 7, "params": { "_meta": {} } });
                message["params"]["_meta"][META_VERSION] = v.into();
                message
            }
            None => json!({ "id": 7, "params": {} }),
        };
        let era_of = |header, claimed| {
            let headers = Headers {
                version: header,
                method: Header::Absent,
                name: Header::Absent,
            };
            era(&message(claimed), &headers).map_err(|refusal| {
                assert_eq!(refusal.status, 400);
                let body = giong_json::parse(&refusal.body).unwrap();
                assert_eq!(body["id"], 7);
                body["error"]["code"].as_i64().unwrap()
            })
        };
        use Header::{Absent, One, Unclear};
        assert_eq!(era_of(Absent, None), Ok(Era::Handshake(None)));
        let old = "2025-06-18";
        assert_eq!(era_of(One(old), None), Ok(Era::Handshake(Some(old))));
        assert_eq!(era_of(One(old), Some(old)), Ok(Era::Handshake(Some(old))));
        assert_eq!(era_of(One(VERSION), Some(VERSION)), Ok(Era::Stateless));
        // `check` says what is missing.
        assert_eq!(era_of(One(VERSION), None), Ok(Era::Stateless));

        assert_eq!(era_of(Absent, Some(VERSION)), Err(HEADER_MISMATCH));
        assert_eq!(era_of(One(old), Some(VERSION)), Err(HEADER_MISMATCH));
        assert_eq!(era_of(One(VERSION), Some(old)), Err(HEADER_MISMATCH));
        assert_eq!(era_of(Unclear, None), Err(HEADER_MISMATCH));
        for unknown in ["2024-11-05", "2099-01-01", ""] {
            assert_eq!(era_of(One(unknown), None), Err(UNSUPPORTED_VERSION));
            let claimed = era_of(One(unknown), Some(unknown));
            assert_eq!(claimed, Err(UNSUPPORTED_VERSION));
        }
    }

    #[test]
    fn an_answer_past_the_limit_is_an_error_with_the_id() {
        let service = giong::Builder::new().workers(1).build().unwrap();
        let state = State::new(service.handle(), std::time::Duration::from_secs(1));
        let mut message = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/list" });
        message["params"] = json!({ "_meta": {} });
        message["params"]["_meta"][META_VERSION] = VERSION.into();
        message["params"]["_meta"][META_CAPABILITIES] = json!({});
        let headers = Headers {
            version: Header::One(VERSION),
            method: Header::One("tools/list"),
            name: Header::Absent,
        };
        let ask = |max_answer| {
            let answer = answer_within(&state, message.clone(), &headers, max_answer);
            let reply = giong::Builder::new().workers(1).block_on(answer).unwrap();
            assert_eq!(reply.status, 200);
            let body = giong_json::parse(&reply.body).unwrap();
            assert_eq!(body["id"], 7);
            (reply.body.len(), body)
        };
        let (bytes, whole) = ask(rpc::MAX_ANSWER);
        assert!(whole["result"]["tools"].is_array());
        // As long as the limit is not past it.
        assert_eq!(ask(bytes).1, whole);
        let (_, cut) = ask(bytes - 1);
        assert_eq!(cut["error"]["code"], -32603, "{cut}");
    }
}
