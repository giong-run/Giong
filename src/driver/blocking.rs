//! The blocking threads of the epoll driver, and of the Windows driver for
//! the file operations Windows has no overlapped form of.
//!
//! A regular file is always "ready" as far as epoll is concerned, so a read
//! that has to wait for the disk would hold up the whole worker. The epoll
//! driver therefore hands file operations (opens, reads, writes, syncs,
//! metadata) to these threads, the way other readiness-based runtimes do.
//!
//! One pool serves the whole process. A thread starts whenever more jobs are
//! queued than idle threads can take, up to [`MAX_THREADS`], and stops after
//! [`IDLE`] without work: a job that blocks for a long time (a FIFO with no
//! writer, a hung network filesystem) holds up only its own thread. A
//! finished job pushes its result onto its worker's [`Completions`] and pokes
//! the worker's eventfd.
//! It is separate from the public blocking lane ([`crate::spawn_blocking`]),
//! so application jobs cannot starve file operations.
//!
//! When every thread is busy, jobs wait their turn. If no job finishes for
//! [`STALL`] while jobs wait, the busy threads are taken to be stuck, and a
//! thread starts for each waiting job, at most doubling the pool per stall
//! and up to [`LIMIT`] threads in all: [`MAX_THREADS`] stuck jobs then hold
//! up nothing but themselves.

use std::collections::VecDeque;
#[cfg(unix)]
use std::io;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::runtime::lock;

/// The most blocking threads at once. Enough for disks that serve many
/// requests in parallel (NVMe), and a bound on what a hung network
/// filesystem can tie up.
pub(super) const MAX_THREADS: usize = 64;

/// The most blocking threads at once when [`MAX_THREADS`] of them are
/// stuck, as Tokio's blocking pool has.
const LIMIT: usize = 512;

/// How long jobs wait with every thread busy and none finishing before one
/// more thread starts. Disks under load finish something far more often,
/// and a job stuck for good waits this long once.
const STALL: Duration = Duration::from_millis(100);

/// How long a thread waits for work before it ends.
const IDLE: Duration = Duration::from_secs(10);

/// How many threads that ran out of work look for more for [`LOOK`] before
/// they sleep. A file operation whose data is cached takes less than one
/// microsecond, and waking a thread for the next takes macOS five, of which
/// the worker that asks pays two. epoll reads what is cached without a
/// thread (`driver::read_cached`), so there a job is worth a wake-up.
const LOOKERS: usize = if cfg!(target_os = "macos") { 2 } else { 0 };

/// How long such a thread looks. It does only when the pool last ran dry for
/// less than this, so that reads that come now and then cost no looking.
const LOOK: Duration = Duration::from_micros(15);

/// A thread looks only after a job shorter than this. A read of 4 KiB from
/// the cache takes an M4 0.6 µs, one of 64 KiB takes 3, and a small file
/// opened, read and closed 7: after the longer two the sleep is cheaper, and
/// a look made them 16% and up to 35% slower, one task at a time.
const SHORT: Duration = Duration::from_micros(2);

type Job = Box<dyn FnOnce() + Send>;

struct State {
    jobs: VecDeque<Job>,
    threads: usize,
    /// Asleep, or told to wake up.
    idle: usize,
    /// Awake with nothing to do, and looking for a job (see [`LOOKERS`]).
    looking: usize,
    /// When a thread last found no job, until one comes, and whether the
    /// one before that came within [`LOOK`]. Kept where threads look only.
    dry_since: Option<Instant>,
    soon: bool,
    /// Jobs finished so far, so that the watcher can tell stuck threads
    /// from busy ones.
    done: u64,
    /// Set while a watcher thread runs.
    watching: bool,
}

struct Pool {
    state: Mutex<State>,
    work: Condvar,
    /// Counts the jobs left to the threads that look, which watch it.
    news: AtomicU32,
    /// [`LOOKERS`] and [`SHORT`], but for tests.
    lookers: usize,
    short: Duration,
}

