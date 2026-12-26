//! MCP's Streamable HTTP transport: each message is a `POST`, answered with
//! one JSON body, or with an event stream when its client wants to hear of
//! progress. No sessions, and `GET` is refused, as the transport allows.

use std::future::{poll_fn, Future};
use std::net::IpAddr;
use std::pin::pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use giong::time::timeout;
use giong_http::{Body, BodySender, Handler, Request, Response};
use giong_json::{json, Map, Value};

use crate::protocol::{
    self, answer_text, Era, Message, Refusal, BATCHES, INVALID_REQUEST, MAX_BATCH, PARSE_ERROR,
    STATELESS,
};
use crate::server::{is_token, until, Inner, Origin};
use crate::text::base64;
use crate::{App, Caller};

/// How often a stream writes while there is nothing to say: over HTTP/1.1 a
/// write is what tells that the client has left.
const KEEP_ALIVE: Duration = Duration::from_secs(5);

impl<S: 'static> Handler for App<S> {
    async fn call(&self, req: Request) -> Response {
        self.handle(req).await
    }
}

impl<S: 'static> App<S> {
    /// Answers one HTTP request, whatever its path.
    ///
    /// Needs the whole body: serve it on a route that does not stream
    /// request bodies. How large one may be is the HTTP server's to say
    /// ([`Server::max_body_size`](giong_http::Server::max_body_size)).
    ///
    /// ```no_run
    /// use giong_mcp_server::{Mcp, Output, Tool};
    /// use giong_web::{Req, Router};
    ///
    /// # fn main() -> std::io::Result<()> {
    /// giong::Builder::new().build()?.run(|_| async {
    ///     let mcp = Mcp::new("greeter", "1.0.0")
    ///         .tool(Tool::new("hello", "Says hello"), |_, _: ()| async {
    ///             Ok(Output::text("hello"))
    ///         })
    ///         .build(());
    ///     let app = Router::new()
    ///         .post("/mcp", move |req: Req| {
    ///             let mcp = mcp.clone();
    ///             async move { Ok(mcp.handle(req.into_http()).await) }
    ///         })
    ///         .build(());
    ///     let listener = giong::net::TcpListener::bind("127.0.0.1:8080").unwrap();
    ///     giong_web::Server::new().serve(listener, app).await;
    /// })
    /// # }
    /// ```
    ///
    /// Cancel safe: dropped early, it drops the tool's future with it. An
    /// event stream it has answered with goes on by itself.
    pub async fn handle(&self, req: Request) -> Response {
        self.answer_http(req, None).await
    }

    /// The same, for a caller the service has already checked: tools see
    /// who it is with [`Call::caller`](crate::Call::caller).
    ///
    /// Cancel safe, like [`handle`](Self::handle).
    pub async fn handle_for(&self, req: Request, caller: Caller) -> Response {
        self.answer_http(req, Some(caller)).await
    }

    async fn answer_http(&self, req: Request, caller: Option<Caller>) -> Response {
        if let Err((status, why)) = self.0.admit(&req) {
            let response = json_response(status, json!({ "error": why }).to_string());
            return match status {
                405 => response.header("Allow", "POST"),
                _ => response,
            };
        }
        let version = header(&req, "MCP-Protocol-Version");
        let era = match version {
            Ok(Some(STATELESS)) => Era::Stateless,
            _ => Era::Handshake,
        };
        let refuse = |id, refusal: Refusal| {
            json_response(refusal.status, refusal.message(id, era).to_string())
        };
        let message = match giong_json::parse_bytes(req.body()) {
            Ok(message) => message,
            Err(e) => {
                let why = format!("parse error: {e}");
                return refuse(None, Refusal::new(400, PARSE_ERROR, why));
            }
        };
        let version = match version {
            Ok(version) => version,
            Err(refusal) => {
                return refuse(message.get("id").filter(|i| is_token(i)).cloned(), refusal)
            }
        };
        if let (Value::Array(_), None | Some(BATCHES)) = (&message, version) {
            let Value::Array(batch) = message else {
                unreachable!("matched above")
            };
            return self.batch(batch, caller).await;
        }
        let (id, method, params) = match protocol::open(message) {
            Ok(Message::Request { id, method, params }) => (Some(id), method, params),
            Ok(Message::Notification { method, params }) => (None, method, params),
            Ok(Message::Response) if era == Era::Handshake => return Response::new(202),
            Ok(Message::Response) => {
                let why = "this server asks clients nothing, so there is nothing to answer";
                return refuse(None, Refusal::new(400, INVALID_REQUEST, why));
            }
            Err((id, refusal)) => return refuse(id, refusal),
        };
        let Some(id) = id else {
            // There is none this server acts on. A header that is there
            // still has to be true.
            return match header(&req, "Mcp-Method") {
                Err(refusal) if era == Era::Stateless => refuse(None, refusal),
                Ok(Some(said)) if era == Era::Stateless && said != method => {
                    refuse(None, says("Mcp-Method", said, &method))
                }
                _ => Response::new(202),
            };
        };
        let checked = protocol::era(&params, Some(version)).and_then(|era| {
            if era == Era::Stateless {
                self.0.check_headers(&req, &method, &params)?;
            }
            Ok(era)
        });
        let era = match checked {
            Ok(era) => era,
            Err(refusal) => return refuse(Some(id), refusal),
        };

        if era == Era::Stateless && method == "subscriptions/listen" {
            return match self.0.listen(&id, &params) {
                Ok(listened) => {
                    let end = answer_text(id, era, Ok(listened.result));
                    let first = event(&listened.acknowledged.to_string());
                    events(first + &event(&end))
                }
                Err(refusal) => refuse(Some(id), refusal),
            };
        }
        let wants_progress = method == "tools/call"
            && params
                .get("_meta")
                .and_then(|m| m.get("progressToken"))
                .is_some_and(is_token)
            && takes_events(&req);
        if wants_progress {
            return self.stream(id, era, method, params, caller);
        }
        let origin = Origin {
            caller,
            notify: None,
        };
        let answer = self.0.answer(era, &method, params, origin).await;
        let status = match &answer {
            // The versions with a handshake have the error in the body only.
            Err(refusal) if era == Era::Stateless => refusal.status,
            _ => 200,
        };
        json_response(status, answer_text(id, era, answer))
    }

    /// Answers with a stream: what the tool says about its progress, then
    /// its answer. The work ends when the client leaves.
    fn stream(
        &self,
        id: Value,
        era: Era,
        method: String,
        params: Map,
        caller: Option<Caller>,
    ) -> Response {
        let (sender, body) = Body::channel();
        let sender = Rc::new(sender);
        let app = self.clone();
        giong::spawn(async move {
            // Dropped with the answer: a task that keeps its `Call` has
            // nothing to say after it, and must not keep the stream open.
            let open = Rc::new(sender.clone());
            let to_client = Rc::downgrade(&open);
            let origin = Origin {
                caller,
                notify: Some(Rc::new(move |message: Value| {
                    let to_client = to_client.clone();
                    let event = event(&message.to_string());
                    Box::pin(poll_fn(move |cx| {
                        let Some(to_client) = to_client.upgrade() else {
                            return Poll::Ready(());
                        };
                        // Begun anew each time, so that no waiting future
                        // holds the stream either. A client that left is
                        // `left`'s to notice.
                        let sent = pin!(to_client.send(event.as_str())).poll(cx);
                        sent.map(drop)
                    }))
                })),
            };
            let answer = app.0.answer(era, &method, params, origin);
            let answer = until(answer, left(&sender)).await;
            drop(open);
            if let Ok(answer) = answer {
                let _ = sender.send(event(&answer_text(id, era, answer))).await;
            }
        });
        events(body)
    }

    /// Answers a batch of messages (2025-03-26), one after the other.
    async fn batch(&self, batch: Vec<Value>, caller: Option<Caller>) -> Response {
        let era = Era::Handshake;
        if batch.is_empty() || batch.len() > MAX_BATCH {
            let why = format!("a batch has 1 to {MAX_BATCH} messages");
            let refusal = Refusal::new(400, INVALID_REQUEST, why);
            return json_response(400, refusal.message(None, era).to_string());
        }
        let mut answers: Vec<String> = Vec::new();
        let mut room = protocol::MAX_ANSWER;
        for message in batch {
            let answer = match protocol::open(message) {
                Ok(Message::Request { id, method, params }) => {
                    let origin = Origin {
                        caller: caller.clone(),
                        notify: None,
                    };
                    let answer = self.0.answer(era, &method, params, origin).await;
                    answer_text(id, era, answer)
                }
                Ok(Message::Notification { .. } | Message::Response) => continue,
                Err((id, refusal)) => refusal.message(id, era).to_string(),
            };
            room = room.saturating_sub(answer.len());
            if room == 0 {
                let why = "the answers of this batch are too large together: send fewer at once";
                let refusal = Refusal::new(200, INVALID_REQUEST, why);
                return json_response(200, refusal.message(None, era).to_string());
            }
            answers.push(answer);
        }
        if answers.is_empty() {
            return Response::new(202);
        }
        json_response(200, format!("[{}]", answers.join(",")))
    }
}

