//! The client of the public gateway benchmark (bench/gateway-public.sh):
//! streamed chat answers from a real engine, directly or through a gateway,
//! with requests arriving open loop (Poisson) and every request's prompt its
//! own, so no engine serves it from its prompt cache.
//!
//!   streams addr=127.0.0.1:8080 api=openai model=m rate=4 conns=64 \
//!     seconds=300 warmup=30 words=200 tokens=64 seed=1 [bucket=60] [pids=1,2]
//!     [key=sk-...]
//!
//! * api: openai (/v1/chat/completions) or anthropic (/v1/messages).
//! * rate: mean requests per second, arrivals spaced by an exponential draw
//!   (a Poisson process), the same schedule for a seed whatever the target.
//! * conns: at most this many requests in flight, one keep-alive connection
//!   each. Every time counts from when its request was due, not from when a
//!   connection was free to send it, so a stall is charged to every request
//!   that waited behind it (no coordinated omission).
//! * salt: a word that starts every prompt, so that runs with the same seed
//!   (the same arrival times and words) still miss the engine's prompt
//!   cache; give each run one of its own.
//! * words, tokens: the prompt's length and the answer's (`ignore_eos`). An
//!   answer with fewer text events than tokens counts as `short`: a gateway
//!   that drops `ignore_eos`, or tokens that decode to no text (a model with
//!   random weights makes those).
//! * key: the API key sent (`Authorization: Bearer`, and `x-api-key` on
//!   Anthropic's API); default `none`.
//! * count: instead of a rate, this many requests due at once at the start
//!   (with warmup=0, they are all measured).
//! * bucket, pids: with bucket > 0, a line every bucket seconds of the run
//!   (warm-up included, marked) with that stretch's percentiles and, for each
//!   process in pids and its descendants, resident memory and CPU time; the
//!   endurance part of the benchmark reads these.
//!
//! Prints `key=value` lines. The last one sums up the measured window:
//! answers, errors, short answers, tokens, the resident memory of pids and
//! their CPU time from the start of the window to the last answer (cpu_ms),
//! and percentiles (p50, p90, p99, p99.9, max) in microseconds of
//!   ttft   from due to the first event that carries text,
//!   itl    every gap between two events that carry text,
//!   e2e    from due to the end of the answer.
//! A text event is an SSE `data:` line with a non-empty `content` (OpenAI)
//! or of type `content_block_delta` (Anthropic); JSON with or without spaces.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

struct Rec {
    due: Instant,
    ok: bool,
    ttft: u32,
    e2e: u32,
    itl: Vec<u32>,
    tokens: u32,
}

#[derive(Default)]
struct Agg {
    ok: u64,
    errors: u64,
    short: u64,
    tokens: u64,
    ttft: Vec<u32>,
    itl: Vec<u32>,
    e2e: Vec<u32>,
}

impl Agg {
    fn add(&mut self, r: &Rec, want: u32) {
        if !r.ok {
            self.errors += 1;
            return;
        }
        self.ok += 1;
        if r.tokens < want {
            self.short += 1;
        }
        self.tokens += u64::from(r.tokens);
        self.ttft.push(r.ttft);
        self.e2e.push(r.e2e);
        self.itl.extend_from_slice(&r.itl);
    }

    fn line(&mut self, secs: f64) -> String {
        let mut s = format!(
            "ok={} errors={} short={} tokens={} rate={:.2}",
            self.ok,
            self.errors,
            self.short,
            self.tokens,
            self.ok as f64 / secs
        );
        for (name, v) in [
            ("ttft", &mut self.ttft),
            ("itl", &mut self.itl),
            ("e2e", &mut self.e2e),
        ] {
            if v.is_empty() {
                continue;
            }
            v.sort_unstable();
            let at = |p: f64| v[((v.len() as f64 * p) as usize).min(v.len() - 1)];
            s += &format!(
                " {name}_p50={} {name}_p90={} {name}_p99={} {name}_p999={} {name}_max={}",
                at(0.50),
                at(0.90),
                at(0.99),
                at(0.999),
                v[v.len() - 1]
            );
        }
        s
    }
}