impl Pool {
    const fn new(lookers: usize, short: Duration) -> Self {
        Pool {
            state: Mutex::new(State {
                jobs: VecDeque::new(),
                threads: 0,
                idle: 0,
                looking: 0,
                dry_since: None,
                soon: false,
                done: 0,
                watching: false,
            }),
            work: Condvar::new(),
            news: AtomicU32::new(0),
            lookers,
            short,
        }
    }
}

fn pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(|| Pool::new(LOOKERS, SHORT))
}

/// Runs `job` on a blocking thread, or on the calling thread if no thread
/// can be started and none exists.
pub(super) fn spawn(job: Job) {
    spawn_on(pool(), job);
}

fn spawn_on(pool: &'static Pool, job: Job) {
    let mut state = lock(&pool.state);
    state.jobs.push_back(job);
    // Each queued job needs a thread of its own. An idle thread is counted
    // as idle until it runs again, so jobs queued before it wakes up must not
    // all count on it: one that blocks would hold up the rest. The same goes
    // for a thread that looks: it takes one job before it sleeps or blocks.
    if state.jobs.len() <= state.looking {
        pool.news.fetch_add(1, Ordering::Relaxed);
        return;
    }
    if state.jobs.len() <= state.idle + state.looking {
        drop(state);
        pool.work.notify_one();
        return;
    }
    if state.threads >= MAX_THREADS {
        // Every thread is busy: the job waits its turn, and a watcher
        // starts another thread if the busy ones turn out to be stuck.
        if !state.watching {
            state.watching = true;
            drop(state);
            let started = crate::runtime::spawn_helper(
                thread::Builder::new().name("giong-blocking-watch".into()),
                move || watch(pool),
            );
            if started.is_err() {
                lock(&pool.state).watching = false;
            }
        }
        return;
    }
    state.threads += 1;
    drop(state);
    if !start(pool) {
        let mut state = lock(&pool.state);
        state.threads -= 1;
        if state.threads == 0 {
            // No thread will ever take it: run what is queued here rather
            // than leave the operations hanging.
            let jobs = std::mem::take(&mut state.jobs);
            drop(state);
            for job in jobs {
                job();
            }
        }
    }
}

/// Starts a blocking thread, already counted in `threads`.
fn start(pool: &'static Pool) -> bool {
    crate::runtime::spawn_helper(
        thread::Builder::new().name("giong-blocking".into()),
        move || work(pool),
    )
    .is_ok()
}

fn work(pool: &'static Pool) {
    let clock = || (pool.lookers > 0).then(Instant::now);
    let mut state = lock(&pool.state);
    // When this thread last came for a job; none where threads do not look.
    let mut now = clock();
    // The last thing this thread did was a short job: it may look for more.
    let mut look = false;
    loop {
        if let Some(job) = state.jobs.pop_front() {
            if let (Some(now), Some(dry)) = (now, state.dry_since.take()) {
                state.soon = now.saturating_duration_since(dry) < LOOK;
            }
            drop(state);
            job();
            let end = clock();
            look = now
                .zip(end)
                .is_some_and(|(now, end)| end - now < pool.short);
            now = end;
            state = lock(&pool.state);
            state.done += 1;
            continue;
        }
        if state.dry_since.is_none() {
            state.dry_since = now;
        }
        if look && state.soon && state.looking < pool.lookers {
            look = false;
            state.looking += 1;
            // Read under the lock: a job that comes from here on changes it.
            let seen = pool.news.load(Ordering::Relaxed);
            drop(state);
            look_for_news(pool, seen);
            now = clock();
            state = lock(&pool.state);
            state.looking -= 1;
            // Whatever ended the look, a job left to it is still there.
            continue;
        }
        look = false;
        state.idle += 1;
        let (next, timeout) = pool
            .work
            .wait_timeout(state, IDLE)
            .unwrap_or_else(|e| e.into_inner());
        state = next;
        state.idle -= 1;
        now = clock();
        if timeout.timed_out() && state.jobs.is_empty() {
            state.threads -= 1;
            return;
        }
    }
}

