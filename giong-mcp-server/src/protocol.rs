//! JSON-RPC 2.0 and the methods of MCP, apart from how messages travel.
//!
//! MCP 2026-07-28 has no handshake: each request says its version and what
//! its client can do ([`Era::Stateless`]). The versions before it begin with
//! `initialize` ([`Era::Handshake`]). Both are served side by side, and
//! nothing is kept between two requests of either.

use giong_json::{json, Map, Value};

use crate::server::{Entry, Inner, Origin};
use crate::text::nearest;
use crate::Output;
use giong::error::Code;

/// The version without a handshake.
pub(crate) const STATELESS: &str = "2026-07-28";
/// The versions with one, newest first.
pub(crate) const HANDSHAKE: [&str; 3] = ["2025-11-25", "2025-06-18", BATCHES];
/// The one version that has JSON-RPC batches: 2025-06-18 removed them.
pub(crate) const BATCHES: &str = "2025-03-26";

pub(crate) const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
pub(crate) const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER: &str = "io.modelcontextprotocol/serverInfo";
const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

pub(crate) const PARSE_ERROR: i64 = -32700;
pub(crate) const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
pub(crate) const INVALID_PARAMS: i64 = -32602;
const INTERNAL: i64 = -32603;
const HEADER_MISMATCH: i64 = -32020;
const UNSUPPORTED_VERSION: i64 = -32022;

/// How long a client may keep the tool list and what `server/discover`
/// said, in milliseconds. Both are fixed while the process lives; a client
/// that outlives a deploy sees the new ones within this time.
const TTL_MS: u64 = 5 * 60 * 1000;

/// Most bytes in one answer.
pub(crate) const MAX_ANSWER: usize = 4 * 1024 * 1024;
/// Most messages in one batch.
pub(crate) const MAX_BATCH: usize = 32;

/// How a request is spoken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Era {
    Handshake,
    Stateless,
}

/// A request refused before it is answered, or an answer that is an error.
#[derive(Debug)]
pub(crate) struct Refusal {
    /// Over HTTP.
    pub(crate) status: u16,
    pub(crate) code: i64,
    message: String,
    data: Option<Value>,
}

impl Refusal {
    pub(crate) fn new(status: u16, code: i64, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            data: None,
        }
    }

    /// A header that does not say what the body says: a proxy that routed on
    /// it and this server would act on two different requests.
    pub(crate) fn mismatch(why: impl std::fmt::Display) -> Self {
        Self::new(400, HEADER_MISMATCH, format!("header mismatch: {why}"))
    }

    /// The JSON-RPC message. MCP 2026-07-28 leaves out an id it does not
    /// know, where JSON-RPC has `null`.
    pub(crate) fn message(self, id: Option<Value>, era: Era) -> Value {
        let mut message = json!({
            "jsonrpc": "2.0",
            "error": { "code": self.code, "message": self.message },
        });
        if let Some(data) = self.data {
            message["error"]["data"] = data;
        }
        match (id, era) {
            (Some(id), _) => message["id"] = id,
            (None, Era::Handshake) => message["id"] = Value::Null,
            (None, Era::Stateless) => {}
        }
        message
    }
}

/// One JSON-RPC message from a client.
#[derive(Debug)]
pub(crate) enum Message {
    Request {
        id: Value,
        method: String,
        params: Map,
    },
    Notification {
        method: String,
        params: Map,
    },
    /// An answer, to a question this server never asks.
    Response,
}

/// Reads one message; with the refusal comes its id, if it has a good one.
pub(crate) fn open(message: Value) -> Result<Message, (Option<Value>, Refusal)> {
    let refuse = |id, code, why: &str| Err((id, Refusal::new(400, code, why)));
    let Value::Object(mut message) = message else {
        return refuse(None, INVALID_REQUEST, "a message is a JSON object");
    };
    let id = message.remove("id");
    if id
        .as_ref()
        .is_some_and(|i| !i.is_string() && !i.is_number())
    {
        return refuse(None, INVALID_REQUEST, "id must be a string or a number");
    }
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return refuse(id, INVALID_REQUEST, "jsonrpc must be \"2.0\"");
    }
    let method = match message.remove("method") {
        Some(Value::String(method)) => method,
        None if message.contains_key("result") || message.contains_key("error") => {
            return Ok(Message::Response)
        }
        _ => return refuse(id, INVALID_REQUEST, "method is missing or not a string"),
    };
    let params = match message.remove("params") {
        // Some clients write null for a parameter they leave out.
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(params)) => params,
        Some(_) => return refuse(id, INVALID_PARAMS, "params must be an object"),
    };
    Ok(match id {
        Some(id) => Message::Request { id, method, params },
        None => Message::Notification { method, params },
    })
}

/// Every version this server speaks, newest first.
fn supported() -> Vec<&'static str> {
    std::iter::once(STATELESS).chain(HANDSHAKE).collect()
}

