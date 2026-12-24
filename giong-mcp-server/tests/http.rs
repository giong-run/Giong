//! The server over HTTP, for clients of both kinds: those that say
//! everything in each request (2026-07-28) and those that begin with a
//! handshake.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use giong::net::TcpListener;
use giong_http::client::Client;
use giong_http::{Request, Response, Server};
use giong_json::{json, Value};
use giong_mcp_server::{App, Call, Caller, Error, Mcp, Output, Tool};
use serde::{Deserialize, Serialize};

const NEW: &str = "2026-07-28";

#[derive(Deserialize)]
struct Add {
    a: i64,
    #[serde(default)]
    b: i64,
}

#[derive(Deserialize, Serialize)]
struct Sum {
    sum: i64,
}

#[derive(Deserialize)]
struct Query {
    region: String,
    limit: Option<u32>,
    #[serde(default)]
    exact: bool,
}

#[derive(Default)]
struct State {
    queries: Rc<Cell<u32>>,
}

async fn add(_: Call<State>, Add { a, b }: Add) -> Result<Output, Error> {
    let too_large = || Error::new("too_large", "the sum does not fit in 64 bits");
    Output::json(&Sum {
        sum: a.checked_add(b).ok_or_else(too_large)?,
    })
}

async fn query(call: Call<State>, q: Query) -> Result<Output, Error> {
    let n = &call.state().queries;
    n.set(n.get() + 1);
    let who = call.caller().map_or("nobody", Caller::id);
    Ok(Output::text(format!(
        "{who} {} {:?} {}",
        q.region, q.limit, q.exact
    )))
}

fn mcp() -> Mcp<State> {
    Mcp::new("tests", "1.2.3")
        .instructions("add first")
        .tool(
            Tool::new("add", "Adds two whole numbers")
                .title("Add")
                .arg("b", "The second, 0 if left out")
                .returns::<Sum>()
                .read_only()
                .idempotent(),
            add,
        )
        .tool(
            Tool::new("query", "Asks a region")
                .arg_header("region", "Region")
                .arg_header("limit", "Limit")
                .arg_header("exact", "Exact"),
            query,
        )
        .tool(Tool::new("secret", "Fails"), |_, _: ()| async {
            std::fs::read("/no/such/file/of/ours")?;
            Ok(Output::text(""))
        })
        .tool(Tool::new("panics", "Panics"), |_, _: ()| async {
            panic!("at the disco")
        })
        .tool(
            Tool::new("lies", "Answers with something else").returns::<Sum>(),
            |_, _: ()| async { Output::json(&json!({ "total": 1 })) },
        )
        .tool(Tool::new("large", "Answers too much"), |_, _: ()| async {
            Ok(Output::text("x".repeat(5 << 20)))
        })
}

fn app() -> App<State> {
    mcp().build(State::default())
}

