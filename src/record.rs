//! Record what a worker sees, and replay it exactly: a failure in
//! production becomes a run on a developer's machine, as often as needed.
//!
//! **Unstable** (feature `unstable-record`): the API and the file format
//! may change in any 1.x release until they are stabilised. Without the
//! feature none of it is compiled, and the runtime is the same as before.
//!
//! # Recording
//!
//! [`Builder::record`](crate::Builder::record), or `GIONG_RECORD=<dir>` in
//! the environment of a binary built with the feature, makes each worker
//! write what it sees to `<dir>/worker-<index>.giongrec`:
//!
//! - which task it polls, in order;
//! - the result of every I/O operation, with the bytes the kernel wrote
//!   for it (what a read or receive got, the address of a datagram's
//!   sender, the metadata of a file);
//! - every clock read giong's timers, deadlines and `giong::time` make;
//! - what the blocking lane's jobs and the shutdown flag looked like when
//!   a task looked at them.
//!
//! It works the same on io_uring and epoll: it records completions, not
//! system calls. A thread of its own writes the file, so the worker never
//! waits for the disk; if the disk falls behind by 16 MiB, recording
//! stops there and says so, and what was written still replays. A
//! recording holds what the service received, so treat it like the
//! service's own data.
//!
//! # Replaying
//!
//! [`Builder::replay`](crate::Builder::replay), or
//! `GIONG_REPLAY=<file>`, runs the same program against one worker's
//! recording instead of the kernel: its tasks are polled in the recorded
//! order, every operation completes with the recorded result and bytes,
//! and the clock reads the recorded times. Nothing is sent or received;
//! sockets and files the program opens are stand-ins. So the run goes
//! through exactly what the recorded one went through, as fast as the CPU
//! allows, and a debugger or a print can stop it anywhere.
//!
//! Replay checks each request the program makes against the recording.
//! The first one that differs stops it with `GIONG-E0042`
//! ([`Code::ReplayDiverged`](crate::error::Code::ReplayDiverged)), naming
//! the event and the ones before it; reaching the end of the recording
//! stops it with `GIONG-E0044`
//! ([`Code::ReplayEnded`](crate::error::Code::ReplayEnded)): for a
//! process that crashed, that is the point it crashed at.
//!
//! # What replays
//!
//! Replay reproduces what one worker does on its own: its tasks, their
//! I/O (TCP, Unix sockets, UDP, files), timers, scopes and deadlines, and
//! jobs on the blocking lane (rerun, and waited for where the recording
//! saw them finished). It cannot recreate:
//!
//! - work another thread sends to the worker ([`Handle::spawn_on`],
//!   [`Handle::spawn_balanced`]): replay stops with `GIONG-E0043`;
//! - state shared with other threads through memory, the time read with
//!   `std::time::Instant::now` and randomness drawn outside giong, and
//!   system calls the program makes itself (`getpeername`, `fstat`): a run
//!   that depends on them differs, and replay says where.
//!
//! While recording, datagrams are sent as each task sends them instead of
//! in one batch per turn of the event loop.
//!
//! [`Handle::spawn_on`]: crate::Handle::spawn_on
//! [`Handle::spawn_balanced`]: crate::Handle::spawn_balanced

mod format;
mod session;

pub use format::{Event, Events, Recording};

// Some are used by Unix-only code.
#[cfg_attr(windows, allow(unused_imports))]
pub(crate) use format::{
    Header, FLAG_END_MISSED, FLAG_OTHERS_RUNNABLE, FLAG_RECV_ONCE, FLAG_SHUTDOWN, FLAG_UNREAD,
    FOREIGN_JOB, FOREIGN_RUN, VALUE_FILE_LEN,
};
#[cfg(target_os = "linux")]
pub(crate) use format::{FLAG_LOOKOUT, FLAG_ROOM, FLAG_UDP};
pub(crate) use session::*;
