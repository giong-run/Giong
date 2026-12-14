//! The gateway against mock engines on loopback: passthrough of both APIs,
//! streamed and whole, translation for an engine that speaks only OpenAI's,
//! model rewriting, slots and the queue, cancellation, and errors in each
//! API's own form.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong_gateway::{Backend, Engine, Gateway, Model};
use giong_http::client::Client;
use giong_http::{Body, Request, Response, Server};

/// What a mock engine saw.
#[derive(Default)]
struct Seen {
    requests: Vec<(String, String, Option<String>)>, // path, model, authorization
    now: usize,
    most: usize,
    cancelled: usize,
}

/// A mock engine: answers OpenAI and Anthropic requests with fixed text,
/// whole or as SSE. The request's own fields steer it: `hold_ms` (wait
/// before answering), `pieces` (events in a stream), `gap_ms` (between
/// events).
fn engine(seen: Rc<RefCell<Seen>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    giong::spawn(async move {
        Server::new()
            .serve(listener, move |req: Request| {
                let seen = seen.clone();
                async move { mock(req, seen).await }
            })
            .await;
    });
    url
}

async fn mock(req: Request, seen: Rc<RefCell<Seen>>) -> Response {
    let v = giong_json::parse_bytes(req.body()).unwrap();
    let model = v["model"].as_str().unwrap_or("").to_owned();
    let auth = req.header_str("authorization").map(str::to_owned);
    {
        let mut s = seen.borrow_mut();
        s.requests
            .push((req.path().to_owned(), model.clone(), auth));
        s.now += 1;
        s.most = s.most.max(s.now);
    }
    if model == "fail" {
        seen.borrow_mut().now -= 1;
        return Response::new(400).header("content-type", "application/json").body(
            r#"{"error":{"message":"the prompt is longer than the context","type":"invalid_request_error"}}"#,
        );
    }
    let hold = v["hold_ms"].as_u64().unwrap_or(0);
    let pieces = v["pieces"].as_u64().unwrap_or(3);
    let gap = v["gap_ms"].as_u64().unwrap_or(0);
    let stream = v["stream"].as_bool().unwrap_or(false);
    giong::time::sleep(Duration::from_millis(hold)).await;
    let anthropic = req.path() == "/v1/messages";
    if !stream {
        seen.borrow_mut().now -= 1;
        let body = if anthropic {
            format!(
                r#"{{"id":"msg_1","type":"message","role":"assistant","model":"{model}","content":[{{"type":"text","text":"hello"}}],"stop_reason":"end_turn","usage":{{"input_tokens":3,"output_tokens":1}}}}"#
            )
        } else {
            format!(
                r#"{{"id":"c1","object":"chat.completion","model":"{model}","choices":[{{"index":0,"message":{{"role":"assistant","content":"hello"}},"finish_reason":"stop"}}]}}"#
            )
        };
        return Response::json(body).header("x-request-id", "r1");
    }
    let (tx, body) = Body::channel();
    giong::spawn(async move {
        let mut ok = true;
        for i in 0..pieces {
            let event = if anthropic {
                format!("event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"t{i}\"}}}}\n\n")
            } else {
                format!("data: {{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"t{i}\"}}}}]}}\n\n")
            };
            if tx.send(event).await.is_err() {
                ok = false;
                break;
            }
            giong::time::sleep(Duration::from_millis(gap)).await;
        }
        if ok {
            let end = if anthropic {
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
            } else {
                "data: [DONE]\n\n"
            };
            ok = tx.send(end).await.is_ok();
        }
        let mut s = seen.borrow_mut();
        s.now -= 1;
        if !ok {
            s.cancelled += 1;
        }
    });
    Response::new(200)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .body(body)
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
        giong::time::timeout(Duration::from_secs(30), f)
            .await
            .expect("the test took over 30 s");
    });
}

async fn post(url: &str, body: &str) -> giong_http::client::Response {
    Client::new()
        .post(url)
        .header("content-type", "application/json")
        .body(body.as_bytes().to_vec())
        .send()
        .await
        .unwrap()
}

