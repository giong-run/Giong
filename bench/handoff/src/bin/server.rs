//! One generation of the service: HTTPS (or plain HTTP) on the listening
//! socket the supervisor passes (systemd's socket activation protocol),
//! handing its connections to the next generation at shutdown when
//! `HANDOFF_PATH` is set.

use std::sync::Arc;
use std::time::Duration;

use giong_http::{Request, Response, Server};

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn main() {
    let sockets = Arc::new(giong::net::activated_sockets().expect("activated sockets"));
    assert!(
        !sockets.is_empty(),
        "start me with a listening socket (LISTEN_FDS)"
    );
    let workers: usize = env("WORKERS").map_or(2, |w| w.parse().unwrap());
    let handoff = env("HANDOFF_PATH");
    let acceptor = env("CERT").map(|cert| {
        let key = env("KEY").expect("KEY");
        let certs = giong_tls::Certificates::from_pem(
            &std::fs::read(cert).unwrap(),
            &std::fs::read(key).unwrap(),
        )
        .unwrap();
        giong_tls::TlsAcceptor::with_certificates(&certs).unwrap()
    });
    let park_ms: u64 = env("PARK_MS").map_or(1000, |v| v.parse().unwrap());
    let pid = std::process::id();
    let rt = giong::Builder::new()
        .workers(workers)
        .shutdown_on_signals(true)
        .shutdown_grace(Duration::from_secs(10))
        .build()
        .unwrap();
    rt.run(move |_| {
        let (sockets, handoff, acceptor) = (sockets.clone(), handoff.clone(), acceptor.clone());
        async move {
            let listener = sockets[0].tcp_listener().unwrap();
            let mut server = Server::new()
                .park_idle_after(Duration::from_millis(park_ms))
                .idle_timeout(Duration::from_secs(120));
            if let Some(path) = handoff {
                server = server.handoff_path(path);
            }
            let handler =
                move |_req: Request| async move { Response::new(200).body(format!("pid {pid}\n")) };
            match acceptor {
                Some(acceptor) => server.serve_tls(listener, acceptor, handler).await,
                None => server.serve(listener, handler).await,
            }
        }
    })
    .unwrap();
    let s = giong_http::handoff_stats();
    eprintln!(
        "STATS pid={pid} sent={} dropped={} adopted={} state_bytes={} send_ns={} adopt_ns={} detach_ns={} batches={}",
        s.sent, s.dropped, s.adopted, s.state_bytes, s.send_ns, s.adopt_ns, s.detach_ns, s.batches
    );
}
