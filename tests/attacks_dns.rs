//! Known attacks on DNS stub resolvers, against giong's own
//! (`giong::net::Resolver`), from a hostile or spoofing name server: forged
//! and malformed datagrams before the real answer (hickory-net
//! RUSTSEC-2026-0517), record counts in the header far beyond the message
//! (hickory-proto RUSTSEC-2026-0491), answers of thousands of records,
//! CNAME loops and chains, compression pointer loops, and answers truncated
//! over TCP too (hickory-resolver RUSTSEC-2026-0513). Each with a bound on
//! the heap the resolving thread held and the CPU time it spent;
//! `docs/ATTACKS.md` lists them.

#![cfg(target_os = "linux")]

#[path = "../giong-http/tests/support/attack.rs"]
mod attack;

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use giong::net::{Resolver, ResolverConfig};

use attack::{Counting, Meter, KIB};

#[global_allocator]
static ALLOC: Counting = Counting;

const A: u16 = 1;
const CNAME: u16 = 5;

/// A query as the server saw it.
struct Query {
    id: u16,
    name: String,
    qtype: u16,
    /// The question section, as asked, to echo.
    question: Vec<u8>,
}

fn parse_query(q: &[u8]) -> Query {
    let mut pos = 12;
    let mut labels = Vec::new();
    while q[pos] != 0 {
        let len = usize::from(q[pos]);
        labels.push(String::from_utf8_lossy(&q[pos + 1..pos + 1 + len]).to_string());
        pos += 1 + len;
    }
    let end = pos + 5;
    Query {
        id: u16::from_be_bytes([q[0], q[1]]),
        name: labels.join("."),
        qtype: u16::from_be_bytes([q[pos + 1], q[pos + 2]]),
        question: q[12..end].to_vec(),
    }
}

/// A response to `q`: flags, counts as given (they need not match), the
/// question, then `body`.
fn response(q: &Query, flags: u16, counts: [u16; 3], body: &[u8]) -> Vec<u8> {
    let mut r = Vec::new();
    r.extend_from_slice(&q.id.to_be_bytes());
    r.extend_from_slice(&flags.to_be_bytes());
    r.extend_from_slice(&1u16.to_be_bytes());
    for c in counts {
        r.extend_from_slice(&c.to_be_bytes());
    }
    r.extend_from_slice(&q.question);
    r.extend_from_slice(body);
    r
}

/// An answer record owned by the query name (a pointer to offset 12).
fn record(rtype: u16, ttl: u32, data: &[u8]) -> Vec<u8> {
    let mut r = vec![0xC0, 12];
    r.extend_from_slice(&rtype.to_be_bytes());
    r.extend_from_slice(&1u16.to_be_bytes());
    r.extend_from_slice(&ttl.to_be_bytes());
    r.extend_from_slice(&(data.len() as u16).to_be_bytes());
    r.extend_from_slice(data);
    r
}

/// A name in wire form.
fn name(n: &str) -> Vec<u8> {
    let mut w = Vec::new();
    for label in n.split('.') {
        w.push(label.len() as u8);
        w.extend_from_slice(label.as_bytes());
    }
    w.push(0);
    w
}

/// A record owned by `owner` (written out).
fn owned(owner: &str, rtype: u16, data: &[u8]) -> Vec<u8> {
    let mut r = name(owner);
    r.extend_from_slice(&rtype.to_be_bytes());
    r.extend_from_slice(&1u16.to_be_bytes());
    r.extend_from_slice(&60u32.to_be_bytes());
    r.extend_from_slice(&(data.len() as u16).to_be_bytes());
    r.extend_from_slice(data);
    r
}

const RESPONSE: u16 = 0x8180;
const TRUNCATED: u16 = 0x8380;

type Answer = dyn Fn(&Query) -> Vec<Vec<u8>> + Send + Sync;