#[test]
fn passes_openai_requests_through_and_rewrites_the_model() {
    run(async {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let e = engine(seen.clone());
        let g = Gateway::builder()
            .model(
                Model::new("qwen3").alias("gpt-4o-mini").backend(
                    Backend::url(&e)
                        .engine_model("qwen3-8b-q4")
                        .api_key("engine-key"),
                ),
            )
            .build()
            .unwrap();
        let url = front(g);
        let r = Client::new()
            .post(&format!("{url}/v1/chat/completions"))
            .header("authorization", "Bearer client-secret")
            .header("content-type", "application/json")
            .body(
                br#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}]}"#.to_vec(),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.header("x-request-id"), Some("r1"));
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["model"], "qwen3-8b-q4");
        let s = seen.borrow();
        let (path, model, auth) = &s.requests[0];
        assert_eq!(path, "/v1/chat/completions");
        assert_eq!(model, "qwen3-8b-q4");
        // The client's key never reaches the engine; the backend's does.
        assert_eq!(auth.as_deref(), Some("Bearer engine-key"));
    });
}

#[test]
fn streams_both_apis_piece_by_piece() {
    run(async {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let e = engine(seen.clone());
        let url = front(
            Gateway::builder()
                .model(Model::new("m").backend(Backend::url(&e).engine(Engine::LlamaCpp)))
                .build()
                .unwrap(),
        );
        for (path, body, last) in [
            (
                "/v1/chat/completions",
                r#"{"model":"m","stream":true,"pieces":5,"messages":[]}"#,
                "data: [DONE]\n\n",
            ),
            (
                "/v1/messages",
                r#"{"model":"m","stream":true,"pieces":5,"max_tokens":9,"messages":[]}"#,
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ),
        ] {
            let mut r = Client::new()
                .post(&format!("{url}{path}"))
                .header("anthropic-version", "2023-06-01")
                .body(body.as_bytes().to_vec())
                .send_streaming()
                .await
                .unwrap();
            assert_eq!(r.status(), 200);
            assert_eq!(r.header("content-type"), Some("text/event-stream"));
            let mut all = Vec::new();
            while let Some(piece) = r.chunk().await.unwrap() {
                all.extend_from_slice(&piece);
            }
            let text = String::from_utf8(all).unwrap();
            assert_eq!(text.matches("t4").count(), 1, "{text}");
            assert!(text.ends_with(last), "{text}");
        }
        assert_eq!(seen.borrow().requests[1].0, "/v1/messages");
    });
}

#[test]
fn errors_come_in_the_client_s_api() {
    run(async {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let e = engine(seen.clone());
        let url = front(
            Gateway::builder()
                .model(Model::new("m").backend(Backend::url(&e)))
                .model(Model::new("mlx").backend(Backend::url(&e).engine(Engine::Mlx)))
                .build()
                .unwrap(),
        );
        let r = post(&format!("{url}/v1/chat/completions"), r#"{"model":"nope"}"#).await;
        assert_eq!(r.status(), 404);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4401"));
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["error"]["code"], "GIONG-E4401");
        assert_eq!(v["error"]["type"], "invalid_request_error");
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("served: m, mlx"));

        let r = post(&format!("{url}/v1/messages"), r#"{"model":"nope"}"#).await;
        assert_eq!(r.status(), 404);
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "not_found_error");
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("GIONG-E4401"));

        for body in [
            r#"{"model":"m","#,
            r#"{"messages":[]}"#,
            r#"{"model":"m","stream":1}"#,
        ] {
            let r = post(&format!("{url}/v1/chat/completions"), body).await;
            assert_eq!(r.status(), 400, "{body}");
            assert_eq!(r.header("giong-error"), Some("GIONG-E4408"), "{body}");
        }

        let r = post(
            &format!("{url}/v1/messages/count_tokens"),
            r#"{"model":"mlx","messages":[]}"#,
        )
        .await;
        assert_eq!(r.status(), 400);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4409"));
        // The OpenAI API reaches the same engine.
        let r = post(
            &format!("{url}/v1/chat/completions"),
            r#"{"model":"mlx","messages":[]}"#,
        )
        .await;
        assert_eq!(r.status(), 200);

        let r = Client::new()
            .get(&format!("{url}/v1/chat/completions"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 405);
        let r = Client::new()
            .get(&format!("{url}/v2/nothing"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404);
    });
}

#[test]
fn an_engine_that_is_down_is_a_coded_502() {
    run(async {
        // A port nothing listens on: bind one, read its number, close it.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = front(
            Gateway::builder()
                .model(Model::new("m").backend(Backend::url(&format!("http://127.0.0.1:{port}"))))
                .build()
                .unwrap(),
        );
        let r = post(&format!("{url}/v1/chat/completions"), r#"{"model":"m"}"#).await;
        assert_eq!(r.status(), 502);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4410"));
        let r = post(&format!("{url}/v1/messages"), r#"{"model":"m"}"#).await;
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["error"]["type"], "api_error");
    });
}

