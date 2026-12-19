//! Agents for the routing benchmark: each one holds conversations with a
//! model through the gateway, turn after turn, sending the whole
//! conversation every turn as agents do, and times each answer's first
//! piece.
//!
//! agents ADDR AGENTS TURNS SYSTEM_KB TURN_KB THINK_MS SECONDS WARMUP_SECONDS [MAX_TOKENS [API]]
//!
//! Every agent shares one system prompt of SYSTEM_KB KiB. A conversation
//! has TURNS turns; each turn adds a user message and an answer of TURN_KB
//! KiB each, then the agent thinks THINK_MS (spread from half to one and a
//! half times that, so agents drift apart) and sends the next. After the
//! last turn it starts a new conversation. Streams on `/v1/messages`,
//! asking for MAX_TOKENS tokens (256 by default); with API `openai`, on
//! `/v1/chat/completions`, the system prompt as the first message.
//! Prints `key=value`: answers, errors, first-piece latency (`ttft_*`) and
//! whole-answer latency (`lat_*`) in microseconds.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let addr = a[1].clone();
    let agents: usize = a[2].parse().unwrap();
    let turns: usize = a[3].parse().unwrap();
    let system_kb: usize = a[4].parse().unwrap();
    let turn_kb: usize = a[5].parse().unwrap();
    let think_ms: u64 = a[6].parse().unwrap();
    let secs: f64 = a[7].parse().unwrap();
    let warmup: f64 = a[8].parse().unwrap();
    let max_tokens: u32 = a.get(9).map_or(256, |m| m.parse().unwrap());
    let openai = a.get(10).is_some_and(|api| api == "openai");
    let system = words(0x5157, system_kb * 1024);
    let start = Instant::now();
    let measure_from = start + Duration::from_secs_f64(warmup);
    let end = measure_from + Duration::from_secs_f64(secs);
    let threads: Vec<_> = (0..agents)
        .map(|agent| {
            let (addr, system) = (addr.clone(), system.clone());
            std::thread::spawn(move || {
                let mut rng = 0x9E37_79B9_7F4A_7C15u64 ^ (agent as u64) << 17;
                let mut out = (Vec::new(), Vec::new(), 0u64);
                // Agents start spread over one think time.
                std::thread::sleep(Duration::from_millis(
                    think_ms * agent as u64 / agents.max(1) as u64,
                ));
                let mut conv = 0u64;
                let mut stream: Option<TcpStream> = None;
                let mut buf = vec![0u8; 256 * 1024];
                'conversations: loop {
                    conv += 1;
                    let mut messages: Vec<String> = Vec::new();
                    for turn in 0..turns {
                        let seed = (agent as u64) << 40 | conv << 16 | turn as u64;
                        messages.push(format!(
                            r#"{{"role":"user","content":"agent {agent} conversation {conv} turn {turn}: {}"}}"#,
                            words(seed, turn_kb * 1024)
                        ));
                        let body = if openai {
                            format!(
                                r#"{{"model":"m","max_tokens":{max_tokens},"stream":true,"messages":[{{"role":"system","content":"{system}"}},{}]}}"#,
                                messages.join(",")
                            )
                        } else {
                            format!(
                                r#"{{"model":"m","max_tokens":{max_tokens},"stream":true,"system":"{system}","messages":[{}]}}"#,
                                messages.join(",")
                            )
                        };
                        let path = if openai { "/v1/chat/completions" } else { "/v1/messages" };
                        let req = format!(
                            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nanthropic-version: 2023-06-01\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        let sent = Instant::now();
                        if sent >= end {
                            break 'conversations;
                        }
                        if stream.is_none() {
                            let Ok(c) = TcpStream::connect(&addr) else {
                                out.2 += 1;
                                std::thread::sleep(Duration::from_millis(10));
                                continue 'conversations;
                            };
                            c.set_nodelay(true).unwrap();
                            stream = Some(c);
                        }
                        let c = stream.as_mut().unwrap();
                        let mut first = None;
                        let ok = c.write_all(req.as_bytes()).is_ok()
                            && read_answer(c, &mut buf, &mut first);
                        let done = Instant::now();
                        if sent >= measure_from {
                            match (ok, first) {
                                (true, Some(f)) => {
                                    out.0.push(micros(f - sent));
                                    out.1.push(micros(done - sent));
                                }
                                _ => out.2 += 1,
                            }
                        }
                        if !ok {
                            stream = None;
                            continue 'conversations;
                        }
                        messages.push(format!(
                            r#"{{"role":"assistant","content":"{}"}}"#,
                            words(seed ^ 0xA5A5, turn_kb * 1024)
                        ));
                        rng ^= rng << 13;
                        rng ^= rng >> 7;
                        rng ^= rng << 17;
                        let think = think_ms / 2 + rng % (think_ms + 1);
                        std::thread::sleep(Duration::from_millis(think));
                    }
                }
                out
            })
        })
        .collect();
    let (mut ttft, mut lat, mut errors) = (Vec::new(), Vec::new(), 0);
    for t in threads {
        let (f, l, e) = t.join().unwrap();
        ttft.extend(f);
        lat.extend(l);
        errors += e;
    }
    print!("ok={} errors={errors}", ttft.len());
    pct("ttft", &mut ttft);
    pct("lat", &mut lat);
    println!();
}