/// A name server on UDP and TCP of one port: each query gets the datagrams
/// (or, over TCP, the messages) `udp` and `tcp` return for it.
fn serve(udp_answer: Arc<Answer>, tcp_answer: Arc<Answer>) -> SocketAddr {
    let (udp, tcp, addr) = (0..100)
        .find_map(|_| {
            let udp = UdpSocket::bind("127.0.0.1:0").ok()?;
            let addr = udp.local_addr().ok()?;
            let tcp = TcpListener::bind(addr).ok()?;
            // Linux 6.0.16 to 6.0.19 report success for a TCP bind to a busy
            // port and leave the socket unbound, so it listens on another
            // one (docs/DEPLOYMENT.md): no pair either (#1165).
            (tcp.local_addr().ok()? == addr).then_some((udp, tcp, addr))
        })
        .expect("a UDP and TCP port pair");
    std::thread::spawn(move || {
        let mut buf = [0u8; 512];
        while let Ok((n, from)) = udp.recv_from(&mut buf) {
            let q = parse_query(&buf[..n]);
            // Paced, so that the client's socket buffer never overflows: a
            // datagram the kernel drops would be the test's doing, not the
            // resolver's (the real answer comes last).
            for (i, datagram) in udp_answer(&q).iter().enumerate() {
                if i % 16 == 15 {
                    std::thread::sleep(Duration::from_millis(1));
                }
                let _ = udp.send_to(datagram, from);
            }
        }
    });
    std::thread::spawn(move || {
        for stream in tcp.incoming() {
            let Ok(mut stream) = stream else { return };
            let tcp_answer = tcp_answer.clone();
            std::thread::spawn(move || {
                let mut len = [0u8; 2];
                while stream.read_exact(&mut len).is_ok() {
                    let mut q = vec![0; usize::from(u16::from_be_bytes(len))];
                    if stream.read_exact(&mut q).is_err() {
                        return;
                    }
                    let q = parse_query(&q);
                    for message in tcp_answer(&q) {
                        let _ = stream.write_all(&(message.len() as u16).to_be_bytes());
                        let _ = stream.write_all(&message);
                    }
                }
            });
        }
    });
    addr
}

/// The address the real answer carries.
const REAL: [u8; 4] = [192, 0, 2, 7];

/// The real answer: one A record, nothing for other types.
fn real(q: &Query) -> Vec<u8> {
    if q.qtype == A {
        response(q, RESPONSE, [1, 0, 0], &record(A, 60, &REAL))
    } else {
        response(q, RESPONSE, [0, 0, 0], &[])
    }
}

/// Looks `host` up through a resolver of `server` on this thread, with the
/// meter attached; returns the result, the heap held above what the thread
/// held before and the CPU time.
fn lookup(
    server: SocketAddr,
    host: &str,
    timeout: Duration,
) -> (std::io::Result<Vec<IpAddr>>, u64, Duration) {
    let meter = Meter::new();
    let _attached = meter.attach();
    let config = ResolverConfig::default()
        .nameservers([server])
        .timeout(timeout)
        .attempts(1);
    let resolver = Resolver::new(config);
    let m = meter.start();
    let started = Instant::now();
    let result = giong::block_on(async { resolver.lookup_ip(host).await });
    let heap = meter.peak_since(&m);
    let cpu = meter.cpu_since(&m).unwrap_or_else(|| started.elapsed());
    eprintln!(
        "attack cost: {host}: heap {heap} B, cpu {cpu:?}, {:?}",
        started.elapsed()
    );
    (result, heap, cpu)
}

/// The CPU bound of a test: `optimised` in an optimised build, eight times
/// that in a debug build, none under a sanitizer.
fn cpu_bound(optimised: Duration) -> Duration {
    if cfg!(any(giong_tsan, giong_asan)) {
        Duration::MAX
    } else if cfg!(debug_assertions) {
        optimised * 8
    } else {
        optimised
    }
}

/// The least CPU time of a lookup: `cpu`, what it cost, or while that is
/// over `bound`, the least of it and up to two more runs of the same lookup
/// (`again`). On a virtual machine, time the host takes from the vCPU counts
/// as the thread's: on the arm64 runner, two lookups that cost 0.5 to 2.7 ms
/// took 20 and 22 ms in the same moment (#952). A cost of the resolver's
/// own comes back on every run, so the least of three still shows it.
fn least_cpu(cpu: Duration, bound: Duration, mut again: impl FnMut() -> Duration) -> Duration {
    let mut least = cpu;
    for _ in 0..2 {
        if least <= bound {
            break;
        }
        least = least.min(again());
    }
    least
}