fn main() {
    let args: HashMap<String, String> = std::env::args()
        .skip(1)
        .map(|a| {
            let (k, v) = a.split_once('=').expect("arguments are key=value");
            (k.to_string(), v.to_string())
        })
        .collect();
    let get = |k: &str, d: &str| args.get(k).cloned().unwrap_or_else(|| d.to_string());
    let addr = get("addr", "127.0.0.1:8080");
    let api = get("api", "openai");
    let model = get("model", "m");
    let rate: f64 = get("rate", "1").parse().unwrap();
    let conns: usize = get("conns", "64").parse().unwrap();
    let secs: f64 = get("seconds", "60").parse().unwrap();
    let warmup: f64 = get("warmup", "10").parse().unwrap();
    let words: usize = get("words", "200").parse().unwrap();
    let tokens: u32 = get("tokens", "64").parse().unwrap();
    let seed: u64 = get("seed", "1").parse().unwrap();
    let salt = get("salt", "");
    let key = get("key", "none");
    let bucket: f64 = get("bucket", "0").parse().unwrap();
    let pids: Vec<u32> = get("pids", "")
        .split(',')
        .filter(|p| !p.is_empty())
        .map(|p| p.parse().unwrap())
        .collect();

    // The schedule: exponential gaps from a seeded generator.
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let start = Instant::now() + Duration::from_millis(200);
    let measure_from = start + Duration::from_secs_f64(warmup);
    let end = measure_from + Duration::from_secs_f64(secs);
    let mut schedule = Vec::new();
    let mut t = 0.0f64;
    // count=N: N requests all due at the start, whatever the rate.
    let count: usize = get("count", "0").parse().unwrap();
    schedule.extend(std::iter::repeat(start).take(count));
    while count == 0 {
        t += -(1.0 - rng.unit()).ln() / rate;
        let due = start + Duration::from_secs_f64(t);
        if due >= end {
            break;
        }
        schedule.push(due);
    }
    let schedule = Arc::new(schedule);
    let next = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel::<Rec>();
    let path = if api == "openai" {
        "/v1/chat/completions"
    } else {
        "/v1/messages"
    };
    let workers: Vec<_> = (0..conns)
        .map(|_| {
            let (schedule, next, tx) = (schedule.clone(), next.clone(), tx.clone());
            let (addr, model, api) = (addr.clone(), model.clone(), api.clone());
            let (salt, key) = (salt.clone(), key.clone());
            std::thread::spawn(move || {
                let mut c: Option<TcpStream> = None;
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&due) = schedule.get(i) else { break };
                    let now = Instant::now();
                    if now < due {
                        std::thread::sleep(due - now);
                    }
                    let req = request(
                        &addr,
                        path,
                        &api,
                        &model,
                        prompt(&salt, seed, i, words),
                        tokens,
                        &key,
                    );
                    let r = one(&mut c, &addr, &req, &api, due, &mut buf);
                    if tx.send(r).is_err() {
                        break;
                    }
                }
            })
        })
        .collect();
    drop(tx);

    let mut total = Agg::default();
    let mut part = Agg::default();
    let mut part_start = start;
    let bucket_len = (bucket > 0.0).then(|| Duration::from_secs_f64(bucket));
    let mut cpu_before = tree_cpu_ms(&pids);
    // CPU time of the processes in pids from the start of the measured window.
    let mut cpu_at_measure: Option<u64> = None;
    loop {
        let mut wait = bucket_len.map_or(Duration::from_secs(3600), |b| {
            (part_start + b).saturating_duration_since(Instant::now())
        });
        if cpu_at_measure.is_none() {
            wait = wait.min(measure_from.saturating_duration_since(Instant::now()));
        }
        match rx.recv_timeout(wait) {
            Ok(r) => {
                if r.due >= measure_from {
                    total.add(&r, tokens);
                }
                if bucket_len.is_some() {
                    part.add(&r, tokens);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if cpu_at_measure.is_none() && Instant::now() >= measure_from {
            cpu_at_measure = Some(tree_cpu_ms(&pids));
        }
        if let Some(b) = bucket_len {
            if Instant::now() >= part_start + b {
                let cpu = tree_cpu_ms(&pids);
                let at = (part_start + b)
                    .saturating_duration_since(start)
                    .as_secs_f64();
                println!(
                    "bucket t={at:.0} warmup={} {} rss_kb={} cpu_ms={}",
                    u8::from(part_start < measure_from),
                    part.line(b.as_secs_f64()),
                    tree_rss_kb(&pids),
                    cpu - cpu_before
                );
                cpu_before = cpu;
                part = Agg::default();
                part_start += b;
            }
        }
    }
    for w in workers {
        w.join().unwrap();
    }
    let cpu = tree_cpu_ms(&pids) - cpu_at_measure.unwrap_or(0);
    println!(
        "{} rss_kb={} cpu_ms={cpu}",
        total.line(secs),
        tree_rss_kb(&pids)
    );
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn prompt(salt: &str, seed: u64, i: usize, words: usize) -> String {
    const VOCAB: [&str; 16] = [
        "alpha", "river", "stone", "cloud", "green", "seven", "quiet", "metal", "light", "paper",
        "north", "glass", "storm", "bread", "music", "tiger",
    ];
    let mut rng = Rng((seed << 32 ^ i as u64).wrapping_mul(0x2545_F491_4F6C_DD1D) | 1);
    let mut s = format!("{salt} {seed} {i}");
    for _ in 0..words {
        s.push(' ');
        s.push_str(VOCAB[(rng.next() >> 60) as usize]);
    }
    s
}

fn request(
    addr: &str,
    path: &str,
    api: &str,
    model: &str,
    text: String,
    tokens: u32,
    key: &str,
) -> Vec<u8> {
    // The words hold no character that needs escaping.
    let body = format!(
        "{{\"model\":\"{model}\",\"stream\":true,\"max_tokens\":{tokens},\"ignore_eos\":true,\
         \"messages\":[{{\"role\":\"user\",\"content\":\"{text}\"}}]}}"
    );
    let mut head = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Authorization: Bearer {key}\r\nContent-Length: {}\r\n",
        body.len()
    );
    if api == "anthropic" {
        head += &format!("anthropic-version: 2023-06-01\r\nx-api-key: {key}\r\n");
    }
    head += "\r\n";
    let mut req = head.into_bytes();
    req.extend_from_slice(body.as_bytes());
    req
}

fn micros(d: Duration) -> u32 {
    d.as_micros().min(u32::MAX as u128) as u32
}

fn one(
    c: &mut Option<TcpStream>,
    addr: &str,
    req: &[u8],
    api: &str,
    due: Instant,
    buf: &mut [u8],
) -> Rec {
    let mut texts: Vec<Instant> = Vec::new();
    let mut ok = false;
    for attempt in 0..2 {
        if c.is_none() {
            match TcpStream::connect(addr) {
                Ok(s) => {
                    s.set_nodelay(true).unwrap();
                    *c = Some(s);
                }
                Err(_) => break,
            }
        }
        let s = c.as_mut().unwrap();
        texts.clear();
        let fresh = attempt == 1;
        match s
            .write_all(req)
            .map_err(|_| None)
            .and_then(|()| read_answer(s, buf, api, &mut texts))
        {
            Ok(keep) => {
                ok = true;
                if !keep {
                    *c = None;
                }
                break;
            }
            // A kept-alive connection the server closed before this request:
            // send it again once on a new one.
            Err(None) if !fresh && texts.is_empty() => *c = None,
            Err(_) => {
                *c = None;
                break;
            }
        }
    }
    let done = Instant::now();
    Rec {
        due,
        ok: ok && !texts.is_empty(),
        ttft: texts.first().map_or(0, |&f| micros(f - due)),
        e2e: micros(done - due),
        itl: texts.windows(2).map(|w| micros(w[1] - w[0])).collect(),
        tokens: texts.len() as u32,
    }
}

/// Reads one answer and stamps every text event when its line is complete.
/// Ok(keep-alive) on a 200 with a whole body; Err(None) when the connection
/// gave nothing back, Err(Some(())) on any other failure.
fn read_answer(
    c: &mut TcpStream,
    buf: &mut [u8],
    api: &str,
    texts: &mut Vec<Instant>,
) -> Result<bool, Option<()>> {
    let mut raw: Vec<u8> = Vec::new();
    let head_end = loop {
        match c.read(buf) {
            Ok(0) | Err(_) => return Err(if raw.is_empty() { None } else { Some(()) }),
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
        if let Some(i) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&raw[..head_end]).to_ascii_lowercase();
    if !head.starts_with("http/1.1 200") {
        return Err(Some(()));
    }
    let keep = !head.contains("connection: close");
    let chunked = head.contains("transfer-encoding: chunked");
    let length = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok());
    let mut body = Lines::default();
    let mut rest = raw[head_end..].to_vec();
    let mut pos = 0;
    let mut got = 0usize;
    loop {
        let now = Instant::now();
        if chunked {
            // Decode as many whole chunks as have arrived.
            loop {
                let Some(nl) = rest[pos..].windows(2).position(|w| w == b"\r\n") else {
                    break;
                };
                let line = std::str::from_utf8(&rest[pos..pos + nl]).unwrap_or("x");
                let Ok(size) = usize::from_str_radix(line.split(';').next().unwrap().trim(), 16)
                else {
                    return Err(Some(()));
                };
                let need = pos + nl + 2 + size + 2;
                if rest.len() < need {
                    // Feed what there is of a long chunk so its lines are
                    // stamped as they arrive; keep the size line.
                    break;
                }
                body.feed(&rest[pos + nl + 2..pos + nl + 2 + size], api, now, texts);
                pos = need;
                if size == 0 {
                    return Ok(keep);
                }
            }
        } else {
            body.feed(&rest[pos..], api, now, texts);
            got += rest.len() - pos;
            pos = rest.len();
            if length.is_some_and(|l| got >= l) {
                return Ok(keep);
            }
        }
        if pos > 0 {
            rest.drain(..pos);
            pos = 0;
        }
        match c.read(buf) {
            Ok(0) | Err(_) => {
                // A body that ends with the connection.
                return if !chunked && length.is_none() && !texts.is_empty() {
                    Ok(false)
                } else {
                    Err(Some(()))
                };
            }
            Ok(n) => rest.extend_from_slice(&buf[..n]),
        }
    }
}

#[derive(Default)]
struct Lines {
    part: Vec<u8>,
}

impl Lines {
    fn feed(&mut self, data: &[u8], api: &str, now: Instant, texts: &mut Vec<Instant>) {
        self.part.extend_from_slice(data);
        let mut start = 0;
        while let Some(nl) = self.part[start..].iter().position(|&b| b == b'\n') {
            let line = &self.part[start..start + nl];
            if line.starts_with(b"data:") && is_text(line, api) {
                texts.push(now);
            }
            start += nl + 1;
        }
        self.part.drain(..start);
    }
}

fn is_text(line: &[u8], api: &str) -> bool {
    if api == "openai" {
        // "content": "x..." (a non-empty string) inside a delta.
        value_after(line, b"\"content\"")
            .is_some_and(|v| v.len() > 1 && v[0] == b'"' && v[1] != b'"')
    } else {
        value_after(line, b"\"type\"").is_some_and(|v| v.starts_with(b"\"content_block_delta\""))
    }
}

/// The bytes after `key`, a colon and any spaces, at the key's first place.
fn value_after<'a>(line: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let i = line.windows(key.len()).position(|w| w == key)?;
    let mut v = &line[i + key.len()..];
    while let [b' ' | b'\t', r @ ..] = v {
        v = r;
    }
    let mut v = v.strip_prefix(b":")?;
    while let [b' ' | b'\t', r @ ..] = v {
        v = r;
    }
    Some(v)
}

fn tree(pids: &[u32]) -> Vec<u32> {
    let mut all: Vec<u32> = pids.to_vec();
    let mut i = 0;
    while i < all.len() {
        let p = all[i];
        if let Ok(tasks) = std::fs::read_dir(format!("/proc/{p}/task")) {
            for t in tasks.flatten() {
                let f = format!(
                    "/proc/{p}/task/{}/children",
                    t.file_name().to_string_lossy()
                );
                if let Ok(s) = std::fs::read_to_string(f) {
                    all.extend(s.split_whitespace().filter_map(|c| c.parse::<u32>().ok()));
                }
            }
        }
        i += 1;
    }
    all
}

fn tree_rss_kb(pids: &[u32]) -> u64 {
    tree(pids)
        .iter()
        .filter_map(|p| std::fs::read_to_string(format!("/proc/{p}/status")).ok())
        .filter_map(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
        })
        .sum()
}

/// User plus system CPU time of the processes and their descendants, in ms
/// (the kernel counts it in ticks of 1/100 s).
fn tree_cpu_ms(pids: &[u32]) -> u64 {
    tree(pids)
        .iter()
        .filter_map(|p| std::fs::read_to_string(format!("/proc/{p}/stat")).ok())
        .filter_map(|s| {
            let f: Vec<&str> = s.rsplit_once(')')?.1.split_whitespace().collect();
            Some(f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?)
        })
        .sum::<u64>()
        * 10
}
