//! giong-http's HTTP/3 server: `Server::serve_h3` on a giong-quic endpoint on every worker,
//! one worker per CPU the process may use, all on UDP port 3012 of `BENCH_HOST`. With
//! `REPORT=1` its workers print `tasks timers heap` every second: what each holds of the first
//! two, and the bytes the process has allocated. `PARK` is `Server::park_idle_after` in
//! milliseconds (default 1000; 0 for no parking).

use giong_http::{Request, Response, Server};

async fn handle(req: Request) -> Response {
    match req.path() {
        "/json" => Response::json(bench_h3::JSON),
        "/users" => Response::json(bench_h3::users()),
        _ => Response::new(404).body("not found\n"),
    }
}

/// The bytes the process has allocated and not given back.
fn heap() -> usize {
    // SAFETY: takes nothing, and returns the allocator's counts by value.
    let m = unsafe { libc::mallinfo2() };
    m.uordblks + m.hblkhd
}

async fn report() {
    loop {
        giong::time::sleep(std::time::Duration::from_secs(1)).await;
        let s = giong::observe::worker_stats();
        println!("{} {} {}", s.tasks, s.timers, heap());
    }
}

fn main() {
    let reports = std::env::var_os("REPORT").is_some();
    let park = std::env::var("PARK").map_or(1000, |v| v.parse().expect("PARK in ms"));
    let pem = |name| std::fs::read(std::env::var(name).expect(name)).expect(name);
    let config = giong_quic::ServerConfig::from_pem(&pem("TLS_CERT"), &pem("TLS_KEY"))
        .expect("a QUIC server configuration")
        .alpn(&[b"h3"]);
    let addr = bench_h3::addr();
    bench_h3::users();
    let rt = giong::Builder::new()
        // QUIC receives coalesced datagrams (GRO), as in giong-http's h3 example.
        .recv_buffers(256, giong::net::GRO_RECV_BUFFER)
        .shutdown_on_signals(true)
        .build()
        .expect("runtime");
    rt.run(move |_| {
        let config = config.clone();
        async move {
            if reports {
                giong::spawn(report());
            }
            let endpoint = giong_quic::Endpoint::server(addr, config).expect("bind");
            Server::new().park_idle_after(std::time::Duration::from_millis(park)).serve_h3(endpoint, handle).await;
        }
    })
    .expect("run");
}
