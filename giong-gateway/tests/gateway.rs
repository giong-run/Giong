//! The gateway against mock engines on loopback: passthrough of both APIs,
//! streamed and whole, translation for an engine that speaks only OpenAI's,
//! model rewriting, slots and the queue, routing policies, engines that
//! fail, cancellation, API keys, rate limits, signed receipts, and errors
//! in each API's own form.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong_gateway::{Backend, Engine, Gateway, Model, Policy, QueueOrder, Receipts};
use giong_http::client::Client;
use giong_http::{Body, Request, Response, Server};

/// What a mock engine saw.
#[derive(Default)]
struct Seen {
    requests: Vec<(String, String, Option<String>)>, // path, model, authorization
    /// The first words of each request's first message, if it has one.
    firsts: Vec<String>,
    now: usize,
    most: usize,
    cancelled: usize,
}

/// A mock engine: answers OpenAI and Anthropic requests with fixed text,
/// whole or as SSE. The request's own fields steer it: `hold_ms` (wait
/// before answering), `pieces` (events in a stream), `gap_ms` (between
/// events), `prompt_tokens` (an OpenAI answer then has a `usage` with
/// these prompt tokens and 1 completion token; a stream, in a last
/// chunk).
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
        if let Some(text) = v["messages"][0]["content"].as_str() {
            s.firsts
                .push(text.split(',').next().unwrap_or("").to_owned());
        }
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
    let usage = v["prompt_tokens"]
        .as_u64()
        .map(|p| format!(r#","usage":{{"prompt_tokens":{p},"completion_tokens":1}}"#))
        .unwrap_or_default();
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
                r#"{{"id":"c1","object":"chat.completion","model":"{model}","choices":[{{"index":0,"message":{{"role":"assistant","content":"hello"}},"finish_reason":"stop"}}]{usage}}}"#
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
        if ok && !usage.is_empty() && !anthropic {
            let last = format!("data: {{\"id\":\"c1\",\"choices\":[]{usage}}}\n\n");
            ok = tx.send(last).await.is_ok();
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
    post_with(url, body, &[]).await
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
        let url = front(
            Gateway::builder()
                .model(Model::new("m").backend(Backend::url(&hang_up_engine())))
                .build()
                .unwrap(),
        );
        let r = post(&format!("{url}/v1/chat/completions"), r#"{"model":"m"}"#).await;
        assert_eq!(r.status(), 502);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4410"));
        // Now set aside: the next request is refused at once, by name.
        let r = post(&format!("{url}/v1/messages"), r#"{"model":"m"}"#).await;
        assert_eq!(r.status(), 503);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4402"));
        assert_eq!(r.header("retry-after"), Some("1"));
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["error"]["type"], "api_error");
        let text = v["error"]["message"].as_str().unwrap();
        assert!(text.contains("1 failures, tried again in"), "{text}");
    });
}

/// An engine that is down: it hangs up on every connection before
/// reading a byte. It keeps its port, so no other server of the test run
/// can take it: a port bound and closed to get one nothing listens on was
/// taken by the test's own gateway once (Linux hands a freed port out
/// again), which then sent requests to itself.
fn hang_up_engine() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    giong::spawn(async move {
        while let Ok(conn) = listener.accept().await {
            drop(conn);
        }
    });
    url
}

/// What llama.cpp answers, from its API and `/health` alike, while it
/// loads a model.
const LOADING: &str =
    r#"{"error":{"code":503,"message":"Loading model","type":"unavailable_error"}}"#;

/// An engine that answers `503` with `LOADING` until `ready` has passed,
/// then answers chats and its health check with `200`; the number of
/// requests (not health checks) it got. `ready` of `None`: never ready.
fn warming_engine(ready: Option<Instant>) -> (String, Rc<RefCell<usize>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let count = Rc::new(RefCell::new(0));
    let c = count.clone();
    giong::spawn(async move {
        Server::new()
            .serve(listener, move |req: Request| {
                if req.method() == "POST" {
                    *c.borrow_mut() += 1;
                }
                let warm = ready.is_some_and(|t| Instant::now() >= t);
                async move {
                    if !warm {
                        return Response::new(503)
                            .header("content-type", "application/json")
                            .body(LOADING);
                    }
                    Response::new(200).header("content-type", "application/json").body(
                        r#"{"id":"c","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"warm"},"finish_reason":"stop"}]}"#,
                    )
                }
            })
            .await;
    });
    (url, count)
}

/// An engine that loads its model for good.
fn loading_engine() -> (String, Rc<RefCell<usize>>) {
    warming_engine(None)
}

/// An engine that answers every request with `status` and `body`; the
/// number of requests it got.
fn failing_engine(status: u16, body: &'static str) -> (String, Rc<RefCell<usize>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let count = Rc::new(RefCell::new(0));
    let c = count.clone();
    giong::spawn(async move {
        Server::new()
            .serve(listener, move |req: Request| {
                if req.method() == "POST" {
                    *c.borrow_mut() += 1;
                }
                async move {
                    Response::new(status)
                        .header("content-type", "application/json")
                        .body(body)
                }
            })
            .await;
    });
    (url, count)
}

