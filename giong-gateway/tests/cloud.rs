//! The gateway in front of a provider's own API ([`Engine::OpenAi`],
//! [`Engine::Anthropic`]), against a mock provider on loopback: where each
//! gets its key, a refused key (`GIONG-E4419`), a key file written anew,
//! the marks for the provider's prompt cache (`Backend::cache_hints`), and
//! OpenAI's Responses API.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong_gateway::{Backend, Engine, ErrorKind, Gateway, Model};
use giong_http::client::Client;
use giong_http::{Request, Response, Server};
use giong_json::Value;

/// One request a mock provider got.
#[derive(Debug, Clone)]
struct Call {
    method: String,
    path: String,
    authorization: Option<String>,
    x_api_key: Option<String>,
    version: Option<String>,
    body: Vec<u8>,
}

impl Call {
    fn json(&self) -> Value {
        giong_json::parse_bytes(&self.body).expect("the provider got JSON")
    }
}

#[derive(Default)]
struct Provider {
    calls: Vec<Call>,
    /// The key the provider accepts; any, when `None`.
    accepts: Option<String>,
}

impl Provider {
    /// The requests for an answer (the health checks left out).
    fn posts(&self) -> Vec<Call> {
        self.calls
            .iter()
            .filter(|c| c.method == "POST")
            .cloned()
            .collect()
    }
}

/// What a provider says to a key it does not know: a part of the key
/// comes back, as OpenAI's does.
const REFUSAL: &str = r#"{"error":{"message":"Incorrect API key provided: sk-wr***ng.","type":"invalid_request_error","code":"invalid_api_key"}}"#;

/// A mock provider: answers both APIs with a fixed text and a usage, and
/// `401` to a key that is not the one it accepts.
fn provider(state: Rc<RefCell<Provider>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    giong::spawn(async move {
        Server::new()
            .serve(listener, move |req: Request| {
                let state = state.clone();
                async move {
                    let call = Call {
                        method: req.method().to_owned(),
                        path: req.path().to_owned(),
                        authorization: req.header_str("authorization").map(str::to_owned),
                        x_api_key: req.header_str("x-api-key").map(str::to_owned),
                        version: req.header_str("anthropic-version").map(str::to_owned),
                        body: req.body().to_vec(),
                    };
                    let mut s = state.borrow_mut();
                    let key = call.x_api_key.clone().or_else(|| {
                        call.authorization
                            .as_deref()
                            .and_then(|a| a.strip_prefix("Bearer "))
                            .map(str::to_owned)
                    });
                    let refused = s.accepts.is_some() && s.accepts != key;
                    let path = call.path.clone();
                    s.calls.push(call);
                    if refused {
                        return Response::new(401)
                            .header("content-type", "application/json")
                            .body(REFUSAL);
                    }
                    if path == "/v1/responses" {
                        return responses_answer(&String::from_utf8_lossy(req.body()));
                    }
                    Response::json(match path.as_str() {
                        "/v1/messages" => {
                            r#"{"id":"msg_1","type":"message","role":"assistant","model":"m","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"cache_read_input_tokens":40,"output_tokens":1}}"#
                        }
                        "/v1/models" => r#"{"data":[]}"#,
                        _ => {
                            r#"{"id":"c1","object":"chat.completion","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":43,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":40}}}"#
                        }
                    })
                }
            })
            .await;
    });
    url
}

/// The mock provider's answer on the Responses API: a response with a
/// usage of 43 input tokens, 40 of them read from the cache, and 1 output
/// token; for `"stream":true`, events that end in a `response.completed`
/// with the whole response, `"pad"` bytes of instructions in it (as
/// OpenAI's has the request's).
fn responses_answer(body: &str) -> Response {
    let v = json(body);
    let pad = "i".repeat(v["pad"].as_u64().unwrap_or(0) as usize);
    let response = |status: &str, usage: &str| {
        format!(
            r#"{{"id":"resp_1","object":"response","status":"{status}","instructions":"{pad}","model":"m","output":[],"tools":[],"truncation":"disabled","usage":{usage},"user":null,"metadata":{{}},"parallel_tool_calls":true}}"#
        )
    };
    let usage = r#"{"input_tokens":43,"input_tokens_details":{"cached_tokens":40,"cache_write_tokens":0},"output_tokens":1,"output_tokens_details":{"reasoning_tokens":0},"total_tokens":44}"#;
    if v["stream"] != true {
        return Response::json(response("completed", usage));
    }
    let events = format!(
        "event: response.created\ndata: {{\"type\":\"response.created\",\"response\":{}}}\n\n\
         event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}}\n\n\
         event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{}}}\n\n",
        response("in_progress", "null"),
        response("completed", usage),
    );
    Response::new(200)
        .header("content-type", "text/event-stream")
        .body(events)
}

