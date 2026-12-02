//! [`install_panic_hook`]: a panic hook that keeps backtraces off the
//! workers.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::io::Write;
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Once, OnceLock};

/// Backtraces waiting for the reporting thread at most: past that, a
/// worker drops its backtrace (and says so) rather than wait or queue
/// without bound.
const QUEUE: usize = 64;

/// A panic's first lines, already written, and its backtrace, not
/// symbolized yet.
struct Report {
    thread: String,
    location: String,
    backtrace: Backtrace,
}

/// The reporting thread's queue, started when the hook is installed (or
/// with the first backtrace); `None` if the thread could not start.
static REPORTER: OnceLock<Option<SyncSender<Report>>> = OnceLock::new();

/// Installs a panic hook that reports a panic on a giong worker without
/// holding the worker up, and leaves panics elsewhere to the hook that was
/// installed before (the standard one, unless the program set its own).
///
/// The panic hook runs on the thread that panicked, before the panic
/// unwinds. When a handler panics on a worker (giong-http answers its
/// request with `500` and goes on), the standard hook runs there, and with
/// `RUST_BACKTRACE` set it captures and symbolizes a full backtrace first:
/// the first time, loading the symbols holds up every task on that worker
/// for tens of milliseconds, and with debug info in the build each later
/// panic holds it up for a few milliseconds
/// ([#262](https://github.com/giong-run/Giong/issues/262)). This hook writes
/// the panic's first lines to standard error at once, as the standard hook
/// does (`thread 'giong-0' panicked at src/main.rs:10:5:` and the message),
/// and, when `RUST_BACKTRACE` or `RUST_LIB_BACKTRACE` asks for backtraces,
/// only captures the backtrace on the worker: the frames are symbolized and
/// written on a thread of the hook's own (`giong-panic`), after the line
/// `stack backtrace of the panic in thread 'giong-0' at src/main.rs:10:5:`.
///
/// Off by default: call it once, early in `main`, before the runtime
/// starts (the thread that writes backtraces starts then, and installed
/// from a worker it would share the worker's CPU); calling it again does
/// nothing. A backtrace that waits behind 64 others is dropped, with a
/// note. A panic that ends the process (one in a worker's main future, say)
/// may end it before its backtrace is written: its first lines are
/// written either way.
pub fn install_panic_hook() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if crate::runtime::current_uid() == 0 {
                return before(info);
            }
            let payload = info.payload();
            let message = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("Box<dyn Any>");
            let location = info
                .location()
                .map_or_else(|| "<unknown>".to_string(), ToString::to_string);
            let thread = std::thread::current()
                .name()
                .unwrap_or("<unnamed>")
                .to_string();
            let mut err = std::io::stderr().lock();
            let _ = writeln!(
                err,
                "\nthread '{thread}' panicked at {location}:\n{message}"
            );
            let backtrace = Backtrace::capture();
            if backtrace.status() != BacktraceStatus::Captured {
                return;
            }
            let report = Report {
                thread,
                location,
                backtrace,
            };
            let dropped = match reporter() {
                Some(queue) => match queue.try_send(report) {
                    Ok(()) => return,
                    Err(TrySendError::Full(_)) => "64 others wait to be written",
                    Err(TrySendError::Disconnected(_)) => "the thread that writes them ended",
                },
                None => "the thread that writes them could not start",
            };
            let _ = writeln!(err, "note: backtrace dropped: {dropped}");
        }));
        // The reporting thread starts now, from the thread that installs
        // the hook, when backtraces are asked for: started by the first
        // panic on a pinned worker, it would share that worker's CPU, and
        // symbolizing there would still hold the worker up.
        if Backtrace::capture().status() == BacktraceStatus::Captured {
            let _ = reporter();
        }
    });
}

/// The reporting thread's queue, started on first use.
fn reporter() -> Option<&'static SyncSender<Report>> {
    REPORTER
        .get_or_init(|| {
            let (queue, reports) = mpsc::sync_channel::<Report>(QUEUE);
            let started = std::thread::Builder::new()
                .name("giong-panic".to_string())
                .spawn(move || {
                    for r in reports {
                        // Symbolized here, by `Display`.
                        let text = format!(
                            "stack backtrace of the panic in thread '{}' at {}:\n{}\n",
                            r.thread, r.location, r.backtrace
                        );
                        let _ = std::io::stderr().lock().write_all(text.as_bytes());
                    }
                });
            started.ok().map(|_| queue)
        })
        .as_ref()
}