#[test]
fn a_failing_engine_is_passed_over_and_the_request_sent_again() {
    run(async {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let good = engine(seen.clone());
        let (loading, loads) = loading_engine();
        // Round robin starts with the first: the engine that hangs up, then
        // the loading engine; the request ends on the good one, answered.
        // The loading engine is waited for, not counted as failing.
        let gateway = Gateway::builder()
            .model(
                Model::new("m")
                    .policy(Policy::RoundRobin)
                    .backend(Backend::url(&hang_up_engine()))
                    .backend(Backend::url(&loading))
                    .backend(Backend::url(&good)),
            )
            .build()
            .unwrap();
        let url = front(gateway.clone());
        let r = post(&format!("{url}/v1/chat/completions"), r#"{"model":"m"}"#).await;
        assert_eq!(r.status(), 200);
        assert_eq!(*loads.borrow(), 1);
        let status = gateway.status();
        let b = status.models()[0].backends();
        assert_eq!(
            b.iter()
                .map(|b| (b.healthy(), b.failures()))
                .collect::<Vec<_>>(),
            [(false, 1), (false, 0), (true, 0)]
        );
        assert!(gateway
            .status()
            .to_json()
            .contains("\"healthy\":false,\"failures\":1"));
        // While the two are set aside, every request goes to the good one.
        for _ in 0..3 {
            let r = post(&format!("{url}/v1/chat/completions"), r#"{"model":"m"}"#).await;
            assert_eq!(r.status(), 200);
        }
        assert_eq!(*loads.borrow(), 1);
        assert_eq!(seen.borrow().requests.len(), 4);
    });
}

#[test]
fn the_last_engine_s_failure_is_the_client_s_answer() {
    run(async {
        let (busy, tries) = failing_engine(503, r#"{"error":"overloaded"}"#);
        let (broken, _) = failing_engine(502, r#"{"error":"bad gateway"}"#);
        let gateway = Gateway::builder()
            .model(Model::new("busy").backend(Backend::url(&busy)))
            .model(Model::new("broken").backend(Backend::url(&broken)))
            .build()
            .unwrap();
        let url = front(gateway.clone());
        // No other engine to try: the engine's own answer is passed on, a
        // 503 that does not say it is loading too.
        for (model, status, text) in [("busy", 503, "overloaded"), ("broken", 502, "bad gateway")] {
            let r = post(
                &format!("{url}/v1/chat/completions"),
                &format!(r#"{{"model":"{model}"}}"#),
            )
            .await;
            assert_eq!(r.status(), status);
            assert!(std::str::from_utf8(r.body()).unwrap().contains(text));
        }
        assert_eq!(*tries.borrow(), 1);
        let status = gateway.status();
        assert_eq!(status.models()[0].backends()[0].failures(), 1);
    });
}

#[test]
fn requests_wait_for_an_engine_that_loads_its_model() {
    run(async {
        let began = Instant::now();
        let (warming, tries) = warming_engine(Some(began + Duration::from_millis(1500)));
        let gateway = Gateway::builder()
            .model(Model::new("m").backend(Backend::url(&warming).engine(Engine::LlamaCpp)))
            .build()
            .unwrap();
        let url = front(gateway.clone());
        // The engine says it is loading: the request waits in the queue
        // rather than failing, and the health check brings the engine back
        // once it is ready.
        let r = post(&format!("{url}/v1/chat/completions"), r#"{"model":"m"}"#).await;
        assert_eq!(r.status(), 200, "{:?}", std::str::from_utf8(r.body()));
        assert!(std::str::from_utf8(r.body()).unwrap().contains("warm"));
        let took = began.elapsed();
        assert!(took >= Duration::from_millis(1400), "{took:?}");
        assert!(took < Duration::from_secs(15), "{took:?}");
        assert!(*tries.borrow() >= 2);
        let status = gateway.status();
        let b = &status.models()[0].backends()[0];
        assert_eq!((b.healthy(), b.failures()), (true, 0));
    });
}

#[test]
fn an_engine_that_never_finishes_loading_times_the_request_out() {
    run(async {
        let (loading, _) = loading_engine();
        let url = front(
            Gateway::builder()
                .model(Model::new("m").backend(Backend::url(&loading)))
                .queue(8, Duration::from_millis(500))
                .build()
                .unwrap(),
        );
        let began = Instant::now();
        let r = post(&format!("{url}/v1/chat/completions"), r#"{"model":"m"}"#).await;
        // Not E4402 (no healthy engine): the engine is coming, the request
        // waited for it as long as the queue allows.
        assert_eq!(r.status(), 503);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4404"));
        assert!(began.elapsed() >= Duration::from_millis(450));
        // A second request waits too, rather than be refused at once.
        let r = post(&format!("{url}/v1/messages"), r#"{"model":"m"}"#).await;
        assert_eq!(r.header("giong-error"), Some("GIONG-E4404"));
    });
}

#[test]
fn a_conversation_stays_on_the_engine_that_holds_its_cache() {
    run(async {
        let seen: Vec<_> = (0..3)
            .map(|_| Rc::new(RefCell::new(Seen::default())))
            .collect();
        let mut model = Model::new("m");
        for s in &seen {
            model = model.backend(Backend::url(&engine(s.clone())).slots(4));
        }
        let url = front(Gateway::builder().model(model).build().unwrap());
        let counts = |seen: &[Rc<RefCell<Seen>>]| -> Vec<usize> {
            seen.iter().map(|s| s.borrow().requests.len()).collect()
        };
        // An agent's system prompt, shared by every conversation, and six
        // conversations of four turns each. The six turns of a round are
        // in flight together, sent 10 ms apart so they arrive in the same
        // order every round.
        let system = "You are a coding agent. ".repeat(100);
        let mut convs: Vec<Vec<String>> = vec![Vec::new(); 6];
        for turn in 0..4 {
            let before = counts(&seen);
            let mut tasks = Vec::new();
            for (c, history) in convs.iter_mut().enumerate() {
                history.push(format!(
                    r#"{{"role":"user","content":"conversation {c}, turn {turn}: {}"}}"#,
                    "words ".repeat(120)
                ));
                history.push(format!(
                    r#"{{"role":"assistant","content":"answer {c}.{turn}: {}"}}"#,
                    "text ".repeat(120)
                ));
                let messages = &history[..history.len() - 1];
                let body = format!(
                    r#"{{"model":"m","hold_ms":200,"system":{:?},"messages":[{}]}}"#,
                    system,
                    messages.join(",")
                );
                let url = url.clone();
                tasks.push(giong::spawn(async move {
                    post(&format!("{url}/v1/messages"), &body).await.status()
                }));
                giong::time::sleep(Duration::from_millis(10)).await;
            }
            for t in tasks {
                assert_eq!(t.await.unwrap(), 200);
            }
            let after = counts(&seen);
            let delta: Vec<usize> = after.iter().zip(&before).map(|(a, b)| a - b).collect();
            // The six spread over the engines: none above 1.25 times its
            // share, rounded up.
            assert!(delta.iter().all(|&d| d <= 3), "turn {turn}: {delta:?}");
            if turn == 0 {
                assert!(delta.iter().filter(|&&d| d > 0).count() >= 2, "{delta:?}");
            }
        }
        // Each engine got whole conversations: every turn of one went to
        // the engine its first turn went to.
        for c in 0..6 {
            let name = format!("conversation {c}");
            let per_engine: Vec<usize> = seen
                .iter()
                .map(|s| s.borrow().firsts.iter().filter(|f| **f == name).count())
                .collect();
            assert!(per_engine.contains(&4), "{name}: {per_engine:?}");
        }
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
fn serves_loopback_only_without_keys() {
    giong::block_on(async {
        let g = Gateway::builder()
            .model(Model::new("m").backend(Backend::url("http://127.0.0.1:1")))
            .build()
            .unwrap();
        let e = g.serve("0.0.0.0:0".parse().unwrap()).await.unwrap_err();
        assert_eq!(e.code(), "GIONG-E4407");
        // With a key it serves any address: still serving after 200 ms.
        let g = Gateway::builder()
            .model(Model::new("m").backend(Backend::url("http://127.0.0.1:1")))
            .api_key_sha256(KEY_SHA256)
            .build()
            .unwrap();
        let served = giong::time::timeout(
            Duration::from_millis(200),
            g.serve("0.0.0.0:0".parse().unwrap()),
        )
        .await;
        assert!(served.is_err(), "{served:?}");
    });
}

/// The SHA-256 of `"sk-local-1"`.
const KEY_SHA256: &str = "04d211dcaabd51753e2c2b59c7840488cf93fa815217d2251b7ae4d8735fbb9a";

#[test]
fn api_keys_are_checked_and_never_passed_on() {
    run(async {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let url = front(
            Gateway::builder()
                .model(
                    Model::new("m")
                        .backend(Backend::url(&engine(seen.clone())).api_key("engine-key")),
                )
                .api_key_sha256(&sha256_hex("sk-other"))
                .api_key_sha256(&sha256_hex("sk-local-1").to_uppercase())
                .build()
                .unwrap(),
        );
        let chat = format!("{url}/v1/chat/completions");
        let body = r#"{"model":"m"}"#;
        // No key: OpenAI's form, 401, a challenge.
        let r = post(&chat, body).await;
        assert_eq!(r.status(), 401);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4407"));
        assert_eq!(r.header("www-authenticate"), Some("Bearer"));
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["error"]["type"], "authentication_error");
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("has no API key"));
        // A wrong one, in Anthropic's header and form.
        let r = post_with(
            &format!("{url}/v1/messages"),
            body,
            &[("x-api-key", "sk-local-2")],
        )
        .await;
        assert_eq!(r.status(), 401);
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["type"], "error");
        assert_eq!(v["error"]["type"], "authentication_error");
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not one of the gateway's"));
        // A bearer with any case and spaces, and x-api-key, both pass.
        let r = post_with(&chat, body, &[("authorization", "bearer  sk-local-1 ")]).await;
        assert_eq!(r.status(), 200);
        let r = post_with(
            &format!("{url}/v1/messages"),
            body,
            &[("x-api-key", "sk-other")],
        )
        .await;
        assert_eq!(r.status(), 200);
        // The engine got its own key, never the client's.
        let auths: Vec<_> = seen.borrow().requests.iter().map(|r| r.2.clone()).collect();
        assert_eq!(
            auths,
            [
                Some("Bearer engine-key".to_owned()),
                Some("Bearer engine-key".to_owned())
            ]
        );
        // Every route but the health check needs a key.
        let client = Client::new();
        for path in ["/v1/models", "/v1/gateway/status", "/metrics", "/nowhere"] {
            let r = client.get(&format!("{url}{path}")).send().await.unwrap();
            assert_eq!(r.status(), 401, "{path}");
        }
        let r = client.get(&format!("{url}/health")).send().await.unwrap();
        assert_eq!(r.status(), 200);
    });
}

/// The SHA-256 in hex of a test key, as `printf %s KEY | sha256sum` gives
/// it.
fn sha256_hex(key: &str) -> String {
    match key {
        "sk-local-1" => KEY_SHA256,
        "sk-other" => "3dcad332ca200026cb05197382714c13fbe0737dee3d327981a235067882d2d3",
        "a" => "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb",
        "b" => "3e23e8160039594a33894f6564e1b1348bbd7a0088d42c4acb73eeaed59c009d",
        _ => unreachable!("no digest for {key}"),
    }
    .to_owned()
}

#[test]
fn requests_over_the_rate_limit_are_refused_per_key() {
    run(async {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let url = front(
            Gateway::builder()
                .model(
                    Model::new("m")
                        .backend(Backend::url(&engine(seen)))
                        .rate_limit(2, 0),
                )
                .api_key_sha256(&sha256_hex("a"))
                .api_key_sha256(&sha256_hex("b"))
                .build()
                .unwrap(),
        );
        let chat = format!("{url}/v1/chat/completions");
        let body = r#"{"model":"m"}"#;
        for _ in 0..2 {
            let r = post_with(&chat, body, &[("authorization", "Bearer a")]).await;
            assert_eq!(r.status(), 200);
        }
        let r = post_with(&chat, body, &[("authorization", "Bearer a")]).await;
        assert_eq!(r.status(), 429);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4405"));
        assert_eq!(r.header("retry-after"), Some("30"));
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["error"]["type"], "requests");
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("2 requests a minute per API key"));
        // In Anthropic's form.
        let r = post_with(&format!("{url}/v1/messages"), body, &[("x-api-key", "a")]).await;
        assert_eq!(r.status(), 429);
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["error"]["type"], "rate_limit_error");
        // The other key has its own.
        let r = post_with(&chat, body, &[("authorization", "Bearer b")]).await;
        assert_eq!(r.status(), 200);
    });
}

#[test]
fn a_fair_queue_serves_a_quiet_key_between_a_busy_key_s_requests() {
    run(async {
        // One slot. Key a's first request holds it while four more of a's
        // and then two of b's queue up, in that order.
        let sent = [
            ("a", 0),
            ("a", 1),
            ("a", 2),
            ("a", 3),
            ("a", 4),
            ("b", 1),
            ("b", 2),
        ];
        for (order, served) in [
            (QueueOrder::Fifo, "a0 a1 a2 a3 a4 b1 b2"),
            // b starts level with a, then each goes in turn while both wait.
            (QueueOrder::FairByKey, "a0 a1 b1 a2 b2 a3 a4"),
        ] {
            let seen = Rc::new(RefCell::new(Seen::default()));
            let gateway = Gateway::builder()
                .model(
                    Model::new("m")
                        .backend(Backend::url(&engine(seen.clone())).slots(1))
                        .queue_order(order),
                )
                .api_key_sha256(&sha256_hex("a"))
                .api_key_sha256(&sha256_hex("b"))
                .build()
                .unwrap();
            let url = front(gateway.clone());
            let chat = format!("{url}/v1/chat/completions");
            let mut answers = Vec::new();
            for (i, (key, n)) in sent.into_iter().enumerate() {
                let chat = chat.clone();
                answers.push(giong::spawn(async move {
                    // The first holds the slot until the others have queued.
                    let hold = if i == 0 { 400 } else { 1 };
                    let body = format!(
                        r#"{{"model":"m","hold_ms":{hold},"messages":[{{"role":"user","content":"{key}{n},"}}]}}"#
                    );
                    let auth = format!("Bearer {key}");
                    post_with(&chat, &body, &[("authorization", &auth)])
                        .await
                        .status()
                }));
                // The next is sent once this one waits (the first: is at
                // the engine), so the queue's order is the order sent.
                loop {
                    let waiting = gateway.status().models()[0].waiting();
                    if waiting == i && seen.borrow().requests.len() == 1 {
                        break;
                    }
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
            }
            for a in answers {
                assert_eq!(a.await.unwrap(), 200);
            }
            assert_eq!(seen.borrow().firsts.join(" "), served, "{order:?}");
        }
    });
}

#[test]
fn a_full_fair_queue_makes_room_for_a_key_with_fewer_requests_waiting() {
    run(async {
        // One slot and a queue of two. Key a's first request holds the
        // slot while two more of a's fill the queue; then b's arrives.
        let sent = [("a", 0), ("a", 1), ("a", 2), ("b", 1)];
        for (order, statuses, served) in [
            // First come, first served: the queue is full, b is refused.
            (QueueOrder::Fifo, [200, 200, 200, 503], "a0 a1 a2"),
            // Fair: a's newest waiting request gives way to b's.
            (QueueOrder::FairByKey, [200, 200, 503, 200], "a0 a1 b1"),
        ] {
            let seen = Rc::new(RefCell::new(Seen::default()));
            let gateway = Gateway::builder()
                .model(
                    Model::new("m")
                        .backend(Backend::url(&engine(seen.clone())).slots(1))
                        .queue_order(order),
                )
                .queue(2, Duration::from_secs(5))
                .api_key_sha256(&sha256_hex("a"))
                .api_key_sha256(&sha256_hex("b"))
                .build()
                .unwrap();
            let url = front(gateway.clone());
            let chat = format!("{url}/v1/chat/completions");
            let mut answers = Vec::new();
            let refused = Rc::new(Cell::new(0));
            for (i, (key, n)) in sent.into_iter().enumerate() {
                let (chat, count) = (chat.clone(), refused.clone());
                answers.push(giong::spawn(async move {
                    let hold = if i == 0 { 1000 } else { 1 };
                    let body = format!(
                        r#"{{"model":"m","hold_ms":{hold},"messages":[{{"role":"user","content":"{key}{n},"}}]}}"#
                    );
                    let auth = format!("Bearer {key}");
                    let r = post_with(&chat, &body, &[("authorization", &auth)]).await;
                    if r.status() != 200 {
                        count.set(count.get() + 1);
                    }
                    (r.status(), r.header("giong-error").map(str::to_owned))
                }));
                // The next is sent once this one waits (the first: is at
                // the engine). The last arrives to a full queue: one
                // request is refused, while the first still holds the slot.
                loop {
                    let waiting = gateway.status().models()[0].waiting();
                    let there = if i < 3 {
                        waiting == i
                    } else {
                        refused.get() == 1
                    };
                    let at_engine = seen.borrow().requests.len();
                    if there && at_engine == 1 {
                        break;
                    }
                    assert!(
                        at_engine <= 1,
                        "{order:?}: the slot came free before {key}{n} was sent"
                    );
                    giong::time::sleep(Duration::from_millis(1)).await;
                }
            }
            for (a, want) in answers.into_iter().zip(statuses) {
                let (status, code) = a.await.unwrap();
                assert_eq!(status, want, "{order:?}");
                if want != 200 {
                    assert_eq!(code.as_deref(), Some("GIONG-E4403"), "{order:?}");
                }
            }
            let mut firsts = seen.borrow().firsts.clone();
            firsts.sort();
            assert_eq!(firsts.join(" "), served, "{order:?}");
        }
    });
}

#[test]
fn tokens_are_limited_and_set_right_from_the_usage() {
    run(async {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let url = front(
            Gateway::builder()
                .model(
                    Model::new("m")
                        .backend(Backend::url(&engine(seen)))
                        .rate_limit(0, 1000),
                )
                .build()
                .unwrap(),
        );
        let chat = format!("{url}/v1/chat/completions");
        // About 770 tokens (3080 bytes) each, but the engine says 9.
        let pad = "x".repeat(3000);
        for stream in [false, true, false, true] {
            let body =
                format!(r#"{{"model":"m","stream":{stream},"prompt_tokens":8,"pad":"{pad}"}}"#);
            let r = post(&chat, &body).await;
            assert_eq!(r.status(), 200, "stream {stream}");
            // The stream is settled when it ends, after the client read it.
            giong::time::sleep(Duration::from_millis(20)).await;
        }
        // Without usage the estimate stands: the bucket is empty now.
        let body = format!(r#"{{"model":"m","pad":"{pad}"}}"#);
        assert_eq!(post(&chat, &body).await.status(), 200);
        let r = post(&chat, &body).await;
        assert_eq!(r.status(), 429);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4406"));
        let v = giong_json::parse_bytes(r.body()).unwrap();
        assert_eq!(v["error"]["type"], "tokens");
        // Counting tokens costs none.
        let r = post(
            &format!("{url}/v1/messages/count_tokens"),
            r#"{"model":"m"}"#,
        )
        .await;
        assert_ne!(r.status(), 429);
    });
}

#[test]
fn an_engine_that_refuses_connections_is_a_coded_502() {
    run(async {
        let url = front(
            Gateway::builder()
                .model(
                    Model::new("m")
                        .backend(Backend::url(&format!("http://127.0.0.1:{}", closed_port()))),
                )
                .build()
                .unwrap(),
        );
        let r = post(&format!("{url}/v1/chat/completions"), r#"{"model":"m"}"#).await;
        assert_eq!(r.status(), 502);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4410"));
        let r = post(&format!("{url}/v1/chat/completions"), r#"{"model":"m"}"#).await;
        assert_eq!(r.header("giong-error"), Some("GIONG-E4402"));
    });
}

/// A port nothing listens on, below Linux's ephemeral range (32768 and up)
/// so that no `bind` to port 0 in the test run can be handed it.
fn closed_port() -> u16 {
    let start = 20000 + (std::process::id() % 5000) as u16;
    (start..32000)
        .find(|&p| std::net::TcpListener::bind(("127.0.0.1", p)).is_ok())
        .expect("a free port below 32000")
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

#[test]
fn metrics_count_answers_tokens_errors_and_engines() {
    run(async {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let engine_url = engine(seen);
        let url = front(
            Gateway::builder()
                .model(Model::new("m").backend(Backend::url(&engine_url).slots(3)))
                .build()
                .unwrap(),
        );
        let chat = format!("{url}/v1/chat/completions");
        let r = post(&chat, r#"{"model":"m","prompt_tokens":10}"#).await;
        assert_eq!(r.status(), 200);
        let r = post(
            &chat,
            r#"{"model":"m","stream":true,"pieces":4,"gap_ms":5,"prompt_tokens":7}"#,
        )
        .await;
        assert_eq!(r.status(), 200);
        let r = post(&chat, r#"{"model":"fail"}"#).await;
        assert_eq!(r.status(), 404);
        let r = post(&format!("{url}/v1/messages"), r#"{"model":"m"}"#).await;
        assert_eq!(r.status(), 200);
        // The stream is counted when it ends, after the client has read it.
        giong::time::sleep(Duration::from_millis(20)).await;
        let r = Client::new()
            .get(&format!("{url}/metrics"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert!(r
            .header("content-type")
            .unwrap()
            .starts_with("text/plain; version=0.0.4"));
        let text = std::str::from_utf8(r.body()).unwrap().to_owned();
        let has = |line: &str| assert!(text.contains(line), "no {line} in:\n{text}");
        has("giong_gateway_requests_total{model=\"m\",status=\"2xx\"} 3\n");
        // From the usage of each: 10 + 7 + 3 in, 1 + 1 + 1 out.
        has("giong_gateway_tokens_total{model=\"m\",kind=\"input\"} 20\n");
        has("giong_gateway_tokens_total{model=\"m\",kind=\"output\"} 3\n");
        has("giong_gateway_errors_total{code=\"GIONG-E4401\"} 1\n");
        has(&format!(
            "giong_gateway_time_to_first_byte_seconds_count{{model=\"m\",engine=\"{engine_url}\"}} 3\n"
        ));
        has("giong_gateway_request_duration_seconds_count{model=\"m\"} 3\n");
        has("giong_gateway_queue_wait_seconds_count{model=\"m\"} 3\n");
        // 4 pieces 5 ms apart, then the usage chunk and [DONE] (which may
        // come as one): 4 or 5 gaps.
        let gaps = text
            .lines()
            .find_map(|l| l.strip_prefix("giong_gateway_stream_gap_seconds_count{model=\"m\"} "))
            .unwrap();
        assert!(gaps == "4" || gaps == "5", "{gaps}");
        has(&format!(
            "giong_gateway_engine_slots{{model=\"m\",engine=\"{engine_url}\"}} 3\n"
        ));
        has(&format!(
            "giong_gateway_engine_healthy{{model=\"m\",engine=\"{engine_url}\"}} 1\n"
        ));
        has(&format!(
            "giong_gateway_engine_in_flight{{model=\"m\",engine=\"{engine_url}\"}} 0\n"
        ));
        has("giong_gateway_waiting{model=\"m\"} 0\n");
        // OpenMetrics when the scraper asks for it.
        let r = Client::new()
            .get(&format!("{url}/metrics"))
            .header("accept", "application/openmetrics-text; version=1.0.0")
            .send()
            .await
            .unwrap();
        assert!(r
            .header("content-type")
            .unwrap()
            .starts_with("application/openmetrics-text"));
        assert!(std::str::from_utf8(r.body()).unwrap().ends_with("# EOF\n"));
    });
}

#[test]
fn a_served_gateway_shows_its_engines_to_giong_mcp() {
    run(async {
        let g = Gateway::builder()
            .model(Model::new("m").backend(Backend::url("http://127.0.0.1:1").slots(2)))
            .build()
            .unwrap();
        // Two serves (as two workers would): the sources come once.
        giong::spawn(g.clone().serve("127.0.0.1:0".parse().unwrap()));
        giong::spawn(g.serve("127.0.0.1:0".parse().unwrap()));
        giong::time::sleep(Duration::from_millis(20)).await;
        let snap = giong::observe::snapshot();
        let mut sources: Vec<_> = snap
            .sources
            .iter()
            .map(|s| (s.kind, s.name.clone(), s.stats.clone()))
            .collect();
        sources.sort();
        assert_eq!(
            sources,
            [
                (
                    "gateway engine",
                    "m http://127.0.0.1:1".to_owned(),
                    vec![
                        ("in_flight", 0),
                        ("slots", 2),
                        ("healthy", 1),
                        ("failures", 0),
                        ("loading", 0)
                    ]
                ),
                (
                    "gateway model",
                    "m".to_owned(),
                    vec![("waiting", 0), ("broken_streams", 0)]
                ),
            ]
        );
    });
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn every_answer_gets_a_signed_receipt_that_verifies_offline() {
    run(async {
        // The ML-DSA-65 key of giong-tls's tests, written where the gateway
        // reads it (no file of the repository is read at run time).
        let dir = std::env::temp_dir().join(format!("giong-gw-receipts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("receipt-key.pem");
        std::fs::write(
            &key,
            include_bytes!("../../giong-tls/tests/data/mldsa/client.key"),
        )
        .unwrap();
        let log = dir.join("log");
        let seen = Rc::new(RefCell::new(Seen::default()));
        let url = front(
            Gateway::builder()
                .model(Model::new("m").backend(Backend::url(&engine(seen.clone()))))
                .receipts(Receipts::new(&key, &log))
                .build()
                .unwrap(),
        );
        let chat = format!("{url}/v1/chat/completions");
        let whole = r#"{"model":"m","prompt_tokens":7,"messages":[]}"#;
        let streamed = r#"{"model":"m","stream":true,"prompt_tokens":5,"messages":[]}"#;
        let a = post(&chat, whole).await;
        let b = post(&chat, streamed).await;
        assert_eq!((a.status(), b.status()), (200, 200));
        let id = |r: &giong_http::client::Response| -> u64 {
            r.header("giong-receipt").unwrap().parse().unwrap()
        };
        let (ia, ib) = (id(&a), id(&b));
        assert_ne!(ia, ib);
        let get = |n: String| {
            let url = url.clone();
            async move {
                Client::new()
                    .get(&format!("{url}/v1/receipts/{n}"))
                    .send()
                    .await
                    .unwrap()
            }
        };
        let public = std::fs::read(log.join("public-key.pem")).unwrap();
        for (n, answer, input) in [(ia, &a, 7), (ib, &b, 5)] {
            // Signed once a second: until then, a coded 404 that says when
            // to ask again.
            let r = loop {
                let r = get(n.to_string()).await;
                if r.status() == 200 {
                    break r;
                }
                assert_eq!(r.status(), 404);
                assert_eq!(r.header("giong-error"), Some("GIONG-E4417"));
                assert_eq!(r.header("retry-after"), Some("1"));
                giong::time::sleep(Duration::from_millis(100)).await;
            };
            let receipt = r.body().to_vec();
            let said = giong_gateway::verify_receipt(&receipt, &public).unwrap();
            assert!(said.starts_with(&format!("ok: receipt {n} ")), "{said}");
            let v = giong_json::parse_bytes(&receipt).unwrap();
            assert_eq!(v["model"].as_str(), Some("m"));
            assert_eq!(v["status"].as_u64(), Some(200));
            assert_eq!(v["input_tokens"].as_u64(), Some(input));
            assert_eq!(v["output_tokens"].as_u64(), Some(1));
            // The hash of exactly what the client got.
            assert_eq!(
                v["response_sha256"].as_str().unwrap(),
                hex(&giong_tls::sibling::Sha256::digest(answer.body()))
            );
            // A receipt changed by one token no longer holds.
            let text = String::from_utf8(receipt.clone()).unwrap();
            let forged = text.replace("\"output_tokens\":1", "\"output_tokens\":2");
            assert!(giong_gateway::verify_receipt(forged.as_bytes(), &public).is_err());
        }
        // The log has the batch, with both leaves.
        let lines = std::fs::read_to_string(log.join("receipts.jsonl")).unwrap();
        let leaves: usize = lines
            .lines()
            .map(|l| {
                giong_json::parse_bytes(l.as_bytes()).unwrap()["count"]
                    .as_u64()
                    .unwrap() as usize
            })
            .sum();
        assert_eq!(leaves, 2);
        // A number never given out, and one that is no number.
        for n in ["999", "x"] {
            let r = get(n.into()).await;
            assert_eq!(r.status(), 404);
            assert_eq!(r.header("giong-error"), Some("GIONG-E4417"));
        }
        // A gateway started again on the same folder goes on after every
        // number the first one gave: a number names one answer for good.
        let batch_of = |receipt: &[u8]| giong_json::parse_bytes(receipt).unwrap()["batch"].as_u64();
        let first_batch = batch_of(get(ib.to_string()).await.body()).unwrap();
        let again = front(
            Gateway::builder()
                .model(Model::new("m").backend(Backend::url(&engine(seen.clone()))))
                .receipts(Receipts::new(&key, &log))
                .build()
                .unwrap(),
        );
        let c = post(&format!("{again}/v1/chat/completions"), whole).await;
        let ic = id(&c);
        assert!(ic > ia.max(ib), "{ic} after {ia} and {ib}");
        let r = loop {
            let r = Client::new()
                .get(&format!("{again}/v1/receipts/{ic}"))
                .send()
                .await
                .unwrap();
            if r.status() == 200 {
                break r;
            }
            assert_eq!(r.header("retry-after"), Some("1"));
            giong::time::sleep(Duration::from_millis(100)).await;
        };
        giong_gateway::verify_receipt(r.body(), &public).unwrap();
        assert!(batch_of(r.body()).unwrap() > first_batch);
        // The first gateway's receipts are in the log, not in its memory.
        let r = Client::new()
            .get(&format!("{again}/v1/receipts/{ia}"))
            .send()
            .await
            .unwrap();
        assert_eq!((r.status(), r.header("retry-after")), (404, None));
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn an_answer_that_cannot_be_translated_still_counts_and_gets_no_receipt() {
    run(async {
        let dir =
            std::env::temp_dir().join(format!("giong-gw-untranslated-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("receipt-key.pem");
        std::fs::write(
            &key,
            include_bytes!("../../giong-tls/tests/data/mldsa/client.key"),
        )
        .unwrap();
        // An OpenAI-only engine whose answer has tokens and no choices.
        let (e, _) = failing_engine(
            200,
            r#"{"id":"c1","usage":{"prompt_tokens":9,"completion_tokens":2}}"#,
        );
        let url = front(
            Gateway::builder()
                .model(Model::new("t").backend(Backend::url(&e).engine(Engine::Mlx)))
                .receipts(Receipts::new(&key, dir.join("log")))
                .build()
                .unwrap(),
        );
        let r = post(
            &format!("{url}/v1/messages"),
            r#"{"model":"t","max_tokens":8,"messages":[{"role":"user","content":"Hi"}]}"#,
        )
        .await;
        assert_eq!(r.status(), 502);
        assert_eq!(r.header("giong-error"), Some("GIONG-E4410"));
        assert_eq!(r.header("giong-receipt"), None);
        let metrics = Client::new()
            .get(&format!("{url}/metrics"))
            .send()
            .await
            .unwrap();
        let text = std::str::from_utf8(metrics.body()).unwrap().to_owned();
        let has = |line: &str| assert!(text.contains(line), "no {line} in:\n{text}");
        // The engine worked on it: its tokens and its time are counted.
        has("giong_gateway_tokens_total{model=\"t\",kind=\"input\"} 9\n");
        has("giong_gateway_tokens_total{model=\"t\",kind=\"output\"} 2\n");
        has("giong_gateway_request_duration_seconds_count{model=\"t\"} 1\n");
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn without_receipts_answers_carry_none_and_a_bad_key_is_refused() {
    run(async {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let url = front(
            Gateway::builder()
                .model(Model::new("m").backend(Backend::url(&engine(seen.clone()))))
                .build()
                .unwrap(),
        );
        let r = post(&format!("{url}/v1/chat/completions"), r#"{"model":"m"}"#).await;
        assert_eq!(r.status(), 200);
        assert_eq!(r.header("giong-receipt"), None);
        let r = Client::new()
            .get(&format!("{url}/v1/receipts/1"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404);
        // An ML-DSA-44 key is not the ML-DSA-65 key receipts are signed
        // with; a missing file is no key at all.
        let dir = std::env::temp_dir().join(format!("giong-gw-badkey-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key44 = dir.join("44.pem");
        std::fs::write(
            &key44,
            include_bytes!("../../giong-tls/tests/data/mldsa/server.key"),
        )
        .unwrap();
        for key in [key44, dir.join("missing.pem")] {
            let e = Gateway::builder()
                .model(Model::new("m").backend(Backend::url("http://127.0.0.1:9")))
                .receipts(Receipts::new(&key, dir.join("log")))
                .build()
                .err()
                .unwrap();
            assert_eq!(e.code(), "GIONG-E4416", "{e}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    });
}