/// Returns once [`Pool::news`] is no longer `seen`, or after [`LOOK`].
fn look_for_news(pool: &Pool, seen: u32) {
    let start = Instant::now();
    loop {
        for _ in 0..32 {
            if pool.news.load(Ordering::Relaxed) != seen {
                return;
            }
            std::hint::spin_loop();
        }
        if start.elapsed() >= LOOK {
            return;
        }
    }
}

/// Runs while jobs wait with every thread busy. A [`STALL`] in which no job
/// finished means the busy threads are stuck (a FIFO with no writer, a hung
/// network filesystem): a thread starts for each waiting job, so the jobs
/// behind them run.
fn watch(pool: &'static Pool) {
    let mut seen = lock(&pool.state).done;
    loop {
        thread::sleep(STALL);
        let mut state = lock(&pool.state);
        if state.jobs.is_empty() {
            state.watching = false;
            return;
        }
        if state.done == seen {
            // A thread for each job that no idle thread will take, so that
            // a few jobs behind stuck ones wait one stall, not one each; at
            // most as many as run already, so that a long queue on a slow
            // but working disk grows the pool by doubling, not in one step.
            let more = (state.jobs.len().saturating_sub(state.idle + state.looking))
                .min(state.threads.max(1))
                .min(LIMIT.saturating_sub(state.threads));
            state.threads += more;
            drop(state);
            let started = (0..more).take_while(|_| start(pool)).count();
            state = lock(&pool.state);
            state.threads -= more - started;
        }
        seen = state.done;
    }
}

/// Results of one worker's blocking jobs, waiting for the worker.
#[cfg(unix)]
pub(super) struct Completions {
    done: Mutex<Vec<(usize, i32)>>,
    /// Set while `done` is not empty, so the worker can check without the
    /// lock.
    any: AtomicBool,
    /// Rung after a push that found `done` empty.
    bell: Ring,
    /// Set while the worker is in [`wait`](Self::wait); changed and read
    /// under the lock of `done`.
    waits: AtomicBool,
    /// Notified after a push while `waits` is set.
    reported: Condvar,
}

/// What wakes the worker for its results.
#[cfg(unix)]
enum Ring {
    /// A bell of their own, which the worker watches for readability.
    Bell(crate::sys::Bell),
    /// The worker's own wake-up (see `Poller::WAKES_WITHOUT_DRAIN`).
    Worker(super::WakeHandle),
}

#[cfg(unix)]
impl Completions {
    pub(super) fn new() -> io::Result<Arc<Self>> {
        Ok(Self::with(Ring::Bell(crate::sys::Bell::new()?)))
    }

    /// Results that ring the worker's own wake-up.
    pub(super) fn ringing(worker: super::WakeHandle) -> Arc<Self> {
        Self::with(Ring::Worker(worker))
    }

    fn with(bell: Ring) -> Arc<Self> {
        Arc::new(Self {
            done: Mutex::new(Vec::new()),
            any: AtomicBool::new(false),
            bell,
            waits: AtomicBool::new(false),
            reported: Condvar::new(),
        })
    }

    /// The descriptor for the worker to watch, if there is one.
    pub(super) fn fd(&self) -> Option<i32> {
        match &self.bell {
            Ring::Bell(bell) => Some(bell.read_fd()),
            Ring::Worker(_) => None,
        }
    }

    fn ring_bell(&self) {
        match &self.bell {
            Ring::Bell(bell) => bell.ring(),
            Ring::Worker(wake) => wake.ring(),
        }
    }

    fn drain_bell(&self) {
        if let Ring::Bell(bell) = &self.bell {
            bell.drain();
        }
    }

