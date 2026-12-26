//! Prompts, resources and the news of them, over HTTP.

mod common;

use std::future::{ready, Ready};
use std::sync::LazyLock;
use std::time::Duration;

use giong::net::TcpListener;
use giong_http::client::{Client, StreamingResponse};
use giong_http::Server;
use giong_json::{json, Value};
use giong_mcp_server::{
    App, Call, Contents, Error, Mcp, Messages, Output, Prompt, Resource, Template, Tool, Updates,
};
use serde::de::{Deserializer, EnumAccess, VariantAccess, Visitor};
use serde::Deserialize;

use common::{ask, body, events, http, new, old, refused, NEW};

#[derive(Deserialize)]
struct Review {
    commit: String,
    #[serde(default)]
    depth: Depth,
    lines: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Depth {
    #[default]
    Quick,
    Thorough,
    Total,
}

#[derive(Deserialize)]
struct Order {
    id: u64,
}

#[derive(Deserialize)]
struct File {
    path: String,
    kind: Depth,
}

async fn review(_: Call<()>, args: Review) -> Result<Messages, Error> {
    if args.commit == "gone" {
        return Err(Error::not_found("no such commit"));
    }
    let asked = format!("{} {:?} {:?}", args.commit, args.depth, args.lines);
    Ok(Messages::user(Output::text(asked))
        .and_assistant(Output::embed(
            "shop://terms",
            Contents::text("# Terms").mime("text/markdown"),
        ))
        .and_user(Output::text("one").and(Output::link("shop://logo", "logo"))))
}

async fn order(_: Call<()>, Order { id }: Order) -> Result<Contents, Error> {
    match id {
        7 => Ok(Contents::text("{}")),
        8 => Err(Error::new("sealed", "it is not to be read")),
        9 => Err(std::io::Error::other("the database is away").into()),
        _ => Err(Error::not_found(format!("no order {id}"))),
    }
}

fn mcp() -> Mcp<()> {
    Mcp::new("shop", "1.0.0")
        .prompt(
            Prompt::new("review", "Reviews a change").arg("commit", "The commit"),
            review,
        )
        .prompt(Prompt::new("panics", "Panics"), |_, _: ()| async {
            panic!("at the disco")
        })
        .resource(
            Resource::new("shop://terms", "terms")
                .description("Of sale")
                .mime("text/markdown")
                .cache_public(Duration::from_secs(60)),
            |_| async { Ok(Contents::text("# Terms")) },
        )
        .resource(Resource::new("shop://logo", "logo"), |_| async {
            Ok(Contents::bytes(b"\x89PNG").mime("image/png"))
        })
        .template(
            Template::new("shop://orders/{id}", "order")
                .mime("application/json")
                .cache_private(Duration::from_millis(1500)),
            order,
        )
        // After the one above, which it overlaps, and before the exact ones.
        .template(
            Template::new("shop://{kind}/{+path}", "file"),
            |_, File { path, kind }| async move { Ok(Contents::text(format!("{kind:?} {path}"))) },
        )
}

/// The result, or the error, of a request of 2025.
async fn old_answer(app: &App<()>, method: &str, params: Value) -> Value {
    let (status, mut answer) = ask(app, old(method, params)).await;
    assert_eq!(status, 200);
    let error = answer["error"].take();
    match error.is_null() {
        true => answer["result"].take(),
        false => error,
    }
}

#[test]
fn what_is_listed() {
    giong::block_on(async {
        let app = mcp().build(());
        let prompts = json!([
            { "name": "review", "description": "Reviews a change", "arguments": [
                { "name": "commit", "required": true, "description": "The commit" },
                { "name": "depth", "required": false },
                { "name": "lines", "required": false },
            ] },
            { "name": "panics", "description": "Panics", "arguments": [] },
        ]);
        let resources = json!([
            { "name": "terms", "uri": "shop://terms", "description": "Of sale",
              "mimeType": "text/markdown" },
            { "name": "logo", "uri": "shop://logo" },
        ]);
        let templates = json!([
            { "name": "order", "uriTemplate": "shop://orders/{id}",
              "mimeType": "application/json" },
            { "name": "file", "uriTemplate": "shop://{kind}/{+path}" },
        ]);
        for (method, key, expected) in [
            ("prompts/list", "prompts", prompts),
            ("resources/list", "resources", resources),
            ("resources/templates/list", "resourceTemplates", templates),
        ] {
            let answer = old_answer(&app, method, json!({})).await;
            let mut whole = json!({});
            whole[key] = expected.clone();
            assert_eq!(answer, whole);
            let (_, answer) = ask(&app, new(method, json!({}), &[])).await;
            assert_eq!(answer["result"][key], expected);
            assert_eq!(answer["result"]["cacheScope"], "public");
        }
    });
}

/// A server says what it has, and knows no methods for what it has not.
#[test]
fn what_a_server_can() {
    giong::block_on(async {
        let updates = Updates::new();
        let lists = json!({ "listChanged": false });
        let still = json!({ "listChanged": false, "subscribe": false });
        let heard = json!({ "listChanged": false, "subscribe": true });
        for (mcp, before, now) in [
            (Mcp::new("t", "0"), json!({}), json!({})),
            (
                mcp(),
                json!({ "prompts": lists.clone(), "resources": still.clone(), "completions": {} }),
                json!({ "prompts": lists, "resources": still.clone(), "completions": {} }),
            ),
            (
                Mcp::new("t", "0")
                    .resource(Resource::new("a:b", "b"), |_| ready(Ok(Contents::text(""))))
                    .updates(&updates),
                json!({ "resources": still }),
                json!({ "resources": heard }),
            ),
        ] {
            let app = mcp.build(());
            let answer = old_answer(&app, "initialize", json!({})).await;
            assert_eq!(answer["capabilities"], before);
            let (_, answer) = ask(&app, new("server/discover", json!({}), &[])).await;
            assert_eq!(answer["result"]["capabilities"], now);
        }
        let app = Mcp::new("t", "0").build(());
        for method in [
            "prompts/list",
            "prompts/get",
            "resources/list",
            "resources/templates/list",
            "resources/read",
            "completion/complete",
        ] {
            let answer = old_answer(&app, method, json!({})).await;
            assert_eq!(answer["code"], -32601, "{method}");
        }
    });
}

#[test]
fn prompts() {
    giong::block_on(async {
        let app = mcp().build(());
        let get = |name: &str, arguments: Value| {
            let params = json!({ "name": name, "arguments": arguments });
            old_answer(&app, "prompts/get", params)
        };
        let arguments = json!({ "commit": "abc", "depth": "thorough", "lines": "12" });
        let expected = json!({ "description": "Reviews a change", "messages": [
            { "role": "user", "content": { "type": "text", "text": "abc Thorough Some(12)" } },
            { "role": "assistant", "content": { "type": "resource", "resource": {
                "uri": "shop://terms", "mimeType": "text/markdown", "text": "# Terms" } } },
            { "role": "user", "content": { "type": "text", "text": "one" } },
            { "role": "user", "content":
                { "type": "resource_link", "uri": "shop://logo", "name": "logo" } },
        ] });
        assert_eq!(get("review", arguments).await, expected);

        for (name, arguments, code, says) in [
            (
                "reviews",
                json!({}),
                -32602,
                "unknown prompt: reviews; did you mean review?",
            ),
            (
                "review",
                json!({}),
                -32602,
                "GIONG-E4501: `commit` is missing",
            ),
            (
                "review",
                json!({ "commit": "a", "lines": "x" }),
                -32602,
                "GIONG-E4501: `lines`: invalid type: string \"x\", expected u32",
            ),
            (
                "review",
                json!({ "commit": "a", "lines": 1 }),
                -32602,
                "lines: a prompt's arguments are strings",
            ),
            ("review", json!([]), -32602, "arguments must be an object"),
            (
                "review",
                json!({ "commit": "gone" }),
                -32602,
                "not_found: no such commit",
            ),
            (
                "panics",
                json!({}),
                -32603,
                "GIONG-E4502: the call failed; the server's log says why",
            ),
            (
                "panics",
                json!({ "x": "" }),
                -32602,
                "GIONG-E4501: unknown argument `x`: there are none",
            ),
        ] {
            let error = get(name, arguments).await;
            assert_eq!(error, json!({ "code": code, "message": says }));
        }

        // The name is in a header, as a tool's is.
        let params = || json!({ "name": "review", "arguments": { "commit": "a" } });
        let (status, answer) = ask(&app, new("prompts/get", params(), &[])).await;
        assert_eq!(
            (status, &answer["result"]["resultType"]),
            (200, &json!("complete"))
        );
        let other = [("Mcp-Name", "panics")];
        let (status, answer) = ask(&app, new("prompts/get", params(), &other)).await;
        assert_eq!((status, &answer["error"]["code"]), (400, &json!(-32020)));
    });
}

#[test]
fn resources() {
    giong::block_on(async {
        let app = mcp().build(());
        for (uri, contents, ttl, scope) in [
            (
                "shop://terms",
                json!({ "mimeType": "text/markdown", "text": "# Terms" }),
                60_000,
                "public",
            ),
            (
                "shop://logo",
                json!({ "mimeType": "image/png", "blob": "iVBORw==" }),
                0,
                "private",
            ),
            (
                "shop://orders/7",
                json!({ "mimeType": "application/json", "text": "{}" }),
                1500,
                "private",
            ),
            (
                "shop://quick/a%20b/c",
                json!({ "text": "Quick a b/c" }),
                0,
                "private",
            ),
        ] {
            let mut contents = contents;
            contents["uri"] = uri.into();
            let answer = old_answer(&app, "resources/read", json!({ "uri": uri })).await;
            assert_eq!(answer, json!({ "contents": [contents.clone()] }));
            let (status, answer) =
                ask(&app, new("resources/read", json!({ "uri": uri }), &[])).await;
            let result = &answer["result"];
            assert_eq!((status, &result["contents"]), (200, &json!([contents])));
            assert_eq!(
                (&result["ttlMs"], &result["cacheScope"]),
                (&json!(ttl), &json!(scope))
            );
        }

        for (uri, why) in [
            ("shop://nothing", ""),
            ("shop://quick/../secret", ""),
            ("shop://orders/5", " (no order 5)"),
            (
                "shop://orders/x",
                " (GIONG-E4501: `id`: invalid type: string \"x\", expected u64)",
            ),
        ] {
            let error = |code: i32| {
                json!({ "code": code, "message": format!("resource not found: {uri}{why}"),
                        "data": { "uri": uri } })
            };
            let answer = old_answer(&app, "resources/read", json!({ "uri": uri })).await;
            assert_eq!(answer, error(-32002));
            let (_, answer) = ask(&app, new("resources/read", json!({ "uri": uri }), &[])).await;
            assert_eq!(answer["error"], error(-32602));
        }
        for (params, code, says) in [
            (json!({}), -32602, "uri is missing or not a string"),
            (
                json!({ "uri": "shop://orders/8" }),
                -32602,
                "sealed: it is not to be read",
            ),
            (
                json!({ "uri": "shop://orders/9" }),
                -32603,
                "GIONG-E4502: the call failed; the server's log says why",
            ),
        ] {
            let error = old_answer(&app, "resources/read", params).await;
            assert_eq!(error, json!({ "code": code, "message": says }));
        }
    });
}

/// A proxy that lets a client read by the header must see the same URI.
#[test]
fn the_uri_in_the_header() {
    giong::block_on(async {
        let app = mcp().build(());
        for (said, expected) in [
            ("shop://orders/7", (200, Value::Null)),
            ("shop://terms", (400, json!(-32020))),
            ("", (400, json!(-32020))),
        ] {
            let params = json!({ "uri": "shop://orders/7" });
            let request = new("resources/read", params, &[("Mcp-Name", said)]);
            let (status, answer) = ask(&app, request).await;
            let code = answer
                .get("error")
                .map_or(Value::Null, |e| e["code"].clone());
            assert_eq!((status, code), expected, "{said}");
        }
    });
}

#[test]
fn what_a_resource_says_of_itself() {
    giong::block_on(async {
        let app = Mcp::new("t", "0")
            .template(Template::new("a://{id}", ""), order)
            .resource(
                // It fits the template too, and is not the template's.
                Resource::new("a://8", "")
                    .mime("text/markdown")
                    .cache_public(Duration::MAX),
                |_| async { Ok(Contents::text("eight").mime("text/plain")) },
            )
            .build(());
        let request = new("resources/read", json!({ "uri": "a://8" }), &[]);
        let (_, answer) = ask(&app, request).await;
        let result = &answer["result"];
        assert_eq!(
            result["contents"],
            json!([{ "uri": "a://8", "mimeType": "text/plain", "text": "eight" }])
        );
        // The largest whole number JavaScript reads exactly.
        assert_eq!(result["ttlMs"], 9_007_199_254_740_991_i64);
    });
}

#[test]
fn suggestions() {
    giong::block_on(async {
        let app = mcp().build(());
        let prompt = json!({ "type": "ref/prompt", "name": "review" });
        let file = json!({ "type": "ref/resource", "uri": "shop://{kind}/{+path}" });
        let terms = json!({ "type": "ref/resource", "uri": "shop://terms" });
        for (of, name, typed, values) in [
            (&prompt, "depth", "", json!(["quick", "thorough", "total"])),
            (&prompt, "depth", "t", json!(["thorough", "total"])),
            (&prompt, "commit", "a", json!([])),
            (&prompt, "none", "", json!([])),
            (&file, "kind", "q", json!(["quick"])),
            (&terms, "kind", "", json!([])),
        ] {
            let params = json!({ "ref": of.clone(), "argument": { "name": name, "value": typed } });
            let answer = old_answer(&app, "completion/complete", params).await;
            let total = values.as_array().unwrap().len();
            let expected = json!({ "values": values, "total": total, "hasMore": false });
            assert_eq!(answer, json!({ "completion": expected }));
        }
        for of in [
            json!({ "type": "ref/prompt", "name": "x" }),
            json!({ "type": "ref/resource", "uri": "shop://x" }),
            json!({ "type": "ref/tool" }),
            json!({}),
        ] {
            let params = json!({ "ref": of, "argument": { "name": "a", "value": "" } });
            let error = old_answer(&app, "completion/complete", params).await;
            assert_eq!(error["code"], -32602);
        }
    });
}

/// A long list is cut, and says so.
#[test]
fn more_suggestions_than_are_sent() {
    /// One of 150 names.
    struct Many;
    impl<'de> Deserialize<'de> for Many {
        fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
            static NAMES: LazyLock<Vec<&str>> = LazyLock::new(|| {
                let name = |n| &*format!("n{n}").leak();
                (0..150).map(name).collect()
            });
            struct Named;
            impl<'de> Visitor<'de> for Named {
                type Value = Many;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a name")
                }
                fn visit_enum<A: EnumAccess<'de>>(self, from: A) -> Result<Many, A::Error> {
                    let (_, holds) = from.variant::<String>()?;
                    holds.unit_variant().map(|()| Many)
                }
            }
            from.deserialize_enum("Many", &NAMES, Named)
        }
    }
    #[derive(Deserialize)]
    #[allow(dead_code)]
    struct Args {
        name: Many,
    }
    giong::block_on(async {
        let app = Mcp::new("t", "0")
            .prompt(Prompt::new("p", ""), |_, _: Args| {
                ready(Ok(Messages::user(Output::text(""))))
            })
            .build(());
        for (typed, sent, total) in [("", 100, 150), ("n1", 61, 61)] {
            let params = json!({ "ref": { "type": "ref/prompt", "name": "p" },
                                 "argument": { "name": "name", "value": typed } });
            let answer = old_answer(&app, "completion/complete", params).await;
            let answer = &answer["completion"];
            assert_eq!(answer["values"].as_array().unwrap().len(), sent);
            assert_eq!(answer["total"], total);
            assert_eq!(answer["hasMore"], sent < total);
        }
    });
}

