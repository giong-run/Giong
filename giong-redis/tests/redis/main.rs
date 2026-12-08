//! Tests against a real Redis server (see `server.rs` for how it is
//! started).

mod client;
#[cfg(all(feature = "cluster", target_os = "linux"))]
mod cluster;
mod connect;
#[cfg(feature = "unstable-grants")]
mod grants;
#[cfg(all(any(feature = "cluster", feature = "sentinel"), target_os = "linux"))]
mod nodes;
mod pool;
mod pubsub;
#[cfg(all(feature = "sentinel", target_os = "linux"))]
mod sentinel;
mod server;

/// Runs `f` on a giong runtime, or skips the test when there is no server.
fn run<F, Fut>(f: F)
where
    F: FnOnce(&'static server::Server) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let Some(server) = server::server() else {
        return;
    };
    giong::block_on(f(server));
}

/// A key unique to the test and the call, so tests can share the server.
fn key(name: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!("{name}:{}", N.fetch_add(1, Ordering::Relaxed))
}