#[test]
fn an_engine_never_gets_more_than_its_slots() {
    run(async {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let e = engine(seen.clone());
        let url = front(
            Gateway::builder()
                .model(Model::new("m").backend(Backend::url(&e).slots(2)))
                .build()
                .unwrap(),
        );
        let mut tasks = Vec::new();
        for _ in 0..6 {
            let url = url.clone();
            tasks.push(giong::spawn(async move {
                post(
                    &format!("{url}/v1/chat/completions"),
                    r#"{"model":"m","hold_ms":60}"#,
                )
                .await
                .status()
            }));
        }
        for t in tasks {
            assert_eq!(t.await.unwrap(), 200);
        }
        let s = seen.borrow();
        assert_eq!(s.requests.len(), 6);
        assert_eq!(s.most, 2, "the engine had more requests at once than slots");
    });
}

#[test]
fn a_full_queue_and_a_long_wait_are_refused() {
    run(async {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let e = engine(seen.clone());
        let url = front(
            Gateway::builder()
                .model(Model::new("m").backend(Backend::url(&e)))
                .queue(1, Duration::from_millis(300))
                .build()
                .unwrap(),
        );
        let busy = {
            let url = url.clone();
            giong::spawn(async move {
                post(
                    &format!("{url}/v1/chat/completions"),
                    r#"{"model":"m","hold_ms":800}"#,
                )
                .await
                .status()
            })
        };
        giong::time::sleep(Duration::from_millis(100)).await;
        let waits = {
            let url = url.clone();
            giong::spawn(async move {
                let r = post(&format!("{url}/v1/chat/completions"), r#"{"model":"m"}"#).await;
                (r.status(), r.header("giong-error").map(str::to_owned))
            })
        };
        giong::time::sleep(Duration::from_millis(100)).await;
        let r = post(&format!("{url}/v1/messages"), r#"{"model":"m"}"#).await;
        assert_eq!(r.status(), 529);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4403"));
        assert_eq!(r.header("retry-after"), Some("1"));
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["error"]["type"], "overloaded_error");
        let (status, code) = waits.await.unwrap();
        assert_eq!((status, code.as_deref()), (503, Some("GIONG-E4404")));
        assert_eq!(busy.await.unwrap(), 200);
    });
}

#[test]
fn a_client_that_leaves_stops_the_engine_and_frees_the_slot() {
    run(async {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let e = engine(seen.clone());
        let g = Gateway::builder()
            .model(Model::new("m").backend(Backend::url(&e).slots(1)))
            .build()
            .unwrap();
        let url = front(g.clone());
        let mut r = Client::new()
            .post(&format!("{url}/v1/chat/completions"))
            .body(br#"{"model":"m","stream":true,"pieces":1000,"gap_ms":5}"#.to_vec())
            .send_streaming()
            .await
            .unwrap();
        assert!(r.chunk().await.unwrap().is_some());
        assert_eq!(g.status().models()[0].backends()[0].in_flight(), 1);
        let left = Instant::now();
        drop(r);
        while seen.borrow().cancelled == 0 || g.status().models()[0].backends()[0].in_flight() != 0
        {
            assert!(
                left.elapsed() < Duration::from_secs(5),
                "the slot was not freed"
            );
            giong::time::sleep(Duration::from_millis(5)).await;
        }
        // The slot is taken again at once.
        let r = post(&format!("{url}/v1/chat/completions"), r#"{"model":"m"}"#).await;
        assert_eq!(r.status(), 200);
    });
}

#[test]
fn lists_models_in_both_forms_and_reports_status() {
    run(async {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let e = engine(seen.clone());
        let url = front(
            Gateway::builder()
                .model(
                    Model::new("m")
                        .alias("gpt-4o")
                        .backend(Backend::url(&e).slots(3)),
                )
                .build()
                .unwrap(),
        );
        let c = Client::new();
        let r = c.get(&format!("{url}/v1/models")).send().await.unwrap();
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["object"], "list");
        assert_eq!(v["data"][1]["id"], "gpt-4o");
        let r = c
            .get(&format!("{url}/v1/models"))
            .header("anthropic-version", "2023-06-01")
            .send()
            .await
            .unwrap();
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["data"][0]["type"], "model");
        assert_eq!(v["last_id"], "gpt-4o");
        let r = c
            .get(&format!("{url}/v1/models/gpt-4o"))
            .send()
            .await
            .unwrap();
        assert_eq!(giong_json::parse_bytes(r.body()).unwrap()["id"], "gpt-4o");
        let r = c.get(&format!("{url}/v1/models/x")).send().await.unwrap();
        assert_eq!(r.status(), 404);
        let r = c
            .get(&format!("{url}/v1/gateway/status"))
            .send()
            .await
            .unwrap();
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["models"][0]["backends"][0]["slots"], 3);
        assert_eq!(v["models"][0]["backends"][0]["in_flight"], 0);
        let r = c.get(&format!("{url}/health")).send().await.unwrap();
        assert_eq!(r.body(), b"ok");
    });
}