/// RUSTSEC-2026-0517 (hickory-net, 2026): one malformed datagram from the
/// server's address aborted the lookup. Here a thousand datagrams come
/// before the real answer: garbage, short ones, wrong ids, other names,
/// other types, queries instead of answers. The lookup waits them out and
/// takes the real answer.
#[test]
fn forged_datagrams_before_the_answer() {
    let forged: Arc<Answer> = Arc::new(|q: &Query| {
        let mut out = Vec::new();
        for i in 0..200u16 {
            out.push(vec![(i % 251) as u8; usize::from(i % 40)]);
            let wrong_id = Query {
                id: q.id.wrapping_add(1 + i),
                name: q.name.clone(),
                qtype: q.qtype,
                question: q.question.clone(),
            };
            out.push(real(&wrong_id));
            let mut other = q.question.clone();
            other[1] ^= 0x20 ^ 1;
            let other = Query {
                id: q.id,
                name: String::new(),
                qtype: q.qtype,
                question: other,
            };
            out.push(response(
                &other,
                RESPONSE,
                [1, 0, 0],
                &record(A, 60, &[6, 6, 6, 6]),
            ));
            let mut not_a = real(q);
            not_a[2] &= 0x7f;
            out.push(not_a);
            let mut cut = real(q);
            cut.truncate(cut.len() - 3);
            out.push(cut);
        }
        out.push(real(q));
        out
    });
    let addr = serve(forged.clone(), forged);
    let (result, heap, cpu) = lookup(addr, "forged.example", Duration::from_secs(5));
    assert_eq!(result.unwrap(), vec![IpAddr::from(REAL)]);
    assert!(heap <= 64 * KIB, "held {heap} bytes");
    // 4-6 ms in a release build on a quiet 4-vCPU VM, but 23.5 ms once in
    // the queue's fallback (sandbox) job (2026-12-10), where every datagram
    // goes through readiness and the seccomp filter on a busy runner.
    let bound = cpu_bound(Duration::from_millis(60));
    let cpu = least_cpu(cpu, bound, || {
        lookup(addr, "forged.example", Duration::from_secs(5)).2
    });
    assert!(cpu <= bound, "{cpu:?}");
}

/// RUSTSEC-2026-0491 (hickory-proto, 2026): the counts in a DNS header
/// sized the decoder's vectors before any record was read, so a small
/// datagram claiming 65,535 records reserved megabytes. Here a hundred such
/// answers come before the real one.
#[test]
fn record_counts_far_beyond_the_message() {
    let counts: Arc<Answer> = Arc::new(|q: &Query| {
        let mut out: Vec<Vec<u8>> = (0..100)
            .map(|_| {
                response(
                    q,
                    RESPONSE,
                    [0xffff, 0xffff, 0xffff],
                    &record(A, 60, &[6, 6, 6, 6]),
                )
            })
            .collect();
        out.push(real(q));
        out
    });
    let addr = serve(counts.clone(), counts);
    let (result, heap, _) = lookup(addr, "counts.example", Duration::from_secs(5));
    assert_eq!(result.unwrap(), vec![IpAddr::from(REAL)]);
    assert!(
        heap <= 128 * KIB,
        "held {heap} bytes for answers of 30 bytes"
    );
}

/// An answer of as many A records as a TCP message holds (about 4,000,
/// all different): read in time linear in the records.
#[test]
fn an_answer_of_thousands_of_records() {
    let many = |q: &Query| {
        if q.qtype != A {
            return vec![response(q, RESPONSE, [0, 0, 0], &[])];
        }
        let n = 4_000u16;
        let mut body = Vec::new();
        for i in 0..n {
            body.extend(record(A, 60, &[10, (i >> 8) as u8, i as u8, 1]));
        }
        vec![response(q, RESPONSE, [n, 0, 0], &body)]
    };
    let truncate: Arc<Answer> = Arc::new(|q: &Query| vec![response(q, TRUNCATED, [0, 0, 0], &[])]);
    let addr = serve(truncate, Arc::new(many));
    let (result, heap, cpu) = lookup(addr, "many.example", Duration::from_secs(5));
    assert_eq!(result.unwrap().len(), 4_000);
    assert!(heap <= 1024 * KIB, "held {heap} bytes");
    // 0.5 to 2.7 ms with the other tests of this file running beside it
    // (ten runs on a 4-core x86-64 container), and more inside the kernel
    // test VMs, where time the host takes from the vCPU counts as the
    // thread's: 5 ms failed there once. Reading 4,000 records in time that
    // grows with their square would take seconds.
    let bound = cpu_bound(Duration::from_millis(15));
    let cpu = least_cpu(cpu, bound, || {
        lookup(addr, "many.example", Duration::from_secs(5)).2
    });
    assert!(cpu <= bound, "{cpu:?}");
}