impl<S: 'static> Inner<S> {
    /// Whether the request may be read at all, or the status and why not.
    fn admit(&self, req: &Request) -> Result<(), (u16, &'static str)> {
        // Canonical: a listener on `[::]` sees 127.0.0.1 as ::ffff:127.0.0.1.
        let peer = req.peer_addr().map(|a| a.ip().to_canonical());
        let local = peer.map_or(true, |ip| ip.is_loopback());
        let host = host_name(req.header_str("host").unwrap_or(""));
        let allowed = self.hosts.iter().any(|h| h.eq_ignore_ascii_case(host));
        if local && !allowed && !is_loopback(host) {
            return Err((
                403,
                "a request from this machine must name it in the Host header, by a loopback \
                 address; Mcp::allow_host allows another name",
            ));
        }
        if let Some(origin) = req.header("origin") {
            let origin = std::str::from_utf8(origin).unwrap_or("");
            let page = origin
                .split_once("://")
                .map_or("", |(_, host)| host_name(host));
            let allowed = self.origins.iter().any(|o| o.eq_ignore_ascii_case(origin));
            if !allowed && !(local && is_loopback(page)) {
                return Err((
                    403,
                    "requests from web pages of this origin are refused; Mcp::allow_origin \
                     allows an origin",
                ));
            }
        }
        if req.method() != "POST" {
            return Err((
                405,
                "send JSON-RPC messages with POST; this server opens no event stream by itself",
            ));
        }
        let kind = req.header_str("content-type").unwrap_or("");
        let kind = kind.split(';').next().unwrap_or("").trim();
        if !kind.eq_ignore_ascii_case("application/json") {
            return Err((415, "the body must be application/json"));
        }
        Ok(())
    }

    /// Whether the headers of a request of [`STATELESS`] say what its body
    /// says.
    fn check_headers(&self, req: &Request, method: &str, params: &Map) -> Result<(), Refusal> {
        must_say(req, "Mcp-Method", method, false)?;
        if method != "tools/call" {
            return Ok(());
        }
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return Ok(()); // refused with the parameters
        };
        must_say(req, "Mcp-Name", name, true)?;
        let Some(entry) = self.tool(name) else {
            return Ok(());
        };
        for arg in &entry.tool.headers {
            let mut value = params.get("arguments");
            for field in &arg.path {
                value = value.and_then(|v| v.get(field.as_str()));
            }
            match value.unwrap_or(&Value::Null) {
                Value::Null => {
                    if header(req, &arg.header)?.is_some() {
                        return Err(Refusal::mismatch(format_args!(
                            "the {} header is there, and the body has no {}",
                            arg.header,
                            arg.path.join(".")
                        )));
                    }
                }
                Value::String(text) => must_say(req, &arg.header, text, true)?,
                Value::Number(n) => {
                    let said = header(req, &arg.header)?;
                    if !said.is_some_and(|said| same_number(said, n)) {
                        let said = said.map_or("is missing".to_owned(), |s| format!("says {s:?}"));
                        return Err(Refusal::mismatch(format_args!(
                            "the {} header {said}, the body {n}",
                            arg.header
                        )));
                    }
                }
                other => must_say(req, &arg.header, &other.to_string(), true)?,
            }
        }
        Ok(())
    }
}