/// How a message with these `params` is spoken. `header` is what the
/// `MCP-Protocol-Version` header says, on a transport that has headers.
pub(crate) fn era(params: &Map, header: Option<Option<&str>>) -> Result<Era, Refusal> {
    let meta = params.get("_meta");
    let claimed = match meta.and_then(|m| m.get(META_VERSION)) {
        None => None,
        Some(Value::String(v)) => Some(v.as_str()),
        Some(_) => {
            let why = format!("_meta: {META_VERSION} must be a string");
            return Err(Refusal::new(400, INVALID_PARAMS, why));
        }
    };
    let version = match (header, claimed) {
        (Some(None), Some(body)) => {
            return Err(Refusal::mismatch(format_args!(
                "the MCP-Protocol-Version header is missing, and the body says {body:?}"
            )))
        }
        (Some(Some(header)), Some(body)) if header != body => {
            return Err(Refusal::mismatch(format_args!(
                "the MCP-Protocol-Version header says {header:?}, the body {body:?}"
            )))
        }
        (Some(Some(version)), _) | (None, Some(version)) => version,
        (Some(None) | None, None) => return Ok(Era::Handshake),
    };
    if HANDSHAKE.contains(&version) {
        return Ok(Era::Handshake);
    }
    if version != STATELESS {
        let mut refusal = Refusal::new(400, UNSUPPORTED_VERSION, "unsupported protocol version");
        refusal.data = Some(json!({ "supported": supported(), "requested": version }));
        return Err(refusal);
    }
    let capabilities = meta.and_then(|m| m.get(META_CAPABILITIES));
    let missing = if claimed.is_none() {
        META_VERSION
    } else if !capabilities.is_some_and(Value::is_object) {
        META_CAPABILITIES
    } else {
        return Ok(Era::Stateless);
    };
    let why = format!("every request of MCP {STATELESS} needs {missing} in params._meta");
    Err(Refusal::new(400, INVALID_PARAMS, why))
}

/// The answer to a request, as the text to send.
pub(crate) fn answer_text(id: Value, era: Era, answer: Result<Value, Refusal>) -> String {
    let text = match answer {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id.clone(), "result": result }),
        Err(refusal) => refusal.message(Some(id.clone()), era),
    }
    .to_string();
    if text.len() <= MAX_ANSWER {
        return text;
    }
    let why = format!(
        "{}: the answer is {} bytes, and at most {MAX_ANSWER} are sent; ask for less",
        Code::McpServerAnswerTooLarge,
        text.len()
    );
    Refusal::new(200, INTERNAL, why)
        .message(Some(id), era)
        .to_string()
}

/// What `subscriptions/listen` gets. Nothing a client can listen for ever
/// changes, so it is told that it will hear nothing, and that this is all:
/// a stream held open for nothing would cost both sides a connection.
pub(crate) struct Listened {
    pub(crate) acknowledged: Value,
    pub(crate) result: Value,
}

