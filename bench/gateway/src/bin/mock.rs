//! A mock engine: OpenAI and Anthropic, whole answers or SSE streams, with no
//! model behind it, so what is measured is the gateway.
//!
//! mock PORT WORKERS TOKENS GAP_US
//!
//! A streamed answer is TOKENS events, GAP_US microseconds apart (0: all at
//! once), then the end event.
//!
//! With `MOCK_LOAD_MS` set, it acts as llama.cpp's server loading a model:
//! it listens at once, and for that many milliseconds answers every request
//! (`GET /health` too) with `503` and `"Loading model"`.
//!
//! `MOCK_ADDR` is the address it listens on (`127.0.0.1` by default), for
//! several engines on one port as a pool's pods are. `GET /metrics` answers
//! as an idle vLLM server does (nothing running, nothing waiting), for an
//! endpoint picker that reads its pods' metrics.

use std::time::{Duration, Instant};

use giong::net::TcpListener;
use giong_http::{Body, Request, Response, Server};

fn main() -> std::io::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let port: u16 = a[1].parse().unwrap();
    let workers: usize = a[2].parse().unwrap();
    let tokens: usize = a[3].parse().unwrap();
    let gap = Duration::from_micros(a[4].parse().unwrap());
    let load = std::env::var("MOCK_LOAD_MS").map_or(0, |ms| ms.parse().unwrap());
    let ready_at = Instant::now() + Duration::from_millis(load);
    let addr: std::net::IpAddr =
        std::env::var("MOCK_ADDR").map_or([127, 0, 0, 1].into(), |a| a.parse().unwrap());
    giong::Builder::new()
        .workers(workers)
        .shutdown_on_signals(true)
        .build()?
        .run(move |_| async move {
            let listener = TcpListener::bind((addr, port)).unwrap();
            Server::new()
                .max_body_size(64 << 20)
                .serve(listener, move |req: Request| async move {
                    if Instant::now() < ready_at {
                        return Response::new(503).header("content-type", "application/json").body(
                            r#"{"error":{"code":503,"message":"Loading model","type":"unavailable_error"}}"#,
                        );
                    }
                    if req.path() == "/metrics" {
                        return Response::text(IDLE_METRICS);
                    }
                    answer(req, tokens, gap)
                })
                .await;
        })
}

/// What vLLM's `/metrics` says of an engine with nothing to do.
const IDLE_METRICS: &str = "\
# TYPE vllm:num_requests_running gauge
vllm:num_requests_running{model_name=\"m\"} 0.0
# TYPE vllm:num_requests_waiting gauge
vllm:num_requests_waiting{model_name=\"m\"} 0.0
# TYPE vllm:gpu_cache_usage_perc gauge
vllm:gpu_cache_usage_perc{model_name=\"m\"} 0.0
";

fn answer(req: Request, tokens: usize, gap: Duration) -> Response {
    let body = req.body();
    // giong-gateway and LiteLLM pass the body compactly; Bifrost re-encodes it
    // indented, with a space after each colon. A plain search for both is enough.
    let stream = find(body, b"\"stream\":true") || find(body, b"\"stream\": true");
    let anthropic = req.path() == "/v1/messages";
    if !stream {
        let text = if anthropic {
            r#"{"id":"msg_1","type":"message","role":"assistant","model":"m","content":[{"type":"text","text":"Hello! How can I help you today?"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":9}}"#
        } else {
            r#"{"id":"chatcmpl-1","object":"chat.completion","created":0,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"Hello! How can I help you today?"},"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"completion_tokens":9,"total_tokens":21}}"#
        };
        return Response::json(text);
    }
    let (tx, out) = Body::channel();
    giong::spawn(async move {
        for i in 0..tokens {
            let event = if anthropic {
                format!("event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"tok{i} \"}}}}\n\n")
            } else {
                format!("data: {{\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"m\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"tok{i} \"}},\"finish_reason\":null}}]}}\n\n")
            };
            if tx.send(event).await.is_err() {
                return;
            }
            if !gap.is_zero() {
                giong::time::sleep(gap).await;
            }
        }
        // The last event says why the answer ended and what it used, as
        // engines send it (llama.cpp puts `usage` in its last chunk); LiteLLM
        // reports a stream without a finish reason as an error.
        let end = if anthropic {
            format!("event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\",\"stop_sequence\":null}},\"usage\":{{\"output_tokens\":{tokens}}}}}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n")
        } else {
            format!("data: {{\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"m\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":12,\"completion_tokens\":{tokens},\"total_tokens\":{}}}}}\n\ndata: [DONE]\n\n", tokens + 12)
        };
        let _ = tx.send(end).await;
    });
    Response::new(200)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .body(out)
}

fn find(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}