/// One HTTP request, with these headers beside its length.
fn http(method: &str, headers: &[(&str, &str)], body: &str) -> Request {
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
async fn ask(app: &App<State>, request: Request) -> (u16, Value) {
    read(app.handle(request).await)
}

fn read(mut response: Response) -> (u16, Value) {
    let status = response.status();
    let body = response.take_body();
    let body = match body.as_bytes() {
        b"" => Value::Null,
        body => giong_json::parse_bytes(body).unwrap(),
    };
    (status, body)
}

/// A request in the way of 2025: no version in its body.
fn old(method: &str, params: Value) -> Request {
    let message = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    http(
        "POST",
        &[("MCP-Protocol-Version", "2025-11-25")],
        &message.to_string(),
    )
}

/// The body of a request of 2026-07-28.
fn body(method: &str, mut params: Value) -> Value {
    if params["_meta"].is_null() {
        params["_meta"] = json!({});
    }
    params["_meta"]["io.modelcontextprotocol/protocolVersion"] = NEW.into();
    params["_meta"]["io.modelcontextprotocol/clientCapabilities"] = json!({});
    json!({ "jsonrpc": "2.0", "id": "x", "method": method, "params": params })
}

/// A whole request of 2026-07-28; `more` headers replace or join its own,
/// and an empty one takes its header away.
fn new(method: &str, params: Value, more: &[(&str, &str)]) -> Request {
    let body = body(method, params);
    let name = body["params"]["name"].as_str().unwrap_or("").to_owned();
    let mut headers = vec![
        ("MCP-Protocol-Version", NEW),
        ("Mcp-Method", method),
        ("Mcp-Name", &name),
    ];
    headers.retain(|h| !more.iter().any(|m| m.0 == h.0));
    headers.extend(more);
    http("POST", &headers, &body.to_string())
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap()
}

#[test]
fn a_client_with_a_handshake() {
    giong::block_on(async {
        let app = app();
        for (asked, answered) in [
            ("2025-11-25", "2025-11-25"),
            ("2025-06-18", "2025-06-18"),
            ("2025-03-26", "2025-03-26"),
            ("2024-11-05", "2025-11-25"),
        ] {
            let params = json!({ "protocolVersion": asked, "capabilities": {},
                                 "clientInfo": { "name": "t", "version": "0" } });
            let message =
                json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": params });
            let (status, answer) = ask(&app, http("POST", &[], &message.to_string())).await;
            assert_eq!(status, 200);
            assert_eq!(
                answer,
                json!({ "jsonrpc": "2.0", "id": 0, "result": {
                    "protocolVersion": answered,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": "tests", "version": "1.2.3" },
                    "instructions": "add first",
                } })
            );
        }

        let ready = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        assert_eq!(
            ask(&app, http("POST", &[], ready)).await,
            (202, Value::Null)
        );
        let (_, answer) = ask(&app, old("ping", json!({}))).await;
        assert_eq!(answer["result"], json!({}));

        let params = json!({ "name": "add", "arguments": { "a": 2, "b": 3 } });
        let (status, answer) = ask(&app, old("tools/call", params)).await;
        assert_eq!(status, 200);
        assert_eq!(
            answer["result"],
            json!({
                "content": [{ "type": "text", "text": "{\"sum\":5}" }],
                "structuredContent": { "sum": 5 },
                "isError": false,
            })
        );

        // An error of the protocol comes with status 200 and in the body.
        let (status, answer) = ask(&app, old("server/discover", json!({}))).await;
        assert_eq!((status, &answer["error"]["code"]), (200, &json!(-32601)));
        let (status, answer) = ask(&app, http("POST", &[], "{")).await;
        assert_eq!((status, &answer["error"]["code"]), (400, &json!(-32700)));
        assert_eq!(answer.get("id"), Some(&Value::Null));
    });
}

#[test]
fn a_client_without_a_handshake() {
    giong::block_on(async {
        let app = app();
        let info = json!({ "io.modelcontextprotocol/serverInfo":
                           { "name": "tests", "version": "1.2.3" } });
        let (status, answer) = ask(&app, new("server/discover", json!({}), &[])).await;
        assert_eq!(status, 200);
        assert_eq!(
            answer,
            json!({ "jsonrpc": "2.0", "id": "x", "result": {
                "supportedVersions": [NEW, "2025-11-25", "2025-06-18", "2025-03-26"],
                "capabilities": { "tools": { "listChanged": false } },
                "instructions": "add first",
                "ttlMs": 300000,
                "cacheScope": "public",
                "resultType": "complete",
                "_meta": info.clone(),
            } })
        );
        let params = json!({ "name": "add", "arguments": { "a": 2 } });
        let (status, answer) = ask(&app, new("tools/call", params, &[])).await;
        assert_eq!(status, 200);
        assert_eq!(answer["result"]["structuredContent"], json!({ "sum": 2 }));
        assert_eq!(answer["result"]["resultType"], "complete");
        assert_eq!(answer["result"]["_meta"], info);

        for method in ["ping", "initialize", "tools/unknown"] {
            let (status, answer) = ask(&app, new(method, json!({}), &[])).await;
            assert_eq!((status, &answer["error"]["code"]), (404, &json!(-32601)));
        }
    });
}

/// `subscriptions/listen` is acknowledged, and ends at once.
#[test]
fn listening() {
    giong::block_on(async {
        let app = app();
        let params = json!({ "notifications": { "toolsListChanged": true } });
        let mut response = app.handle(new("subscriptions/listen", params, &[])).await;
        assert_eq!(
            response.get_header("content-type"),
            Some("text/event-stream")
        );
        let body = response.take_body();
        let events = events(body.as_bytes());
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0]["method"],
            "notifications/subscriptions/acknowledged"
        );
        assert_eq!(
            events[0]["params"],
            json!({ "_meta": { "io.modelcontextprotocol/subscriptionId": "x" }, "notifications": {} })
        );
        assert_eq!(
            events[1]["result"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
            "x"
        );
        let (status, answer) = ask(&app, new("subscriptions/listen", json!({}), &[])).await;
        assert_eq!((status, &answer["error"]["code"]), (200, &json!(-32602)));
    });
}