/// Serves `gateway` on a free loopback port; its base URL.
fn front(gateway: Gateway) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    giong::spawn(async move {
        Server::new().serve(listener, gateway).await;
    });
    url
}

fn run<F: std::future::Future<Output = ()>>(f: F) {
    giong::block_on(async {
        giong::time::timeout(Duration::from_secs(60), f)
            .await
            .expect("the test took over 60 s");
    });
}

async fn post_with(
    url: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> giong_http::client::Response {
    let mut req = Client::new()
        .post(url)
        .header("content-type", "application/json");
    for (k, v) in headers {
        req = req.header(k, *v);
    }
    req.body(body.as_bytes().to_vec()).send().await.unwrap()
}

async fn post(url: &str, body: &str) -> giong_http::client::Response {
    post_with(url, body, &[]).await
}

fn json(text: &str) -> Value {
    giong_json::parse_bytes(text.as_bytes()).expect("the test's JSON")
}

#[test]
fn each_provider_gets_the_key_where_it_reads_it() {
    run(async {
        let state = Rc::new(RefCell::new(Provider::default()));
        let p = provider(state.clone());
        let url = front(
            Gateway::builder()
                .model(
                    Model::new("gpt")
                        .backend(Backend::url(&p).engine(Engine::OpenAi).api_key("sk-o")),
                )
                .model(
                    Model::new("claude")
                        .backend(Backend::url(&p).engine(Engine::Anthropic).api_key("sk-a")),
                )
                .build()
                .unwrap(),
        );
        let chat = |model: &str| {
            format!(r#"{{"model":"{model}","messages":[{{"role":"user","content":"hi"}}]}}"#)
        };
        let messages = |model: &str| {
            format!(
                r#"{{"model":"{model}","max_tokens":8,"messages":[{{"role":"user","content":"hi"}}]}}"#
            )
        };
        // The client's own credentials never reach a provider.
        let mine = [("authorization", "Bearer client"), ("x-api-key", "client")];

        // OpenAI: a bearer token alone.
        let r = post_with(&format!("{url}/v1/chat/completions"), &chat("gpt"), &mine).await;
        assert_eq!(r.status(), 200);
        // Anthropic's Messages API: x-api-key alone, and a version when the
        // client named none.
        let r = post_with(&format!("{url}/v1/messages"), &messages("claude"), &mine).await;
        assert_eq!(r.status(), 200);
        // The client's version is the client's choice.
        let r = post_with(
            &format!("{url}/v1/messages"),
            &messages("claude"),
            &[("anthropic-version", "2026-10-21")],
        )
        .await;
        assert_eq!(r.status(), 200);
        // Anthropic's OpenAI compatibility endpoint: a bearer token.
        let r = post(&format!("{url}/v1/chat/completions"), &chat("claude")).await;
        assert_eq!(r.status(), 200);
        // An Anthropic request for OpenAI is translated, as for any engine
        // that speaks only OpenAI's API.
        let r = post(&format!("{url}/v1/messages"), &messages("gpt")).await;
        assert_eq!(r.status(), 200);
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["type"], "message");

        let calls = state.borrow().posts();
        let seen: Vec<_> = calls
            .iter()
            .map(|c| {
                (
                    c.path.as_str(),
                    c.authorization.as_deref(),
                    c.x_api_key.as_deref(),
                    c.version.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("/v1/chat/completions", Some("Bearer sk-o"), None, None),
                ("/v1/messages", None, Some("sk-a"), Some("2023-06-01")),
                ("/v1/messages", None, Some("sk-a"), Some("2026-10-21")),
                ("/v1/chat/completions", Some("Bearer sk-a"), None, None),
                ("/v1/chat/completions", Some("Bearer sk-o"), None, None),
            ]
        );
        // Without cache_hints a body goes on byte for byte.
        assert_eq!(calls[0].body, chat("gpt").as_bytes());
        assert_eq!(calls[1].body, messages("claude").as_bytes());
    });
}

#[test]
fn a_refused_key_is_a_coded_502_and_another_backend_answers() {
    run(async {
        let strict = Rc::new(RefCell::new(Provider {
            accepts: Some("right".into()),
            ..Provider::default()
        }));
        let p = provider(strict.clone());
        let open = Rc::new(RefCell::new(Provider::default()));
        let q = provider(open.clone());
        let url = front(
            Gateway::builder()
                .model(
                    Model::new("alone")
                        .backend(Backend::url(&p).engine(Engine::OpenAi).api_key("wrong")),
                )
                .model(Model::new("keyless").backend(Backend::url(&p).engine(Engine::Anthropic)))
                .model(
                    Model::new("pair")
                        .backend(Backend::url(&p).engine(Engine::OpenAi).api_key("wrong"))
                        .backend(Backend::url(&q).engine(Engine::OpenAi).api_key("other")),
                )
                // An engine someone runs: its 401 is the client's to read.
                .model(Model::new("local").backend(Backend::url(&p).api_key("wrong")))
                .build()
                .unwrap(),
        );
        let body = |model: &str| {
            format!(
                r#"{{"model":"{model}","max_tokens":8,"messages":[{{"role":"user","content":"hi"}}]}}"#
            )
        };

        let r = post(&format!("{url}/v1/chat/completions"), &body("alone")).await;
        assert_eq!(r.status(), 502);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4419"));
        let text = String::from_utf8_lossy(r.body()).into_owned();
        // Not the provider's words, which quote a part of the key.
        assert!(
            !text.contains("sk-wr") && !text.contains("Incorrect"),
            "{text}"
        );
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["error"]["code"], "GIONG-E4419");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("refused the backend's API key"),
            "{text}"
        );

        // Set aside now, as a failing engine is: the requests refused
        // meanwhile are told why, not only that the engine is failing.
        let r = post(&format!("{url}/v1/chat/completions"), &body("alone")).await;
        assert_eq!(r.status(), 502);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4419"));
        let text = String::from_utf8_lossy(r.body()).into_owned();
        assert!(
            text.contains("refused the backend's API key, 1 failures"),
            "{text}"
        );
        assert_eq!(strict.borrow().posts().len(), 1);

        // In Anthropic's form, and without a key at all.
        let r = post(&format!("{url}/v1/messages"), &body("keyless")).await;
        assert_eq!(r.status(), 502);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4419"));
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "api_error");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("the backend has none"),
            "{v:?}"
        );

        // A second backend whose key works answers; the client sees no error.
        for _ in 0..3 {
            let r = post(&format!("{url}/v1/chat/completions"), &body("pair")).await;
            assert_eq!(r.status(), 200);
        }
        assert_eq!(open.borrow().posts().len(), 3);

        let r = post(&format!("{url}/v1/chat/completions"), &body("local")).await;
        assert_eq!(r.status(), 401);
        assert_eq!(r.header("giong-error"), None);
        assert_eq!(r.body(), REFUSAL.as_bytes());
    });
}

