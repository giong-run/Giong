//! Tests against a real PostgreSQL server (see `server.rs` for how it is
//! started).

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
    Fut: std::future::Future<Output = ()>,
{
    let Some(server) = server::server() else {
        return;
    };
    giong::block_on(f(server));
}