fn events(body: &[u8]) -> Vec<Value> {
    std::str::from_utf8(body)
        .unwrap()
        .split_terminator("\n\n")
        .filter(|event| *event != ":")
        .map(|event| giong_json::parse(event.strip_prefix("data: ").unwrap()).unwrap())
        .collect()
}

#[test]
fn what_a_tool_is_listed_as() {
    giong::block_on(async {
        let (_, answer) = ask(&app(), old("tools/list", json!({}))).await;
        let tools = answer["result"]["tools"].as_array().unwrap();
        assert_eq!(
            tools[0],
            json!({
                "name": "add",
                "title": "Add",
                "description": "Adds two whole numbers",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "a": { "type": "integer" },
                        "b": { "type": "integer", "description": "The second, 0 if left out" },
                    },
                    "required": ["a"],
                    "additionalProperties": false,
                },
                "outputSchema": {
                    "type": "object",
                    "properties": { "sum": { "type": "integer" } },
                    "required": ["sum"],
                },
                "annotations": { "readOnlyHint": true, "idempotentHint": true },
            })
        );
        assert_eq!(
            tools[1]["inputSchema"]["properties"]["region"],
            json!({ "type": "string", "x-mcp-header": "Region" })
        );
        assert_eq!(
            tools[2]["inputSchema"],
            json!({ "type": "object", "additionalProperties": false })
        );
    });
}

/// What the model reads when it calls wrongly, or when the tool fails.
#[test]
fn errors_the_model_reads() {
    giong::block_on(async {
        let app = app();
        for (name, args, expected) in [
            ("add", json!({}), "GIONG-E4501: `a` is missing"),
            (
                "add",
                json!({ "a": "2" }),
                "GIONG-E4501: `a`: invalid type: string",
            ),
            (
                "query",
                json!({ "region": "eu", "limti": 3 }),
                "GIONG-E4501: unknown argument `limti`: did you mean `limit`?",
            ),
            (
                "secret",
                json!({ "x": 1 }),
                "GIONG-E4501: unknown argument `x`",
            ),
            (
                "add",
                json!({ "a": i64::MAX, "b": 1 }),
                "too_large: the sum does not fit in 64 bits",
            ),
            (
                "secret",
                json!({}),
                "GIONG-E4502: the call failed; the server's log says why",
            ),
            (
                "panics",
                json!({}),
                "GIONG-E4502: the call failed; the server's log says why",
            ),
            (
                "lies",
                json!({}),
                "GIONG-E4503: the tool's answer is not what it declares; the server's log says why",
            ),
        ] {
            let params = json!({ "name": name, "arguments": args });
            let (status, answer) = ask(&app, old("tools/call", params)).await;
            let result = &answer["result"];
            assert_eq!(
                (status, &result["isError"]),
                (200, &json!(true)),
                "{answer}"
            );
            assert!(text(result).starts_with(expected), "{answer}");
            assert!(result.get("structuredContent").is_none());
        }
        // Not a call of a tool at all.
        for (params, expected) in [
            (json!({}), "name is missing"),
            (
                json!({ "name": "ad" }),
                "unknown tool: ad; did you mean add?",
            ),
            (
                json!({ "name": "add", "arguments": [1] }),
                "arguments must be",
            ),
        ] {
            let (_, answer) = ask(&app, old("tools/call", params)).await;
            assert_eq!(answer["error"]["code"], -32602);
            let message = answer["error"]["message"].as_str().unwrap();
            assert!(message.starts_with(expected), "{message}");
        }
        // Clients that write null for what they leave out are understood.
        let null = json!({ "name": "large", "arguments": null });
        let (_, answer) = ask(&app, old("tools/call", null)).await;
        let message = answer["error"]["message"].as_str().unwrap();
        assert!(message.starts_with("GIONG-E4504: "), "{message}");
        assert_eq!(answer["id"], 1);
    });
}