/// Serves `app`: the address, and a client for it.
fn serve(app: App<()>) -> (String, Client) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    giong::spawn(async move { Server::new().serve(listener, app).await });
    let client = Client::builder().http2_prior_knowledge(true).build();
    (url, client)
}

/// They tell of it as tools do.
#[test]
fn progress_of_prompts_and_resources() {
    giong::block_on(async {
        let (url, client) = serve(
            Mcp::new("t", "0")
                .prompt(Prompt::new("p", ""), |call: Call<()>, _: ()| async move {
                    call.progress(1.0, None, "").await;
                    Ok(Messages::user(Output::text("")))
                })
                .resource(Resource::new("a:b", ""), |call: Call<()>| async move {
                    call.progress(1.0, None, "").await;
                    Ok(Contents::text(""))
                })
                .build(()),
        );
        for (method, key, name, answer) in [
            ("prompts/get", "name", "p", "messages"),
            ("resources/read", "uri", "a:b", "contents"),
        ] {
            let mut params = json!({ "_meta": { "progressToken": 7 } });
            params[key] = name.into();
            let response = client
                .post(&url)
                .json(body(method, params).to_string())
                .header("MCP-Protocol-Version", NEW)
                .header("Mcp-Method", method)
                .header("Mcp-Name", name)
                .send()
                .await
                .unwrap();
            let events = events(response.body());
            assert_eq!(events.len(), 2, "{events:?}");
            assert_eq!(events[0]["params"]["progressToken"], 7);
            assert!(events[1]["result"][answer].is_array(), "{events:?}");
        }
    });
}

