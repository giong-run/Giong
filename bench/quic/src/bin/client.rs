//! Load generator: quinn on a multi-threaded Tokio runtime. Each connection
//! has a socket and an endpoint of its own, up to 64 of them, and there is at
//! least one per client thread, so that no endpoint's driver limits the
//! client and a server with a socket per worker gets work on all of them.
//! Prints one `key=value` line.
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;

include!("../args.rs");

static ZEROS: [u8; 65536] = [0; 65536];

/// An endpoint on a socket of its own. Its receive buffer is as large as the
/// system allows up to 4 MiB: with the default, 208 KiB, the client's own
/// socket drops part of what a fast server sends at once.
fn endpoint(server: SocketAddr, port: u16, fresh: bool) -> quinn::Endpoint {
    let any = if server.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let mut bind: SocketAddr = any.parse().unwrap();
    bind.set_port(port);
    let kind = socket2::Domain::for_address(bind);
    let socket = socket2::Socket::new(kind, socket2::Type::DGRAM, None).unwrap();
    let _ = socket.set_recv_buffer_size(4 << 20);
    socket.bind(&bind.into()).expect("the client's port");
    let mut ep = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        socket.into(),
        Arc::new(quinn::TokioRuntime),
    )
    .unwrap();
    ep.set_default_client_config(bench_quic::client_config_with(!fresh));
    ep
}