/// A proxy routes on the headers and the server acts on the body, so they
/// must say the same.
#[test]
fn headers_say_what_the_body_says() {
    giong::block_on(async {
        let queries = Rc::new(Cell::new(0));
        let app = mcp().build(State {
            queries: queries.clone(),
        });
        let args = |region: &str| json!({ "name": "query", "arguments": { "region": region, "limit": 10, "exact": true } });
        let region = ("Mcp-Param-Region", "eu");
        let limit = ("Mcp-Param-Limit", "10");
        let exact = ("Mcp-Param-Exact", "true");
        let good = [region, limit, exact];
        let (status, answer) = ask(&app, new("tools/call", args("eu"), &good)).await;
        assert_eq!(status, 200);
        assert_eq!(text(&answer["result"]), "nobody eu Some(10) true");

        // Text no header carries is sent in base64.
        let hue = [("Mcp-Param-Region", "=?base64?SHXhur8=?="), limit, exact];
        let (status, _) = ask(&app, new("tools/call", args("Huế"), &hue)).await;
        assert_eq!(status, 200);
        assert_eq!(queries.get(), 2);

        let without = |name: &'static str| (name, "");
        let bad: &[&[(&str, &str)]] = &[
            &[without("Mcp-Method"), region, limit, exact],
            &[("Mcp-Method", "tools/list"), region, limit, exact],
            &[without("Mcp-Name"), region, limit, exact],
            &[("Mcp-Name", "add"), region, limit, exact],
            &[
                ("Mcp-Name", "query"),
                ("Mcp-Name", "add"),
                region,
                limit,
                exact,
            ],
            &[limit, exact],
            &[("Mcp-Param-Region", "us"), limit, exact],
            &[("Mcp-Param-Region", "=?base64?dXM=?="), limit, exact],
            &[region, ("Mcp-Param-Limit", "11"), exact],
            &[region, limit, ("Mcp-Param-Exact", "false")],
            &[without("MCP-Protocol-Version"), region, limit, exact],
            &[("MCP-Protocol-Version", "2025-11-25"), region, limit, exact],
        ];
        for headers in bad {
            let (status, answer) = ask(&app, new("tools/call", args("eu"), headers)).await;
            assert_eq!(
                (status, &answer["error"]["code"], &answer["id"]),
                (400, &json!(-32020), &json!("x")),
                "{headers:?} {answer}"
            );
        }
        // A header for an argument that is not there.
        let params = json!({ "name": "query", "arguments": { "region": "eu" } });
        let (status, _) = ask(&app, new("tools/call", params, &[region, limit])).await;
        assert_eq!(status, 400);
        assert_eq!(queries.get(), 2, "refused, and it ran");

        // So must the header of a notification, if it has one.
        let news = r#"{"jsonrpc":"2.0","method":"notifications/x"}"#;
        for (said, expected) in [("notifications/x", 202), ("", 202), ("tools/call", 400)] {
            let headers = [("MCP-Protocol-Version", NEW), ("Mcp-Method", said)];
            let (status, answer) = ask(&app, http("POST", &headers, news)).await;
            assert_eq!(status, expected, "{said}");
            let code = &answer["error"]["code"];
            assert_eq!(*code == -32020, expected == 400, "{answer}");
        }
    });
}

