//! # giong-mysql
//!
//! A MySQL and MariaDB client and connection pool for the [giong]
//! thread-per-core runtime. MySQL 8.0 and later, MariaDB 10.6 and later.
//!
//! ```no_run
//! use giong_mysql::{Client, Config};
//!
//! fn main() -> Result<(), giong_mysql::Error> {
//!     let config = Config::from_url("mysql://app:secret@localhost/shop")?;
//!     giong::block_on(async {
//!         let client = Client::connect(&config).await?;
//!         let rows = client
//!             .query("SELECT id, name FROM products WHERE price < ?", &[&100i32])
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
//!   round trip from then on; parameters and results travel in MySQL's
//!   binary format.
//! * **A pool per worker** ([`Pool`]): no locks, no threads in between;
//!   statements that stand alone share connections, transactions take one,
//!   and a connection's session is reset before it is shared again.
//! * **TLS** through `giong-tls` (rustls), on by default for remote hosts and
//!   always checking the certificate. **`caching_sha2_password`** (MySQL's
//!   default) with its fast path, and its full path over TLS, a Unix socket,
//!   or RSA with the server's public key; `mysql_native_password` too.
//! * **Transactions that cannot end silently.** When the server ends one
//!   early (a deadlock or a lock wait timeout rolls it back, DDL commits
//!   it), or a statement in it was given up, later statements and
//!   [`Transaction::commit`] fail instead of running outside it.
//! * **Every result set of a stored procedure** with
//!   [`Client::query_sets`].
//! * **Streaming rows**, with the `stream` feature: `Client::query_stream`
//!   returns a `RowStream` that hands out a statement's rows as they
//!   arrive, keeping at most 256 KiB of them.
//! * **Errors that say what to do**, with the server's error number and
//!   SQLSTATE in [`DbError`].
//! * **Limits everywhere**, all finite and documented on [`Config`]: connect
//!   timeout, statement timeout, lock waits, result size, statement cache,
//!   pool wait.
//!
//! ## What it does not do (yet)
//!
//! `LOAD DATA LOCAL INFILE` (refused, so the server cannot read client
//! files), cursors, streaming rows without the `stream` feature,
//! compression, MariaDB's own extensions (its
//! `client_ed25519` login among them), several hosts with failover, and
//! authentication plugins other than those above (LDAP, Kerberos, PAM).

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
/// Entry points for the fuzz targets in `giong-mysql/fuzz`, built only for them
/// (`cargo fuzz` sets `--cfg fuzzing`) and the tests. Not part of the API.
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzzing;
mod pool;
mod protocol;
mod row;
mod secret;
mod session;
mod sql_hash;
// Needs Rust 1.100 with the `allocator-api` feature (the stable `Allocator`
// trait), above the crate's `rust-version`: Clippy checks it against that.
#[cfg_attr(feature = "allocator-api", clippy::msrv = "1.100")]
mod store;
mod text;
mod tls;
pub mod types;

#[cfg(feature = "stream")]
pub use client::RowStream;
pub use client::{CancelToken, Client, Transaction};
pub use config::{Config, Tls};
pub use error::{DbError, Error, ErrorKind};
pub use pool::{Pool, PoolStats, PooledClient};
pub use row::{Column, Row, RowIndex};
pub use types::{Bits, ColumnType, Encoded, FromSql, ToSql};

/// The TLS connector type, re-exported so that [`Tls::Verify`] can be built
/// without depending on `giong-tls` directly.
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