/// The one value of a header; refused when it is sent twice or not in ASCII,
/// which a proxy may read another way.
fn header<'a>(req: &'a Request, name: &str) -> Result<Option<&'a str>, Refusal> {
    let mut values = req
        .headers()
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, value)| value);
    match (values.next(), values.next()) {
        (None, _) => Ok(None),
        (Some(value), None) if value.is_ascii() => Ok(std::str::from_utf8(value).ok()),
        _ => Err(Refusal::mismatch(format_args!(
            "the {name} header must be sent once, in ASCII"
        ))),
    }
}

fn says(name: &str, said: &str, expected: &str) -> Refusal {
    Refusal::mismatch(format_args!(
        "the {name} header says {said:?}, the body {expected:?}"
    ))
}

/// Checks that the header says `expected`: as it is or, with `encoded`, as
/// `=?base64?...?=`, the form for text a header cannot carry.
fn must_say(req: &Request, name: &str, expected: &str, encoded: bool) -> Result<(), Refusal> {
    let Some(said) = header(req, name)? else {
        return Err(Refusal::mismatch(format_args!(
            "the {name} header is missing"
        )));
    };
    let inner = said
        .strip_prefix("=?base64?")
        .and_then(|s| s.strip_suffix("?="))
        .filter(|_| encoded);
    let same = match inner {
        // Encoding what is expected leaves nothing of the client's to decode.
        Some(inner) => inner == base64(expected.as_bytes()),
        None => said == expected,
    };
    if same {
        Ok(())
    } else {
        Err(says(name, said, expected))
    }
}