#[test]
fn versions() {
    giong::block_on(async {
        let app = app();
        let message = body("tools/list", json!({}))
            .to_string()
            .replace(NEW, "2027-01-01");
        let headers = [
            ("MCP-Protocol-Version", "2027-01-01"),
            ("Mcp-Method", "tools/list"),
        ];
        let (status, answer) = ask(&app, http("POST", &headers, &message)).await;
        assert_eq!((status, &answer["error"]["code"]), (400, &json!(-32022)));
        assert_eq!(answer["error"]["data"]["requested"], "2027-01-01");
        assert_eq!(answer["error"]["data"]["supported"][0], NEW);

        // The new version needs both of its fields in every request.
        for missing in ["protocolVersion", "clientCapabilities"] {
            let mut message = body("tools/list", json!({}));
            let meta = message["params"]["_meta"].as_object_mut().unwrap();
            meta.remove(format!("io.modelcontextprotocol/{missing}").as_str());
            let headers = [("MCP-Protocol-Version", NEW), ("Mcp-Method", "tools/list")];
            let (status, answer) = ask(&app, http("POST", &headers, &message.to_string())).await;
            assert_eq!((status, &answer["error"]["code"]), (400, &json!(-32602)));
        }
    });
}

#[test]
fn batches_are_for_the_version_that_has_them() {
    giong::block_on(async {
        let app = app();
        let batch = json!([
            { "jsonrpc": "2.0", "id": 1, "method": "ping" },
            { "jsonrpc": "2.0", "method": "notifications/initialized" },
            { "jsonrpc": "1.0", "id": 2, "method": "ping" },
            { "jsonrpc": "2.0", "id": 3, "method": "tools/call",
              "params": { "name": "add", "arguments": { "a": 1 } } },
        ])
        .to_string();
        let version = [("MCP-Protocol-Version", "2025-03-26")];
        let (status, answer) = ask(&app, http("POST", &version, &batch)).await;
        assert_eq!(status, 200);
        let ids: Vec<&Value> = answer
            .as_array()
            .unwrap()
            .iter()
            .map(|a| &a["id"])
            .collect();
        assert_eq!(ids, [&json!(1), &json!(2), &json!(3)]);
        assert_eq!(answer[1]["error"]["code"], -32600);

        for (version, message) in [
            ("2025-06-18", batch.clone()),
            (NEW, batch),
            ("2025-03-26", "[]".to_owned()),
            ("2025-03-26", format!("[{}1]", "1,".repeat(32))),
        ] {
            let headers = [("MCP-Protocol-Version", version)];
            let (status, answer) = ask(&app, http("POST", &headers, &message)).await;
            assert_eq!((status, &answer["error"]["code"]), (400, &json!(-32600)));
        }

        // Each answer has room, both together have not.
        let half = |_: Call<()>, _: ()| async { Ok(Output::text("x".repeat(5 << 19))) };
        let app = Mcp::new("t", "0")
            .tool(Tool::new("half", ""), half)
            .build(());
        let one = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": { "name": "half" } });
        let ask = |batch: Value| app.handle(http("POST", &[], &batch.to_string()));
        let (_, answer) = read(ask(json!([one.clone()])).await);
        assert_eq!(answer[0]["result"]["isError"], false);
        let (_, answer) = read(ask(json!([one.clone(), one])).await);
        assert_eq!(answer["error"]["code"], -32600);
        let why = answer["error"]["message"].as_str().unwrap();
        assert!(why.contains("too large together"), "{why}");
    });
}