/// Without `Mcp::updates` there is no news, and the client is told so.
#[test]
fn listening_to_a_server_without_news() {
    giong::block_on(async {
        let (url, client) = serve(mcp().build(()));
        let params = json!({ "notifications": { "resourceSubscriptions": ["shop://terms"] } });
        let response = client
            .post(&url)
            .json(body("subscriptions/listen", params).to_string())
            .header("MCP-Protocol-Version", NEW)
            .header("Mcp-Method", "subscriptions/listen")
            .send()
            .await
            .unwrap();
        let events = events(response.body());
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0]["params"]["notifications"], json!({}));
        assert_eq!(events[1]["result"]["resultType"], "complete");
    });
}

/// What a listening client gets, one event after the other.
struct News(StreamingResponse, Vec<u8>);

impl News {
    /// The next event. The limit is for all of it: a keep-alive comes every
    /// five seconds and is not news.
    async fn next(&mut self) -> Value {
        let news = giong::time::timeout(Duration::from_secs(30), self.read()).await;
        news.expect("no news")
    }

    async fn read(&mut self) -> Value {
        loop {
            if let Some(end) = self.1.windows(2).position(|w| w == b"\n\n") {
                let event: Vec<u8> = self.1.drain(..end + 2).collect();
                match events(&event).pop() {
                    Some(event) => return event,
                    None => continue,
                }
            }
            let chunk = self.0.chunk().await.unwrap();
            self.1.extend_from_slice(&chunk.expect("the stream ended"));
        }
    }
}