/// Whether the header's text is the body's number, however each is written.
fn same_number(said: &str, number: &giong_json::Number) -> bool {
    match (said.parse::<i128>(), number.to_string().parse::<i128>()) {
        (Ok(said), Ok(number)) => said == number,
        _ => said
            .parse::<f64>()
            .is_ok_and(|said| said == number.as_f64()),
    }
}

/// Whether the client reads event streams: MCP has it say so.
fn takes_events(req: &Request) -> bool {
    req.header_str("accept").map_or(true, |accept| {
        accept.split(',').any(|kind| {
            let kind = kind.split(';').next().unwrap_or("").trim();
            kind.eq_ignore_ascii_case("text/event-stream") || kind == "text/*" || kind == "*/*"
        })
    })
}

/// The name in `name[:port]` or `[v6][:port]`.
pub(crate) fn host_name(host: &str) -> &str {
    match host.strip_prefix('[') {
        Some(rest) => rest.split_once(']').map_or("", |(v6, _)| v6),
        None => host.rsplit_once(':').map_or(host, |(name, _)| name),
    }
}

fn is_loopback(name: &str) -> bool {
    name.eq_ignore_ascii_case("localhost")
        || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn json_response(status: u16, body: String) -> Response {
    Response::new(status)
        .header("Content-Type", "application/json")
        .body(body)
}

fn events(body: impl Into<Body>) -> Response {
    Response::new(200)
        .header("Content-Type", "text/event-stream")
        .header("Cache-Control", "no-store")
        // nginx would keep the events until the answer is there.
        .header("X-Accel-Buffering", "no")
        .body(body)
}

fn event(data: &str) -> String {
    format!("data: {data}\n\n")
}

/// Waits until the client is gone.
async fn left(client: &BodySender) {
    while timeout(KEEP_ALIVE, client.closed()).await.is_err() {
        // A comment, which clients skip.
        if client.send(":\n\n").await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        for host in [
            "127.0.0.1:7777",
            "127.0.0.1",
            "localhost:80",
            "LOCALHOST",
            "[::1]:7777",
            "[::1]",
            "127.1.2.3:9",
        ] {
            assert!(is_loopback(host_name(host)), "{host}");
        }
        for host in [
            "example.com",
            "evil.localhost.example.com:80",
            "10.0.0.1:7777",
            "[::]:7777",
            "[::1",
            "",
        ] {
            assert!(!is_loopback(host_name(host)), "{host}");
        }
    }

    #[test]
    fn numbers_in_a_header() {
        let number = |text| match giong_json::parse(text).unwrap() {
            Value::Number(n) => n,
            _ => unreachable!(),
        };
        for (said, sent, same) in [
            ("42", "42", true),
            ("42.0", "42", true),
            ("42", "42.0", true),
            ("-7", "-7", true),
            ("42", "43", false),
            ("", "0", false),
            ("x", "0", false),
            // One f64, and two numbers.
            ("9007199254740993", "9007199254740992", false),
        ] {
            assert_eq!(same_number(said, &number(sent)), same, "{said} {sent}");
        }
    }
}
