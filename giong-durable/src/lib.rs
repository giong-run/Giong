//! Durable workflows on giong: async functions that go on where they were
//! after a crash or a deploy, with their state in the application's own
//! PostgreSQL or in a file, and no server to run beside it.
//!
//! A workflow does its work in named steps. The result of each step is in the
//! journal before the workflow goes on, so after a crash the workflow runs
//! again from its beginning with the steps it had finished answered from the
//! journal, and goes on from there.
//!
//! ```
//! use giong_durable::{Durable, Failure, MemoryJournal, Run};
//! use std::time::Duration;
//!
//! # async fn charge(order: u64, key: &str) -> std::io::Result<u64> { Ok(order * 10) }
//! # async fn ship(order: u64, key: &str) -> std::io::Result<()> { Ok(()) }
//! async fn checkout(run: &mut Run<MemoryJournal>, order: u64) -> Result<u64, Failure> {
//!     // Tried again when it fails; `key` is the same each time.
//!     let paid = run.step("charge", async |key| Ok(charge(order, key).await?)).await?;
//!     // Counted from the first time the workflow got here, through restarts.
//!     run.sleep("time to cancel", Duration::from_millis(10)).await?;
//!     run.step("ship", async |key| Ok(ship(order, key).await?)).await?;
//!     Ok(paid)
//! }
//!
//! giong::block_on(async {
//!     // One per worker. It goes on with the workflows left unfinished.
//!     let durable = Durable::builder(MemoryJournal::new())
//!         .workflow("checkout", checkout)
//!         .open()
//!         .await?;
//!
//!     // Durable when it returns, whatever happens to this process.
//!     durable.start("checkout", "DH-1042", &1042u64).await?;
//!
//!     // Or run it and wait for its output. The same id and input again
//!     // runs nothing twice: this waits for the workflow started above.
//!     let paid: u64 = durable.call("checkout", "DH-1042", &1042u64).await?;
//!     assert_eq!(paid, 10420);
//! #   Ok::<(), giong_durable::Error>(())
//! # }).unwrap();
//! ```
//!
//! # What happens how often
//!
//! * A step whose result was recorded never runs again.
//! * A step that was running when the process died runs again: its effects
//!   happen at least once. Give them the key that the [step](Run::step)
//!   gets, and a service that honours idempotency keys has the effect once.
//! * What a [`tx_step`](Run::tx_step) writes to the journal's own database is
//!   written exactly once: the writes and the record are one transaction.
//! * A workflow that was started finishes, with an output or with a failure,
//!   as long as some process runs its code.
//!
//! # Rules for a workflow's code
//!
//! It runs again from its beginning after every crash, so what it does
//! between steps must come out the same each time: it may use its input and
//! what the steps returned. The clock, random numbers, a configuration, the
//! order of a `HashMap` and other services belong in steps. Where a deploy
//! changes the steps, branch on [`Run::version`]. An engine that finds the
//! code on another path than the journal stops the workflow and says so
//! (`GIONG-E0701`, [`Durable::stuck`]).
//!
//! A task the workflow spawns with [`giong::spawn`] is not part of it: start
//! another workflow instead ([`Run::start`] and [`Run::join`]).
//!
//! A workflow runs in the context its engine was opened in, not in that of
//! the task that starts or calls it: that task is gone when the workflow
//! goes on after a crash. A budget, a capability grant or a deadline that
//! should bind a workflow is entered in the workflow's own code.
//!
//! # Journals
//!
//! * [`PgJournal`](postgres::PgJournal) (feature `postgres`): tables in the
//!   application's own database, shared by any number of processes. Each
//!   workflow is run by one worker at a time, which holds a
//!   [lease](Builder::lease); the others take over when it dies.
//! * [`FileJournal`](file::FileJournal): one file, for a service of one
//!   process that has no PostgreSQL. No database and no feature needed. With
//!   several workers, each has a file and workflow ids of its own.
//! * [`MemoryJournal`]: for tests.
//!
//! # Features
//!
//! * `postgres`: [`PgJournal`](postgres::PgJournal) and
//!   [`tx_step`](Run::tx_step).
//! * `listen`: messages and finishes wake waiting workflows of other
//!   processes at once
//!   ([`with_notifications`](postgres::PgJournal::with_notifications)).
//! * `http`: requests as steps, [`Run::http`].
//! * `json`: [`Json`], any serde type as a value.

#![warn(missing_docs)]
// `eprintln!` panics when nobody reads stderr any more.
#![cfg_attr(not(test), warn(clippy::print_stderr))]

use std::panic::{catch_unwind, AssertUnwindSafe};

mod engine;
pub mod error;
mod failure;
pub mod file;
mod group;
#[cfg(feature = "http")]
pub mod http;
mod memory;
mod news;
#[cfg(feature = "postgres")]
pub mod postgres;
mod retry;
mod run;
mod store;
mod value;

#[cfg(test)]
mod alike;
#[cfg(test)]
mod tests;

/// The README's examples compile.
#[cfg(all(doctest, feature = "postgres", feature = "http"))]
#[doc = include_str!("../README.md")]
struct Readme;

pub use engine::{Builder, Durable, Started, Stuck, Versions};
pub use error::{Code, Error};
pub use failure::Failure;
pub use memory::MemoryJournal;
pub use retry::Retry;
pub use run::Run;
pub use store::{Journal, Status};
#[cfg(feature = "json")]
pub use value::Json;
pub use value::Value;

/// Wakes a task that waits for a journal. Its waker may be one that the
/// application wrote, and panic: that costs this wake-up, not those of the
/// others that wait with it.
pub(crate) fn wake(waker: std::task::Waker) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| waker.wake())) {
        drop_quietly(payload);
    }
}

/// Drops `value`, which is the application's or what its code panicked with:
/// a panic in its destructor must not end the task that others depend on. What
/// that one carries may panic as well when it is dropped, and is leaked then.
pub(crate) fn drop_quietly<T>(value: T) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(value))) {
        std::mem::forget(catch_unwind(AssertUnwindSafe(|| drop(payload))));
    }
}
