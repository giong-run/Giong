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
//!
//! A thread that sleeps is not kept waiting when the code under test has to
//! share a CPU with other busy threads, though: the scheduler runs a thread
//! that wakes from a sleep at once, ahead of those that keep a CPU busy.
//! So on Linux the witness also reads how long the threads given to
//! [`Pauses::include`] waited for a CPU (the kernel's `run_delay`, in
//! `/proc/self/task/<tid>/schedstat`) during each of its sleeps, and
//! [`Pauses::longest_since`] counts what one of them waited in all.
//!
//! Windows keeps no such count for a thread. There the witness reads what
//! the machine's CPUs idled in all during each sleep (`GetSystemTimes`):
//! for as much of the sleep as no CPU's worth of idle time covers, some
//! thread that wanted a CPU had none, and that counts like a wait of an
//! included thread (#1069: a worker's timer ran 8 ms late for 100 ms beside
//! the 43 other tests of its file, with every sleep of the witness on
//! time). A machine with a CPU to spare excuses nothing. On macOS neither
//! is read.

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

/// Threads whose waits for a CPU count: the kernel's number for each, and
/// what it had waited in all at the last look, in nanoseconds.
type Watched = Mutex<Vec<(i32, Option<u64>)>>;

/// The witness thread and what it saw. Dropping it ends the thread.
pub struct Pauses {
    stop: Arc<AtomicBool>,
    /// The threads whose waits for a CPU count, with what they had waited
    /// in all at the last look (Linux).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    threads: Arc<Watched>,
    /// When each late sleep ended, and for how long sleeps had then been
    /// late one after the other.
    late: Arc<Mutex<VecDeque<(Instant, Duration)>>>,
    /// When each sleep in which an included thread waited for a CPU ended,
    /// and the longest such wait of one thread during it.
    waits: Arc<Mutex<VecDeque<(Instant, Duration)>>>,
    thread: Option<JoinHandle<()>>,
}

impl Pauses {
    /// Starts the witness. A sleep counts as late when it ended more than
    /// `over` after it should have.
    pub fn watch(over: Duration) -> Pauses {
        let stop = Arc::new(AtomicBool::new(false));
        let late = Arc::new(Mutex::new(VecDeque::new()));
        let threads = Arc::new(Mutex::new(Vec::new()));
        let waits = Arc::new(Mutex::new(VecDeque::new()));
        let (stopped, seen, watched, waited) =
            (stop.clone(), late.clone(), threads.clone(), waits.clone());
        let thread = std::thread::Builder::new()
            .name("pause-witness".into())
            .spawn(move || {
                // When the first of the late sleeps in a row should have
                // ended.
                let mut late_since: Option<Instant> = None;
                let mut idle = idle_time();
                while !stopped.load(Ordering::Relaxed) {
                    let begun = Instant::now();
                    let due = begun + TICK;
                    std::thread::sleep(TICK);
                    let end = Instant::now();
                    let wait = cpu_waits(&watched).max(no_idle_cpu(&mut idle, end - begun));
                    if !wait.is_zero() {
                        keep(&mut waited.lock().unwrap(), end, wait);
                    }
                    if end.saturating_duration_since(due) <= over {
                        late_since = None;
                        continue;
                    }
                    let since = *late_since.get_or_insert(due);
                    keep(&mut seen.lock().unwrap(), end, end.duration_since(since));
                }
            })
            .unwrap();
        Pauses {
            stop,
            threads,
            late,
            waits,
            thread: Some(thread),
        }
    }

    /// Counts the waits for a CPU of thread `tid` (the kernel's number for
    /// it, from `gettid`) from now on. Linux only.
    #[cfg(target_os = "linux")]
    pub fn include(&self, tid: i32) {
        let now = run_delay(tid);
        self.threads.lock().unwrap().push((tid, now));
    }

    /// The longest time for which every sleep was late, among those that
    /// ended at or after `since`, or, if longer, what an included thread
    /// waited for a CPU in all during the sleeps that ended then (on
    /// Windows: for how long the machine had no CPU to spare during them):
    /// zero when neither happened.
    pub fn longest_since(&self, since: Instant) -> Duration {
        let late = self.late.lock().unwrap();
        let slept = late
            .iter()
            .filter(|&&(at, _)| at >= since)
            .map(|&(_, span)| span)
            .max()
            .unwrap_or_default();
        let waits = self.waits.lock().unwrap();
        let waited = waits
            .iter()
            .filter(|&&(at, _)| at >= since)
            .map(|&(_, wait)| wait)
            .sum();
        slept.max(waited)
    }
}

/// Adds `(at, span)` to `list` and drops what is older than [`KEEP`].
fn keep(list: &mut VecDeque<(Instant, Duration)>, at: Instant, span: Duration) {
    while list.front().is_some_and(|&(t, _)| t + KEEP < at) {
        list.pop_front();
    }
    list.push_back((at, span));
}

/// The longest of the waits for a CPU that each included thread has had
/// since the last call (zero outside Linux).
#[cfg(target_os = "linux")]
fn cpu_waits(threads: &Watched) -> Duration {
    let mut longest = Duration::ZERO;
    for (tid, last) in threads.lock().unwrap().iter_mut() {
        let now = run_delay(*tid);
        if let (Some(now), Some(before)) = (now, *last) {
            longest = longest.max(Duration::from_nanos(now.saturating_sub(before)));
        }
        *last = now;
    }
    longest
}

#[cfg(not(target_os = "linux"))]
fn cpu_waits(_: &Watched) -> Duration {
    Duration::ZERO
}

/// For how much of a sleep of `slept` the machine had no CPU to spare: the
/// sleep less what its CPUs idled in all since `before`, which becomes the
/// reading of now. Zero when the idle time covers half of the sleep or
/// more, and where it cannot be read.
fn no_idle_cpu(before: &mut Option<Duration>, slept: Duration) -> Duration {
    let now = idle_time();
    let busy = match (*before, now) {
        (Some(before), Some(now)) => slept.saturating_sub(now.saturating_sub(before)),
        _ => Duration::ZERO,
    };
    *before = now;
    // Less than half of it is a machine that had a CPU most of the time.
    if busy < slept / 2 {
        return Duration::ZERO;
    }
    busy
}

/// What the machine's CPUs have idled in all, added up over the CPUs.
/// Windows only: there the witness has nothing else to tell a worker that
/// waited for a CPU by.
#[cfg(windows)]
fn idle_time() -> Option<Duration> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;

    let mut idle = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    // SAFETY: writes the idle time into a local; the other two are not
    // asked for, which null says.
    let read = unsafe { GetSystemTimes(&mut idle, std::ptr::null_mut(), std::ptr::null_mut()) };
    if read == 0 {
        return None;
    }
    // In units of 100 ns.
    let ticks = u64::from(idle.dwHighDateTime) << 32 | u64::from(idle.dwLowDateTime);
    Some(Duration::from_nanos(ticks.saturating_mul(100)))
}

#[cfg(not(windows))]
fn idle_time() -> Option<Duration> {
    None
}

/// How long thread `tid` of this process has waited for a CPU in all, in
/// nanoseconds: the second field of its `schedstat`. `None` once the
/// thread has ended, or where the kernel keeps no such count.
#[cfg(target_os = "linux")]
fn run_delay(tid: i32) -> Option<u64> {
    std::fs::read_to_string(format!("/proc/self/task/{tid}/schedstat"))
        .ok()?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

impl Drop for Pauses {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
