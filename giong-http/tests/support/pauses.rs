//! A witness of the times the machine did not let this process's threads
//! run, for tests that assert something that holds only while it does.
//!
//! A shared runner stops a process now and then (the virtual machine is
//! paused, or more threads want a CPU than there are): for a server that
//! measures how long ready work waits for its worker, that is the same as a
//! worker that has fallen behind (#926). A test cannot keep the machine from
//! it, but it can know that it happened: [`Pauses::watch`] starts a thread
//! that sleeps 20 ms at a time and writes down every sleep that ended late,
//! with how long it had then been late without one sleep on time in
//! between. That thread does nothing else, so its sleeps are late when the
//! machine is, and not when the code under test is slow.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long the witness asks to sleep each time. Not shorter: on a crowded
/// machine a thread that wakes a thousand times a second takes CPU time
/// from the tests that run beside it (with 1 ms, a neighbour that needs
/// its worker to get a seventh of a CPU failed 5 times in 25 under 8 busy
/// loops on 2 CPUs; with 20 ms, as without the witness, never in 60).
const TICK: Duration = Duration::from_millis(20);
/// How long a late sleep is kept.
const KEEP: Duration = Duration::from_secs(60);

/// The witness thread and what it saw. Dropping it ends the thread.
pub struct Pauses {
    stop: Arc<AtomicBool>,
    /// When each late sleep ended, and for how long sleeps had then been
    /// late one after the other.
    late: Arc<Mutex<VecDeque<(Instant, Duration)>>>,
    thread: Option<JoinHandle<()>>,
}

impl Pauses {
    /// Starts the witness. A sleep counts as late when it ended more than
    /// `over` after it should have.
    pub fn watch(over: Duration) -> Pauses {
        let stop = Arc::new(AtomicBool::new(false));
        let late = Arc::new(Mutex::new(VecDeque::new()));
        let (stopped, seen) = (stop.clone(), late.clone());
        let thread = std::thread::Builder::new()
            .name("pause-witness".into())
            .spawn(move || {
                // When the first of the late sleeps in a row should have
                // ended.
                let mut late_since: Option<Instant> = None;
                while !stopped.load(Ordering::Relaxed) {
                    let due = Instant::now() + TICK;
                    std::thread::sleep(TICK);
                    let end = Instant::now();
                    if end.saturating_duration_since(due) <= over {
                        late_since = None;
                        continue;
                    }
                    let since = *late_since.get_or_insert(due);
                    let mut seen = seen.lock().unwrap();
                    while seen.front().is_some_and(|&(at, _)| at + KEEP < end) {
                        seen.pop_front();
                    }
                    seen.push_back((end, end.duration_since(since)));
                }
            })
            .unwrap();
        Pauses {
            stop,
            late,
            thread: Some(thread),
        }
    }

    /// The longest time for which every sleep was late, among those that
    /// ended at or after `since`: zero when none was.
    pub fn longest_since(&self, since: Instant) -> Duration {
        let seen = self.late.lock().unwrap();
        seen.iter()
            .filter(|&&(at, _)| at >= since)
            .map(|&(_, span)| span)
            .max()
            .unwrap_or_default()
    }
}

impl Drop for Pauses {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
