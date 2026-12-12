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

/// [`run`] without `Builder::lifo_slot`, for a test that relies on tasks
/// starting in the order they were spawned (`GIONG_LIFO_SLOT=1` would start
/// the last one first): the order a pool serves its waiters in, or two
/// statements meant to share a batch.
fn run_in_spawn_order<F, Fut>(f: F)
where
    F: FnOnce(&'static server::Server) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let Some(server) = server::server() else {
        return;
    };
    giong::Builder::new()
        .lifo_slot(false)
        .block_on(f(server))
        .unwrap();
}
