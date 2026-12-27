//! # giong-redis
//!
//! A Redis client for the [giong] thread-per-core runtime: one connection
//! carries the commands of many tasks at once, with pipelines,
//! transactions, Pub/Sub and a pool per worker.
//!
//! ```no_run
//! use giong_redis::{cmd, Client, Config};
//!
//! fn main() -> Result<(), giong_redis::Error> {
//!     let config = Config::from_url("redis://localhost:6379")?;
//!     giong::block_on(async {
//!         let client = Client::connect(&config).await?;
//!         client.set_ex("session:42", "data", std::time::Duration::from_secs(3600)).await?;
//!         let session: Option<String> = client.get("session:42").await?;
//!         let top: Vec<String> = client
//!             .query(&cmd("ZRANGE").arg("leaders").arg(0).arg(9).arg("REV"))
//!             .await?;
//!         println!("{session:?} {top:?}");
//!         Ok(())
//!     })
//! }
//! ```
//!
//! ## What it does
//!
//! * **Pipelining across tasks.** Tasks that share a [`Client`] send their
//!   commands together, and one round trip answers all of them, with no
//!   locks and no task in between.
//! * **Any command**, built with [`cmd`] and read as the Rust type asked
//!   for ([`FromValue`]): `Option<String>`, `i64`, `Vec<(String, f64)>`,
//!   `HashMap<String, String>`... Methods for the everyday ones (`get`,
//!   `set`, `set_ex`, `incr`, `hgetall`...).
//! * **Pipelines and transactions** ([`Pipeline`], made
//!   [atomic](Pipeline::atomic) with `MULTI`/`EXEC`), and optimistic
//!   transactions with `WATCH` ([`Client::watch`]).
//! * **Commands that would break sharing are refused** before they are
//!   sent, with what to use instead: `MULTI`, `SELECT`, `SUBSCRIBE`, and
//!   blocking commands outside [`Client::query_blocking`].
//! * **Pub/Sub** ([`PubSub`]), with patterns.
//! * **A pool per worker** ([`Pool`]): shared connections for most
//!   commands, a connection to itself for a task that needs one.
//! * **RESP3** (Redis 6 and later, Valkey), ACL users, TLS through
//!   `giong-tls` (rustls), Unix sockets.
//! * **Limits everywhere**, all finite and documented on [`Config`]:
//!   connect timeout, response timeout, reply size, pool wait. A reply over
//!   the limit is thrown away as it arrives and the connection stays
//!   usable.
//! * **Errors that say what to do**, with the server's error code
//!   (`WRONGTYPE`, `NOSCRIPT`...) in [`Error::server_code`].
//! * **Redis Sentinel**, with the `sentinel` feature (off by default):
//!   `Config::sentinels` (or a `redis+sentinel://` URL) has every
//!   connection ask the sentinels where the primary is, and a [`Pool`]
//!   leaves the old primary as soon as a failover is announced.
//! * **Redis Cluster**, with the `cluster` feature (off by default):
//!   `Cluster` sends each command to the primary that serves its keys, a
//!   pipeline to every node it spans at once, and follows resharding and
//!   failovers by itself.
//!
//! ## What it does not do (yet)
//!
//! Reading from replicas (of a cluster, or through Sentinel), client-side
//! caching (`CLIENT TRACKING` can be turned on with [`Client::query`], but
//! a client passes over the invalidations it brings), sharded Pub/Sub
//! (`SSUBSCRIBE`), RESP2-only servers (Redis 5 and older), and streaming a
//! large reply in pieces.

#![warn(missing_docs)]
// `eprintln!` panics when nobody reads stderr any more.
#![cfg_attr(not(test), warn(clippy::print_stderr))]

mod client;
#[cfg(feature = "cluster")]
mod cluster;
mod cmd;
mod commands;
mod config;
mod connect;
mod error;
#[cfg(test)]
mod fuzz_tests;
/// Entry points for the fuzz targets in `giong-redis/fuzz`, built only for them
/// (`cargo fuzz` sets `--cfg fuzzing`) and the tests. Not part of the API.
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzzing;
mod pool;
mod pubsub;
mod resp;
mod secret;
#[cfg(feature = "sentinel")]
mod sentinel;
mod value;

pub use client::{Client, Watch};
#[cfg(feature = "cluster")]
pub use cluster::Cluster;
pub use cmd::{cmd, Cmd, Pipeline};
pub use config::{Config, Tls};
pub use error::{Error, ErrorKind, ServerError};
pub use pool::{Pool, PoolStats, PooledClient};
pub use pubsub::{Message, PubSub};
pub use value::{ArgWriter, FromValue, ToArg, Value};

/// The TLS connector type, re-exported so that [`Tls::Verify`] can be built
/// without depending on `giong-tls` directly. Needs the `tls` feature (on by
/// default).
#[cfg(feature = "tls")]
pub use giong_tls::TlsConnector;

/// Wakes a task that waits for an answer, or for a connection of a pool. Its
/// waker may be one that the application wrote, and panic: that costs this
/// wake-up, not the connection's own tasks with everyone else on it.
#[inline]
pub(crate) fn wake(waker: std::task::Waker) {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| waker.wake())) {
        drop_payload(payload);
    }
}

/// Drops what a waker panicked with. It is the application's as well, and may
/// panic when it is dropped. What that one carries is leaked.
#[cold]
#[inline(never)]
fn drop_payload(payload: Box<dyn std::any::Any + Send>) {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    std::mem::forget(catch_unwind(AssertUnwindSafe(|| drop(payload))));
}