/// CNAME records that loop, and a chain longer than any resolver follows:
/// the loop ends where it closes, the chain is refused.
#[test]
fn cname_loops_and_chains() {
    let looped = |q: &Query| {
        let mut body = owned(&q.name, CNAME, &name("b.loop.example"));
        body.extend(owned("b.loop.example", CNAME, &name(&q.name)));
        vec![response(q, RESPONSE, [2, 0, 0], &body)]
    };
    let addr = serve(Arc::new(looped), Arc::new(looped));
    let (result, _, _) = lookup(addr, "a.loop.example", Duration::from_secs(2));
    assert!(result.map_or(true, |a| a.is_empty()));

    let chain = |q: &Query| {
        let mut body = owned(&q.name, CNAME, &name("c0.chain.example"));
        for i in 0..40 {
            body.extend(owned(
                &format!("c{i}.chain.example"),
                CNAME,
                &name(&format!("c{}.chain.example", i + 1)),
            ));
        }
        body.extend(owned("c40.chain.example", A, &[6, 6, 6, 6]));
        vec![response(q, RESPONSE, [42, 0, 0], &body)]
    };
    let addr = serve(Arc::new(chain), Arc::new(chain));
    let (result, _, cpu) = lookup(addr, "chain.example", Duration::from_secs(2));
    assert!(result.is_err(), "{result:?}");
    let bound = cpu_bound(Duration::from_millis(5));
    let cpu = least_cpu(cpu, bound, || {
        lookup(addr, "chain.example", Duration::from_secs(2)).2
    });
    assert!(cpu <= bound, "{cpu:?}");
}

/// Names whose compression pointers loop: each such answer is ignored, and
/// the real one after them is taken.
#[test]
fn compression_pointer_loops() {
    let loops: Arc<Answer> = Arc::new(|q: &Query| {
        let mut out = Vec::new();
        for _ in 0..100 {
            // An answer owned by a pointer to itself.
            let mut r = response(q, RESPONSE, [1, 0, 0], &[]);
            let at = r.len() as u16;
            r.extend_from_slice(&(0xC000 | at).to_be_bytes());
            r.extend_from_slice(&[0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 6, 6, 6, 6]);
            out.push(r);
        }
        out.push(real(q));
        out
    });
    let addr = serve(loops.clone(), loops);
    let (result, _, cpu) = lookup(addr, "pointers.example", Duration::from_secs(5));
    assert_eq!(result.unwrap(), vec![IpAddr::from(REAL)]);
    let bound = cpu_bound(Duration::from_millis(20));
    let cpu = least_cpu(cpu, bound, || {
        lookup(addr, "pointers.example", Duration::from_secs(5)).2
    });
    assert!(cpu <= bound, "{cpu:?}");
}

/// RUSTSEC-2026-0513 (hickory-resolver, 2026): an answer truncated over
/// TCP too made the resolver ask again until its deadline. Here the server
/// truncates every answer, over both: one query over each, and the lookup
/// ends at once.
#[test]
fn answers_truncated_over_tcp_too() {
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = asked.clone();
    let truncate: Arc<Answer> = Arc::new(move |q: &Query| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        vec![response(q, TRUNCATED, [0, 0, 0], &[])]
    });
    let addr = serve(truncate.clone(), truncate);
    let started = Instant::now();
    let (result, _, _) = lookup(addr, "truncated.example", Duration::from_secs(5));
    assert!(result.map_or(true, |a| a.is_empty()));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    // A and AAAA, each over UDP and then TCP.
    let n = asked.load(std::sync::atomic::Ordering::SeqCst);
    assert!(n <= 4, "{n} queries for one lookup");
    let _ = Ipv4Addr::LOCALHOST;
}
