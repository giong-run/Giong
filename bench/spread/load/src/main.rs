//! The client of bench/spread.sh: HTTP/1.1, open loop.
//!
//!   bench-spread-load <port> <path> <rate> <seconds> <attempts> <seed> <out.csv>
//!
//! Requests fall due at random times (Poisson), whatever becomes of the
//! others. Each attempt takes the idle connection that was used last, as
//! Go's `net/http` and Node's `http.Agent` do, or opens one, and has a
//! second; if it gets no `200` in that time, the next one starts after 50 to
//! 150 ms. An answer with `Connection: close` ends its connection.
//!
//! The file has a line per second: requests due, attempts sent, `200`s,
//! other answers, attempts that timed out, attempts that failed, requests
//! that got no `200` in any attempt (by the second they were due), and the
//! median and 99th percentile of the `200`s in ms. An attempt also fails if
//! the server closes the connection before it answers.

use std::cell::RefCell;
use std::io;
use std::rc::Rc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const PATIENCE: Duration = Duration::from_secs(1);

#[derive(Default, Clone)]
struct Second {
    due: u64,
    sent: u64,
    ok: u64,
    other: u64,
    late: u64,
    broken: u64,
    failed: u64,
    ms: Vec<f64>,
}

/// xorshift64*
struct Random(u64);

impl Random {
    /// From 0 up to 1.
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Reads one answer: its status, and whether the connection stays.
async fn answer(stream: &mut TcpStream) -> io::Result<(u16, bool)> {
    let mut got = Vec::with_capacity(1024);
    loop {
        if stream.read_buf(&mut got).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&got[..end]).to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .map_or(0, |n| n.trim().parse().expect("a length"));
        while got.len() < end + 4 + length {
            if stream.read_buf(&mut got).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        let status = head[9..12].parse().expect("a status");
        return Ok((status, !head.contains("connection: close")));
    }
}

async fn attempt(port: u16, request: &[u8], idle: &RefCell<Vec<TcpStream>>) -> io::Result<u16> {
    let kept = idle.borrow_mut().pop();
    let mut stream = match kept {
        Some(stream) => stream,
        None => TcpStream::connect(("127.0.0.1", port)).await?,
    };
    stream.set_nodelay(true)?;
    stream.write_all(request).await?;
    let (status, stays) = answer(&mut stream).await?;
    if stays {
        idle.borrow_mut().push(stream);
    }
    Ok(status)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let port: u16 = args[1].parse().expect("a port");
    let request: Rc<[u8]> = format!("GET {} HTTP/1.1\r\nHost: bench\r\n\r\n", args[2])
        .into_bytes()
        .into();
    let rate: f64 = args[3].parse().expect("a rate");
    let seconds: usize = args[4].parse().expect("seconds");
    let attempts: u32 = args[5].parse().expect("attempts");
    let seed: u64 = args[6].parse().expect("a seed");
    let random = Rc::new(RefCell::new(Random(
        seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
    )));
    let log = Rc::new(RefCell::new(vec![Second::default(); seconds + 10]));
    let idle: Rc<RefCell<Vec<TcpStream>>> = Rc::default();
    let start = Instant::now();
    let now = move || (start.elapsed().as_secs_f64() as usize).min(seconds + 9);
    let one = {
        let log = log.clone();
        let random = random.clone();
        move |due: usize| {
            let (log, idle) = (log.clone(), idle.clone());
            let (request, random) = (request.clone(), random.clone());
            async move {
                log.borrow_mut()[due].due += 1;
                for left in (0..attempts).rev() {
                    let from = Instant::now();
                    log.borrow_mut()[now()].sent += 1;
                    let got = tokio::time::timeout(PATIENCE, attempt(port, &request, &idle)).await;
                    {
                        let mut log = log.borrow_mut();
                        let second = &mut log[now()];
                        match got {
                            Ok(Ok(200)) => {
                                second.ok += 1;
                                second.ms.push(from.elapsed().as_secs_f64() * 1e3);
                                return;
                            }
                            Ok(Ok(_)) => second.other += 1,
                            Ok(Err(_)) => second.broken += 1,
                            Err(_) => second.late += 1,
                        }
                    }
                    if left > 0 {
                        let pause = 0.05 + 0.1 * random.borrow_mut().next();
                        tokio::time::sleep(Duration::from_secs_f64(pause)).await;
                    }
                }
                log.borrow_mut()[due].failed += 1;
            }
        }
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        let mut due = 0.0;
        loop {
            due += -(1.0 - random.borrow_mut().next()).ln() / rate;
            if due >= seconds as f64 {
                return;
            }
            let at = start + Duration::from_secs_f64(due);
            if at > Instant::now() {
                tokio::time::sleep_until(at.into()).await;
            }
            tokio::task::spawn_local(one(due as usize));
        }
    });
    let mut out = String::from("second,due,sent,ok,other,timeout,broken,failed,p50_ms,p99_ms\n");
    for (i, second) in log.borrow_mut().iter_mut().take(seconds).enumerate() {
        second.ms.sort_by(f64::total_cmp);
        let ms = |share: f64| {
            let last = second.ms.len().saturating_sub(1);
            let at = ((second.ms.len() as f64 * share) as usize).min(last);
            second.ms.get(at).copied().unwrap_or(0.0)
        };
        out += &format!(
            "{i},{},{},{},{},{},{},{},{:.1},{:.1}\n",
            second.due,
            second.sent,
            second.ok,
            second.other,
            second.late,
            second.broken,
            second.failed,
            ms(0.5),
            ms(0.99),
        );
    }
    std::fs::write(&args[7], out).expect("write");
}