#[test]
fn a_key_file_written_anew_is_read_after_a_refusal() {
    run(async {
        let dir = std::env::temp_dir().join(format!("giong-gw-cloud-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("key");
        std::fs::write(&file, "old\n").unwrap();
        let state = Rc::new(RefCell::new(Provider {
            accepts: Some("new".into()),
            ..Provider::default()
        }));
        let p = provider(state.clone());
        let url = front(
            Gateway::builder()
                .model(
                    Model::new("m").backend(
                        Backend::url(&p)
                            .engine(Engine::Anthropic)
                            .api_key_file(&file),
                    ),
                )
                .build()
                .unwrap(),
        );
        let body = r#"{"model":"m","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#;
        let r = post(&format!("{url}/v1/messages"), body).await;
        assert_eq!(r.header("giong-error"), Some("GIONG-E4419"));
        // The same file, a new key: no restart.
        std::fs::write(&file, "new\n").unwrap();
        // The engine is set aside for a moment after a failure; its health
        // check, or the next request let through, reads the file again.
        let began = Instant::now();
        loop {
            let r = post(&format!("{url}/v1/messages"), body).await;
            if r.status() == 200 {
                break;
            }
            assert!(
                began.elapsed() < Duration::from_secs(40),
                "still {} ({:?}) after 40 s",
                r.status(),
                r.header("giong-error")
            );
            giong::time::sleep(Duration::from_millis(100)).await;
        }
        let last = state.borrow().posts().pop().unwrap();
        assert_eq!(last.x_api_key.as_deref(), Some("new"));
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn cache_hints_mark_what_the_client_did_not() {
    run(async {
        let state = Rc::new(RefCell::new(Provider::default()));
        let p = provider(state.clone());
        let url = front(
            Gateway::builder()
                .model(
                    Model::new("claude").backend(
                        Backend::url(&p)
                            .engine(Engine::Anthropic)
                            .engine_model("claude-opus-5-5")
                            .cache_hints(true),
                    ),
                )
                .model(
                    Model::new("gpt")
                        .backend(Backend::url(&p).engine(Engine::OpenAi).cache_hints(true)),
                )
                .build()
                .unwrap(),
        );
        let mark = json(r#"{"type":"ephemeral"}"#);

        // Anthropic, the first request with a system prompt: only the
        // model is renamed, since nothing says the prompt comes again.
        let sent = r#"{"model":"claude","max_tokens":8,"system":"Be brief.","messages":[{"role":"user","content":"1"}]}"#;
        let r = post(&format!("{url}/v1/messages"), sent).await;
        assert_eq!(r.status(), 200);
        let got = state.borrow().posts().pop().unwrap();
        assert_eq!(
            String::from_utf8(got.body).unwrap(),
            sent.replace(r#""model":"claude""#, r#""model":"claude-opus-5-5""#)
        );

        // Its next turn: the system prompt and the request are marked,
        // the model is renamed, the rest is as sent.
        let sent = r#"{"model":"claude","max_tokens":8,"system":"Be brief.","messages":[{"role":"user","content":"1"},{"role":"assistant","content":"2"},{"role":"user","content":"3"}]}"#;
        let r = post(&format!("{url}/v1/messages"), sent).await;
        assert_eq!(r.status(), 200);
        let got = state.borrow().posts().pop().unwrap().json();
        assert_eq!(got["model"], "claude-opus-5-5");
        assert_eq!(
            got["system"],
            json(r#"[{"type":"text","text":"Be brief.","cache_control":{"type":"ephemeral"}}]"#)
        );
        assert_eq!(got["cache_control"], mark);
        assert_eq!(got["messages"], json(sent)["messages"]);
        assert_eq!(got["max_tokens"], json("8"));

        // A request the client marked itself: only the model is renamed.
        let sent = r#"{"model":"claude","max_tokens":8,"system":[{"type":"text","text":"Be brief.","cache_control":{"type":"ephemeral","ttl":"1h"}}],"messages":[{"role":"user","content":"1"},{"role":"assistant","content":"2"},{"role":"user","content":"3"}]}"#;
        let r = post(&format!("{url}/v1/messages"), sent).await;
        assert_eq!(r.status(), 200);
        let got = state.borrow().posts().pop().unwrap();
        assert_eq!(
            String::from_utf8(got.body).unwrap(),
            sent.replace(r#""model":"claude""#, r#""model":"claude-opus-5-5""#)
        );

        // Counting tokens is not marked.
        let sent =
            r#"{"model":"claude","system":"Be brief.","messages":[{"role":"user","content":"1"}]}"#;
        let r = post(&format!("{url}/v1/messages/count_tokens"), sent).await;
        assert_eq!(r.status(), 200);
        let got = state.borrow().posts().pop().unwrap().json();
        assert_eq!(got["system"], "Be brief.");

        // OpenAI: one key for one system prompt, whatever the conversation.
        let chat = |user: &str| {
            format!(
                r#"{{"model":"gpt","messages":[{{"role":"system","content":"Be brief."}},{{"role":"user","content":"{user}"}}]}}"#
            )
        };
        let mut keys = Vec::new();
        for user in ["one", "two"] {
            let r = post(&format!("{url}/v1/chat/completions"), &chat(user)).await;
            assert_eq!(r.status(), 200);
            let got = state.borrow().posts().pop().unwrap().json();
            assert_eq!(got["messages"], json(&chat(user))["messages"]);
            keys.push(got["prompt_cache_key"].as_str().unwrap().to_owned());
        }
        assert!(keys[0].starts_with("giong-"), "{keys:?}");
        assert_eq!(keys[0], keys[1]);

        // A translated request gets OpenAI's hint too.
        let sent = r#"{"model":"gpt","max_tokens":8,"system":"Be brief.","messages":[{"role":"user","content":"hi"}]}"#;
        let r = post(&format!("{url}/v1/messages"), sent).await;
        assert_eq!(r.status(), 200);
        let got = state.borrow().posts().pop().unwrap().json();
        assert!(got["prompt_cache_key"].as_str().is_some(), "{got:?}");
    });
}

#[test]
fn cache_hints_are_for_the_providers_own_apis() {
    let e = Gateway::builder()
        .model(
            Model::new("m").backend(
                Backend::url("http://127.0.0.1:8080")
                    .engine(Engine::LlamaCpp)
                    .cache_hints(true),
            ),
        )
        .build()
        .expect_err("cache_hints on llama.cpp");
    assert_eq!(e.kind(), ErrorKind::Config, "{e}");
    assert!(e.detail().contains("cache_hints"), "{e}");
    // Off is fine anywhere.
    Gateway::builder()
        .model(
            Model::new("m").backend(
                Backend::url("http://127.0.0.1:8080")
                    .engine(Engine::LlamaCpp)
                    .cache_hints(false),
            ),
        )
        .build()
        .expect("cache_hints off");
}

#[test]
fn without_cache_hints_a_body_goes_on_as_the_client_sent_it() {
    run(async {
        let state = Rc::new(RefCell::new(Provider::default()));
        let p = provider(state.clone());
        // Neither backend asks for hints: off is the default.
        let url = front(
            Gateway::builder()
                .model(
                    Model::new("claude")
                        .backend(Backend::url(&p).engine(Engine::Anthropic).api_key("sk-a")),
                )
                .model(
                    Model::new("gpt")
                        .backend(Backend::url(&p).engine(Engine::OpenAi).api_key("sk-o")),
                )
                .build()
                .unwrap(),
        );
        // What `cache_hints` would mark: tools and a system prompt sent
        // twice, then a conversation that goes on from a request sent
        // before.
        let messages = |more: &str| {
            format!(
                r#"{{"model":"claude","max_tokens":8,"tools":[{{"name":"f","input_schema":{{"type":"object"}}}}],"system":"Be brief.","messages":[{{"role":"user","content":"hi"}}{more}]}}"#
            )
        };
        let chat = |more: &str| {
            format!(
                r#"{{"model":"gpt","tools":[{{"type":"function","function":{{"name":"f"}}}}],"messages":[{{"role":"system","content":"Be brief."}},{{"role":"user","content":"hi"}}{more}]}}"#
            )
        };
        let next = r#",{"role":"assistant","content":"hello"},{"role":"user","content":"and?"}"#;
        let mut sent = Vec::new();
        for more in ["", "", next] {
            for (path, body) in [
                ("/v1/messages", messages(more)),
                ("/v1/chat/completions", chat(more)),
            ] {
                let r = post(&format!("{url}{path}"), &body).await;
                assert_eq!(r.status(), 200, "{path}");
                sent.push((path, body));
            }
        }
        let calls = state.borrow().posts();
        assert_eq!(calls.len(), sent.len());
        for (call, (path, body)) in calls.iter().zip(&sent) {
            assert_eq!(call.path, *path);
            assert_eq!(
                String::from_utf8_lossy(&call.body),
                body.as_str(),
                "the provider got another body on {path}"
            );
        }

        // A translated request gets no key for OpenAI's cache either.
        let translated = messages("").replace(r#""model":"claude""#, r#""model":"gpt""#);
        for _ in 0..2 {
            let r = post(&format!("{url}/v1/messages"), &translated).await;
            assert_eq!(r.status(), 200);
            let got = state.borrow().posts().pop().unwrap();
            assert_eq!(got.path, "/v1/chat/completions");
            let got = String::from_utf8_lossy(&got.body).into_owned();
            assert!(!got.contains("prompt_cache_key"), "{got}");
            assert!(!got.contains("cache_control"), "{got}");
        }
    });
}

#[test]
fn a_request_after_a_401_reads_the_key_file_again() {
    // An engine someone runs: its 401 goes to the client and the engine is
    // not set aside, so no health check comes between the two requests.
    // The second request itself has to read the file.
    run(async {
        let dir =
            std::env::temp_dir().join(format!("giong-gw-cloud-key-again-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("key");
        std::fs::write(&file, "old\n").unwrap();
        let state = Rc::new(RefCell::new(Provider {
            accepts: Some("new".into()),
            ..Provider::default()
        }));
        let p = provider(state.clone());
        let url = front(
            Gateway::builder()
                .model(
                    Model::new("m").backend(
                        Backend::url(&p)
                            .engine(Engine::OpenAiCompatible)
                            .api_key_file(&file),
                    ),
                )
                .build()
                .unwrap(),
        );
        let body = r#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#;
        let chat = format!("{url}/v1/chat/completions");
        // The key was read before: a request with it is answered 401.
        let r = post(&chat, body).await;
        assert_eq!(r.status(), 401);
        assert_eq!(r.body(), REFUSAL.as_bytes());
        std::fs::write(&file, "new\n").unwrap();
        let r = post(&chat, body).await;
        assert_eq!(r.status(), 200);
        let posts = state.borrow().posts();
        let keys: Vec<_> = posts.iter().map(|c| c.authorization.as_deref()).collect();
        assert_eq!(keys, [Some("Bearer old"), Some("Bearer new")]);
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn the_responses_api_goes_on_as_sent_and_its_usage_is_read() {
    run(async {
        let state = Rc::new(RefCell::new(Provider::default()));
        let p = provider(state.clone());
        let url = front(
            Gateway::builder()
                .model(
                    Model::new("gpt").backend(
                        Backend::url(&p)
                            .engine(Engine::OpenAi)
                            .api_key("sk-o")
                            .engine_model("gpt-real")
                            // No marks on this API: the body changes only
                            // in its model.
                            .cache_hints(true),
                    ),
                )
                .model(
                    Model::new("claude")
                        .backend(Backend::url(&p).engine(Engine::Anthropic).api_key("sk-a")),
                )
                .build()
                .unwrap(),
        );
        let ask = |model: &str, more: &str| {
            format!(
                r#"{{"model":"{model}","instructions":"Be brief.","tools":[{{"type":"function","name":"f","parameters":{{}}}}],"input":"hi"{more}}}"#
            )
        };
        // A whole answer; the client's own credentials stay behind.
        let r = post_with(
            &format!("{url}/v1/responses"),
            &ask("gpt", ""),
            &[("authorization", "Bearer client")],
        )
        .await;
        assert_eq!(r.status(), 200);
        assert_eq!(
            json(std::str::from_utf8(r.body()).unwrap())["object"],
            "response"
        );
        // A stream whose last event, the whole response, is longer than
        // the gateway keeps of an event (64 KiB); the path without `/v1`.
        let streamed = ask("gpt", r#","stream":true,"pad":70000"#);
        let r = post(&format!("{url}/responses"), &streamed).await;
        assert_eq!(r.status(), 200);
        let text = std::str::from_utf8(r.body()).unwrap();
        assert!(text.len() > 140_000, "{}", text.len());
        assert!(text.ends_with("\"parallel_tool_calls\":true}}\n\n"));
        assert_eq!(text.matches("event: ").count(), 3);

        let calls = state.borrow().posts();
        assert_eq!(calls.len(), 2);
        for (call, sent) in calls.iter().zip([ask("gpt", ""), streamed]) {
            assert_eq!(call.path, "/v1/responses");
            assert_eq!(call.authorization.as_deref(), Some("Bearer sk-o"));
            assert_eq!(call.x_api_key, None);
            assert_eq!(
                call.body,
                sent.replace(r#""model":"gpt""#, r#""model":"gpt-real""#)
                    .as_bytes()
            );
        }

        // Both usages were read: input tokens less those from the cache.
        let metrics = Client::new()
            .get(&format!("{url}/metrics"))
            .send()
            .await
            .unwrap();
        let metrics = std::str::from_utf8(metrics.body()).unwrap().to_owned();
        for line in [
            "giong_gateway_tokens_total{model=\"gpt\",kind=\"input\"} 6\n",
            "giong_gateway_tokens_total{model=\"gpt\",kind=\"cached\"} 80\n",
            "giong_gateway_tokens_total{model=\"gpt\",kind=\"output\"} 2\n",
        ] {
            assert!(metrics.contains(line), "no {line:?} in:\n{metrics}");
        }

        // Anthropic has no such API: the request is refused by name and
        // does not reach it.
        let r = post(&format!("{url}/v1/responses"), &ask("claude", "")).await;
        assert_eq!(r.status(), 400);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4409"));
        assert!(std::str::from_utf8(r.body())
            .unwrap()
            .contains("no Responses API"));
        assert_eq!(state.borrow().posts().len(), 2);

        // Only a response's making is served, not what a provider stores.
        let r = Client::new()
            .get(&format!("{url}/v1/responses"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 405);
        let r = Client::new()
            .get(&format!("{url}/v1/responses/resp_1"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404);
    });
}
