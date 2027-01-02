//! # giong-postgres
//!
//! A PostgreSQL client and connection pool for the [giong] thread-per-core
//! runtime.
//!
//! ```no_run
//! use giong_postgres::{Client, Config};
//!
//! fn main() -> Result<(), giong_postgres::Error> {
//!     let config = Config::from_url("postgres://app:secret@localhost/shop")?;
//!     giong::block_on(async {
//!         let client = Client::connect(&config).await?;
//!         let rows = client
//!             .query("SELECT id, name FROM products WHERE price < $1", &[&100i32])
//!             .await?;
//!         for row in &rows {
//!             let id: i64 = row.get("id")?;
//!             let name: &str = row.get("name")?;
//!             println!("{id} {name}");
//!         }
//!         Ok(())
//!     })
//! }
//! ```
//!
//! ## What it does
//!
//! * **Pipelining across tasks.** Tasks that share a connection send their
//!   statements together, and one round trip answers all of them.
//! * **Prepared statements, kept.** Every statement is prepared the first
//!   time a connection runs it and kept in a bounded cache, so it takes one
//!   round trip from then on; parameters and results travel in binary.
//! * **A pool per worker** ([`Pool`]): no locks, no threads in between;
//!   statements that stand alone share connections, transactions take one.
//! * **TLS** through `giong-tls` (rustls), on by default for remote hosts and
//!   always checking the certificate. **SCRAM-SHA-256** (and MD5 and clear
//!   text only over TLS or to this machine, unless `require_auth` allows MD5).
//! * **Arrays**: a `Vec<T>` or `&[T]` is an array parameter
//!   (`WHERE id = ANY($1)`), and an array column reads as a `Vec<T>`.
//! * **Several hosts**, tried in order, and `target_session_attrs` to reach
//!   the primary or a standby ([`Config::fallback_host`],
//!   [`TargetSessionAttrs`]).
//! * **Errors that say what to do**, with the server's SQLSTATE code and
//!   fields in [`DbError`].
//! * **Limits everywhere**, all finite and documented on [`Config`]: connect
//!   timeout, statement timeout (enforced by the server), result size,
//!   statement cache, pool wait.
//! * **`LISTEN`/`NOTIFY`**, with the `listen` feature: `Pool::listen` gives a
//!   `Listener` on a connection of its own, which opens again by itself and
//!   says when notifications may have been missed.
//! * **`COPY`**, with the `copy` feature: `Client::copy_in` streams data
//!   into a table (`COPY ... FROM STDIN`) and `Client::copy_out` streams it
//!   out (`COPY ... TO STDOUT`), each in bounded memory.
//! * **Streaming rows**, with the `stream` feature: `Client::query_stream`
//!   returns a `RowStream` that hands out a statement's rows as they
//!   arrive, keeping at most 256 KiB of them.
//!
//! ## What it does not do (yet)
//!
//! Streaming rows without the `stream` feature, arrays of more than one
//! dimension and types beyond those listed in [`types`] (read them as
//! strings), channel binding (`SCRAM-SHA-256-PLUS`), spreading connections
//! over several hosts (they are tried in order), and SASLprep
//! normalization of non-ASCII passwords.

#![warn(missing_docs)]
// `eprintln!` panics when nobody reads stderr any more.
#![cfg_attr(not(test), warn(clippy::print_stderr))]

mod auth;
mod client;
mod config;
mod connect;
mod error;
#[cfg(test)]
mod fuzz_tests;
/// Entry points for the fuzz targets in `giong-postgres/fuzz`, built only for them
/// (`cargo fuzz` sets `--cfg fuzzing`) and the tests. Not part of the API.
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzzing;
#[cfg(feature = "listen")]
mod listen;
mod pool;
mod protocol;
mod row;
mod secret;
mod sql_hash;
// Needs Rust 1.100 with the `allocator-api` feature (the stable `Allocator`
// trait), above the crate's `rust-version`: Clippy checks it against that.
#[cfg_attr(feature = "allocator-api", clippy::msrv = "1.100")]
mod store;
mod text;
pub mod types;

#[cfg(feature = "stream")]
pub use client::RowStream;
pub use client::{Answer, CancelToken, Client, Transaction};
#[cfg(feature = "copy")]
pub use client::{CopyIn, CopyOut};
pub use config::{AuthMethod, Config, TargetSessionAttrs, Tls};
pub use error::{DbError, Error, ErrorKind};
#[cfg(feature = "listen")]
pub use listen::{Listener, Notification};
pub use pool::{Pool, PoolStats, PooledClient};
pub use row::{Column, Row, RowIndex};
pub use types::{FromSql, ToSql, Type};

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