/// `len` bytes of lower-case words from `seed`: text with no character
/// JSON would escape.
fn words(seed: u64, len: usize) -> String {
    let mut s = String::with_capacity(len);
    let mut x = seed | 1;
    while s.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        for i in 0..(3 + x % 6) {
            s.push(char::from(b'a' + ((x >> (8 * i)) % 26) as u8));
        }
        s.push(' ');
    }
    s.truncate(len);
    s
}

fn pct(name: &str, v: &mut [u32]) {
    if v.is_empty() {
        return;
    }
    v.sort_unstable();
    let at = |p: f64| v[((v.len() as f64 * p) as usize).min(v.len() - 1)];
    let mean = v.iter().map(|&x| u64::from(x)).sum::<u64>() / v.len() as u64;
    print!(
        " {name}_mean={mean} {name}_p50={} {name}_p90={} {name}_p99={} {name}_max={}",
        at(0.50),
        at(0.90),
        at(0.99),
        v[v.len() - 1]
    );
}

fn micros(d: Duration) -> u32 {
    d.as_micros().min(u32::MAX as u128) as u32
}

/// Reads one chunked answer (as `load.rs` does); `first` gets the time
/// the first piece of its body arrived.
fn read_answer(c: &mut TcpStream, buf: &mut [u8], first: &mut Option<Instant>) -> bool {
    let mut have = 0;
    let head_end = loop {
        match c.read(&mut buf[have..]) {
            Ok(0) | Err(_) => return false,
            Ok(n) => have += n,
        }
        if let Some(i) = buf[..have].windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if have == buf.len() {
            return false;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
    if !head.starts_with("http/1.1 200") || !head.contains("transfer-encoding: chunked") {
        return false;
    }
    let mut rest: Vec<u8> = buf[head_end..have].to_vec();
    if !rest.is_empty() {
        *first = Some(Instant::now());
    }
    let mut pos = 0;
    loop {
        if let Some(nl) = rest[pos..].windows(2).position(|w| w == b"\r\n") {
            let line = std::str::from_utf8(&rest[pos..pos + nl]).unwrap_or("x");
            let Ok(size) = usize::from_str_radix(line.split(';').next().unwrap().trim(), 16) else {
                return false;
            };
            let need = pos + nl + 2 + size + 2;
            if rest.len() >= need {
                if size == 0 {
                    return true;
                }
                pos = need;
                continue;
            }
        }
        match c.read(buf) {
            Ok(0) | Err(_) => return false,
            Ok(n) => {
                first.get_or_insert_with(Instant::now);
                rest.extend_from_slice(&buf[..n]);
            }
        }
    }
}
