//! The check behind the fuzz target in `giong-mcp-server/fuzz` (and a test):
//! any bytes as one HTTP request to a small server, through the checks of
//! the transport, the JSON-RPC dispatch and the reading of arguments.
//!
//! A request that giong-http refuses is skipped: its own targets cover that.
//! Whatever the rest is:
//!
//! * nothing panics, and the answer comes;
//! * the status is one the server means to send, and its body is JSON or an
//!   event stream of JSON;
//! * a result comes only for a request that names this machine;
//! * nothing the client says it holds changes what `Call::once` kept;
//! * no handler sees a value its type does not allow, nor a path that leads
//!   out of a directory.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;

use giong_http::Request;
use giong_json::Value;
use serde::Deserialize;

use crate::{
    App, Call, Contents, Error, Mcp, Messages, Output, Prompt, Resource, Template, Tool, Updates,
};

#[derive(Deserialize)]
#[allow(dead_code)]
struct Anything {
    name: String,
    #[serde(default, alias = "n")]
    count: Option<u8>,
    #[serde(default)]
    kinds: Vec<Kind>,
    #[serde(default)]
    inner: Option<Box<Anything>>,
    #[serde(default)]
    by_key: BTreeMap<i16, f64>,
    #[serde(default)]
    any: Value,
}

#[derive(Deserialize)]
#[allow(dead_code)]
enum Kind {
    Plain,
    One(bool),
    Pair(char, i64),
    Named { of: String },
}

/// Fixed, so that the seeds stay good.
const KEY: [u8; 32] = [7; 32];

/// Read from texts, or typed by a user.
#[derive(Deserialize)]
#[allow(dead_code)]
struct Typed {
    id: Option<u8>,
    ratio: Option<f64>,
    kind: Option<Plain>,
    #[serde(default)]
    path: String,
}

#[derive(Deserialize)]
#[allow(dead_code)]
enum Plain {
    One,
    Two,
}

fn app(calls: Rc<Cell<u32>>) -> App<()> {
    Mcp::new("fuzzed", "0")
        .instructions("none")
        .tool(
            Tool::new("anything", "Takes a little of everything")
                .arg_header("name", "Name")
                .arg_header("count", "Count"),
            move |_, args: Anything| {
                calls.set(calls.get() + 1);
                async move { Ok(Output::text(args.name)) }
            },
        )
        .tool(Tool::new("nothing", "Takes nothing"), |_, _: ()| async {
            Err(Error::new("nothing", "there is nothing"))
        })
        .tool(
            Tool::new("confirm", "Asks first"),
            |call: Call<()>, _: ()| async move {
                let n = call.once("n", async { Ok(7u8) }).await?;
                let kind: Typed = call.ask("kind", "Which?")?;
                assert_eq!(n, 7);
                Ok(Output::text(kind.path))
            },
        )
        .state_key(KEY)
        .prompt(Prompt::new("ask", "Asks"), |_, args: Typed| async move {
            Ok(Messages::user(Output::text(args.path)))
        })
        .resource(Resource::new("f:x", "x"), |_| async {
            Err(Error::not_found("it is gone"))
        })
        .template(
            Template::new("f://{id}-{kind}/{+path}.md", "file"),
            |_, args: Typed| async move {
                // Nothing that leads a handler out of its directory.
                let path = std::path::Path::new(&args.path);
                let below = |c| matches!(c, std::path::Component::Normal(_));
                assert!(path.components().all(below), "{:?}", args.path);
                assert!(!args.path.is_empty());
                Ok(Contents::text(args.path))
            },
        )
        .updates(&Updates::new())
        .build(())
}