    /// Called on a blocking thread when the job for `key` is done.
    pub(super) fn push(&self, key: usize, res: i32) {
        let mut done = lock(&self.done);
        done.push((key, res));
        // Set and cleared under the lock. Set already: the worker has not
        // taken the results since, and whoever set it rings, so this one
        // goes with them.
        let rung = self.any.swap(true, Ordering::Release);
        let waits = self.waits.load(Ordering::Relaxed);
        drop(done);
        if !rung {
            // The `Arc` keeps the bell open while any job can still call
            // this.
            self.ring_bell();
        }
        if waits {
            self.reported.notify_one();
        }
    }

    /// `true` if results are waiting; no lock, no system call.
    pub(super) fn any(&self) -> bool {
        self.any.load(Ordering::Acquire)
    }

    /// Resets the bell if no result is waiting. A job that finishes while
    /// [`take`](Self::take) runs can ring the bell after `take` reset it
    /// and took the job's result: the bell then stays readable with nothing
    /// to take, and a level-triggered watch would report it on every wait.
    /// A job's ring comes after its `any`, so a reset here never hides a
    /// result: `any` already says it.
    pub(super) fn quiet(&self) {
        if !self.any() {
            self.drain_bell();
        }
    }

    /// Blocks the worker's thread until a result is there, `limit` at most;
    /// it may end early. The end of a runtime waits here and not for the
    /// bell: that one may be the worker's own, which any thread rings, and
    /// one that was rung stays so until the worker takes it.
    pub(super) fn wait(&self, limit: Duration) {
        let done = lock(&self.done);
        if done.is_empty() {
            self.waits.store(true, Ordering::Relaxed);
            let woken = self.reported.wait_timeout(done, limit);
            let (_done, _) = woken.unwrap_or_else(|e| e.into_inner());
            self.waits.store(false, Ordering::Relaxed);
        }
    }

    /// Rings the bell as a job does, with no result.
    #[cfg(test)]
    pub(super) fn ring(&self) {
        self.ring_bell();
    }

    /// Takes the waiting results, and resets the bell.
    pub(super) fn take(&self, into: &mut Vec<(usize, i32)>) {
        self.drain_bell();
        let mut done = lock(&self.done);
        self.any.store(false, Ordering::Relaxed);
        into.append(&mut done);
    }
}

/// Lets a blocking job see that it was cancelled before it started.
pub(super) struct Cancel(AtomicBool);

impl Cancel {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self(AtomicBool::new(false)))
    }

    pub(super) fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// With threads that look for work before they sleep, every job runs,
    /// whenever it comes, and none waits behind one that blocks.
    #[test]
    fn a_thread_that_looks_for_work_takes_every_job_left_to_it() {
        static POOL: Pool = Pool::new(2, Duration::MAX);
        let pool = &POOL;
        let (tell, told) = mpsc::channel();
        let rounds = if cfg!(miri) { 20 } else { 5_000 };
        let mut seed = 0x2545_f491_u32;
        for round in 0..rounds {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let jobs = 1 + seed as usize % 4;
            // All of them hold their thread until all of them have started.
            let started = Arc::new(std::sync::Barrier::new(jobs));
            for _ in 0..jobs {
                let (tell, started) = (tell.clone(), started.clone());
                spawn_on(
                    pool,
                    Box::new(move || {
                        started.wait();
                        tell.send(()).unwrap();
                    }),
                );
            }
            for _ in 0..jobs {
                told.recv_timeout(Duration::from_secs(20))
                    .unwrap_or_else(|_| panic!("round {round}: a job was left behind"));
            }
            // Up to twice the time a thread looks.
            let pause = Duration::from_nanos(u64::from(seed >> 8) % 30_000);
            let start = Instant::now();
            while start.elapsed() < pause {
                std::hint::spin_loop();
            }
        }
        assert!(lock(&pool.state).jobs.is_empty());
    }
}