#[test]
fn serves_loopback_only() {
    giong::block_on(async {
        let g = Gateway::builder()
            .model(Model::new("m").backend(Backend::url("http://127.0.0.1:1")))
            .build()
            .unwrap();
        let e = g.serve("0.0.0.0:0".parse().unwrap()).await.unwrap_err();
        assert_eq!(e.code(), "GIONG-E4407");
    });
}

#[test]
fn reads_a_configuration_file() {
    let dir = std::env::temp_dir().join(format!("giong-gateway-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.json");
    std::fs::write(
        &path,
        r#"{"models":[{"name":"m","backends":[{"url":"http://127.0.0.1:8080","slots":2}]}]}"#,
    )
    .unwrap();
    let g = Gateway::from_config(&path).unwrap();
    assert_eq!(g.status().models()[0].backends()[0].slots(), 2);
    std::fs::write(&path, r#"{"models":[],"listen":"x"}"#).unwrap();
    let e = Gateway::from_config(&path).unwrap_err();
    assert_eq!(e.code(), "GIONG-E4400");
    assert!(e.detail().contains("unknown field \"listen\""), "{e}");
    let e = Gateway::from_config(dir.join("missing.json")).unwrap_err();
    assert!(e.detail().starts_with("cannot read"), "{e}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn translates_anthropic_requests_for_an_engine_that_speaks_only_openai() {
    run(async {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let e = engine(seen.clone());
        let url = front(
            Gateway::builder()
                .model(
                    Model::new("claude-haiku").backend(
                        Backend::url(&e)
                            .engine(Engine::Mlx)
                            .engine_model("mlx-community/qwen3"),
                    ),
                )
                .model(
                    Model::new("small")
                        .backend(Backend::url(&e).engine(Engine::Mlx).engine_model("fail")),
                )
                .build()
                .unwrap(),
        );
        let ask = r#"{"model":"claude-haiku","max_tokens":64,"system":[{"type":"text","text":"Be brief.","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":"Hi"}]}"#;

        // Whole.
        let r = post(&format!("{url}/v1/messages"), ask).await;
        assert_eq!(r.status(), 200);
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["type"], "message");
        assert_eq!(v["model"], "claude-haiku");
        assert_eq!(v["content"][0]["text"], "hello");
        assert_eq!(v["stop_reason"], "end_turn");
        let last = seen.borrow().requests.last().cloned().unwrap();
        assert_eq!(last.0, "/v1/chat/completions");
        assert_eq!(last.1, "mlx-community/qwen3");

        // Streamed.
        let streamed = ask.replacen('{', r#"{"stream":true,"#, 1);
        let r = post(&format!("{url}/v1/messages"), &streamed).await;
        assert_eq!(r.status(), 200);
        assert_eq!(r.header("content-type"), Some("text/event-stream"));
        let text = std::str::from_utf8(r.body()).unwrap();
        let events: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("event: "))
            .collect();
        assert_eq!(
            events,
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop",
            ],
            "{text}"
        );
        assert!(text.contains(r#""text_delta","text":"t2""#), "{text}");

        // What has no form in OpenAI's API is refused, by name.
        let r = post(
            &format!("{url}/v1/messages"),
            r#"{"model":"claude-haiku","max_tokens":9,"tools":[{"type":"web_search_20250305","name":"web_search"}],"messages":[]}"#,
        )
        .await;
        assert_eq!(r.status(), 400);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4409"));
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("web_search_20250305"));

        // The engine's own error keeps its status, in Anthropic's form.
        let r = post(
            &format!("{url}/v1/messages"),
            r#"{"model":"small","max_tokens":9,"messages":[{"role":"user","content":"Hi"}]}"#,
        )
        .await;
        assert_eq!(r.status(), 400);
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "invalid_request_error");
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("longer than the context"));
    });
}