/// A web page must not reach the server through its user's browser.
#[test]
fn who_may_ask() {
    giong::block_on(async {
        let strict = app();
        let open = mcp()
            .allow_host("mcp.example.com")
            .allow_host("fd00::1")
            .allow_origin("https://app.example.com")
            .build(State::default());
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let from = |host, origin| http("POST", &[("Host", host), ("Origin", origin)], ping);
        for (app, host, origin, expected) in [
            (&strict, "localhost:80", "", 200),
            (&strict, "[::1]:80", "", 200),
            (&strict, "127.0.0.1", "http://localhost:3000", 200),
            (&strict, "evil.example", "", 403),
            (&strict, "localhost", "https://evil.example", 403),
            (&strict, "localhost", "null", 403),
            (&strict, "localhost", "https://app.example.com", 403),
            (&open, "mcp.example.com:80", "", 200),
            (&open, "MCP.example.com", "https://app.example.com", 200),
            (&open, "mcp.example.com", "http://app.example.com", 403),
            (&open, "[FD00::1]:80", "", 200),
            (&open, "example.com", "", 403),
        ] {
            let (status, _) = ask(app, from(host, origin)).await;
            assert_eq!(status, expected, "{host} {origin}");
        }

        // A listener on `[::]` has the clients of 127.0.0.1 under another
        // address, and one from elsewhere may use any name.
        for (peer, expected) in [
            ("[::1]:9", 403),
            ("[::ffff:127.0.0.1]:9", 403),
            ("[::ffff:10.0.0.7]:9", 200),
            ("10.0.0.7:9", 200),
        ] {
            let request = from("evil.example", "").with_peer_addr(peer.parse().unwrap());
            assert_eq!(ask(&strict, request).await.0, expected, "{peer}");
        }
        // A page on its user's machine is not one on the server's.
        let page = from("mcp.example.com", "http://localhost:3000");
        let page = page.with_peer_addr("10.0.0.7:9".parse().unwrap());
        assert_eq!(ask(&strict, page).await.0, 403);

        let mut response = strict.handle(http("GET", &[], "")).await;
        assert_eq!(response.status(), 405);
        assert_eq!(response.get_header("allow"), Some("POST"));
        assert!(giong_json::parse_bytes(response.take_body().as_bytes()).is_ok());
        // A form, which a page may send anywhere without asking.
        let form = [("Content-Type", "text/plain")];
        assert_eq!(ask(&strict, http("POST", &form, ping)).await.0, 415);
    });
}

#[test]
fn the_caller_the_service_checked() {
    giong::block_on(async {
        let app = Mcp::new("t", "0")
            .tool(
                Tool::new("who", "Who calls"),
                |call: Call<()>, _: ()| async move {
                    let caller = call.caller().ok_or_else(|| Error::new("nobody", ""))?;
                    let role = caller.data::<&str>().copied();
                    assert!(caller.data::<u8>().is_none());
                    Ok(Output::text(format!("{} {role:?}", caller.id())))
                },
            )
            .build(());
        let request = || old("tools/call", json!({ "name": "who" }));
        let caller = Caller::new("user-7").with("admin");
        assert!(!format!("{caller:?}").contains("admin"));
        let (_, answer) = read(app.handle_for(request(), caller).await);
        assert_eq!(text(&answer["result"]), "user-7 Some(\"admin\")");
        let (_, answer) = read(app.handle(request()).await);
        assert_eq!(answer["result"]["isError"], true);
    });
}

/// A panic before there is a future to run fails the call like any other.
#[test]
fn panics_before_the_handler_runs() {
    struct Picky;
    impl<'de> Deserialize<'de> for Picky {
        fn deserialize<D: serde::Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
            #[derive(Deserialize)]
            struct Fields {
                n: u8,
            }
            let Fields { n } = Fields::deserialize(from)?;
            assert_ne!(n, 13, "unlucky");
            Ok(Self)
        }
    }
    giong::block_on(async {
        let app = Mcp::new("t", "0")
            .tool(
                Tool::new("closure", ""),
                |_: Call<()>, _: ()| -> std::future::Ready<Result<Output, Error>> {
                    panic!("no future")
                },
            )
            .tool(Tool::new("picky", ""), |_, _: Picky| async {
                Ok(Output::text("fine"))
            })
            .build(());
        for (name, args, expected) in [
            ("closure", json!({}), "GIONG-E4502: "),
            ("picky", json!({ "n": 13 }), "GIONG-E4502: "),
            ("picky", json!({ "n": 7 }), "fine"),
        ] {
            let params = json!({ "name": name, "arguments": args });
            let (_, answer) = read(app.handle(old("tools/call", params)).await);
            let said = text(&answer["result"]);
            assert!(said.starts_with(expected), "{said}");
        }
    });
}

