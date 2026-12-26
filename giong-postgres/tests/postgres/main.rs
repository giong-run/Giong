//! Tests against a real PostgreSQL server (see `server.rs` for how it is
//! started).

use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::task::Poll;

#[cfg(feature = "allocator-api")]
mod arena;
mod arrays;
mod auth;
mod client;
#[cfg(feature = "copy")]
mod copy;
#[cfg(unix)]
mod failover;
#[cfg(feature = "unstable-grants")]
mod grants;
#[cfg(feature = "listen")]
mod listen;
mod pgbouncer;
mod pool;
mod server;
#[cfg(feature = "stream")]
mod stream;
mod transaction;

/// Runs `f` on a giong runtime, or skips the test when there is no server.
fn run<F, Fut>(f: F)
where
    F: FnOnce(&'static server::Server) -> Fut,
    Fut: Future<Output = ()>,
{
    let Some(server) = server::server() else {
        return;
    };
    giong::block_on(f(server));
}

/// Runs `futures` at once, polled in their order.
async fn all<T, const N: usize>(futures: [impl Future<Output = T>; N]) -> [T; N] {
    let mut futures = futures.map(Box::pin);
    let mut results = [const { None }; N];
    poll_fn(|cx| {
        for (future, result) in futures.iter_mut().zip(&mut results) {
            if result.is_none() {
                if let Poll::Ready(r) = future.as_mut().poll(cx) {
                    *result = Some(r);
                }
            }
        }
        match results.iter().all(Option::is_some) {
            true => Poll::Ready(()),
            false => Poll::Pending,
        }
    })
    .await;
    results.map(Option::unwrap)
}

/// Polls `f` once, and expects it to wait.
async fn start<T>(f: &mut Pin<Box<impl Future<Output = T>>>) {
    let waits = poll_fn(|cx| Poll::Ready(f.as_mut().poll(cx).is_pending())).await;
    assert!(waits, "it has to wait for the server");
}