/// Panics if the server answers `data` in a way it must not.
pub fn check_request(data: &[u8]) {
    let Ok(request) = Request::from_bytes(data) else {
        return;
    };
    let host = crate::http::host_name(request.header_str("host").unwrap_or("")).to_owned();
    let local = host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    let wanted = String::from_utf8_lossy(request.body()).contains("anything");
    let calls = Rc::new(Cell::new(0));
    let app = app(calls.clone());
    let (status, kind, body) = giong::Builder::new()
        .workers(1)
        .ring_entries(8)
        .recv_buffers(1, 1024)
        .block_on(async move {
            let mut response = app.handle(request).await;
            let kind = response.get_header("content-type").unwrap_or("").to_owned();
            let body = response.take_body();
            // The answer with progress is written by a task of its own,
            // which a test over a socket covers.
            let body = (!body.is_stream()).then(|| body.as_bytes().to_vec());
            (response.status(), kind, body)
        })
        .expect("a runtime for the server");

    assert!(
        [200, 202, 400, 403, 404, 405, 415].contains(&status),
        "status {status}"
    );
    if !local {
        assert_eq!(status, 403, "answered to the name {host:?}");
    }
    assert!(calls.get() <= if wanted { 32 } else { 0 } || !local);
    let Some(body) = body else {
        assert_eq!((status, kind.as_str()), (200, "text/event-stream"));
        return;
    };
    match kind.as_str() {
        "" => assert!(status == 202 && body.is_empty()),
        "text/event-stream" => {
            let stream = std::str::from_utf8(&body).expect("the stream is UTF-8");
            for event in stream.split_terminator("\n\n") {
                let data = event.strip_prefix("data: ").expect("an event of one line");
                giong_json::parse(data).expect("the event is JSON");
            }
        }
        "application/json" => {
            let answer = giong_json::parse_bytes(&body).expect("the body is JSON");
            let messages = match &answer {
                Value::Array(batch) => batch.as_slice(),
                one => std::slice::from_ref(one),
            };
            for message in messages {
                let is = |key| message.get(key).is_some();
                assert!(is("result") != is("error"), "{message}");
            }
        }
        other => panic!("a body of {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(headers: &str, body: &str) -> Vec<u8> {
        format!(
            "POST / HTTP/1.1\r\nHost: localhost\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    /// The seeds of the target, which `GIONG_FUZZ_SEEDS=<dir>` writes out.
    #[test]
    fn requests_the_target_starts_from() {
        const JSON: &str = "Content-Type: application/json\r\n";
        const META: &str = r#""_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}"#;
        let new = |method: &str, more: &str| {
            format!("{JSON}MCP-Protocol-Version: 2026-07-28\r\nMcp-Method: {method}\r\n{more}")
        };
        let everything = r#"{"name":"é","n":3,"kinds":["Plain",{"One":true},{"Pair":["x",-1]},{"Named":{"of":"y"}}],"inner":{"name":"b"},"by_key":{"-4":1.5},"any":[null]}"#;
        let seeds = [
            request(JSON, r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#),
            request(
                JSON,
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            ),
            request(
                JSON,
                r#"[{"jsonrpc":"2.0","id":1,"method":"tools/list"},{"jsonrpc":"2.0","method":"x"},7]"#,
            ),
            request(
                JSON,
                &format!(
                    r#"{{"jsonrpc":"2.0","id":"a","method":"tools/call","params":{{"name":"anything","arguments":{everything}}}}}"#
                ),
            ),
            request(
                JSON,
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"anything","arguments":{"nmae":"x"}}}"#,
            ),
            request(
                &new("server/discover", ""),
                &format!(r#"{{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{{{META}}}}}"#),
            ),
            request(
                &new("subscriptions/listen", ""),
                &format!(
                    r#"{{"jsonrpc":"2.0","id":1,"method":"subscriptions/listen","params":{{{META},"notifications":{{}}}}}}"#
                ),
            ),
            request(
                &new(
                    "tools/call",
                    "Mcp-Name: anything\r\nMcp-Param-Name: =?base64?w6k=?=\r\nMcp-Param-Count: 3\r\n",
                ),
                &format!(
                    r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{{META},"name":"anything","arguments":{}}}}}"#,
                    everything.replace("\"n\"", "\"count\"")
                ),
            ),
            request(&new("tools/call", "Mcp-Name: nothing\r\n"), &format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"nothing",{}}}}}"#,
                META.replacen("{\"io", "{\"progressToken\":1,\"io", 1)
            )),
            request("Origin: http://a.example\r\n", "x"),
            request(
                JSON,
                r#"{"jsonrpc":"2.0","id":1,"method":"prompts/get","params":{"name":"ask","arguments":{"id":"7","ratio":"0.5","kind":"One","path":"x"}}}"#,
            ),
            request(
                &new("resources/read", "Mcp-Name: f://7-Two/a/b%20c.md\r\n"),
                &format!(
                    r#"{{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{{{META},"uri":"f://7-Two/a/b%20c.md"}}}}"#
                ),
            ),
            request(
                &new("subscriptions/listen", ""),
                &format!(
                    r#"{{"jsonrpc":"2.0","id":1,"method":"subscriptions/listen","params":{{{META},"notifications":{{"resourceSubscriptions":["f:x"]}}}}}}"#
                ),
            ),
            request(
                JSON,
                r#"{"jsonrpc":"2.0","id":1,"method":"completion/complete","params":{"ref":{"type":"ref/prompt","name":"ask"},"argument":{"name":"kind","value":"T"}}}"#,
            ),
        ];
        let ask = |more: &str| {
            let meta = META.replacen(
                "Capabilities\":{}",
                "Capabilities\":{\"elicitation\":{}}",
                1,
            );
            request(
                &new("tools/call", "Mcp-Name: confirm\r\n"),
                &format!(
                    r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{{meta},"name":"confirm"{more}}}}}"#
                ),
            )
        };
        let app = app(Rc::default());
        let state = crate::ask::seed_state(app.0.state_key, "confirm", "kind", "Which?");
        let answered = ask(&format!(
            r#","requestState":"{state}","inputResponses":{{"kind":{{"action":"accept","content":{{"id":3,"kind":"One","path":"x"}}}}}}"#
        ));
        // A good signature takes the target past the check of it.
        let request = Request::from_bytes(&answered).unwrap();
        let mut response = giong::block_on(async move { app.handle(request).await });
        let answer = giong_json::parse_bytes(response.take_body().as_bytes()).unwrap();
        assert_eq!(answer["result"]["content"][0]["text"], "x", "{answer}");
        let seeds = seeds.into_iter().chain([ask(""), answered]);
        let seeds: Vec<Vec<u8>> = seeds.collect();
        for (i, seed) in seeds.iter().enumerate() {
            assert!(Request::from_bytes(seed).is_ok(), "seed {i}");
            check_request(seed);
            if let Some(dir) = std::env::var_os("GIONG_FUZZ_SEEDS") {
                std::fs::write(std::path::Path::new(&dir).join(i.to_string()), seed).unwrap();
            }
        }
    }
}