/// Counts the futures of a tool that are alive.
struct Alive(Rc<Cell<i32>>, Option<giong::sync::oneshot::Sender<()>>);

impl Drop for Alive {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
        if let Some(gone) = self.1.take() {
            let _ = gone.send(());
        }
    }
}

/// Progress comes while the tool works; a client that leaves ends the work.
#[test]
fn progress_and_a_client_that_leaves() {
    giong::block_on(async {
        let alive = Rc::new(Cell::new(0));
        let (tell, gone) = giong::sync::oneshot::channel();
        let tell = Rc::new(Cell::new(Some(tell)));
        let count = alive.clone();
        let app = Mcp::new("t", "0")
            .tool(
                Tool::new("steps", "Works"),
                |call: Call<()>, _: ()| async move {
                    call.progress(1.0, Some(3.0), "one").await;
                    call.progress(1.0, Some(3.0), "again").await;
                    call.progress(f64::NAN, None, "").await;
                    call.progress(3.0, None, "").await;
                    Ok(Output::text("done"))
                },
            )
            .tool(
                Tool::new("waits", "Never ends"),
                move |call: Call<()>, _: ()| {
                    count.set(count.get() + 1);
                    let alive = Alive(count.clone(), tell.take());
                    async move {
                        let _alive = alive;
                        call.progress(1.0, None, "started").await;
                        std::future::pending().await
                    }
                },
            )
            .build(());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = giong::spawn(async move { Server::new().serve(listener, app).await });
        // HTTP/2 tells at once that a client left a request.
        let client = Client::builder().http2_prior_knowledge(true).build();
        let call = |name: &str, accept: &str| {
            let params = json!({ "name": name, "_meta": { "progressToken": 7 } });
            client
                .post(&url)
                .json(body("tools/call", params).to_string())
                .header("MCP-Protocol-Version", NEW)
                .header("Mcp-Method", "tools/call")
                .header("Mcp-Name", name)
                .header("Accept", accept)
        };

        let both = "application/json, text/event-stream";
        let response = call("steps", both).send().await.unwrap();
        assert_eq!(response.header("content-type"), Some("text/event-stream"));
        let events = events(response.body());
        let progress = |params| json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": params });
        assert_eq!(events.len(), 3, "{events:?}");
        assert_eq!(
            events[0],
            progress(
                json!({ "progressToken": 7, "progress": 1.0, "total": 3.0, "message": "one" })
            )
        );
        assert_eq!(
            events[1],
            progress(json!({ "progressToken": 7, "progress": 3.0 }))
        );
        assert_eq!(text(&events[2]["result"]), "done");

        // One that reads no event streams gets the answer alone.
        let response = call("steps", "application/json").send().await.unwrap();
        assert_eq!(response.header("content-type"), Some("application/json"));

        let mut response = call("waits", both).send_streaming().await.unwrap();
        assert!(response.chunk().await.unwrap().is_some());
        assert_eq!(alive.get(), 1);
        drop(response);
        let left = giong::time::timeout(Duration::from_secs(30), gone).await;
        left.expect("the tool goes on without a client").unwrap();
        assert_eq!(alive.get(), 0);
        server.abort();
    });
}