impl<S: 'static> Inner<S> {
    fn info(&self) -> Value {
        json!({ "name": self.name.as_str(), "version": self.version.as_str() })
    }

    fn capabilities(&self) -> Value {
        json!({ "tools": { "listChanged": false } })
    }

    pub(crate) fn listen(&self, id: &Value, params: &Map) -> Result<Listened, Refusal> {
        if !params.get("notifications").is_some_and(Value::is_object) {
            let why = "subscriptions/listen needs a notifications object";
            return Err(Refusal::new(200, INVALID_PARAMS, why));
        }
        let mut acknowledged = json!({
            "jsonrpc": "2.0",
            "method": "notifications/subscriptions/acknowledged",
            "params": { "_meta": {}, "notifications": {} },
        });
        acknowledged["params"]["_meta"][META_SUBSCRIPTION] = id.clone();
        let mut result = self.complete(json!({}));
        result["_meta"][META_SUBSCRIPTION] = id.clone();
        Ok(Listened {
            acknowledged,
            result,
        })
    }

    /// `result` with the fields every result of [`STATELESS`] has.
    fn complete(&self, mut result: Value) -> Value {
        result["resultType"] = "complete".into();
        result["_meta"] = json!({});
        result["_meta"][META_SERVER] = self.info();
        result
    }

    /// Answers any request but `subscriptions/listen`.
    pub(crate) async fn answer(
        &self,
        era: Era,
        method: &str,
        params: Map,
        origin: Origin,
    ) -> Result<Value, Refusal> {
        let stateless = era == Era::Stateless;
        // The same for every client.
        let shared = |mut result: Value| {
            if stateless {
                result["ttlMs"] = TTL_MS.into();
                result["cacheScope"] = "public".into();
            }
            result
        };
        let result = match method {
            "server/discover" if stateless => {
                let mut result = json!({
                    "supportedVersions": supported(),
                    "capabilities": self.capabilities(),
                });
                if let Some(text) = &self.instructions {
                    result["instructions"] = text.as_str().into();
                }
                shared(result)
            }
            "initialize" if !stateless => {
                let asked = params.get("protocolVersion").and_then(Value::as_str);
                let version = HANDSHAKE.into_iter().find(|&v| asked == Some(v));
                let mut result = json!({
                    "protocolVersion": version.unwrap_or(HANDSHAKE[0]),
                    "capabilities": self.capabilities(),
                    "serverInfo": self.info(),
                });
                if let Some(text) = &self.instructions {
                    result["instructions"] = text.as_str().into();
                }
                result
            }
            "ping" if !stateless => json!({}),
            "tools/list" => {
                let tools: Vec<Value> = self.tools.iter().map(|t| t.tool.listed.clone()).collect();
                shared(json!({ "tools": tools }))
            }
            "tools/call" => self.call(era, params, origin).await?,
            _ => {
                let why = format!("method not found: {method}");
                return Err(Refusal::new(404, METHOD_NOT_FOUND, why));
            }
        };
        Ok(if stateless {
            self.complete(result)
        } else {
            result
        })
    }

    pub(crate) fn tool(&self, name: &str) -> Option<&Entry<S>> {
        self.tools.iter().find(|t| t.tool.name == name)
    }

    async fn call(&self, era: Era, mut params: Map, origin: Origin) -> Result<Value, Refusal> {
        let refuse = |why: String| Refusal::new(200, INVALID_PARAMS, why);
        let Some(Value::String(name)) = params.get("name") else {
            return Err(refuse("name is missing or not a string".into()));
        };
        let Some(entry) = self.tool(name) else {
            let known = self.tools.iter().map(|t| t.tool.name.as_str());
            return Err(refuse(match nearest(name, known) {
                Some(near) => format!("unknown tool: {name}; did you mean {near}?"),
                None => format!("unknown tool: {name}"),
            }));
        };
        let token = params
            .get("_meta")
            .and_then(|m| m.get("progressToken"))
            .cloned();
        let args = match params.remove("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(args)) => args,
            Some(_) => return Err(refuse("arguments must be an object".into())),
        };
        Ok(match self.run(entry, args, token, origin).await {
            Ok(output) => {
                let mut result = json!({ "content": output.content });
                // The versions with a handshake have objects only; the text
                // has the value too.
                let fits = |v: &Value| era == Era::Stateless || v.is_object();
                if let Some(value) = output.structured.filter(fits) {
                    result["structuredContent"] = value;
                }
                result["isError"] = false.into();
                result
            }
            // An error of the tool is an answer: the model reads it, and
            // tries again.
            Err(why) => json!({ "content": Output::text(why).content, "isError": true }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_speaks_how() {
        let era_of = |header: Option<Option<&str>>, claimed: Option<&str>| {
            let mut meta = json!({});
            if let Some(version) = claimed {
                meta[META_VERSION] = version.into();
                meta[META_CAPABILITIES] = json!({});
            }
            let mut params = Map::new();
            params.insert("_meta", meta);
            era(&params, header).map_err(|refusal| {
                assert_eq!(refusal.status, 400);
                refusal.code
            })
        };
        let old = "2025-06-18";
        for (header, claimed, expected) in [
            (Some(None), None, Ok(Era::Handshake)),
            (Some(Some(old)), None, Ok(Era::Handshake)),
            (Some(Some(old)), Some(old), Ok(Era::Handshake)),
            (Some(Some(STATELESS)), Some(STATELESS), Ok(Era::Stateless)),
            (Some(Some(STATELESS)), None, Err(INVALID_PARAMS)),
            (Some(None), Some(STATELESS), Err(HEADER_MISMATCH)),
            (Some(Some(old)), Some(STATELESS), Err(HEADER_MISMATCH)),
            (Some(Some(STATELESS)), Some(old), Err(HEADER_MISMATCH)),
            (Some(Some("2099-01-01")), None, Err(UNSUPPORTED_VERSION)),
            (Some(Some("")), Some(""), Err(UNSUPPORTED_VERSION)),
            // Without headers.
            (None, None, Ok(Era::Handshake)),
            (None, Some(old), Ok(Era::Handshake)),
            (None, Some(STATELESS), Ok(Era::Stateless)),
            (None, Some("2099-01-01"), Err(UNSUPPORTED_VERSION)),
        ] {
            let got = era_of(header, claimed);
            assert_eq!(got, expected, "header {header:?}, body {claimed:?}");
        }
    }

    #[test]
    fn an_answer_past_the_limit_is_an_error_with_the_id() {
        let answer = |bytes: usize| {
            let result = Ok(json!({ "text": "x".repeat(bytes) }));
            let text = answer_text(7.into(), Era::Stateless, result);
            (text.len(), giong_json::parse(&text).unwrap())
        };
        let around = answer(0).0;
        let (len, whole) = answer(MAX_ANSWER - around);
        assert_eq!(len, MAX_ANSWER);
        assert!(whole["result"].is_object());
        let (_, cut) = answer(MAX_ANSWER - around + 1);
        assert_eq!(cut["error"]["code"], INTERNAL);
        assert_eq!(cut["id"], 7);
    }
}
