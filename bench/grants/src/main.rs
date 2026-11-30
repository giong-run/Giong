//! What a capability grant costs the operations it checks, on one giong
//! worker: loopback TCP connects (by address and by name), file opens, and
//! spawns.
//!
//!   bench-grants <mode> <operations> [rules]
//!
//! Modes:
//!   connect-addr    connect to 127.0.0.1:<port>, no grant
//!   connect-name    connect to localhost:<port>, no grant
//!   open            open and close a file, no grant
//!   spawn           spawn and await an empty task, no grant
//!   connect-addr-granted, connect-name-granted, open-granted,
//!   spawn-granted   the same inside `Scope::grant`, with a grant of
//!                   [rules] rules (default 1; the matching rule is last)
//!   connect-addr-scoped, connect-name-scoped, open-scoped,
//!   spawn-scoped    the same inside a `Scope` without a grant (what the
//!                   scope alone costs)
//!
//! The client closes with SO_LINGER 0 (a reset), so that no port waits in
//! TIME_WAIT and runs of any length can follow each other.
//! Prints nanoseconds per operation.

use std::os::fd::AsRawFd;
use std::time::Instant;

#[cfg(feature = "grants")]
use giong::grant::{Access, Grant};
use giong::net::{TcpListener, TcpStream};
#[cfg(feature = "grants")]
use giong::task::Scope;

fn reset_on_close(s: &TcpStream) {
    let l = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    // SAFETY: a valid socket and a `linger` of the right size.
    unsafe {
        libc::setsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            (&l as *const libc::linger).cast(),
            std::mem::size_of::<libc::linger>() as libc::socklen_t,
        );
    }
}

async fn connects(target: &str, n: u64) {
    for _ in 0..n {
        let s = TcpStream::connect(target).await.unwrap();
        reset_on_close(&s);
    }
}

async fn opens(path: &std::path::Path, n: u64) {
    for _ in 0..n {
        drop(giong::fs::File::open(path).await.unwrap());
    }
}

async fn spawns(n: u64) {
    for _ in 0..n {
        giong::spawn(async {}).await.unwrap();
    }
}

#[cfg(feature = "grants")]
fn grant(
    rules: usize,
    last: impl FnOnce(giong::grant::GrantBuilder) -> giong::grant::GrantBuilder,
) -> Grant {
    let mut b = Grant::builder("bench");
    for i in 1..rules {
        b = b.connect(&format!("host-{i}.example.com:443"));
    }
    last(b).build().unwrap()
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| "connect-addr".into());
    let n: u64 = args.next().map(|s| s.parse().unwrap()).unwrap_or(20_000);
    #[cfg_attr(not(feature = "grants"), allow(unused_variables))]
    let rules: usize = args.next().map(|s| s.parse().unwrap()).unwrap_or(1);
    let dir = std::env::temp_dir().join(format!("bench-grants-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();
    let file = dir.join("f");
    std::fs::write(&file, b"x").unwrap();
    let dir2 = dir.clone();
    let ns = giong::block_on(async move {
        #[cfg_attr(not(feature = "grants"), allow(unused_variables))]
        let dir = dir2;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let _server = giong::spawn(async move {
            loop {
                drop(listener.accept().await);
            }
        });
        let by_addr = format!("127.0.0.1:{port}");
        let by_name = format!("localhost:{port}");
        // Warm up: the resolver, the file cache, the task cache.
        connects(&by_name, 500).await;
        opens(&file, 500).await;
        spawns(500).await;
        let start = Instant::now();
        match mode.as_str() {
            "connect-addr" => connects(&by_addr, n).await,
            "connect-name" => connects(&by_name, n).await,
            "open" => opens(&file, n).await,
            "spawn" => spawns(n).await,
            #[cfg(feature = "grants")]
            m if m.ends_with("-scoped") => {
                // The same inside a Scope without a grant: what the scope
                // alone costs, so that the granted modes' difference to it
                // is the grant's.
                let start = Instant::now();
                Scope::new()
                    .run(async {
                        match m {
                            "connect-addr-scoped" => connects(&by_addr, n).await,
                            "connect-name-scoped" => connects(&by_name, n).await,
                            "open-scoped" => opens(&file, n).await,
                            _ => spawns(n).await,
                        }
                        Ok::<_, std::io::Error>(())
                    })
                    .await
                    .unwrap();
                return start.elapsed().as_nanos() as f64 / n as f64;
            }
            #[cfg(feature = "grants")]
            m => {
                let g = match m {
                    "connect-addr-granted" => {
                        grant(rules, |b| b.connect_net("127.0.0.1", Some(port)))
                    }
                    "connect-name-granted" => grant(rules, |b| b.connect(&by_name)),
                    "open-granted" => grant(rules, |b| b.files(&dir, Access::ReadOnly)),
                    "spawn-granted" => grant(rules, |b| b),
                    _ => panic!("unknown mode {m}"),
                };
                // Built outside the timed loop, as a service builds its
                // grants once; the scope is entered once around the loop.
                let start = Instant::now();
                Scope::new()
                    .grant(g)
                    .run(async {
                        match m {
                            "connect-addr-granted" => connects(&by_addr, n).await,
                            "connect-name-granted" => connects(&by_name, n).await,
                            "open-granted" => opens(&file, n).await,
                            _ => spawns(n).await,
                        }
                        Ok::<_, std::io::Error>(())
                    })
                    .await
                    .unwrap();
                return start.elapsed().as_nanos() as f64 / n as f64;
            }
            #[cfg(not(feature = "grants"))]
            m => panic!("unknown mode {m} (granted modes need the grants feature)"),
        }
        start.elapsed().as_nanos() as f64 / n as f64
    });
    let _ = std::fs::remove_dir_all(&dir);
    println!("{ns:.0}");
}