/// Tasks of a handler tell of its progress side by side, and one that goes on
/// after the answer holds nothing up.
#[test]
fn progress_from_other_tasks() {
    giong::block_on(async {
        let stop = Rc::new(Cell::new(false));
        let stopped = stop.clone();
        let app = Mcp::new("t", "0")
            .tool(
                Tool::new("two", "Two tasks"),
                |call: Call<()>, _: ()| async move {
                    let (call, done) = (Rc::new(call), Rc::new(Cell::new(0)));
                    let tasks = [(); 2].map(|()| {
                        let (call, done) = (call.clone(), done.clone());
                        giong::spawn(async move {
                            for _ in 0..50 {
                                done.set(done.get() + 1);
                                call.progress(done.get().into(), None, "").await;
                            }
                        })
                    });
                    for task in tasks {
                        task.await.unwrap();
                    }
                    Ok(Output::text("done"))
                },
            )
            .tool(
                Tool::new("outlived", "Answers before its task ends"),
                move |call: Call<()>, _: ()| {
                    let stopped = stopped.clone();
                    async move {
                        giong::spawn(async move {
                            let mut done = 0.0;
                            while !stopped.get() {
                                done += 1.0;
                                call.progress(done, None, "").await;
                                giong::yield_now().await;
                            }
                        });
                        giong::yield_now().await;
                        Ok(Output::text("done"))
                    }
                },
            )
            .build(());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = giong::spawn(async move { Server::new().serve(listener, app).await });
        let client = Client::new();
        let call = |name: &str| {
            let params = json!({ "name": name, "_meta": { "progressToken": 7 } });
            let request = client
                .post(&url)
                .json(body("tools/call", params).to_string())
                .header("MCP-Protocol-Version", NEW)
                .header("Mcp-Method", "tools/call")
                .header("Mcp-Name", name);
            async move {
                let response = giong::time::timeout(Duration::from_secs(20), request.send()).await;
                let response = response.expect("the answer does not come").unwrap();
                events(response.body())
            }
        };
        let two = call("two").await;
        assert_eq!(two.len(), 101);
        assert_eq!(text(&two[100]["result"]), "done");
        let outlived = call("outlived").await;
        assert_eq!(text(&outlived[outlived.len() - 1]["result"]), "done");
        let answers = outlived.iter().filter(|e| e.get("result").is_some());
        assert_eq!(answers.count(), 1);
        stop.set(true);
        server.abort();
    });
}

fn refused(declare: impl FnOnce() + std::panic::UnwindSafe) -> String {
    let payload = std::panic::catch_unwind(declare).expect_err("declared");
    *payload.downcast::<String>().unwrap()
}

/// What cannot be served is refused while the server is built.
#[test]
fn declarations_that_cannot_be() {
    fn text() -> std::future::Ready<Result<Output, Error>> {
        std::future::ready(Ok(Output::text("")))
    }
    #[derive(Deserialize)]
    #[allow(dead_code)]
    struct Tags {
        tags: Vec<Add>,
        ratio: f64,
        a: String,
        b: String,
    }
    fn add(tool: Tool) {
        let _ = Mcp::<()>::new("t", "0").tool(tool, |_, _: Tags| text());
    }
    let tool = || Tool::new("t", "");
    let cases: [(String, &str); 11] = [
        (refused(|| drop(Tool::new("a b", ""))), "is not a tool name"),
        (
            refused(|| {
                let two = |_, _: ()| text();
                let _ = Mcp::<()>::new("t", "0")
                    .tool(Tool::new("a", ""), two)
                    .tool(Tool::new("a", ""), two);
            }),
            "two tools are named a",
        ),
        (
            refused(|| drop(Mcp::<()>::new("t", "0").tool(Tool::new("a", ""), |_, _: u8| text()))),
            "no names a schema could list",
        ),
        (
            refused(|| add(tool().arg("tag", ""))),
            "has no argument tag; it has tags",
        ),
        (
            refused(|| add(tool().arg_header("tags.a", "A"))),
            "inside a list",
        ),
        (
            refused(|| add(tool().arg_header("ratio", "R"))),
            "no string",
        ),
        (
            refused(|| add(tool().arg_header("a", "X").arg_header("b", "x"))),
            "for two arguments",
        ),
        (
            refused(|| add(tool().arg_header("a", "X Y"))),
            "is not a header name",
        ),
        (refused(|| add(tool().returns::<u8>())), "not a struct"),
        (
            refused(|| drop(Mcp::<()>::new("t", "0").allow_host("http://a"))),
            "is not a host",
        ),
        (
            refused(|| drop(Mcp::<()>::new("t", "0").allow_origin("a.example"))),
            "is not an origin",
        ),
    ];
    for (panic, expected) in cases {
        assert!(panic.contains("GIONG-E4500"), "{panic}");
        assert!(panic.contains(expected), "{panic}");
    }
}
