//! A mock engine with a prompt cache, for the routing benchmark: what a
//! llama.cpp server does with its slots, without a model.
//!
//! kvengine PORT SLOTS PREFILL_US_PER_KB TOKENS GAP_US CACHE
//!
//! The engine keeps the last CACHE prompts it read (the request bodies),
//! as vLLM's and SGLang's prefix caches and llama.cpp's `--cache-ram` keep
//! prompts beyond the ones in its slots, and forgets the least recently
//! used first. A request takes a free slot, and "reads" only the bytes of
//! its prompt past the longest start it shares with a kept prompt,
//! PREFILL_US_PER_KB microseconds per KiB.
//! Reading is one at a time per engine, as an engine's compute is shared:
//! a request waits for the reads before it. Then TOKENS events are streamed
//! GAP_US apart (Anthropic SSE). `GET /stats` answers
//! `requests=N prompt_bytes=N cached_bytes=N busy=N`: the bytes of prompt
//! sent and how many of them a slot already held.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use giong::net::TcpListener;
use giong::sync::Mutex;
use giong_http::{Body, Request, Response, Server};

#[derive(Default)]
struct Engine {
    /// Kept prompts, the most recently used last.
    cache: Vec<Vec<u8>>,
    keep: usize,
    busy: Vec<bool>,
    requests: u64,
    prompt_bytes: u64,
    cached_bytes: u64,
    /// Requests sent while every slot was busy (the gateway should never).
    over: u64,
}

fn main() -> std::io::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let port: u16 = a[1].parse().unwrap();
    let slots: usize = a[2].parse().unwrap();
    let us_per_kb: u64 = a[3].parse().unwrap();
    let tokens: usize = a[4].parse().unwrap();
    let gap = Duration::from_micros(a[5].parse().unwrap());
    let keep: usize = a[6].parse().unwrap();
    giong::Builder::new()
        .workers(1)
        .shutdown_on_signals(true)
        .build()?
        .run(move |_| async move {
            let engine = Rc::new(RefCell::new(Engine {
                keep,
                busy: vec![false; slots],
                ..Engine::default()
            }));
            let compute = Rc::new(Mutex::new(()));
            let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
            Server::new()
                .max_body_size(64 << 20)
                .serve(listener, move |req: Request| {
                    let (engine, compute) = (engine.clone(), compute.clone());
                    async move { answer(req, engine, compute, us_per_kb, tokens, gap).await }
                })
                .await;
        })
}

fn shared(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

async fn answer(
    req: Request,
    engine: Rc<RefCell<Engine>>,
    compute: Rc<Mutex<()>>,
    us_per_kb: u64,
    tokens: usize,
    gap: Duration,
) -> Response {
    if req.path() == "/stats" {
        let e = engine.borrow();
        return Response::text(format!(
            "requests={} prompt_bytes={} cached_bytes={} over={}",
            e.requests, e.prompt_bytes, e.cached_bytes, e.over
        ));
    }
    let prompt = req.body().to_vec();
    let (slot, cached) = {
        let mut e = engine.borrow_mut();
        let Some(slot) = e.busy.iter().position(|b| !b) else {
            e.over += 1;
            return Response::new(503).body("every slot is busy");
        };
        let best = (0..e.cache.len()).max_by_key(|&i| shared(&e.cache[i], &prompt));
        let cached = best.map_or(0, |i| shared(&e.cache[i], &prompt));
        e.busy[slot] = true;
        e.requests += 1;
        e.prompt_bytes += prompt.len() as u64;
        e.cached_bytes += cached as u64;
        (slot, cached)
    };
    let read = Duration::from_micros((prompt.len() - cached) as u64 * us_per_kb / 1024);
    {
        let _reading = compute.lock().await;
        giong::time::sleep(read).await;
    }
    {
        // The prompt is kept, the most recent; a kept prompt it extends is
        // dropped (it holds nothing this one does not).
        let mut e = engine.borrow_mut();
        e.cache.retain(|p| !prompt.starts_with(&p[..p.len().saturating_sub(2)]));
        e.cache.push(prompt);
        if e.cache.len() > e.keep {
            e.cache.remove(0);
        }
    }
    let (tx, out) = Body::channel();
    giong::spawn(async move {
        for i in 0..tokens {
            let event = format!(
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"tok{i} \"}}}}\n\n"
            );
            if tx.send(event).await.is_err() {
                break;
            }
            if !gap.is_zero() {
                giong::time::sleep(gap).await;
            }
        }
        let _ = tx
            .send("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_owned())
            .await;
        engine.borrow_mut().busy[slot] = false;
    });
    Response::new(200)
        .header("content-type", "text/event-stream")
        .body(out)
}