/// Clients hear of what they asked for, from the moment they are told that
/// they listen, until the server shuts down.
#[test]
fn news_of_resources() {
    giong::block_on(async {
        let updates = Updates::new();
        let app = mcp().updates(&updates).build(());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = giong::spawn(async move { Server::new().serve(listener, app).await });
        let client = Client::builder().http2_prior_knowledge(true).build();
        let uris = json!([
            "shop://terms",
            "shop://orders/7",
            "shop://terms",
            "other://x"
        ]);
        let params = json!({ "notifications": { "resourceSubscriptions": uris,
                                                "toolsListChanged": true } });
        let response = client
            .post(&url)
            .json(body("subscriptions/listen", params).to_string())
            .header("MCP-Protocol-Version", NEW)
            .header("Mcp-Method", "subscriptions/listen")
            .header("Accept", "application/json, text/event-stream")
            .send_streaming()
            .await
            .unwrap();
        let mut news = News(response, Vec::new());
        let meta = json!({ "io.modelcontextprotocol/subscriptionId": "x" });
        let first = news.next().await;
        assert_eq!(first["method"], "notifications/subscriptions/acknowledged");
        assert_eq!(
            first["params"],
            json!({ "_meta": meta.clone(), "notifications": {
                "resourceSubscriptions": ["shop://orders/7", "shop://terms"] } })
        );
        let updated = |uri: &str| {
            json!({ "jsonrpc": "2.0", "method": "notifications/resources/updated",
                    "params": { "uri": uri, "_meta": meta.clone() } })
        };

        let from_a_thread = updates.clone();
        std::thread::spawn(move || {
            from_a_thread.resource("shop://logo");
            from_a_thread.resource("shop://terms");
        })
        .join()
        .unwrap();
        assert_eq!(news.next().await, updated("shop://terms"));

        // Too much at once: it may all have changed.
        for _ in 0..5000 {
            updates.resource("shop://logo");
        }
        assert_eq!(news.next().await, updated("shop://orders/7"));
        assert_eq!(news.next().await, updated("shop://terms"));
        // Which is said once, not again for each change still held.
        for _ in 0..5000 {
            updates.resource("shop://terms");
        }
        assert_eq!(news.next().await, updated("shop://orders/7"));
        assert_eq!(news.next().await, updated("shop://terms"));
        updates.resource("shop://orders/7");
        assert_eq!(news.next().await, updated("shop://orders/7"));

        giong::handle().shutdown();
        let end = news.next().await;
        assert_eq!(end["result"]["resultType"], "complete");
        let end = &end["result"]["_meta"];
        assert_eq!(end["io.modelcontextprotocol/subscriptionId"], "x");
        assert_eq!(end["io.modelcontextprotocol/serverInfo"]["name"], "shop");
        server.abort();
    });
}