fn main() {
    let addr: SocketAddr = arg("addr", "127.0.0.1:4433".parse().unwrap());
    let conns: usize = arg("conns", 8);
    let streams: usize = arg("streams", 16);
    let size: u64 = arg("size", 100);
    let warmup: f64 = arg("warmup", 2.0);
    let secs: f64 = arg("secs", 5.0);
    let threads: usize = arg("threads", 3);
    // This many requests and no more, however long they take, in place of
    // `--warmup` and `--secs`: for a server under callgrind.
    let total: u64 = arg("total", 0);
    // `--connect 1`: a new connection for every request, `conns` of them at a
    // time, each with a full handshake.
    let fresh: bool = arg("connect", 0u8) == 1;
    // Each request sends this many bytes after its size.
    let up: usize = arg("up", 0);
    // The sockets' ports: this one and those after it, so that a server with
    // a socket per worker gets the same connections on the same workers in
    // every run. 0: any.
    let port: u16 = arg("port", 0);
    let server_pid: u32 = arg("server-pid", 0);
    // The server runs on another machine: read its CPU time over ssh.
    let server_ssh: String = arg("server-ssh", String::new());
    let ssh = (!server_ssh.is_empty()).then_some(server_ssh);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let endpoints: Vec<_> = (0..threads.max(conns.min(64)))
            .map(|i| endpoint(addr, if port == 0 { 0 } else { port + i as u16 }, fresh))
            .collect();
        let phase = Arc::new(AtomicU8::new(u8::from(total > 0)));
        let started = Arc::new(AtomicU64::new(0));
        let reqs = Arc::new(AtomicU64::new(0));
        let bytes = Arc::new(AtomicU64::new(0));
        let errors = Arc::new(AtomicU64::new(0));
        let lat = Arc::new(Mutex::new(Vec::<u32>::new()));
        let mut tasks = Vec::new();
        let mut held = Vec::new();
        let mut opening = std::collections::VecDeque::new();
        // No request before every connection is there: those that are open
        // would fill the server's receive buffer, and the handshakes of the
        // others, lost in it again and again, could take minutes.
        let (start, ready) = tokio::sync::watch::channel(false);
        for c in 0..conns {
            // Sixteen handshakes at a time.
            while opening.len() < (conns - c).min(16) {
                let i = c + opening.len();
                let connecting = endpoints[i % endpoints.len()].connect(addr, "localhost").unwrap();
                opening.push_back(tokio::spawn(connecting));
            }
            let conn = opening.pop_front().unwrap().await.unwrap().expect("handshake");
            held.push(conn.clone());
            for _ in 0..streams {
                let (ep, conn) = (endpoints[c % endpoints.len()].clone(), conn.clone());
                let (phase, reqs, bytes, errors, lat) =
                    (phase.clone(), reqs.clone(), bytes.clone(), errors.clone(), lat.clone());
                let (started, mut ready) = (started.clone(), ready.clone());
                tasks.push(tokio::spawn(async move {
                    let mut mine = Vec::new();
                    let _ = ready.wait_for(|go| *go).await;
                    loop {
                        let p = phase.load(Relaxed);
                        if p == 2 || total > 0 && started.fetch_add(1, Relaxed) >= total {
                            break;
                        }
                        let t0 = Instant::now();
                        let r: Result<(), Box<dyn std::error::Error + Send + Sync>> = async {
                            let conn = match fresh {
                                true => ep.connect(addr, "localhost")?.await?,
                                false => conn.clone(),
                            };
                            let (mut send, mut recv) = conn.open_bi().await?;
                            send.write_all(&size.to_be_bytes()).await?;
                            // Counted as they come and go: over a slow path a
                            // request may not end within the window.
                            let moved = |n: usize| {
                                if phase.load(Relaxed) == 1 {
                                    bytes.fetch_add(n as u64, Relaxed);
                                }
                            };
                            let mut left = up;
                            while left > 0 {
                                let n = left.min(ZEROS.len());
                                send.write_chunk(Bytes::from_static(&ZEROS[..n])).await?;
                                moved(n);
                                left -= n;
                            }
                            send.finish()?;
                            while let Some(chunk) = recv.read_chunk(usize::MAX, true).await? {
                                moved(chunk.bytes.len());
                            }
                            if fresh {
                                conn.close(0u32.into(), b"done");
                            }
                            Ok(())
                        }
                        .await;
                        match r {
                            Ok(()) if p == 1 && phase.load(Relaxed) == 1 => {
                                reqs.fetch_add(1, Relaxed);
                                mine.push(t0.elapsed().as_micros() as u32);
                            }
                            Ok(()) => {}
                            Err(_) => {
                                errors.fetch_add(1, Relaxed);
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        }
                    }
                    lat.lock().unwrap().extend(mine);
                }));
            }
        }
        start.send(true).unwrap();
        if total == 0 {
            tokio::time::sleep(Duration::from_secs_f64(warmup)).await;
        }
        let cpu0 = bench_quic::cpu_ticks_on(ssh.as_deref(), server_pid);
        let me0 = bench_quic::cpu_ticks(std::process::id());
        // What the server sent the client, counted over the window: its
        // datagrams and the ACK frames in them (how often it acknowledges).
        let seen = |held: &[quinn::Connection]| {
            held.iter().fold((0u64, 0u64), |(d, a), c| {
                let s = c.stats();
                (d + s.udp_rx.datagrams, a + s.frame_rx.acks)
            })
        };
        // All of it with `--total`: the handshakes' few are in it.
        let rx0 = if total > 0 { (0, 0) } else { seen(&held) };
        let t0 = Instant::now();
        phase.store(1, Relaxed);
        if total > 0 {
            for t in tasks.drain(..) {
                t.await.unwrap();
            }
        } else {
            tokio::time::sleep(Duration::from_secs_f64(secs)).await;
        }
        phase.store(2, Relaxed);
        let el = t0.elapsed().as_secs_f64();
        let cpu1 = bench_quic::cpu_ticks_on(ssh.as_deref(), server_pid);
        let me1 = bench_quic::cpu_ticks(std::process::id());
        let (r, b) = (reqs.load(Relaxed), bytes.load(Relaxed));
        let rx1 = seen(&held);
        let per_req = |n: u64| if r > 0 { n as f64 / r as f64 } else { 0.0 };
        let (srv_dgrams, srv_acks) = (per_req(rx1.0 - rx0.0), per_req(rx1.1 - rx0.1));
        // Let the loops notice the stop and hand in their latencies: 5 s for
        // all of them, since a large request may take longer than that.
        let end = tokio::time::Instant::now() + Duration::from_secs(5);
        for t in &mut tasks {
            let _ = tokio::time::timeout_at(end, t).await;
        }
        let unfinished = tasks.iter().filter(|t| !t.is_finished()).count();
        let mut l = lat.lock().unwrap().clone();
        l.sort_unstable();
        let pct = |p: f64| l.get(((l.len() as f64 * p) as usize).min(l.len().saturating_sub(1))).copied().unwrap_or(0);
        let tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
        let srv_cpu = (cpu1 - cpu0) as f64 / tck;
        // What the client's side of the connections saw of the path: its
        // own packets declared lost, the times it cut its window, and the
        // slowest connection's round-trip time.
        let (mut lost, mut cut, mut rtt) = (0, 0, Duration::ZERO);
        for conn in &held {
            let path = conn.stats().path;
            lost += path.lost_packets;
            cut += path.congestion_events;
            rtt = rtt.max(path.rtt);
        }
        println!(
            "req_s={:.2} gbit_s={:.6} p50_us={} p99_us={} p999_us={} max_us={} mean_us={:.0} srv_cpu_pct={:.1} srv_us_per_req={:.2} srv_ns_per_kib={:.1} cli_cpu_pct={:.1} errors={} cli_lost_packets={lost} cli_congestion_events={cut} cli_max_rtt_us={} srv_dgrams_per_req={srv_dgrams:.3} srv_acks_per_req={srv_acks:.3} unfinished={unfinished}",
            r as f64 / el,
            b as f64 * 8.0 / el / 1e9,
            pct(0.50),
            pct(0.99),
            pct(0.999),
            l.last().copied().unwrap_or(0),
            if l.is_empty() { 0.0 } else { l.iter().map(|&x| x as f64).sum::<f64>() / l.len() as f64 },
            srv_cpu / el * 100.0,
            if r > 0 { srv_cpu * 1e6 / r as f64 } else { 0.0 },
            if b > 0 { srv_cpu * 1e9 / (b as f64 / 1024.0) } else { 0.0 },
            (me1 - me0) as f64 / tck / el * 100.0,
            errors.load(Relaxed),
            rtt.as_micros(),
        );
        for ep in endpoints {
            ep.close(0u32.into(), b"done");
        }
    });
}
