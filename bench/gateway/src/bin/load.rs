//! An open-loop load generator for the gateway benchmark: one std thread per
//! connection, HTTP/1.1 with keep-alive, one request at a time on each.
//! Requests are due at RATE per second in total, spread evenly; a request's
//! latency counts from when it was due, so a stall is charged for every
//! request that waited behind it (no coordinated omission).
//!
//! load ADDR PATH BODY_FILE RATE CONNS SECONDS WARMUP_SECONDS
//!
//! RATE 0 sends as fast as answers come (throughput). Prints one line of
//! `key=value`: whole latency, and for chunked (streamed) answers the time
//! to the first piece of the body and the gaps between pieces, in
//! microseconds.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

struct Sample {
    total: Vec<u32>,
    /// From when the request was written, not when it was due: what the
    /// service took, without the generator's own lateness.
    svc: Vec<u32>,
    first: Vec<u32>,
    gaps: Vec<u32>,
    errors: u64,
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let addr = a[1].clone();
    let path = a[2].clone();
    let body = std::fs::read(&a[3]).unwrap();
    let rate: f64 = a[4].parse().unwrap();
    let conns: usize = a[5].parse().unwrap();
    let secs: f64 = a[6].parse().unwrap();
    let warmup: f64 = a[7].parse().unwrap();
    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nanthropic-version: 2023-06-01\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    req.extend_from_slice(&body);
    let start = Instant::now() + Duration::from_millis(200);
    let measure_from = start + Duration::from_secs_f64(warmup);
    let end = measure_from + Duration::from_secs_f64(secs);
    let threads: Vec<_> = (0..conns)
        .map(|i| {
            let (addr, req) = (addr.clone(), req.clone());
            std::thread::spawn(move || {
                let interval = (rate > 0.0).then(|| Duration::from_secs_f64(conns as f64 / rate));
                let offset =
                    interval.map_or(Duration::ZERO, |iv| iv.mul_f64(i as f64 / conns as f64));
                conn(&addr, &req, start + offset, interval, measure_from, end)
            })
        })
        .collect();
    let mut all = Sample {
        total: Vec::new(),
        svc: Vec::new(),
        first: Vec::new(),
        gaps: Vec::new(),
        errors: 0,
    };
    for t in threads {
        let s = t.join().unwrap();
        all.total.extend(s.total);
        all.svc.extend(s.svc);
        all.first.extend(s.first);
        all.gaps.extend(s.gaps);
        all.errors += s.errors;
    }
    let n = all.total.len();
    print!("ok={n} errors={} rate={:.0}", all.errors, n as f64 / secs);
    pct("lat", &mut all.total);
    pct("svc", &mut all.svc);
    pct("ttfb", &mut all.first);
    pct("gap", &mut all.gaps);
    println!();
}

fn pct(name: &str, v: &mut [u32]) {
    if v.is_empty() {
        return;
    }
    v.sort_unstable();
    let at = |p: f64| v[((v.len() as f64 * p) as usize).min(v.len() - 1)];
    print!(
        " {name}_p50={} {name}_p90={} {name}_p99={} {name}_p999={} {name}_max={}",
        at(0.50),
        at(0.90),
        at(0.99),
        at(0.999),
        v[v.len() - 1]
    );
}

fn conn(
    addr: &str,
    req: &[u8],
    first_due: Instant,
    interval: Option<Duration>,
    measure_from: Instant,
    end: Instant,
) -> Sample {
    let mut s = Sample {
        total: Vec::new(),
        svc: Vec::new(),
        first: Vec::new(),
        gaps: Vec::new(),
        errors: 0,
    };
    let mut stream: Option<TcpStream> = None;
    let mut due = first_due;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let now = Instant::now();
        if now >= end {
            break;
        }
        if interval.is_some() {
            if now < due {
                std::thread::sleep(due - now);
            }
        } else {
            due = Instant::now().max(due);
        }
        let sent_at = if interval.is_some() {
            due
        } else {
            Instant::now()
        };
        let counted = sent_at >= measure_from;
        if stream.is_none() {
            match TcpStream::connect(addr) {
                Ok(c) => {
                    c.set_nodelay(true).unwrap();
                    stream = Some(c);
                }
                Err(_) => {
                    s.errors += u64::from(counted);
                    due += interval.unwrap_or(Duration::from_millis(10));
                    continue;
                }
            }
        }
        let c = stream.as_mut().unwrap();
        let mut arrivals = Vec::new();
        let written = Instant::now();
        let ok = c.write_all(req).is_ok() && read_answer(c, &mut buf, &mut arrivals);
        let done = Instant::now();
        if counted {
            if ok {
                s.total.push(micros(done - sent_at));
                s.svc.push(micros(done - written));
                if let Some(&f) = arrivals.first() {
                    s.first.push(micros(f - sent_at));
                    for w in arrivals.windows(2) {
                        s.gaps.push(micros(w[1] - w[0]));
                    }
                }
            } else {
                s.errors += 1;
            }
        }
        if !ok {
            stream = None;
        }
        if let Some(iv) = interval {
            due += iv;
        }
    }
    s
}

fn micros(d: Duration) -> u32 {
    d.as_micros().min(u32::MAX as u128) as u32
}

/// Reads one answer: its head, then a body with a length or chunked. For a
/// chunked body, the time each chunk's data arrived goes to `arrivals`.
fn read_answer(c: &mut TcpStream, buf: &mut [u8], arrivals: &mut Vec<Instant>) -> bool {
    let mut have = 0;
    // The head.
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
    if !head.starts_with("http/1.1 200") {
        return false;
    }
    let mut rest: Vec<u8> = buf[head_end..have].to_vec();
    if let Some(len) = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        while rest.len() < len {
            match c.read(buf) {
                Ok(0) | Err(_) => return false,
                Ok(n) => rest.extend_from_slice(&buf[..n]),
            }
        }
        return true;
    }
    if !head.contains("transfer-encoding: chunked") {
        return false;
    }
    // Chunked: a size line, data, CRLF, until the chunk of size 0.
    let mut pos = 0;
    if !rest.is_empty() {
        arrivals.push(Instant::now());
    }
    loop {
        // A whole size line?
        if let Some(nl) = rest[pos..].windows(2).position(|w| w == b"\r\n") {
            let line = std::str::from_utf8(&rest[pos..pos + nl]).unwrap_or("x");
            let size = usize::from_str_radix(line.split(';').next().unwrap().trim(), 16);
            let Ok(size) = size else { return false };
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
                arrivals.push(Instant::now());
                rest.extend_from_slice(&buf[..n]);
            }
        }
    }
}