/// Refused before the stream begins, so a client reads it as any error.
#[test]
fn what_nobody_can_listen_for() {
    giong::block_on(async {
        let app = mcp().updates(&Updates::new()).build(());
        for uris in [
            json!("shop://terms"),
            json!([1]),
            json!(vec!["shop://terms"; 1025]),
        ] {
            let params = json!({ "notifications": { "resourceSubscriptions": uris } });
            let (_, answer) = ask(&app, new("subscriptions/listen", params, &[])).await;
            assert_eq!(answer["error"]["code"], -32602);
        }
        // As many as one request may name.
        let uris = json!(vec!["shop://terms"; 1024]);
        let params = json!({ "notifications": { "resourceSubscriptions": uris } });
        let response = app.handle(new("subscriptions/listen", params, &[])).await;
        let kind = response.get_header("content-type");
        assert_eq!(kind, Some("text/event-stream"));
        let old = json!({ "jsonrpc": "2.0", "id": 1, "method": "subscriptions/listen" });
        let (_, answer) = ask(&app, http("POST", &[], &old.to_string())).await;
        assert_eq!(answer["error"]["code"], -32601);
    });
}

/// What cannot be served is refused while the server is built.
#[test]
fn declarations_that_cannot_be() {
    fn no_messages<A>(_: Call<()>, _: A) -> Ready<Result<Messages, Error>> {
        ready(Ok(Messages::user(Output::text(""))))
    }
    fn nothing<A>(_: Call<()>, _: A) -> Ready<Result<Contents, Error>> {
        ready(Ok(Contents::text("")))
    }
    #[derive(Deserialize)]
    #[allow(dead_code)]
    struct Tags {
        tags: Vec<String>,
    }
    let server = || Mcp::<()>::new("t", "0");
    let cases: [(String, &str); 15] = [
        (
            refused(|| drop(Prompt::new("a b", ""))),
            "is not a prompt name",
        ),
        (
            refused(|| {
                let one = || Prompt::new("a", "");
                drop(
                    server()
                        .prompt(one(), no_messages::<()>)
                        .prompt(one(), no_messages::<()>),
                );
            }),
            "two prompts are named a",
        ),
        (
            refused(|| drop(server().prompt(Prompt::new("a", ""), no_messages::<Tags>))),
            "tags, of the prompt a, cannot be read from a text",
        ),
        (
            refused(|| drop(server().prompt(Prompt::new("a", ""), no_messages::<String>))),
            "what the prompt a takes has no names",
        ),
        (
            refused(|| {
                let prompt = Prompt::new("a", "").arg("ID", "");
                drop(server().prompt(prompt, no_messages::<Order>));
            }),
            "the prompt a has no argument ID; it has id",
        ),
        (
            refused(|| drop(Resource::new("terms", ""))),
            "is not the URI of a resource",
        ),
        (
            refused(|| drop(Resource::new("7a://b", ""))),
            "is not the URI of a resource",
        ),
        (
            refused(|| {
                let one = || Resource::new("a:b", "");
                let empty = |_| ready(Ok(Contents::text("")));
                drop(server().resource(one(), empty).resource(one(), empty));
            }),
            "two resources are at a:b",
        ),
        (
            refused(|| drop(Resource::new("a://b c", ""))),
            "is not the URI of a resource",
        ),
        (
            refused(|| drop(Resource::new("a://{b}", ""))),
            "is not the URI of a resource",
        ),
        (
            refused(|| drop(Template::new("a://b", ""))),
            "nothing in it varies",
        ),
        (
            refused(|| drop(Template::new("{a}://b", ""))),
            "does not begin with a scheme",
        ),
        (
            refused(|| {
                let template = Template::new("a://{id}/{name}", "");
                drop(server().template(template, nothing::<Order>));
            }),
            "has {name}, which its handler does not read",
        ),
        (
            refused(|| {
                let template = Template::new("a://{path}", "");
                drop(server().template(template, nothing::<File>));
            }),
            "has no {kind}, which its handler needs",
        ),
        (
            refused(|| {
                let one = || Template::new("a://{id}", "");
                drop(
                    server()
                        .template(one(), nothing::<Order>)
                        .template(one(), nothing::<Order>),
                );
            }),
            "two resources are at a://{id}",
        ),
    ];
    for (panic, expected) in cases {
        assert!(panic.contains("GIONG-E4500"), "{panic}");
        assert!(panic.contains(expected), "{panic}");
    }
}

/// In a tool, what is not found is an answer the model reads.
#[test]
fn a_tool_that_finds_nothing() {
    giong::block_on(async {
        let app = Mcp::new("t", "0")
            .tool(Tool::new("find", "Finds"), |_, _: ()| async {
                Err(Error::not_found("no order 5"))
            })
            .build(());
        let answer = old_answer(&app, "tools/call", json!({ "name": "find" })).await;
        let text = json!([{ "type": "text", "text": "not_found: no order 5" }]);
        assert_eq!(answer, json!({ "content": text, "isError": true }));
    });
}
