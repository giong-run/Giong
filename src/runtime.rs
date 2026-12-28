//! Runtime construction, the per-worker event loop, and cross-thread plumbing.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::marker::PhantomData;
use std::mem;
use std::panic;
use std::pin::{pin, Pin};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use crate::buf::BufPool;
use crate::companion::{kept_waker, wakes_same};
#[cfg(unix)]
use crate::driver::Io;
use crate::driver::{ChosenBy, Driver, DriverChoice, DriverKind, Park};
use crate::error::Code;
use crate::executor::{
    drop_quietly, quietly, wake, Entry, KeptWaker, RemoteJoinHandle, TaskSlot, TaskWaker, MAIN,
};
use crate::lane::{BlockingHandle, LaneConfig, LaneStats, Lanes};
use crate::notify::{Doorbell, JobCount};
use crate::observe::{self, Counters, Location, Pulse, WorkerState};
#[cfg(unix)]
use crate::op::Op;
use crate::slab::Slab;
use crate::sys;
use crate::time::Timers;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

static NEXT_UID: AtomicUsize = AtomicUsize::new(1);

// ---------------------------------------------------------------- shared state

/// Work sent to a worker from another thread.
pub(crate) enum Inject {
    /// Wake the task in this slot.
    Wake(usize),
    /// Run a closure on the worker thread (used by [`Handle::spawn_on`]).
    Run(Box<dyn FnOnce() + Send>),
    /// A shutdown was requested: wake the worker's shutdown waiters.
    Shutdown,
    /// Look at the runtime's queue of balanced jobs (see
    /// [`Handle::spawn_balanced`]); nothing else to do.
    Poke,
    /// A socket's wait list woke one of this worker's tasks from the
    /// sending thread, just before: see [`Worker::wake_owed`].
    Owed(crate::net::Owed),
}

/// How busy a worker is, published for other threads choosing where to
/// send work. The numbers are hints: a worker writes `queued` and `tasks`
/// between batches of tasks, with no clock reads and no ordering, and
/// readers may see them a little late. `incoming` is kept apart from them,
/// so that a worker writing its counts never erases work sent to it that it
/// has not taken in yet.
///
/// On a cache line of its own, so that a worker updating it does not slow
/// down threads that touch its injector.
#[repr(align(64))]
pub(crate) struct Load {
    /// Tasks waiting in the run queue, as of the last batch.
    queued: AtomicUsize,
    /// Live tasks, plus connections this worker kept since it last counted.
    tasks: AtomicUsize,
    /// Work other threads have sent to this worker (a `spawn_on` closure, a
    /// connection handed over by a balanced listener) that it has not taken
    /// in yet. Raised by the sender before the work is visible, lowered by
    /// the worker when it takes it.
    incoming: AtomicUsize,
}

impl Load {
    fn new() -> Self {
        Self {
            queued: AtomicUsize::new(0),
            tasks: AtomicUsize::new(0),
            incoming: AtomicUsize::new(0),
        }
    }
}

/// The most items a drained injector buffer may hold room for and still be
/// kept for reuse (24 bytes each).
const INJECTED_KEPT: usize = 256;

/// The part of a worker that other threads may touch.
pub(crate) struct WorkerShared {
    /// Process-wide unique id of this worker instance (never 0).
    pub(crate) uid: usize,
    pub(crate) load: Load,
    /// What the worker publishes for [`Handle::pulse`].
    pub(crate) counters: Counters,
    /// What the worker's batches of tasks do besides polling, read once per
    /// batch: [`RuntimeShared::measuring`]'s bits, copied here by
    /// `set_measuring`, and [`MANY_TASKS`], which the worker sets itself.
    pub(crate) mode: AtomicU8,
    injector: Mutex<Vec<Inject>>,
    /// Tells the worker that `injector` has items, and wakes it if it sleeps.
    bell: Doorbell,
    closed: AtomicBool,
    /// The most idle time [`Handle::pulse`] has reported for this worker, in
    /// nanoseconds, so that its readings never go down. Written by the
    /// threads that read, never by the worker, and away from `counters`.
    idle_seen: AtomicU64,
    /// Rung to wake the worker when it sleeps in the kernel: its driver's
    /// handle, set once the driver is up (a worker cannot sleep before).
    wake: OnceLock<crate::driver::WakeHandle>,
    /// How the worker's driver was chosen; set once the driver is up.
    driver_choice: OnceLock<DriverChoice>,
    /// The runtime's sandbox and what this worker got (see
    /// [`crate::sandbox`]); empty without one. Set once, when the worker
    /// starts.
    sandbox: OnceLock<crate::sandbox::WorkerSandbox>,
    /// The clock of the worker thread's CPU time, and when the worker
    /// started on [`observe::clock_ns`], for balanced listeners telling how
    /// busy it has been (see `RuntimeShared::busy_ns_of`); set when the
    /// worker starts.
    #[cfg(all(target_os = "linux", not(miri)))]
    cpu_clock: OnceLock<(libc::clockid_t, u64)>,
    /// The worker thread's id, for the hang guard to read what it waits in
    /// (`/proc/self/task/<tid>/syscall`); set when the worker starts under
    /// a hang guard.
    #[cfg(all(target_os = "linux", not(miri)))]
    tid: OnceLock<i32>,
}

impl WorkerShared {
    fn new() -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            uid: NEXT_UID.fetch_add(1, Ordering::Relaxed),
            load: Load::new(),
            counters: Counters::new(),
            mode: AtomicU8::new(0),
            injector: Mutex::new(Vec::new()),
            bell: Doorbell::new(),
            closed: AtomicBool::new(false),
            idle_seen: AtomicU64::new(0),
            wake: OnceLock::new(),
            driver_choice: OnceLock::new(),
            sandbox: OnceLock::new(),
            #[cfg(all(target_os = "linux", not(miri)))]
            cpu_clock: OnceLock::new(),
            #[cfg(all(target_os = "linux", not(miri)))]
            tid: OnceLock::new(),
        }))
    }

    /// Hands work to the worker and wakes it if it is asleep in the kernel.
    ///
    /// Never inlined, and the attribute has to stay: the waker calls this only
    /// for a wake from another thread, and with this body inside it the waker
    /// pushes five callee-saved registers on entry instead of two, on every
    /// wake, the same-thread ones too. Without the attribute the compiler is
    /// free to inline it again, as it once did, and every wake costs 7
    /// instructions more (55 against 48:
    /// bench/results/instr/core-rows-drift.txt).
    #[inline(never)]
    pub(crate) fn inject(&self, item: Inject) -> bool {
        {
            let mut queue = lock(&self.injector);
            if self.closed.load(Ordering::Acquire) {
                return false;
            }
            queue.push(item);
        }
        // Handshake with `Doorbell::prepare_park` in `Worker::drive`: at least
        // one side always observes the other (modelled in `notify`).
        if self.bell.ring() {
            if let Some(wake) = self.wake.get() {
                wake.ring();
            }
        }
        true
    }

    fn close(&self) {
        let dropped = {
            let mut queue = lock(&self.injector);
            self.closed.store(true, Ordering::Release);
            mem::take(&mut *queue)
        };
        // One by one, and quietly, as the tasks themselves are: a panic in
        // what a job captured would cut short the teardown this is part of,
        // and a second one end the process.
        dropped.into_iter().for_each(drop_quietly);
    }
}

/// State shared by all workers of one runtime.
pub(crate) struct RuntimeShared {
    workers: Vec<Arc<WorkerShared>>,
    shutdown: AtomicBool,
    /// Where the next search for the least loaded worker starts.
    next_pick: AtomicUsize,
    /// Jobs from [`Handle::spawn_balanced`] that no worker has taken yet.
    jobs: Mutex<Jobs>,
    /// How many jobs wait in `jobs`, readable without the lock.
    jobs_len: JobCount,
    /// What workers measure: [`PROFILING`] (see [`Handle::set_profiling`])
    /// and [`TRACING`] (see [`Handle::set_request_tracing`]), one load per
    /// batch of tasks for both.
    measuring: AtomicU8,
    /// How many times request tracing was turned on: a request counts only
    /// in the window it began in (see [`counts_trace`](Self::counts_trace)).
    trace_window: AtomicUsize,
    /// The blocking and compute lanes ([`crate::lane`]).
    pub(crate) lanes: Lanes,
    /// What decided how many workers there are (see [`Handle::workers_from`]).
    workers_from: &'static str,
    /// Balanced listeners judge workers by their recent CPU time (see
    /// [`Builder::balance_by_cpu_time`]).
    pub(crate) by_cpu_time: bool,
    /// A hang guard watches the workers (see [`Builder::hang_guard`]): they
    /// publish their thread's CPU clock and id when they start (Linux).
    #[cfg_attr(not(all(target_os = "linux", not(miri))), allow(dead_code))]
    hang_guard: bool,
    /// What the hang guard has reported (see [`Handle::hangs`]).
    pub(crate) hangs: observe::HangReports,
    /// What the wait guard has reported (see [`Handle::stuck_waits`]).
    pub(crate) waits: observe::WaitReports,
    /// The memory limit (see [`Builder::memory_limit`]); `None` without one.
    pub(crate) memory: Option<Arc<observe::MemoryState>>,
}

/// In [`RuntimeShared::measuring`]: workers time every task poll for
/// [`observe::take_profile`].
pub(crate) const PROFILING: u8 = 1;
/// In [`RuntimeShared::measuring`]: workers trace requests for
/// [`observe::take_requests`], and time every task poll to find long ones.
pub(crate) const TRACING: u8 = 2;
/// In [`WorkerShared::mode`]: the worker's task table has grown to
/// [`MANY_TASKS_SLOTS`] slots, so a long batch of tasks prefetches the
/// tasks it polls next (see `Worker::prefetch_ahead`).
pub(crate) const MANY_TASKS: u8 = 1 << 5;
/// In [`WorkerShared::mode`]: [`Builder::short_polls_first`] is on, so each
/// turn polls the tasks whose recent polls were short before the others
/// (see `Worker::run_short_first`).
pub(crate) const SHORT_FIRST: u8 = 1 << 6;
/// In [`WorkerShared::mode`]: [`Builder::lifo_slot`] is on, so a task that
/// is the only one the task being polled woke (or spawned) is polled right
/// after it (see `Worker::run_lifo`).
pub(crate) const LIFO_SLOT: u8 = 1 << 7;
/// The size of the task table, in slots, at which a worker sets
/// [`MANY_TASKS`]: about where the tasks' memory outgrows the core's own
/// caches, measured per architecture (`bench/prefetch.sh`,
/// bench/results/prefetch). On x86-64 prefetching pays from 500 tasks on; on
/// a Neoverse N2 it cost 5 to 7% at 500 and 1,000 tasks and saved 13% at
/// 2,000. Elsewhere [`crate::sys::prefetch`] does nothing, so the worker never
/// sets the bit.
#[cfg(target_arch = "x86_64")]
pub(crate) const MANY_TASKS_SLOTS: usize = 256;
/// See the x86-64 value.
#[cfg(target_arch = "aarch64")]
pub(crate) const MANY_TASKS_SLOTS: usize = 2048;
/// See the x86-64 value.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub(crate) const MANY_TASKS_SLOTS: usize = usize::MAX;
/// In `Worker::now` during a replay: the time there is the recorded one
/// for this turn (no reading on the nanosecond clock is 1).
#[cfg(feature = "unstable-record")]
const REPLAYED: u64 = 1;
/// In [`RuntimeShared::measuring`]: workers record or replay every task
/// poll ([`crate::record`]), so the batch that does not costs nothing.
#[cfg(feature = "unstable-record")]
pub(crate) const RECORDING: u8 = 4;
/// In [`RuntimeShared::measuring`]: a worker of the runtime has
/// [`Builder::max_send_delay`], whose turns take the measured path, so that
/// a runtime without it pays nothing for it.
pub(crate) const SENDS_EARLY: u8 = 8;
/// In [`RuntimeShared::measuring`]: a wait guard runs (see
/// [`Builder::wait_guard`]), so a worker notes which task it polls.
pub(crate) const WATCHING: u8 = 16;

impl RuntimeShared {
    fn new(
        (workers, workers_from): (usize, &'static str),
        lanes: LaneConfig,
        by_cpu_time: bool,
        hang_guard: bool,
        memory: Option<Arc<observe::MemoryState>>,
    ) -> io::Result<Arc<Self>> {
        let workers = (0..workers)
            .map(|_| WorkerShared::new())
            .collect::<io::Result<Vec<_>>>()?;
        Ok(Arc::new(Self {
            workers,
            shutdown: AtomicBool::new(false),
            next_pick: AtomicUsize::new(0),
            jobs: Mutex::new(Jobs {
                queue: VecDeque::new(),
                stopped: false,
            }),
            jobs_len: JobCount::new(),
            measuring: AtomicU8::new(0),
            trace_window: AtomicUsize::new(0),
            lanes: Lanes::new(lanes),
            workers_from,
            by_cpu_time,
            hang_guard,
            hangs: observe::HangReports::default(),
            waits: observe::WaitReports::default(),
            memory,
        }))
    }

    /// The worker that looks least busy: the lowest sum of live tasks,
    /// runnable tasks (so a runnable task counts twice) and work sent to it
    /// that it has not taken in yet, plus one for a worker that is awake,
    /// since it is running something. Ties go to
    /// `local` (the caller's own worker), then to the first one found from a
    /// starting point that moves on every call.
    fn least_loaded(&self, local: Option<usize>) -> usize {
        self.least_loaded_of(local, |_| true).unwrap_or(0)
    }

    /// [`least_loaded`](Self::least_loaded) among the workers for which
    /// `eligible` is true; `None` if there is none.
    pub(crate) fn least_loaded_of(
        &self,
        local: Option<usize>,
        eligible: impl Fn(usize) -> bool,
    ) -> Option<usize> {
        let n = self.workers.len();
        let start = self.next_pick.fetch_add(1, Ordering::Relaxed);
        let mut best = local.filter(|&i| i < n && eligible(i));
        let mut best_score = best.map(|i| self.score(i));
        for k in 0..n {
            let i = (start + k) % n;
            if Some(i) == local || !eligible(i) {
                continue;
            }
            let s = self.score(i);
            if best_score.map_or(true, |b| s < b) {
                best = Some(i);
                best_score = Some(s);
            }
        }
        best
    }

    /// Number of workers.
    pub(crate) fn workers(&self) -> usize {
        self.workers.len()
    }

    /// `true` while workers should time task polls for the profile.
    pub(crate) fn profiling(&self) -> bool {
        self.measuring() & PROFILING != 0
    }

    /// What workers measure: [`PROFILING`] and [`TRACING`] bits.
    pub(crate) fn measuring(&self) -> u8 {
        self.measuring.load(Ordering::Relaxed)
    }

    /// The current request tracing window: see [`counts_trace`](Self::counts_trace).
    pub(crate) fn trace_window(&self) -> usize {
        self.trace_window.load(Ordering::Relaxed)
    }

    /// Whether a request whose trace began in `window` is counted when it
    /// ends: only while tracing is still on, in that same window. A request
    /// that ends after tracing was turned off spent time no one measured
    /// (long polls are no longer timed), so it would be slow for no reason
    /// the report can give (#744).
    pub(crate) fn counts_trace(&self, window: usize) -> bool {
        self.measuring() & TRACING != 0 && self.trace_window() == window
    }

    fn set_measuring(&self, what: u8, on: bool) {
        if on {
            self.measuring.fetch_or(what, Ordering::Relaxed);
        } else {
            self.measuring.fetch_and(!what, Ordering::Relaxed);
        }
        // Each worker reads its own copy, next to its other bits.
        for worker in &self.workers {
            if on {
                worker.mode.fetch_or(what, Ordering::Relaxed);
            } else {
                worker.mode.fetch_and(!what, Ordering::Relaxed);
            }
        }
    }

    /// How busy worker `i` looks; see [`least_loaded`](Self::least_loaded).
    pub(crate) fn score(&self, i: usize) -> usize {
        let w = &self.workers[i];
        let awake = usize::from(!w.bell.looks_asleep());
        w.load.tasks.load(Ordering::Relaxed)
            + w.load.queued.load(Ordering::Relaxed)
            + w.load.incoming.load(Ordering::Relaxed)
            + awake
    }

    /// [`score`](Self::score) without the term for being awake: the work
    /// worker `i` has, whatever it is doing right now.
    pub(crate) fn work(&self, i: usize) -> usize {
        let w = &self.workers[i];
        w.load.tasks.load(Ordering::Relaxed)
            + w.load.queued.load(Ordering::Relaxed)
            + w.load.incoming.load(Ordering::Relaxed)
    }

    /// What worker `i` published for choosing where to send work: its live
    /// tasks, its runnable tasks, and the work sent to it that it has not
    /// taken in yet.
    pub(crate) fn counts_of(&self, i: usize) -> (usize, usize, usize) {
        let load = &self.workers[i].load;
        (
            load.tasks.load(Ordering::Relaxed),
            load.queued.load(Ordering::Relaxed),
            load.incoming.load(Ordering::Relaxed),
        )
    }

    /// The process-wide id of worker `i`.
    pub(crate) fn uid_of(&self, i: usize) -> usize {
        self.workers[i].uid
    }

    /// Runs `f` on worker `i`, from any thread, unless it has stopped.
    pub(crate) fn run_on(&self, i: usize, f: Box<dyn FnOnce() + Send>) {
        self.sending(i);
        if !self.workers[i].inject(Inject::Run(f)) {
            self.received(i);
        }
    }

    /// Whether worker `i` of this runtime is the one with the number `uid` in
    /// the process.
    pub(crate) fn has(&self, i: usize, uid: usize) -> bool {
        self.workers.get(i).is_some_and(|w| w.uid == uid)
    }

    /// Whether worker `i` sleeps and nothing has been sent to it that it has
    /// not taken: it has polled every task that it had to poll.
    pub(crate) fn idle(&self, i: usize) -> bool {
        let bell = &self.workers[i].bell;
        bell.looks_asleep() && !bell.peek()
    }

    /// How many workers the runtime has.
    pub(crate) fn worker_count(&self) -> usize {
        self.workers.len()
    }

    /// Whether worker `i` busy-polls for work right now.
    pub(crate) fn spinning(&self, i: usize) -> bool {
        self.workers[i].counters.spinning()
    }

    /// The thread id of worker `i`, once it has started under a hang guard.
    #[cfg(all(target_os = "linux", not(miri)))]
    pub(crate) fn thread_id(&self, i: usize) -> Option<i32> {
        self.workers[i].tid.get().copied()
    }

    /// What worker `i` is doing and has done (see [`Handle::pulse`]).
    pub(crate) fn pulse_of(&self, worker: usize) -> Pulse {
        let shared = &self.workers[worker];
        let (ticks, polls, parks, idle, spawned, polling) = shared.counters.read();
        // Idle time includes the sleep in progress, measured on this thread's
        // clock, which may be read a moment after the sleep ended: keep the
        // highest value given out, so that a later reading is never lower.
        let idle = shared
            .idle_seen
            .fetch_max(idle, Ordering::Relaxed)
            .max(idle);
        let idle = Duration::from_nanos(idle);
        let state = if shared.closed.load(Ordering::Acquire) || ticks == 0 {
            WorkerState::Stopped
        } else if shared.bell.looks_asleep() {
            WorkerState::Parked
        } else {
            WorkerState::Running
        };
        Pulse {
            worker,
            state,
            driver: shared.counters.driver(),
            ticks,
            polls,
            parks,
            idle,
            spawned,
            tasks: shared.load.tasks.load(Ordering::Relaxed),
            runnable: shared.load.queued.load(Ordering::Relaxed),
            polling: if state == WorkerState::Running {
                polling
            } else {
                None
            },
        }
    }

    /// Task polls worker `i` has made so far.
    pub(crate) fn polls_of(&self, i: usize) -> u64 {
        self.workers[i].counters.polls()
    }

    /// Nanoseconds of CPU time worker `i` has spent working so far: the
    /// CPU time of its thread, less the time it spent spinning for work;
    /// and when it started, on [`observe::clock_ns`]. `None` before its
    /// thread has started, after it has ended, under Miri, off Linux and
    /// while its CPU clock reads 0 (gVisor). One system call: the kernel keeps a thread's CPU time.
    #[cfg(all(target_os = "linux", not(miri)))]
    pub(crate) fn busy_ns_of(&self, i: usize) -> Option<(u64, u64)> {
        let w = &self.workers[i];
        let (clock, started) = *w.cpu_clock.get()?;
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid place for the result. A clock of a thread
        // that has ended gives an error, which is checked.
        if unsafe { libc::clock_gettime(clock, &mut ts) } != 0 {
            return None;
        }
        let cpu = u64::try_from(ts.tv_sec)
            .ok()?
            .saturating_mul(1_000_000_000)
            .saturating_add(u64::try_from(ts.tv_nsec).ok()?);
        #[cfg(test)]
        let cpu = fake_cpu::read(i, started).unwrap_or(cpu);
        // A thread that has started has used some CPU time on Linux. gVisor
        // can answer 0: no figure, so counts of tasks decide.
        if cpu == 0 {
            return None;
        }
        Some((cpu.saturating_sub(w.counters.spin_ns()), started))
    }

    /// See the Linux version: a thread's CPU time is not read here.
    #[cfg(not(all(target_os = "linux", not(miri))))]
    pub(crate) fn busy_ns_of(&self, _i: usize) -> Option<(u64, u64)> {
        None
    }

    /// Counts work about to be sent to `worker` from any thread, before it
    /// is visible to the worker, so that the next choice in the same burst
    /// takes it into account. The worker calls [`received`](Self::received)
    /// when it takes the work in.
    pub(crate) fn sending(&self, worker: usize) {
        self.workers[worker]
            .load
            .incoming
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Worker `worker` has taken in one piece of work counted by
    /// [`sending`](Self::sending).
    pub(crate) fn received(&self, worker: usize) {
        self.workers[worker]
            .load
            .incoming
            .fetch_sub(1, Ordering::Relaxed);
    }

    /// Runs `f` once on every worker, from any thread: a worker that has
    /// stopped skips it.
    pub(crate) fn run_on_each(&self, f: fn()) {
        for (i, worker) in self.workers.iter().enumerate() {
            self.sending(i);
            if !worker.inject(Inject::Run(Box::new(f))) {
                self.received(i);
            }
        }
    }

    /// Counts one more task on `worker`, which must be the current thread's
    /// worker, until it next writes its real count: for work it takes on
    /// several times in one batch, such as connections a balanced listener
    /// keeps.
    pub(crate) fn count_local(&self, worker: usize) {
        self.workers[worker]
            .load
            .tasks
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Queues a job for the first worker with nothing else to do, and wakes
    /// one that is asleep, if any.
    ///
    /// No wake-up is lost: see [`JobCount`] (modelled with loom in
    /// `notify`).
    fn push_job(&self, job: Box<dyn FnOnce() + Send>) {
        {
            let mut jobs = lock(&self.jobs);
            if jobs.stopped {
                drop(jobs);
                // Dropping the job cancels its handle.
                drop(job);
                return;
            }
            jobs.queue.push_back(job);
        }
        self.jobs_len.added();
        let n = self.workers.len();
        let start = self.next_pick.fetch_add(1, Ordering::Relaxed);
        for k in 0..n {
            let w = &self.workers[(start + k) % n];
            if w.bell.looks_asleep() {
                w.inject(Inject::Poke);
                return;
            }
        }
    }

    /// Takes the oldest queued balanced job, if any.
    fn take_job(&self) -> Option<Box<dyn FnOnce() + Send>> {
        if !self.jobs_len.any() {
            return None;
        }
        let job = lock(&self.jobs).queue.pop_front();
        if job.is_some() {
            self.jobs_len.taken();
        }
        job
    }

    /// The runtime will run no more work: every worker has stopped, or it
    /// never ran. Drops the work still queued for it, and from now on drops
    /// new work at once, so that every handle to such work resolves to
    /// [`JoinError::Cancelled`](crate::JoinError::Cancelled) instead of
    /// waiting forever. Idempotent.
    fn stop(&self) {
        for worker in &self.workers {
            worker.close();
        }
        let stranded = {
            let mut jobs = lock(&self.jobs);
            jobs.stopped = true;
            mem::take(&mut jobs.queue)
        };
        for _ in 0..stranded.len() {
            self.jobs_len.taken();
        }
        // Outside the lock: dropping a job cancels its handle, which wakes
        // whoever awaits it. Quietly, as in `WorkerShared::close`.
        stranded.into_iter().for_each(drop_quietly);
        self.lanes.stop();
    }

    fn shutdown(&self) {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        // Each worker wakes its own waiters: they are worker-local, so that
        // waiting for a shutdown costs no shared lock on the hot path.
        for worker in &self.workers {
            worker.inject(Inject::Shutdown);
        }
    }
}

/// The queue behind [`Handle::spawn_balanced`].
struct Jobs {
    queue: VecDeque<Box<dyn FnOnce() + Send>>,
    /// The runtime has stopped (or will never run): no worker will take a
    /// job any more, so a new one is dropped at once, which cancels its
    /// handle.
    stopped: bool,
}

// ---------------------------------------------------------------------- worker

#[derive(Clone)]
struct Config {
    /// `None`: io_uring where the kernel allows it, epoll elsewhere.
    driver: Option<DriverKind>,
    /// Where `driver` came from.
    chosen_by: ChosenBy,
    spin: Option<Duration>,
    spin_busy: Option<Duration>,
    send_delay: Option<Duration>,
    short_first: bool,
    lifo_slot: bool,
    ring_entries: u32,
    buf_count: u16,
    buf_size: usize,
    shutdown_grace: Duration,
    precise_timers: bool,
    recv_bundles: bool,
    /// See [`Builder::sandbox`].
    sandbox: Option<crate::sandbox::Sandbox>,
    /// See [`Builder::record`] and [`Builder::replay`].
    #[cfg(feature = "unstable-record")]
    record: Option<crate::record::Plan>,
}

/// Everything a worker thread owns. Reached through a thread-local.
/// A single-shot operation whose future was dropped: its key, its
/// resources, whether its result is a descriptor to close, and whether it
/// must run to the end (see [`Driver::cancel_op`]).
type DeferredCancel = (usize, Option<Box<dyn Any>>, bool, bool);

/// See [`Worker::deferred`].
#[derive(Default)]
struct Deferred {
    /// Multishot operations whose owner went away.
    multis: Vec<usize>,
    /// Single-shot operations whose future was dropped.
    cancels: Vec<DeferredCancel>,
    /// Descriptors given up.
    closes: Vec<sys::RawFile>,
    /// Sockets given up, where a socket is not a descriptor.
    #[cfg(windows)]
    sock_closes: Vec<sys::RawSock>,
    /// File handles given up that are closed on a blocking thread.
    #[cfg(windows)]
    file_closes: Vec<sys::RawFile>,
}

impl Deferred {
    fn is_empty(&self) -> bool {
        // Destructured so that a field added later cannot be left out: the
        // pattern stops compiling until it is named here.
        let Deferred {
            multis,
            cancels,
            closes,
            #[cfg(windows)]
            sock_closes,
            #[cfg(windows)]
            file_closes,
        } = self;
        #[cfg(windows)]
        if !sock_closes.is_empty() || !file_closes.is_empty() {
            return false;
        }
        multis.is_empty() && cancels.is_empty() && closes.is_empty()
    }
}

pub(crate) struct Worker {
    pub(crate) index: usize,
    pub(crate) shared: Arc<WorkerShared>,
    pub(crate) rt: Arc<RuntimeShared>,
    pub(crate) driver: RefCell<Driver>,
    /// Which driver `driver` is, readable without borrowing it.
    pub(crate) driver_kind: DriverKind,
    /// [`Builder::max_send_delay`] in the driver's ticks, on io_uring only.
    pub(crate) send_delay_ticks: Option<u32>,
    /// With [`Builder::short_polls_first`]: the recent poll time, in the
    /// driver's ticks, from which a task waits for the end of the turn.
    pub(crate) short_first_ticks: Option<u32>,
    /// With [`Builder::short_polls_first`]: the tasks of the running turn
    /// whose recent polls were long, polled after the others.
    pub(crate) heavy: RefCell<VecDeque<Entry>>,
    /// Driver work that came up while the driver was borrowed (code a
    /// waker's `wake` or `drop` runs is inside the borrow); done at the next
    /// turn of the event loop.
    deferred: RefCell<Deferred>,
    /// Something was pushed to `deferred` since it was last handled: one
    /// load per turn instead of a borrow and a look at every list.
    deferred_waiting: Cell<bool>,
    pub(crate) tasks: RefCell<Slab<TaskSlot>>,
    pub(crate) queue: RefCell<VecDeque<Entry>>,
    /// Tasks left during the running batch to be polled at its end
    /// (`spawn_at_turn_end`, `yield_to_turn_end`), and whether those are
    /// being polled.
    pub(crate) late: RefCell<VecDeque<Entry>>,
    pub(crate) late_running: Cell<bool>,
    /// With [`Builder::lifo_slot`]: how many more entries the run queue's
    /// front gives before the last task of the latest fan-out (a poll that
    /// woke or spawned several tasks) is polled; the slot waits until then
    /// (see `Worker::lifo_next`).
    pub(crate) fanned: Cell<usize>,
    /// The injector's last buffer, drained and kept for the next swap: other
    /// threads push into it without allocating, and the worker frees nothing.
    injected: Cell<Vec<Inject>>,
    /// Datagrams sent in this turn of the loop, for one `sendmmsg` at its end.
    pub(crate) sends: RefCell<crate::net::SendQueue>,
    /// Work for the end of each turn's batch of tasks, read on every turn
    /// as one load: [`SENDS_WAITING`] (`sends` may hold datagrams),
    /// [`LATE_WAITING`] (`late` holds tasks) and [`WAKES_OWED`] (`owed`
    /// holds wake-ups).
    pub(crate) turn_end: Cell<u8>,
    /// See [`Worker::wake_owed`].
    owed: RefCell<OwedWakes>,
    pub(crate) timers: RefCell<Timers>,
    /// The time read in this turn of the loop, on
    /// [`clock_ns`](crate::observe::clock_ns); 0 if not read yet (see
    /// [`Worker::clock_ns`]).
    now_ns: Cell<u64>,
    /// The last `now_ns` asked for as an `Instant`, and that `Instant` (see
    /// [`Worker::clock`]).
    now: Cell<(u64, Instant)>,
    /// Where the timer wheel started, as an `Instant` and on `clock_ns`:
    /// turns `now_ns` into an `Instant`.
    epoch: (Instant, u64),
    /// Tasks polled since the event loop last looked for I/O.
    polled_since_io: Cell<usize>,
    pub(crate) pool: Rc<BufPool>,
    pub(crate) next_task_uid: Cell<u64>,
    /// How long to busy-poll for new work before blocking in the kernel.
    spin: Option<Duration>,
    /// How long to busy-poll before a sleep: `spin`, or with
    /// [`Builder::spin_when_busy`] its time.
    park_spin: Option<Duration>,
    /// Whether the worker counts its rests (`observe::rests`): set by the
    /// first reading, since telling one costs a look at the driver before
    /// each sleep (a system call on a readiness driver).
    pub(crate) rests_watched: Cell<bool>,
    /// `park_spin` spins only when the last sleep lasted at most this long,
    /// in nanoseconds: `u64::MAX` for `spin`, which always does.
    spin_after_ns: u64,
    /// [`Counters::own_idle_ns`](crate::observe::Counters::own_idle_ns)
    /// when `park_spin` last looked (see [`slept_briefly`](Self::slept_briefly)),
    /// `u64::MAX` before the first look.
    idle_at_park: Cell<u64>,
    /// [`Counters::polls`](crate::observe::Counters::polls) at that look:
    /// sleeps with no task polled between them are one gap between bursts
    /// of work.
    polls_at_park: Cell<u64>,
    /// Work that arrives without a completion (an IPC ring another process
    /// writes), watched while the worker spins (see [`SpinProbe`]).
    probes: RefCell<Vec<Probe>>,
    /// The id the next probe gets (see [`Worker::remove_probe`]).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))] // used by `ipc` only
    next_probe: Cell<u64>,
    /// What to do before the event loop sleeps, one bit each: probes to
    /// arm ([`PARK_PROBES`]: `probes` is not empty, read in the spin loop
    /// without borrowing it), tables to trim ([`PARK_TRIM`]), memory to
    /// give back after a quiet second ([`PARK_QUIET`]), receives to put at
    /// rest ([`PARK_REST`]), what the driver is to free ([`PARK_GRAVES`]).
    /// One flag, so that a worker with none reads one byte.
    park_work: Cell<u8>,
    /// When an idle sleep last cut the trims' wait short (see
    /// [`trim_tables`](Self::trim_tables)), on `observe::clock_ns`.
    idle_trim_ns: Cell<u64>,
    /// Tasks done on this worker (see [`note_done`](Self::note_done)).
    tasks_done: Cell<u64>,
    /// The count of `tasks_done` that sets [`PARK_QUIET`]: [`QUIET_TASKS`]
    /// past the last time the worker looked for a quiet second (see
    /// [`quiet_wait`](Self::quiet_wait)).
    quiet_from: Cell<u64>,
    /// When the worker next looks whether it has been quiet, on
    /// `observe::clock_ns`; 0 while it is not looking.
    quiet_at: Cell<u64>,
    /// The worker's task polls (`Counters::polls`) when `quiet_at` was set.
    quiet_polls: Cell<u64>,
    /// `tasks_done` when `quiet_at` was set.
    quiet_done: Cell<u64>,
    /// Writes held back until the end of the turn (see [`Publish`]).
    publishers: RefCell<Vec<Rc<dyn Publish>>>,
    /// `publishers` is not empty.
    publish_waiting: Cell<bool>,
    /// Tasks on this worker waiting for a shutdown request.
    shutdown_waiters: RefCell<Slab<Waker>>,
    /// How long remaining tasks may keep running after the main future is done.
    shutdown_grace: Duration,
    /// The main future is done and the remaining tasks are being drained.
    draining: Cell<bool>,
    /// Where the main future was started (see [`crate::observe`]).
    main_location: Cell<Location>,
    /// The thread is under a capability grant, since work under one started
    /// this runtime on it: a task that is to run under none, such as one that
    /// connects for a pool made outside, has to say so.
    #[cfg(feature = "grants")]
    pub(crate) under_grant: Cell<bool>,
    /// Registered sources and the profile being gathered.
    pub(crate) observe: observe::Local,
    /// The budget of the task being polled, or null (see [`crate::budget`]).
    pub(crate) budget: Cell<*const crate::budget::Inner>,
    /// The budget I/O slots of operations in flight, by driver key.
    pub(crate) io_charges: RefCell<Vec<Option<crate::budget::IoCharge>>>,
    /// Request tracing is on for this thread (see `observe::requests`).
    pub(crate) tracing: Cell<bool>,
}

/// Something a spinning worker can watch for work that arrives without a
/// completion: the peer of an IPC channel writes shared memory, and wakes
/// this worker through the kernel only when told it sleeps.
///
/// While the worker spins it calls [`ready`](Self::ready); before it
/// blocks in the kernel it calls [`arm`](Self::arm), after which the peer
/// must wake it through the kernel. A probe found ready, and every armed
/// probe, is removed and the task that registered it woken.
/// A registered [`SpinProbe`]: its id, the probe, and the waker of the task
/// waiting for it.
type Probe = (u64, Box<dyn SpinProbe>, KeptWaker);

pub(crate) trait SpinProbe {
    /// Whether the work is there. Called many times per microsecond.
    fn ready(&self) -> bool;
    /// Switches the peer to waking through the kernel.
    fn arm(&self);
}

/// A write to memory another process polls, held back until the tasks of
/// this turn have run: an IPC sender makes a burst of messages visible
/// with one store instead of one per message. The worker calls
/// [`publish`](Self::publish) once the runnable tasks have been polled,
/// before it looks for I/O, spins or blocks.
pub(crate) trait Publish {
    fn publish(&self);
}

thread_local! {
    static WORKER: RefCell<Option<Rc<Worker>>> = const { RefCell::new(None) };
    static CURRENT_UID: Cell<usize> = const { Cell::new(0) };
    /// The worker's driver wants the sockets giong makes or accepts to be
    /// non-blocking from the start (see `Driver::nonblocking_sockets`):
    /// asked once per connection, so kept here rather than behind the
    /// worker's `RefCell`s.
    #[cfg(unix)]
    static NONBLOCKING_SOCKETS: Cell<bool> = const { Cell::new(false) };
}

/// See `Driver::nonblocking_sockets`: `false` outside a worker, and while
/// replaying.
#[cfg(unix)]
#[inline]
pub(crate) fn nonblocking_sockets() -> bool {
    #[cfg(feature = "unstable-record")]
    if crate::record::replaying() {
        return false;
    }
    NONBLOCKING_SOCKETS.try_with(Cell::get).unwrap_or(false)
}

/// The uid of the worker running on this thread, or 0.
pub(crate) fn current_uid() -> usize {
    CURRENT_UID.try_with(|c| c.get()).unwrap_or(0)
}

/// Runs `f` with the current worker, or returns `None` outside of a runtime.
pub(crate) fn try_with_worker<R>(f: impl FnOnce(&Worker) -> R) -> Option<R> {
    WORKER
        .try_with(|w| w.borrow().as_deref().map(f))
        .ok()
        .flatten()
}

/// Runs `f` with the current worker. Panics with [`Code::NotInRuntime`]
/// outside of a runtime.
pub(crate) fn with_worker<R>(f: impl FnOnce(&Worker) -> R) -> R {
    match try_with_worker(f) {
        Some(r) => r,
        None => not_in_runtime(),
    }
}

/// Drops what the driver handed back from a turn (resources of operations
/// the kernel finished with after their future was dropped). Almost every
/// turn hands back an empty vector that never allocated: forgetting it
/// frees nothing, and costs nothing, where dropping it is a call.
#[inline(always)]
fn bury(graveyard: Vec<Box<dyn Any>>) {
    if graveyard.capacity() == 0 {
        // No allocation, so no element (len <= capacity): nothing to free.
        mem::forget(graveyard);
    } else {
        bury_now(graveyard);
    }
}

#[inline(never)]
fn bury_now(graveyard: Vec<Box<dyn Any>>) {
    graveyard.into_iter().for_each(drop_quietly);
}

impl Worker {
    /// Exchanges work with the kernel in the middle of a turn, as the event
    /// loop does between turns: what the turn queued is submitted and what
    /// completed wakes its tasks, without waiting. With
    /// [`Builder::short_polls_first`], between long polls.
    pub(crate) fn exchange_io(&self) {
        let graveyard = self.driver.borrow_mut().poll();
        bury(graveyard);
    }
}

#[cold]
#[inline(never)]
fn not_in_runtime() -> ! {
    panic!(
        "{}",
        crate::error::Error::new(
            Code::NotInRuntime,
            "this must be called from inside a giong runtime, and this thread runs none (a \
             plain thread, or another runtime's executor such as Tokio's)",
            "start a runtime with giong::block_on or Builder::build()?.run(..), and call this \
             from the futures it runs. giong's futures cannot be awaited on another executor \
             (giong-compat adapts the I/O traits, not the runtime). Code that may run outside \
             giong can check giong::try_worker_id() first.",
        )
    )
}

/// A sleep at least this long is an idle worker's (see `Worker::trim_tables`).
const IDLE_SLEEP: Duration = Duration::from_millis(100);
/// How often idle sleeps may cut the trims' wait short.
const IDLE_TRIM_EVERY: Duration = Duration::from_secs(1);
/// How many tasks are done on a worker before it looks for a quiet second
/// in which to give back the memory they freed (see `Worker::quiet_wait`):
/// a burst of connections, each served by a task of its own, that ended.
const QUIET_TASKS: u64 = 32;
/// The second a worker looks at: it is quiet if it polled fewer than
/// [`QUIET_POLLS`] tasks in it.
const QUIET: Duration = Duration::from_secs(1);
/// See [`QUIET`]: a timer or an idle connection's deadline now and then
/// leaves a worker quiet.
const QUIET_POLLS: u64 = 64;

/// A bit of `Worker::park_work`: probes to arm before sleeping.
const PARK_PROBES: u8 = 1;
/// A bit of `Worker::park_work`: the task or timer table grew past a few
/// thousand slots and may be trimmed before sleeping.
const PARK_TRIM: u8 = 2;
/// A bit of `Worker::park_work`: tasks were spawned since memory was last
/// given back; look for a quiet second (see `Worker::quiet_wait`).
const PARK_QUIET: u8 = 4;
/// A bit of `Worker::park_work`: wake-ups wait in `Worker::owed`, and the
/// worker does not sleep on them (set and cleared with [`WAKES_OWED`]).
const PARK_OWED: u8 = 8;
/// A bit of `Worker::park_work`: the driver has had many operations at once,
/// and receives that wait for long may go to rest (`Driver::rest_long_waits`).
const PARK_REST: u8 = 16;
/// A bit of `Worker::park_work`: the driver has something to free (see
/// `Worker::empty_graveyard_before_sleep`).
const PARK_GRAVES: u8 = 32;

/// See [`Worker::wake_owed`].
#[derive(Default)]
struct OwedWakes {
    /// In the order they were given.
    wakes: Vec<crate::net::Owed>,
    /// How many of them the last end of a turn left for the next one: a
    /// whole batch of tasks has run since those were given.
    waited: usize,
    /// The emptied list of the last turn that had some, kept for its
    /// memory.
    spare: Vec<crate::net::Owed>,
}

/// Polls after which a busy worker looks for I/O again, where that takes a
/// system call (every driver but io_uring).
const IO_POLL_INTERVAL: usize = 61;

impl Worker {
    fn new(index: usize, rt: Arc<RuntimeShared>, cfg: &Config) -> io::Result<Rc<Self>> {
        let shared = rt.workers[index].clone();
        let pool = BufPool::new(cfg.buf_count, cfg.buf_size)?;
        let (mut driver, mut choice, ring_lines) = Driver::new(
            cfg.driver,
            cfg.chosen_by,
            cfg.ring_entries,
            pool.clone(),
            cfg.sandbox.as_ref(),
        )?;
        #[cfg(feature = "unstable-record")]
        let driver_kind = match &cfg.record {
            None => driver.kind(),
            // Before the sandbox: the file is created and the writer thread
            // started while the thread may still do both.
            Some(crate::record::Plan::Record(dir)) => {
                crate::record::begin_record(
                    dir,
                    crate::record::Header {
                        worker: index,
                        workers: rt.workers.len(),
                        driver: driver.kind(),
                        sends_to: driver.sends_to(),
                        zero_copy_min: driver.zero_copy_min(),
                        version: env!("CARGO_PKG_VERSION").to_owned(),
                    },
                )?;
                driver.kind()
            }
            Some(crate::record::Plan::Replay(rec)) => {
                crate::record::begin_replay(rec.clone());
                rec.driver()
            }
        };
        #[cfg(feature = "unstable-record")]
        if cfg.record.is_some() {
            rt.set_measuring(RECORDING, true);
        }
        #[cfg(not(feature = "unstable-record"))]
        let driver_kind = driver.kind();
        // The worker's ring is restricted by now; the thread's own layers
        // come next, before any task runs.
        if let Some(s) = &cfg.sandbox {
            let mut ring = ring_lines;
            if ring.is_empty() {
                ring.push(crate::sandbox::no_ring(s));
            }
            let thread = crate::sandbox::apply_thread(s)?;
            // A worker instance is built once, so the slot is always empty
            // here.
            let _ = shared.sandbox.set(crate::sandbox::finish(s, ring, thread)?);
        }
        driver.set_precise_timers(cfg.precise_timers);
        if driver.set_recv_bundles(cfg.recv_bundles) {
            choice
                .io_uring_features
                .push(crate::IoUringFeature::RecvBundles);
        }
        // A worker instance is built once, so the slots are always empty
        // here.
        let _ = shared.wake.set(driver.waker());
        shared.counters.set_driver(driver.kind());
        // A worker instance is built once, so the slot is always empty here.
        let _ = shared.driver_choice.set(choice);
        // Miri has no CPU-time clocks, and macOS no `pthread_getcpuclockid`;
        // balanced listeners then go by counts, as they do unless asked.
        #[cfg(all(target_os = "linux", not(miri)))]
        if rt.hang_guard {
            // SAFETY: `gettid` takes no arguments and cannot fail.
            let tid = unsafe { libc::syscall(libc::SYS_gettid) };
            if let Ok(tid) = i32::try_from(tid) {
                let _ = shared.tid.set(tid);
            }
        }
        #[cfg(all(target_os = "linux", not(miri)))]
        if rt.by_cpu_time || rt.hang_guard {
            let started = observe::clock_ns();
            let mut clock: libc::clockid_t = 0;
            // SAFETY: `pthread_self` names the calling thread, which is the
            // worker's own; `clock` is a valid place for the result.
            if unsafe { libc::pthread_getcpuclockid(libc::pthread_self(), &mut clock) } == 0 {
                let _ = shared.cpu_clock.set((clock, started));
            }
        }
        let send_delay_ticks = send_delay_ticks(cfg.send_delay, driver_kind);
        #[cfg(target_os = "linux")]
        let short_first_ticks = cfg.short_first.then(crate::driver::long_poll_ticks);
        // Off the driver's tick clock (Linux only), the option does nothing.
        #[cfg(not(target_os = "linux"))]
        let short_first_ticks: Option<u32> = {
            let _ = cfg.short_first;
            None
        };
        if short_first_ticks.is_some() {
            shared.mode.fetch_or(SHORT_FIRST, Ordering::Relaxed);
        }
        if cfg.lifo_slot {
            shared.mode.fetch_or(LIFO_SLOT, Ordering::Relaxed);
        }
        if send_delay_ticks.is_some() {
            rt.set_measuring(SENDS_EARLY, true);
        }
        let timers = Timers::new();
        let epoch = timers.epoch();
        let worker = Rc::new(Self {
            index,
            shared,
            rt,
            driver_kind,
            send_delay_ticks,
            short_first_ticks,
            heavy: RefCell::new(VecDeque::new()),
            driver: RefCell::new(driver),
            deferred: RefCell::new(Deferred::default()),
            deferred_waiting: Cell::new(false),
            tasks: RefCell::new(Slab::new()),
            queue: RefCell::new(VecDeque::with_capacity(256)),
            late: RefCell::new(VecDeque::new()),
            late_running: Cell::new(false),
            fanned: Cell::new(0),
            injected: Cell::new(Vec::new()),
            sends: RefCell::new(crate::net::SendQueue::new()),
            turn_end: Cell::new(0),
            owed: RefCell::new(OwedWakes::default()),
            timers: RefCell::new(timers),
            now_ns: Cell::new(0),
            now: Cell::new((0, epoch.0)),
            epoch,
            polled_since_io: Cell::new(0),
            pool,
            next_task_uid: Cell::new(1),
            spin: cfg.spin,
            park_spin: cfg.spin.or(cfg.spin_busy),
            rests_watched: Cell::new(false),
            spin_after_ns: match (cfg.spin, cfg.spin_busy) {
                (None, Some(busy)) => u64::try_from(busy.as_nanos()).unwrap_or(u64::MAX) - 1,
                _ => u64::MAX,
            },
            idle_at_park: Cell::new(u64::MAX),
            polls_at_park: Cell::new(u64::MAX),
            probes: RefCell::new(Vec::new()),
            next_probe: Cell::new(0),
            park_work: Cell::new(0),
            idle_trim_ns: Cell::new(0),
            tasks_done: Cell::new(0),
            quiet_from: Cell::new(QUIET_TASKS),
            quiet_at: Cell::new(0),
            quiet_polls: Cell::new(0),
            quiet_done: Cell::new(0),
            publishers: RefCell::new(Vec::new()),
            publish_waiting: Cell::new(false),
            shutdown_waiters: RefCell::new(Slab::new()),
            shutdown_grace: cfg.shutdown_grace,
            draining: Cell::new(false),
            main_location: Cell::new(panic::Location::caller()),
            #[cfg(feature = "grants")]
            under_grant: Cell::new(false),
            observe: observe::Local::default(),
            budget: Cell::new(std::ptr::null()),
            io_charges: RefCell::new(Vec::new()),
            tracing: Cell::new(false),
        });
        // SAFETY: the flag and both tables are fields of the worker, which
        // stays in its `Rc` until it is dropped, tables and all.
        unsafe {
            let flag = &worker.park_work;
            worker.tasks.borrow_mut().watch_trims(flag, PARK_TRIM);
            worker.timers.borrow_mut().watch_trims(flag, PARK_TRIM);
            worker.driver.borrow_mut().watch_waits(flag, PARK_REST);
            worker
                .tasks
                .borrow_mut()
                .watch_size(&worker.shared.mode, MANY_TASKS, MANY_TASKS_SLOTS);
        }
        Ok(worker)
    }

    /// The runtime's sandbox and what this worker got, if it has one.
    pub(crate) fn sandbox(&self) -> Option<&crate::sandbox::WorkerSandbox> {
        self.shared.sandbox.get()
    }

    /// Runs `fut` to completion on this thread, then tears the worker down.
    /// `location` is where the caller started the runtime.
    fn run<F: Future>(self: Rc<Self>, fut: F, location: Location) -> F::Output {
        self.main_location.set(location);
        WORKER.with(|w| {
            let mut slot = w.borrow_mut();
            if slot.is_some() {
                drop(slot);
                panic!(
                    "{}",
                    crate::error::Error::new(
                        Code::RuntimeAlreadyRunning,
                        "block_on was called on a thread where a giong runtime already runs, \
                         such as from inside a task",
                        "await the future instead. To run work elsewhere, use giong::spawn, \
                         Handle::spawn_on or Handle::spawn_balanced; to start a separate \
                         runtime, start it on a thread of its own.",
                    )
                );
            }
            *slot = Some(self.clone());
        });
        observe::waits::set_worker(self.shared.uid);
        CURRENT_UID.with(|c| c.set(self.shared.uid));
        #[cfg(unix)]
        NONBLOCKING_SOCKETS.with(|c| c.set(self.driver.borrow().nonblocking_sockets()));

        // Tear down on every exit path, including a panic in the main future.
        struct Teardown(Rc<Worker>);
        impl Drop for Teardown {
            fn drop(&mut self) {
                self.0.teardown();
                #[cfg(feature = "unstable-grants")]
                crate::sandbox::effects::runtime_ended();
            }
        }
        let _teardown = Teardown(self.clone());

        // In a learning run (`GIONG_EFFECTS_LEARN`) every task runs under the
        // learning grant: tasks spawned from this one inherit it. A runtime
        // started by work that already has a chain (which then ends in the
        // learning grant) keeps that one.
        #[cfg(feature = "grants")]
        self.under_grant.set(crate::grant::active());
        #[cfg(feature = "grants")]
        let fut = {
            let node = crate::grant::current_node();
            #[cfg(feature = "unstable-grants")]
            let node = node.or_else(crate::sandbox::effects::learning_node);
            crate::grant::Under::new(node, fut)
        };
        // Declared after the guard, so the main future is dropped *before* the
        // teardown runs and its in-flight I/O is cancelled through the driver.
        let mut fut = pin!(fut);
        let main = TaskWaker::main(self.shared.clone());
        // Lent to each poll without a count of its own; `main` outlives it.
        let waker = main.lend();
        let mut output = None;
        self.queue.borrow_mut().push_back(MAIN);

        self.drive(
            &mut || {
                if output.is_none() {
                    main.start_poll();
                    let mut cx = Context::from_waker(&waker);
                    if let Poll::Ready(value) = fut.as_mut().poll(&mut cx) {
                        output = Some(value);
                    }
                }
                output.is_some()
            },
            &|| false,
        );
        self.drain(&main, &waker);
        output.expect("giong: event loop exited before the main future completed")
    }

    /// Graceful shutdown: after the main future is done, keeps running the
    /// remaining tasks until none are left or the grace period is over.
    fn drain(&self, main: &Arc<TaskWaker>, waker: &Waker) {
        if self.shutdown_grace.is_zero() || self.tasks.borrow().len() == 0 {
            return;
        }
        // From here on `shutdown_signal()` resolves on this worker, so tasks
        // know to finish what they are doing and stop taking new work.
        self.draining.set(true);
        self.wake_shutdown_waiters();

        // The deadline is an ordinary timer owned by the main task slot.
        let mut deadline = pin!(crate::time::sleep(self.shutdown_grace));
        let mut expired = false;
        self.queue.borrow_mut().push_back(MAIN);
        self.drive(
            &mut || {
                if !expired {
                    main.start_poll();
                    let mut cx = Context::from_waker(waker);
                    expired = deadline.as_mut().poll(&mut cx).is_ready();
                }
                expired
            },
            &|| self.tasks.borrow().len() == 0,
        );
    }

    /// Hands the datagrams queued in this turn to the kernel (see
    /// [`crate::net::SendQueue`]) once no other task is runnable, or once
    /// they have waited a whole turn.
    /// The end of a turn's batch of tasks, when there is work for it: the
    /// tasks left for it first (their sends join the turn's), then the
    /// datagrams.
    #[inline(never)]
    fn end_turn(&self, tick: u32, poll_main: &mut dyn FnMut()) {
        if self.turn_end.get() & LATE_WAITING != 0 {
            // The bit stays set while they run, so that their sends wait
            // for one submission (see `send_now`) as the run queue's do.
            self.run_late(poll_main);
            self.turn_end.set(self.turn_end.get() & !LATE_WAITING);
        }
        if self.turn_end.get() & SENDS_WAITING != 0 {
            self.flush_sends(tick);
        }
        if self.turn_end.get() & WAKES_OWED != 0 {
            self.pass_on_wakes();
        }
    }

    /// A socket's wait list woke the task that had waited longest on it
    /// (`net::seats`), a task of this worker. The wake-up is that task's
    /// for one turn: if its future still has not polled the socket when a
    /// batch of tasks that had the task in it has ended, the wake-up goes
    /// on to the next future in line, so that a future that is kept and
    /// not polled holds up nobody behind it.
    pub(crate) fn wake_owed(&self, owed: crate::net::Owed) {
        // A replay polls what the recording names, whoever was woken.
        #[cfg(feature = "unstable-record")]
        if crate::record::replaying() {
            return;
        }
        self.owed.borrow_mut().wakes.push(owed);
        self.turn_end.set(self.turn_end.get() | WAKES_OWED);
        self.park_work.set(self.park_work.get() | PARK_OWED);
    }

    /// The end of a turn with wake-ups in `owed`: those whose tasks have
    /// run since are passed on where the future did not look. That is all
    /// of them when nothing is left to run, and otherwise those the last
    /// turn's end saw already: one given during this turn's batch, or
    /// between the last one and it, may be for a task the batch did not
    /// reach.
    #[inline(never)]
    fn pass_on_wakes(&self) {
        let mut due = {
            let mut owed = self.owed.borrow_mut();
            let due = if self.queue.borrow().is_empty() {
                owed.wakes.len()
            } else {
                owed.waited
            };
            let mut list = mem::take(&mut owed.spare);
            list.extend(owed.wakes.drain(..due));
            owed.waited = owed.wakes.len();
            if owed.wakes.is_empty() {
                self.turn_end.set(self.turn_end.get() & !WAKES_OWED);
                self.park_work.set(self.park_work.get() & !PARK_OWED);
            }
            list
        };
        // Outside the borrow: one that is passed on wakes a task, and the
        // list owes that wake-up in turn.
        for owed in due.drain(..) {
            owed.pass_on();
        }
        self.owed.borrow_mut().spare = due;
    }

    #[inline(never)]
    fn flush_sends(&self, tick: u32) {
        let wakers = {
            let mut q = self.sends.borrow_mut();
            if !q.due(tick, self.queue.borrow().is_empty()) {
                return;
            }
            self.turn_end.set(self.turn_end.get() & !SENDS_WAITING);
            // Behind what the ring holds, as with a send made at once.
            let mut driver = self.driver.borrow_mut();
            if driver.blocks_direct_send() {
                driver.submit_queued();
            }
            drop(driver);
            q.flush()
        };
        for waker in wakers {
            waker.wake();
        }
    }

    fn wake_shutdown_waiters(&self) {
        let waiters = self.shutdown_waiters.borrow_mut().take_all();
        for waker in waiters {
            wake(waker);
        }
        // An armed `time::Alarm` goes off at shutdown too.
        let alarms = self.timers.borrow().alarm_wakers();
        for waker in alarms {
            wake(waker);
        }
    }

    /// The event loop: run tasks → enter the kernel → fire timers → repeat.
    ///
    /// `poll_main` polls the main future and returns `true` once it is done.
    /// `idle` is checked after every batch of tasks and also ends the loop.
    fn drive(&self, poll_main: &mut dyn FnMut() -> bool, idle: &dyn Fn() -> bool) {
        #[cfg(feature = "unstable-record")]
        if crate::record::replaying() {
            return self.drive_replay(poll_main);
        }
        let mut done = false;
        let mut tick: u32 = 0;
        // Only io_uring reads its completions from memory; every other
        // driver asks the kernel for them.
        let asks_kernel = self.driver_kind != DriverKind::IoUring;
        loop {
            self.shared.counters.tick();
            self.close_deferred();
            self.drain_injected();
            tick = tick.wrapping_add(1);
            // A balanced job goes to a worker with nothing else to run, and
            // now and then to a busy one, so that jobs are not left waiting
            // while every worker stays busy.
            if self.queue.borrow().is_empty() || tick % 61 == 0 {
                self.take_balanced_job();
            }
            self.publish_load();
            let batch = if asks_kernel {
                self.queue.borrow().len()
            } else {
                0
            };
            self.run_tasks(&mut || done = poll_main());
            if self.publish_waiting.get() {
                self.publish_deferred();
            }
            if self.turn_end.get() != 0 {
                self.end_turn(tick, &mut || done = poll_main());
            }
            self.publish_load();
            if done || idle() {
                #[cfg(feature = "unstable-record")]
                crate::record::drive_end();
                break;
            }

            if !self.queue.borrow().is_empty() {
                // More tasks are runnable. On the other drivers, looking for
                // I/O costs a system call (`epoll_wait`, `kevent`,
                // `GetQueuedCompletionStatusEx`) however little is ready, so
                // with small batches (tasks handing work to each other) it
                // waits until IO_POLL_INTERVAL polls have run since the last
                // look, as Tokio does. io_uring reads its completions from
                // memory.
                if asks_kernel {
                    let polled = self.polled_since_io.get() + batch;
                    if polled < IO_POLL_INTERVAL {
                        self.polled_since_io.set(polled);
                        self.fire_timers();
                        continue;
                    }
                    self.polled_since_io.set(0);
                }
                // Just exchange work with the kernel.
                let graveyard = self.driver.borrow_mut().poll_busy();
                bury(graveyard);
                self.fire_timers();
                continue;
            }

            // With `spin_when_busy`, only while the worker's sleeps are
            // short: then waking it again soon would cost more than watching
            // for the work.
            if let Some(spin) = self.park_spin {
                if self.slept_briefly() {
                    // Hand queued submissions (responses!) to the kernel
                    // first, then watch for new work without giving up the CPU.
                    let graveyard = self.driver.borrow_mut().poll();
                    bury(graveyard);
                    self.fire_timers();
                    if !self.queue.borrow().is_empty() || self.spin_for_work(spin) {
                        continue;
                    }
                }
            }

            let mut wait = match self.timers.borrow().next_deadline_ns() {
                None => Park::Wait(None),
                Some(deadline) => {
                    // On the timers' own clock: no conversion to `Instant`.
                    let now = crate::observe::clock_ns();
                    if deadline <= now {
                        Park::Poll
                    } else {
                        Park::Wait(Some(Duration::from_nanos(deadline - now)))
                    }
                }
            };
            // Announce that we are going to sleep, then re-check for injected
            // work (see `WorkerShared::inject`) and balanced jobs (see
            // `RuntimeShared::push_job`): `prepare_park` ends with the fence.
            let mode = if (self.park_work.get() != 0 && self.before_park(&mut wait))
                || self.shared.bell.prepare_park()
                || self.rt.jobs_len.any()
            {
                Park::Poll
            } else {
                wait
            };
            // Time spent asleep, for `Handle::pulse`: two clock reads per
            // sleep, which costs a system call anyway. Said before the sleep
            // as well as after, so that a reader sees a sleep in progress.
            let sleeps = matches!(mode, Park::Wait(_));
            if sleeps {
                if self.rests_watched.get() {
                    self.note_rest();
                }
                self.shared.counters.sleeping();
            }
            let graveyard = self.driver.borrow_mut().park(mode);
            self.polled_since_io.set(0);
            self.shared.bell.unpark();
            if sleeps {
                // The reading that ends the sleep is the clock of the turn
                // that starts: the timers fire by it, with no second read.
                let now = self.shared.counters.woke();
                // Buffers of cancelled operations: dropped outside the
                // driver borrow.
                bury(graveyard);
                self.fire_timers_at(now);
            } else {
                bury(graveyard);
                self.fire_timers();
            }
        }
    }

    /// Whether `park_spin` spins before this sleep: always with
    /// [`Builder::spin_before_park`]; with [`Builder::spin_when_busy`], when
    /// the worker slept at most its duration between its last two bursts of
    /// work (or not at all, when the last spin found work). Read from the
    /// idle total the sleeps keep anyway, so that the sleep itself pays
    /// nothing for it.
    ///
    /// A wake that polls no task (a timer that fires a little before its
    /// task is due, a signal, a stray bell) does not end the gap: its sleeps
    /// add up, so that a worker idle for long does not take the short rest
    /// of such a sleep for a sign of busy times and spin.
    #[inline]
    fn slept_briefly(&self) -> bool {
        if self.spin_after_ns == u64::MAX {
            return true;
        }
        let polls = self.shared.counters.polls();
        if self.polls_at_park.replace(polls) == polls {
            // No task since the last look: the gap goes on.
            return false;
        }
        let idle = self.shared.counters.own_idle_ns();
        let last = self.idle_at_park.replace(idle);
        // `u64::MAX` before the first look: no sleep to judge by yet.
        last != u64::MAX && idle.wrapping_sub(last) <= self.spin_after_ns
    }

    /// Gives the memory that a burst of tasks freed back once the worker
    /// has been quiet for a second ([`release_free_memory`]): glibc keeps
    /// freed memory for reuse, so the connections of a burst that came and
    /// went would otherwise stay resident until the next one.
    ///
    /// Runs before a sleep while [`PARK_QUIET`] is set: once
    /// [`QUIET_TASKS`] tasks are done since the worker last looked (see
    /// [`note_done`](Self::note_done)). The worker then never sleeps
    /// longer than [`QUIET`], and at the end of each such second gives the
    /// memory back if it polled fewer than [`QUIET_POLLS`] tasks in it.
    /// After a busy second in which fewer than [`QUIET_TASKS`] tasks were
    /// done it stops looking until as many more are: a busy worker reuses
    /// what its tasks freed. A worker whose tasks live
    /// on (a fixed set of connections) never looks, and its sleeps pay
    /// nothing; one that looks pays a comparison on the turn's clock.
    #[inline(always)]
    fn quiet_wait(&self, wait: &mut Park) {
        // Not while recording: a replay has no clock to sleep by.
        #[cfg(feature = "unstable-record")]
        if crate::record::on() {
            return;
        }
        // The turn's clock (0 if the turn read none): a turn late at
        // worst, for a one-second window.
        let now = self.now_ns.get();
        if now >= self.quiet_at.get() {
            self.quiet_due(now);
        }
        // Woken within a second: a sleep that starts in the second looked
        // at ends after it. A worker that has just given the memory back
        // sleeps one second at most once more.
        match wait {
            Park::Wait(Some(d)) if *d <= QUIET => {}
            Park::Wait(_) => *wait = Park::Wait(Some(QUIET)),
            Park::Poll => {}
        }
    }

    /// The second [`quiet_wait`](Self::quiet_wait) looked at is over (or
    /// none was started): gives the memory back if it was quiet, else
    /// looks at the next one.
    #[cold]
    #[inline(never)]
    fn quiet_due(&self, now: u64) {
        let now = if now == 0 { self.clock_ns() } else { now };
        let polls = self.shared.counters.polls();
        let done = self.tasks_done.get();
        let look_on = if self.quiet_at.get() == 0 {
            true
        } else if polls.wrapping_sub(self.quiet_polls.get()) < QUIET_POLLS {
            // A quiet second: give the memory back. If the process did
            // less than a second ago (another worker's release), look
            // again at the next one.
            !release_free_memory()
        } else {
            // A busy second: look on while a burst of tasks is ending in
            // it. A worker that keeps busy otherwise reuses what its tasks
            // freed, and does not pay for looking for long.
            done.wrapping_sub(self.quiet_done.get()) >= QUIET_TASKS
        };
        if look_on {
            self.quiet_at
                .set(now.saturating_add(QUIET.as_nanos() as u64));
            self.quiet_polls.set(polls);
            self.quiet_done.set(done);
            return;
        }
        // Looks again once as many more tasks are done.
        self.quiet_from.set(done.wrapping_add(QUIET_TASKS));
        self.quiet_at.set(0);
        self.park_work.set(self.park_work.get() & !PARK_QUIET);
    }

    /// Counts a task that is done, and sets [`PARK_QUIET`] once
    /// [`QUIET_TASKS`] more are than when the worker last looked (see
    /// [`quiet_wait`](Self::quiet_wait)).
    #[inline(always)]
    pub(crate) fn note_done(&self) {
        let done = self.tasks_done.get().wrapping_add(1);
        self.tasks_done.set(done);
        if done == self.quiet_from.get() {
            self.park_work.set(self.park_work.get() | PARK_QUIET);
        }
    }

    /// The event loop of a replay (see [`crate::record`]): polls the tasks
    /// the recording names, in its order, instead of asking the kernel
    /// what is ready. Every operation they start completes from the
    /// recording.
    #[cfg(feature = "unstable-record")]
    #[cold]
    fn drive_replay(&self, poll_main: &mut dyn FnMut() -> bool) {
        use crate::record::Step;
        loop {
            // Descriptors and multishot operations given up: closed (or
            // forgotten) here as in the recorded loop, which records none
            // of it.
            self.close_deferred();
            match crate::record::step() {
                Step::Poll(id) => {
                    // Wake-ups decide nothing in a replay: the recording
                    // says which task runs next.
                    Self::clear_queue(&self.queue);
                    self.enqueue(id);
                    let before = crate::record::position();
                    self.run_tasks(&mut || {
                        poll_main();
                    });
                    if crate::record::position() == before {
                        crate::record::poll_missed(id);
                    }
                }
                Step::Turn => self.now.set((0, self.epoch.0)),
                Step::Clock(now) => self.now.set((REPLAYED, now)),
                // Never hurried while recording (see `before_park`).
                Step::Trim => self.trim_tables(false),
                Step::DriveEnd => break,
            }
        }
        Self::clear_queue(&self.queue);
    }

    /// Keeps [`PARK_PROBES`] in `park_work` in step with the probes left.
    fn note_probes(&self, left: usize) {
        let work = self.park_work.get() & !PARK_PROBES;
        self.park_work
            .set(if left == 0 { work } else { work | PARK_PROBES });
    }

    /// The driver holds what a dropped operation used, and the kernel is done
    /// with it: a turn frees it when it is over, but the next one may be a
    /// long sleep.
    pub(crate) fn empty_graveyard_before_sleep(&self) {
        self.park_work.set(self.park_work.get() | PARK_GRAVES);
    }

    /// The work of `park_work` before the event loop sleeps: tables to
    /// trim, memory to give back after a quiet second (which may shorten
    /// `wait`), then probes to arm. `true` if there is to be another turn
    /// first: a probe woke a task, or that turn frees something.
    #[inline(never)]
    fn before_park(&self, wait: &mut Park) -> bool {
        let work = self.park_work.get();
        if work & PARK_TRIM != 0 {
            // About to sleep for a while, or until woken: idle. Not while
            // recording: a replay trims where the recording did, with no
            // clock to hurry by, and must hand out the same task keys.
            let idle = match wait {
                Park::Wait(None) => true,
                Park::Wait(Some(d)) => *d >= IDLE_SLEEP,
                _ => false,
            };
            #[cfg(feature = "unstable-record")]
            let idle = idle && !crate::record::on();
            self.trim_tables(idle);
        }
        if work & PARK_QUIET != 0 {
            self.quiet_wait(wait);
        }
        if work & PARK_REST != 0 {
            self.rest_long_waits(wait);
        }
        self.park_work.set(self.park_work.get() & !PARK_GRAVES);
        let graves = work & PARK_GRAVES != 0 && self.driver.borrow().has_graveyard();
        // Wake-ups to pass on, with nothing left to run: the end of the
        // next turn does it, without a sleep before.
        (work & PARK_PROBES != 0 && self.fire_probes(true)) || work & PARK_OWED != 0 || graves
    }

    /// Lets the driver put receives at rest that have waited for long, and
    /// ends the sleep when it wants to look again.
    fn rest_long_waits(&self, wait: &mut Park) {
        // Not while recording: a replay has no clock to look by.
        #[cfg(feature = "unstable-record")]
        if crate::record::on() {
            return;
        }
        // The turn's clock: a turn late at worst, for waits of seconds.
        let now = self.clock_ns();
        let Some(due) = self.driver.borrow_mut().rest_long_waits(now) else {
            return;
        };
        let left = Duration::from_nanos(due.saturating_sub(now));
        match wait {
            Park::Wait(Some(d)) if *d <= left => {}
            Park::Wait(_) => *wait = Park::Wait(Some(left)),
            Park::Poll => {}
        }
    }

    /// Gives back the task table, run queue and timer table a burst of
    /// tasks or timers grew, once most of it is vacant (see [`Slab::trim`]).
    /// The queue is empty here: the event loop only sleeps with nothing to
    /// run. Clears [`PARK_TRIM`] once neither table is big any more.
    ///
    /// The trims back off by counting the sleeps that ask, which suits a
    /// busy worker; a worker that goes idle right after a burst sleeps
    /// rarely and would keep the burst's tables for minutes. So an `idle`
    /// sleep (long, or until woken) lets a due trim run at once, at most
    /// once per [`IDLE_TRIM_EVERY`].
    fn trim_tables(&self, idle: bool) {
        #[cfg(feature = "unstable-record")]
        crate::record::trim();
        if idle {
            let now = crate::observe::clock_ns();
            if now.saturating_sub(self.idle_trim_ns.get()) >= IDLE_TRIM_EVERY.as_nanos() as u64 {
                self.idle_trim_ns.set(now);
                self.tasks.borrow_mut().hurry_trim();
                self.timers.borrow_mut().hurry_trim();
            }
        }
        let mut tasks = self.tasks.borrow_mut();
        let slots = tasks.slots();
        let trimmed = tasks.trim_due() && tasks.trim();
        if trimmed {
            self.queue.borrow_mut().shrink_to(tasks.len());
        }
        // The table shrank: a burst of tasks has ended.
        let shrank = trimmed && tasks.slots() < slots;
        let armed = tasks.trim_armed();
        drop(tasks);
        let armed = self.timers.borrow_mut().trim() || armed;
        if !armed {
            self.park_work.set(self.park_work.get() & !PARK_TRIM);
        }
        if shrank {
            // What the burst left behind can go too (if no other release
            // ran within `TRIM_GAP`; this one is not tried again).
            release_free_memory();
        }
    }

    /// Whether this worker busy-polls before blocking (`spin_before_park`):
    /// only then are [`SpinProbe`]s watched.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))] // used by `ipc` only
    pub(crate) fn spins(&self) -> bool {
        self.spin.is_some()
    }

    /// Registers `probe`; `waker` is woken when it fires. Returns the id
    /// that [`remove_probe`](Self::remove_probe) takes.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))] // used by `ipc` only
    pub(crate) fn add_probe(&self, probe: Box<dyn SpinProbe>, waker: KeptWaker) -> u64 {
        let id = self.next_probe.get();
        self.next_probe.set(id.wrapping_add(1));
        self.probes.borrow_mut().push((id, probe, waker));
        self.park_work.set(self.park_work.get() | PARK_PROBES);
        id
    }

    /// Removes the probe `id` if it has not fired: its task stopped
    /// waiting for it (woken for another reason, or cancelled).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))] // used by `ipc` only
    pub(crate) fn remove_probe(&self, id: u64) {
        let mut probes = self.probes.borrow_mut();
        if let Some(i) = probes.iter().position(|(p, _, _)| *p == id) {
            let removed = probes.swap_remove(i);
            self.note_probes(probes.len());
            drop(probes);
            // The probe and waker are dropped outside the borrow.
            drop(removed);
        }
    }

    /// Holds `p` until the end of this turn (see [`Publish`]).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))] // used by `ipc` only
    pub(crate) fn defer_publish(&self, p: Rc<dyn Publish>) {
        self.publishers.borrow_mut().push(p);
        self.publish_waiting.set(true);
    }

    /// Publishes what is held back now: a task about to busy-wait for an
    /// answer must not hold back its own question.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))] // used by `ipc` only
    pub(crate) fn publish_now(&self) {
        if self.publish_waiting.get() {
            self.publish_deferred();
        }
    }

    fn publish_deferred(&self) {
        self.publish_waiting.set(false);
        // `publish` stores and may write an eventfd; it never reaches back
        // into the worker, so the list stays borrowed (and keeps its room).
        for p in self.publishers.borrow_mut().drain(..) {
            p.publish();
        }
    }

    /// Wakes the tasks of the probes that are ready (`arm`: after arming
    /// each one, before blocking; every probe is removed then) and removes
    /// them. `true` if any task was woken.
    fn fire_probes(&self, arm: bool) -> bool {
        let mut fired = Vec::new();
        {
            let mut probes = self.probes.borrow_mut();
            let mut i = 0;
            while i < probes.len() {
                let (_, probe, _) = &probes[i];
                // An armed probe's task is woken whatever `arm` found: it
                // now waits through the kernel, which it sets up when polled.
                if arm || probe.ready() {
                    if arm {
                        probe.arm();
                    }
                    let (_, _, waker) = probes.swap_remove(i);
                    fired.push(waker);
                } else {
                    i += 1;
                }
            }
            self.note_probes(probes.len());
        }
        let any = !fired.is_empty();
        for waker in fired {
            waker.wake();
        }
        any
    }

    /// Hands a descriptor that was given up while the driver was borrowed to
    /// the driver at the next turn of the event loop. The epoll driver must
    /// forget a descriptor before its number can be reused, so it is never
    /// closed behind the driver's back.
    pub(crate) fn defer_close(&self, fd: sys::RawFile) {
        self.deferred.borrow_mut().closes.push(fd);
        self.deferred_waiting.set(true);
    }

    /// [`defer_close`](Self::defer_close) for a file handle that is closed
    /// on a blocking thread (see `Driver::close_file`).
    #[cfg(windows)]
    pub(crate) fn defer_close_file(&self, fd: sys::RawFile) {
        self.deferred.borrow_mut().file_closes.push(fd);
        self.deferred_waiting.set(true);
    }

    /// [`defer_close`](Self::defer_close) for a socket.
    pub(crate) fn defer_close_sock(&self, sock: sys::RawSock) {
        #[cfg(unix)]
        self.defer_close(sock);
        #[cfg(windows)]
        {
            self.deferred.borrow_mut().sock_closes.push(sock);
            self.deferred_waiting.set(true);
        }
    }

    /// Drops the multishot operation `key`, whose owner went away while the
    /// driver was borrowed, at the next turn of the event loop. Before the
    /// deferred closes, since the operation holds a reference to its socket.
    pub(crate) fn defer_drop_multi(&self, key: usize) {
        self.deferred.borrow_mut().multis.push(key);
        self.deferred_waiting.set(true);
    }

    /// Cancels the single-shot operation `key`, whose future was dropped
    /// while the driver was borrowed, at the next turn of the event loop;
    /// see [`Driver::cancel_op`].
    pub(crate) fn defer_cancel(
        &self,
        key: usize,
        data: Option<Box<dyn Any>>,
        result_is_fd: bool,
        finish: bool,
    ) {
        self.deferred
            .borrow_mut()
            .cancels
            .push((key, data, result_is_fd, finish));
        self.deferred_waiting.set(true);
    }

    /// Where the main future was started.
    pub(crate) fn main_location(&self) -> Location {
        self.main_location.get()
    }

    pub(crate) fn driver_kind(&self) -> DriverKind {
        self.driver_kind
    }

    pub(crate) fn is_draining(&self) -> bool {
        self.draining.get()
    }

    /// Operations the driver tracks, and armed timers.
    pub(crate) fn io_and_timers(&self) -> (usize, usize) {
        let io = self
            .driver
            .try_borrow()
            .map(|d| d.tracked_ops())
            .unwrap_or(0);
        (io, self.timers.borrow().len())
    }

    /// Hands the driver what was given up while it was borrowed. Checked
    /// on every turn, and almost always empty: the test is inline and the
    /// work out of line.
    #[inline]
    fn close_deferred(&self) {
        if self.deferred_waiting.get() {
            self.close_deferred_now();
        }
    }

    #[inline(never)]
    fn close_deferred_now(&self) {
        // Cleared first: what the driver's work below defers again sets it.
        self.deferred_waiting.set(false);
        if self.deferred.borrow().is_empty() {
            return;
        }
        let deferred = mem::take(&mut *self.deferred.borrow_mut());
        let mut driver = self.driver.borrow_mut();
        for key in deferred.multis {
            driver.drop_multi(key);
        }
        for (key, data, result_is_fd, finish) in deferred.cancels {
            driver.cancel_op(key, data, result_is_fd, finish);
        }
        for fd in deferred.closes {
            driver.close_fd(fd);
        }
        #[cfg(windows)]
        for fd in deferred.file_closes {
            driver.close_file(fd);
        }
        #[cfg(windows)]
        for sock in deferred.sock_closes {
            driver.close_sock(sock);
        }
        // What the cancellations freed (a budget's I/O slot may be among
        // it, and wake a task): dropped outside the driver, before the
        // worker sleeps.
        let graveyard = driver.take_graveyard();
        drop(driver);
        graveyard.into_iter().for_each(drop_quietly);
    }

    /// Publishes how busy this worker is (see [`Load`]): two relaxed stores
    /// to a cache line only this thread writes.
    fn publish_load(&self) {
        let load = &self.shared.load;
        load.queued
            .store(self.queue.borrow().len(), Ordering::Relaxed);
        load.tasks
            .store(self.tasks.borrow().len(), Ordering::Relaxed);
    }

    /// With no task to run, before a sleep or a spin: counts a rest
    /// (`observe::rests`) if the driver has nothing either, not even what
    /// the kernel holds back (io_uring's deferred task work, a readiness
    /// driver's events not yet asked for). What it finds is kept for the
    /// park that follows.
    #[cold]
    #[inline(never)]
    fn note_rest(&self) {
        if !self.driver.borrow_mut().has_completions() {
            self.shared.counters.rested();
        }
    }

    /// What `park_work` asks of a worker that spins: wake-ups to pass on
    /// end the spin (the end of the next turn passes them on), and due
    /// probes are fired. `true` if there is something to do now.
    #[cold]
    #[inline(never)]
    fn park_work_while_spinning(&self) -> bool {
        let work = self.park_work.get();
        work & PARK_OWED != 0 || (work & PARK_PROBES != 0 && self.fire_probes(false))
    }

    /// Busy-polls for up to `spin`. Returns `true` as soon as there is
    /// something to do: a completion, a cross-thread wake-up, a due timer,
    /// or a wake-up to pass on.
    fn spin_for_work(&self, spin: Duration) -> bool {
        /// Says the worker stopped spinning, on every way out.
        struct Spinning<'a>(&'a observe::Counters);
        impl Drop for Spinning<'_> {
            fn drop(&mut self) {
                self.0.set_spinning(false);
            }
        }
        self.shared.counters.set_spinning(true);
        let _spinning = Spinning(&self.shared.counters);
        if self.rests_watched.get() {
            self.note_rest();
        }
        let start = Instant::now();
        let deadline = match self.timers.borrow().next_deadline() {
            Some(timer) => timer.min(start + spin),
            None => start + spin,
        };
        // Spinning uses the CPU but is not work: balanced listeners that go
        // by CPU time take it off the thread's CPU time when they tell how
        // busy a worker is, and giong-http's overload control counts it as
        // idle (`observe::idle_time`). It is counted at every clock read, so
        // that a long spin shows while it lasts.
        let mut counted = start;
        loop {
            // Reading the clock costs about as much as the checks, so look at
            // the ring many times per clock read.
            for _ in 0..64 {
                if self.shared.bell.peek()
                    || self.rt.jobs_len.any()
                    || self.driver.borrow_mut().has_completions()
                    || (self.park_work.get() & (PARK_PROBES | PARK_OWED) != 0
                        && self.park_work_while_spinning())
                {
                    self.shared.counters.spun(counted.elapsed());
                    return true;
                }
                std::hint::spin_loop();
            }
            let now = Instant::now();
            self.shared.counters.spun(now - counted);
            counted = now;
            if now >= deadline {
                // A due timer is work; an expired spin budget is not.
                return self
                    .timers
                    .borrow()
                    .next_deadline()
                    .is_some_and(|timer| timer <= Instant::now());
            }
        }
    }

    /// Starts one queued balanced job on this worker, if there is one.
    fn take_balanced_job(&self) {
        if let Some(job) = self.rt.take_job() {
            #[cfg(feature = "unstable-record")]
            crate::record::foreign(crate::record::FOREIGN_JOB);
            // Like an injected job: a panic building the future must not
            // take the worker down.
            quietly(job);
        }
    }

    fn drain_injected(&self) {
        if !self.shared.bell.take() {
            return;
        }
        // Swap buffers rather than take one: the injector keeps the drained
        // buffer's capacity for the next pushes.
        let mut items = self.injected.take();
        mem::swap(&mut items, &mut *lock(&self.shared.injector));
        for item in items.drain(..) {
            match item {
                // By its slot, which is all another thread may know of a
                // task: the table says whether the task is still there, and
                // where its block is.
                Inject::Wake(id) => self.enqueue(id),
                // A panic while building the future is treated like a panic in
                // a task: it must not take the worker down.
                Inject::Run(f) => {
                    #[cfg(feature = "unstable-record")]
                    crate::record::foreign(crate::record::FOREIGN_RUN);
                    self.rt.received(self.index);
                    quietly(f);
                }
                Inject::Shutdown => self.wake_shutdown_waiters(),
                Inject::Poke => {}
                Inject::Owed(owed) => self.wake_owed(owed),
            }
        }
        // A burst's buffer is not kept: it would hold its memory for good.
        if items.capacity() <= INJECTED_KEPT {
            self.injected.set(items);
        }
    }

    /// The current time, read at most once per turn of the event loop: the
    /// first timer polled in a turn reads the clock and the others reuse it.
    pub(crate) fn clock(&self) -> Instant {
        #[cfg(feature = "unstable-record")]
        if crate::record::replaying() {
            return self.replayed_clock();
        }
        let ns = self.clock_ns();
        match self.now.get() {
            (seen, now) if seen == ns => now,
            _ => self.instant_at(ns),
        }
    }

    /// `ns`, the clock of the turn, as an `Instant`, kept for the next
    /// [`clock`](Self::clock) of the turn. The same clock, counted from
    /// where the timer wheel started, so never later than the reading
    /// itself (see `Timers::start_ns`).
    #[inline(never)]
    fn instant_at(&self, ns: u64) -> Instant {
        let (start, start_ns) = self.epoch;
        let now = start + Duration::from_nanos(ns.saturating_sub(start_ns));
        // What the program sees: a replay hands it back (`replayed_clock`).
        #[cfg(feature = "unstable-record")]
        crate::record::clock_seen(now);
        self.now.set((ns, now));
        now
    }

    /// [`clock`](Self::clock) in a replay: the turn's time as recorded. A
    /// turn of the replay (see `drive_replay`) forgets it, as a turn of the
    /// recorded loop did, and the next reading takes the recorded one.
    #[cfg(feature = "unstable-record")]
    #[cold]
    fn replayed_clock(&self) -> Instant {
        match self.now.get() {
            (REPLAYED, now) => now,
            _ => {
                let now = crate::record::now();
                self.now.set((REPLAYED, now));
                now
            }
        }
    }

    /// The clock of this turn on [`clock_ns`](crate::observe::clock_ns),
    /// read at most once per turn, as [`clock`](Self::clock).
    fn clock_ns(&self) -> u64 {
        match self.now_ns.get() {
            0 => {
                let now = crate::observe::clock_ns();
                self.now_ns.set(now);
                now
            }
            now => now,
        }
    }

    /// `true` once a [`ShutdownSignal`] polled on this worker resolves: the
    /// runtime is shutting down, or the worker is draining its tasks.
    pub(crate) fn shutting_down(&self) -> bool {
        let down = self.rt.shutdown.load(Ordering::SeqCst) || self.draining.get();
        #[cfg(feature = "unstable-record")]
        let down = crate::record::flag(crate::record::FLAG_SHUTDOWN, down);
        down
    }

    /// Reads the clock again and keeps the new time for the rest of the turn.
    /// A real `Instant::now`, not one made from a nanosecond reading: a
    /// deadline taken from `Instant::now` earlier in the turn (a zero
    /// timeout) must have passed by it, and a made one lags the real time by
    /// the moment between the wheel's two start readings. The timers keep
    /// firing by the turn's nanosecond reading, which is no later.
    pub(crate) fn refresh_clock(&self) -> Instant {
        #[cfg(feature = "unstable-record")]
        if crate::record::replaying() {
            let now = crate::record::now();
            self.now.set((REPLAYED, now));
            return now;
        }
        let ns = self.clock_ns();
        let now = crate::record::now();
        self.now.set((ns, now));
        now
    }

    /// Wakes the tasks whose timers expired. Called on every turn, usually
    /// with no timer armed: the test is inline and the work out of line.
    #[inline]
    fn fire_timers(&self) {
        #[cfg(feature = "unstable-record")]
        crate::record::turn();
        // Time has passed in the kernel: the next read is a fresh one.
        self.now_ns.set(0);
        if self.timers.borrow().len() != 0 {
            self.fire_timers_now();
        }
    }

    /// [`fire_timers`](Self::fire_timers) with the clock already read for
    /// the new turn: `now`, on [`clock_ns`](crate::observe::clock_ns).
    #[inline]
    fn fire_timers_at(&self, now: u64) {
        #[cfg(feature = "unstable-record")]
        crate::record::turn();
        self.now_ns.set(now);
        if self.timers.borrow().len() != 0 {
            self.fire_timers_now();
        }
    }

    /// With a timer armed: a turn that ends before the wheel's next check
    /// time (nearly every turn while the armed timers are a connection's
    /// deadlines, seconds away) returns after one comparison.
    #[inline(never)]
    fn fire_timers_now(&self) {
        let now = self.clock_ns();
        let expired = {
            let mut timers = self.timers.borrow_mut();
            if !timers.may_expire(now) {
                return;
            }
            timers.expired_ns(now)
        };
        for waker in expired {
            wake(waker);
        }
    }

    fn teardown(self: &Rc<Self>) {
        // 0. The recording ends here; a replay answers what is left
        //    without reading it.
        #[cfg(feature = "unstable-record")]
        crate::record::finish();
        // 1. Stop accepting cross-thread work.
        self.shared.close();
        // A waker that is called or dropped here, or a buffer that is dropped,
        // may be the last to own more I/O, and may spawn: again, then, until
        // none does.
        loop {
            // 2. Drop every task while the worker is still reachable, so that
            //    their I/O futures can hand in-flight buffers over to the
            //    driver.
            self.drop_all_tasks();
            let timers = self.timers.borrow_mut().clear();
            timers.into_iter().for_each(drop_quietly);
            let waiters = self.shutdown_waiters.borrow_mut().take_all();
            waiters.into_iter().for_each(drop_quietly);
            // 3. Cancel all I/O and wait until the kernel has let go of our
            //    memory.
            self.close_deferred();
            let (quiesced, graveyard) = {
                let mut driver = self.driver.borrow_mut();
                let quiesced = driver.shutdown();
                (quiesced, driver.take_graveyard())
            };
            if !quiesced {
                // The kernel may still write into our buffers: leak them (and
                // the ring) rather than risk a use-after-free.
                mem::forget(graveyard);
                mem::forget(self.clone());
                break;
            }
            let last = graveyard.is_empty()
                && !self.deferred_waiting.get()
                && self.tasks.borrow().len() == 0;
            graveyard.into_iter().for_each(drop_quietly);
            if last {
                break;
            }
        }
        // 4. Detach from the thread.
        #[cfg(feature = "unstable-record")]
        crate::record::close();
        let _ = WORKER.try_with(|w| w.borrow_mut().take());
        let _ = CURRENT_UID.try_with(|c| c.set(0));
        observe::waits::set_worker(0);
        #[cfg(target_os = "linux")]
        let _ = NONBLOCKING_SOCKETS.try_with(|c| c.set(false));
    }
}

// --------------------------------------------------------------------- builder

/// Configures and starts a runtime.
///
/// ```no_run
/// giong::Builder::new()
///     .workers(4)
///     .shutdown_on_signals(true)
///     .build()?
///     .run(|worker| async move {
///         println!("worker {worker} is up");
///         giong::shutdown_signal().await;
///     })?;
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Clone, Debug)]
pub struct Builder {
    workers: Option<usize>,
    driver: Option<DriverKind>,
    /// `None`: pin unless a CPU quota gives the process fewer CPUs than its
    /// affinity mask (see [`Builder::pin_cores`]).
    pin_cores: Option<bool>,
    ring_entries: u32,
    buf_count: u16,
    buf_size: usize,
    signals: bool,
    spin: Option<Duration>,
    spin_busy: Option<Duration>,
    send_delay: Option<Duration>,
    short_first: bool,
    /// `None`: off, unless the `GIONG_LIFO_SLOT` test hook turns it on (see
    /// [`Builder::lifo_slot`]).
    lifo_slot: Option<bool>,
    shutdown_grace: Duration,
    max_blocking_threads: usize,
    /// `None`: the CPU budget (see [`Builder::compute_threads`]).
    compute_threads: Option<usize>,
    /// `None`: four per compute thread.
    compute_backlog: Option<usize>,
    open_files: bool,
    precise_timers: bool,
    recv_bundles: bool,
    by_cpu_time: bool,
    /// `Duration::ZERO`: no hang guard.
    hang_guard: Duration,
    /// See [`Builder::wait_guard`]; zero without one.
    wait_guard: Duration,
    /// `None`: no memory limit; `Some(0)`: the cgroup's.
    memory_limit: Option<u64>,
    sandbox: Option<crate::sandbox::Sandbox>,
    #[cfg(feature = "unstable-grants")]
    effects: Option<crate::grant::Grant>,
    #[cfg(feature = "unstable-record")]
    record: Option<RecordChoice>,
    /// Makes this worker panic before it reports that it started. A field
    /// of the builder, not a static, so that the runtimes of other tests
    /// running at the same time are not touched.
    #[cfg(test)]
    panic_on_start: Option<usize>,
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

impl Builder {
    /// A builder with the default configuration: one worker per CPU the
    /// process may use, each pinned to its own core where the process has
    /// those CPUs to itself (see [`workers`](Self::workers) and
    /// [`pin_cores`](Self::pin_cores)).
    pub fn new() -> Self {
        Self {
            workers: None,
            driver: None,
            pin_cores: None,
            ring_entries: 1024,
            buf_count: 512,
            buf_size: 16 * 1024,
            signals: false,
            spin: None,
            spin_busy: None,
            send_delay: None,
            short_first: false,
            lifo_slot: None,
            shutdown_grace: Duration::ZERO,
            max_blocking_threads: crate::lane::DEFAULT_MAX_BLOCKING,
            compute_threads: None,
            compute_backlog: None,
            open_files: true,
            precise_timers: false,
            recv_bundles: false,
            by_cpu_time: false,
            hang_guard: Duration::ZERO,
            wait_guard: Duration::ZERO,
            memory_limit: None,
            sandbox: None,
            #[cfg(feature = "unstable-grants")]
            effects: None,
            #[cfg(feature = "unstable-record")]
            record: None,
            #[cfg(test)]
            panic_on_start: None,
        }
    }

    /// Number of worker threads.
    ///
    /// Defaults to the number of CPUs the process may use: the CPUs it may run
    /// on (its affinity mask, as `taskset` or a cpuset sets it), or fewer when
    /// a CPU quota allows less (a container's CPU limit: `cpu.max` in cgroup
    /// v2, `cpu.cfs_quota_us` in v1), rounded down and at least one. A
    /// Kubernetes pod with `limits.cpu: 2` on a 64-core node gets 2 workers,
    /// not 64 that the quota would throttle. This is
    /// [`std::thread::available_parallelism`], never more than the affinity
    /// mask allows.
    pub fn workers(mut self, n: usize) -> Self {
        self.workers = Some(n.max(1));
        self
    }

    /// The I/O driver every worker uses. By default giong uses io_uring where
    /// the kernel allows it and falls back to epoll where it does not: in a
    /// Docker container with the default seccomp profile, under gVisor, with
    /// the `kernel.io_uring_disabled` sysctl set, or on a kernel older than
    /// 6.0. [`driver_kind`](crate::driver_kind) tells which one a worker got.
    ///
    /// Name a driver to take that choice away: with
    /// [`DriverKind::IoUring`] the runtime fails to start where io_uring is
    /// not available (`GIONG-E0001`) instead of running on epoll; with
    /// [`DriverKind::Epoll`] it never uses io_uring.
    ///
    /// When no driver is named here, the `GIONG_DRIVER` environment variable
    /// can name one (`io_uring` or `epoll` on Linux, `kqueue` on macOS, `iocp`
    /// on Windows), so that a deployment can choose without a rebuild. Any
    /// other value makes [`build`](Self::build) fail with `GIONG-E0004`.
    ///
    /// A driver this operating system does not have, named either way, makes
    /// `build` fail too: io_uring with `GIONG-E0001`, the others with
    /// `GIONG-E0004`.
    ///
    /// ```no_run
    /// let rt = giong::Builder::new().driver(giong::DriverKind::Epoll).build()?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn driver(mut self, kind: DriverKind) -> Self {
        self.driver = Some(kind);
        self
    }

    /// Pin each worker thread to one CPU of the process's affinity mask, in
    /// order.
    ///
    /// By default workers are pinned, unless a CPU quota gives the process
    /// fewer CPUs than its affinity mask (most containers with a CPU limit):
    /// the process then shares those CPUs with others, and pinning would put
    /// every worker on the lowest-numbered ones, so the workers are left to
    /// the kernel's scheduler. `pin_cores(true)` pins them anyway, and
    /// `pin_cores(false)` never pins.
    ///
    /// giong's own threads (the [`spawn_blocking`](crate::spawn_blocking)
    /// pool and the blocking pool behind file operations, the accept, signal
    /// and recording threads) run on every CPU of the mask, even when a
    /// worker starts them. That mask is read once, by the first runtime in
    /// the process that pins: a later runtime built under a different mask
    /// sends its helper threads to the first one's CPUs. A thread a task starts itself with
    /// [`std::thread::spawn`] inherits its worker's one CPU, as any Linux or
    /// Windows thread inherits the CPUs of the thread that starts it: start
    /// it from `main`, or use `spawn_blocking`.
    pub fn pin_cores(mut self, pin: bool) -> Self {
        self.pin_cores = Some(pin);
        self
    }

    /// Size of each worker's io_uring submission queue (default: 1024).
    pub fn ring_entries(mut self, entries: u32) -> Self {
        self.ring_entries = entries.clamp(8, 32768).next_power_of_two();
        self
    }

    /// Per-worker receive buffer pool: `count` buffers (rounded up to a power
    /// of two, at most 32768) of `size` bytes each. Default: 512 × 16 KiB.
    ///
    /// Each receive brings at most one buffer's worth, so the size sets how
    /// many receives a bulk transfer takes: at 16 KiB, giong's own `recv`
    /// spends about 12% less CPU per byte than at 8 KiB (`bench/compat.sh`).
    ///
    /// The pool only needs to cover the connections that receive data within
    /// one turn of the event loop; when it runs short, giong moves data that
    /// nobody has read yet to the heap instead of failing. Buffers the
    /// application holds ([`RecvBuf`](crate::buf::RecvBuf)s it keeps) are not
    /// copied: while they are all held, receives on the worker wait for one
    /// to come back.
    ///
    /// `count` is an upper bound, not what a worker uses. The memory is
    /// reserved, not touched; free buffers are reused most recent first, and
    /// with io_uring a worker lends the kernel 16 of them at first and twice
    /// as many each time a turn of the event loop takes most of those. A
    /// worker serving a few connections touches a few buffers.
    ///
    /// On Linux 6.12 and newer, stream receives fill these buffers piece by
    /// piece ([`IoUringFeature::PackedBuffers`](crate::IoUringFeature::PackedBuffers)):
    /// a hundred connections that each send a short request share one or two
    /// buffers instead of taking one each. A buffer is free again once every
    /// [`RecvBuf`](crate::buf::RecvBuf) cut from it has been dropped.
    pub fn recv_buffers(mut self, count: usize, size: usize) -> Self {
        self.buf_count = count.clamp(1, 32768).next_power_of_two() as u16;
        self.buf_size = size.max(64);
        self
    }

    /// Busy-poll for up to `duration` before a worker goes to sleep in the
    /// kernel (default: never).
    ///
    /// A sleeping worker has to be woken by an interrupt and rescheduled
    /// before it can react, which costs tens of microseconds — more inside a
    /// virtual machine. While spinning, the worker notices new completions
    /// within nanoseconds. This trades CPU for latency: a spinning worker
    /// keeps its core busy even when there is nothing to do, so use it for
    /// latency-sensitive services on dedicated cores, with a duration on the
    /// order of the gaps between requests (tens to hundreds of microseconds).
    /// A duration longer than a century (`Duration::MAX`) counts as a
    /// century: spin for as long as there is no work.
    pub fn spin_before_park(mut self, duration: Duration) -> Self {
        let duration = duration.min(Duration::from_secs(100 * 365 * 24 * 3600));
        self.spin = (!duration.is_zero()).then_some(duration);
        self
    }

    /// Busy-poll for up to `duration` before a worker goes to sleep, but only
    /// while its sleeps are short: when it slept less than `duration` between
    /// its last two bursts of work (default: never). Wakes that find no task
    /// to poll do not count as work.
    ///
    /// Waking a sleeping worker costs the CPU that wakes it, not only the
    /// worker: the thread that completed the I/O (a NIC interrupt, or a
    /// client on the same machine) pays for the reschedule and the
    /// interrupt to the worker's core, which inside a virtual machine is an
    /// exit to the hypervisor. A busy worker that sleeps between bursts a
    /// few microseconds apart pays that on every burst. With this on, such a
    /// worker watches for the next burst instead, while an idle one, whose
    /// sleeps are long, still sleeps at once and costs nothing.
    ///
    /// The trade: under heavy load the worker's core stays busy through
    /// gaps shorter than `duration`, so it shows more CPU time than the work
    /// takes. Measured on a 4-vCPU Arm Neoverse-N2 runner with wrk on two
    /// cores and the server on two, 100 pipelined connections: 2.70M req/s
    /// with 50 us against 2.60M without (Tokio 2.69M), the server at 189%
    /// CPU against 140% (bench/results/latency-options). With
    /// [`spin_before_park`](Self::spin_before_park), which always spins,
    /// this has no effect.
    pub fn spin_when_busy(mut self, duration: Duration) -> Self {
        let duration = duration.min(Duration::from_secs(1));
        self.spin_busy = (!duration.is_zero()).then_some(duration);
        self
    }

    /// Poll the tasks whose recent polls were short before those whose
    /// polls were long, in each turn of a worker (default: `false`, every
    /// task in the order it was woken).
    ///
    /// A worker polls every task that was ready when its turn began. A task
    /// that takes 50 us or more of CPU per poll (a CPU-heavy handler, a
    /// large body to compress or encrypt) delays every short request queued
    /// behind it in the turn. With this on, a worker keeps a decaying
    /// measure of each task's recent poll time and leaves the tasks above
    /// 50 us to the end of the turn, as least-attained-service scheduling
    /// does: short requests are answered first, and long ones still run in
    /// the same turn, so none starves. New tasks count as short.
    ///
    /// The trade: two reads of a cycle counter per poll, and long tasks
    /// finish later when short ones keep arriving. Linux only; elsewhere
    /// this is ignored.
    pub fn short_polls_first(mut self, on: bool) -> Self {
        self.short_first = on;
        self
    }

    /// Poll a task right after the task that woke it, instead of at the
    /// back of the run queue (default: `false`, every task in the order it
    /// was woken).
    ///
    /// A worker polls every task that was ready when its turn began; a task
    /// woken meanwhile waits behind every task already queued, for the next
    /// turn. With this on, when a poll wakes (or spawns) exactly one other
    /// task on its own worker, that task is polled at once, while what it
    /// needs is still in the core's caches, as with Tokio's LIFO slot. A
    /// request handed from one task to another (a channel, a pool's
    /// connection) and its answer then go through within one turn, however
    /// long the run queue is.
    ///
    /// Use it for request/response-heavy services whose workers have long
    /// run queues. Measured in instructions per operation on io_uring
    /// (`bench/instr`, bench/results/lifo-slot): a round trip between two
    /// tasks over channels while 64 other tasks are runnable, 68% fewer;
    /// the same round trip with nothing else runnable, 11% fewer; a
    /// Redis `GET` through giong-redis, 3.6% fewer.
    ///
    /// A poll that wakes or spawns several tasks (a fan-out: an HTTP/2
    /// connection waking its streams, a loop spawning a batch) leaves them
    /// all in the order they were woken, as without the slot, and until the
    /// last of them has been polled, what they wake waits its turn too.
    /// Such tasks often all feed one task that gathers their work (a
    /// connection's writer, a group commit, giong-postgres's `batch_reads`),
    /// which then finds all of it in one poll, as without the slot: ten
    /// HTTP/2 requests at once on one connection cost 0.5% more
    /// instructions with the slot, and tasks spawned together start in the
    /// order they were spawned. A worker that only ever has one task to run
    /// pays for the look after each poll: `yield_now` in a loop, 21% more; a
    /// TCP echo, 3% more; HTTP/1.1, 2% more. It changes the order tasks run
    /// in, and a task woken alone can run before tasks that were woken
    /// earlier by other polls.
    ///
    /// How it works: after each poll the worker looks at the tasks that
    /// poll queued; if it is one task, other than the one that was polled,
    /// it polls it at once, at most three times in a row; after the third,
    /// what the poll woke waits at the back of the run queue, so two tasks
    /// that keep waking each other cannot keep the worker from its other
    /// tasks, its timers or its I/O. A task that wakes itself
    /// ([`yield_now`](crate::yield_now)) goes to the back of the queue, as
    /// without this, and does not count, so a task that wakes one other and
    /// itself hands the slot to that one. What a task wakes in its last
    /// poll goes to the back as well: most often a task joining it, which
    /// may be waiting for more (a loop over `JoinHandle`s), and finds them
    /// done in one poll at the back of the queue rather than being polled
    /// once per task. Wake-ups from other threads, from I/O and from timers
    /// arrive between batches of tasks and are not affected. Each poll from
    /// the slot is a poll like any other: it gets its own budget of
    /// immediate operations, and the [hang guard](Self::hang_guard) and
    /// profiles see it. With [`short_polls_first`](Self::short_polls_first),
    /// which orders each turn by the tasks' recent poll time, and while a
    /// recording is made or replayed, the slot is not used. Off, it costs
    /// nothing.
    pub fn lifo_slot(mut self, on: bool) -> Self {
        self.lifo_slot = Some(on);
        self
    }

    /// With io_uring, while a worker runs tasks that each take 50 us or
    /// more of CPU, hand the I/O they queued (their responses) to the kernel
    /// as soon as `duration` has passed since it last went, instead of at
    /// the end of the worker's turn (default: off, at the end of the turn).
    ///
    /// A worker polls every task that was ready when its turn began, and
    /// what they queue reaches the kernel together at the turn's end, in
    /// one system call. With CPU-heavy handlers a turn can take
    /// milliseconds, so a response made early in it waits for every task
    /// after it, by how much depending on where in the turn it fell: that
    /// spread shows in the tail latency. With this on, a response waits
    /// behind CPU-heavy tasks for about `duration` plus one task at most.
    /// Turns of short polls (I/O-bound requests) are not changed.
    ///
    /// The trade: one more system call each `duration` during such turns,
    /// and the peer is woken more often (on one machine, the client's wake
    /// is paid by the server's core). Measured with wrk on its own cores,
    /// 50 connections on `/compute?n=25` (about 150 us of CPU each) on a
    /// 4-vCPU Arm Neoverse-N2 runner, 250 us: p99 8.72 ms against 10.16
    /// without (Tokio 8.83), and 0.5% fewer requests per second (2.7% on an
    /// Intel Xeon 6975P runner)
    /// (bench/results/latency-options). Epoll and kqueue send at once
    /// already, and ignore this. Zero turns it off; longer than a second
    /// counts as a second.
    pub fn max_send_delay(mut self, duration: Duration) -> Self {
        let duration = duration.min(Duration::from_secs(1));
        self.send_delay = (!duration.is_zero()).then_some(duration);
        self
    }

    /// Wake short timed waits on time on macOS (default: `false`).
    ///
    /// macOS adds timer slack to a wait's time limit, to batch wake-ups and
    /// save power: a 2 ms sleep takes 2 to 4 ms. With this on, a wait of up
    /// to 100 ms is timed with a kernel timer marked critical, which fires
    /// on time; longer waits keep the limit, whose slack is under 1% of
    /// them. The cost, measured on the CI runners with a task that sleeps
    /// 2 ms in a loop: about a third more CPU time (7.05 against 5.28 ms
    /// per second), more interrupt wake-ups (411 against 348 per second)
    /// and a higher Energy Impact (2.77 against 2.08). Turn it on where
    /// the latency of short sleeps and timeouts matters more than battery.
    /// Linux and Windows time their waits without this slack, and ignore
    /// the option.
    pub fn precise_timers(mut self, enable: bool) -> Self {
        self.precise_timers = enable;
        self
    }

    /// Let stream receives take several pool buffers in one completion
    /// where the kernel can (default: `false`):
    /// [`IoUringFeature::RecvBundles`](crate::IoUringFeature::RecvBundles),
    /// io_uring on Linux 6.18 and newer with packed buffers. A stream
    /// that brings more than one buffer's worth at a time then costs
    /// one pass through the socket and one completion instead of one
    /// per buffer; `recv` still hands out one buffer at a time, and
    /// `recv_into` stops the bundle so that a large body goes straight
    /// into its buffer. Measured on a cloud VM (`bench/pipelines`,
    /// `bench/results/pipelines-bundles`): 8 bulk streams into one
    /// worker moved 2.9 times as many bytes per second with 61% less
    /// CPU per GiB, 64 streams 2.4 times with 51% less; one stream
    /// stayed level, and HTTP uploads of 16 and 64 KiB came within 2%.
    /// The cost is on small messages: a TCP echo runs about 6% more
    /// instructions per round trip and an HTTP/1 request 3% more. Turn
    /// it on for services that receive in bulk (uploads, proxies,
    /// replication, media). Other kernels, drivers and systems ignore
    /// it; [`driver_choice`](crate::driver_choice) lists the feature where it is in
    /// use, and `GIONG_IO_URING_OFF=recv-bundles` turns it off again.
    ///
    /// If the kernel ever reported a bundle out of step with the buffer
    /// ring (one that does not start where the last receive ended, or is
    /// longer than the ring holds), the worker panics rather than hand out
    /// buffers the kernel may still write.
    pub fn recv_bundles(mut self, enable: bool) -> Self {
        self.recv_bundles = enable;
        self
    }

    /// Let balanced listeners ([`TcpListener::bind_balanced`]) judge how busy
    /// each worker is by the CPU time its thread used lately, not only by
    /// counts of tasks (default: `false`).
    ///
    /// By counts alone, a worker kept busy by a few hot connections looks
    /// less busy than one holding hundreds of idle keep-alive connections,
    /// and gets the new ones. With this on, the listener that accepts a
    /// connection reads each worker's CPU time from the kernel at most every
    /// 5 ms (one system call per worker; nothing is added to the workers'
    /// loops, and time spent in [`spin_before_park`](Self::spin_before_park)
    /// does not count as busy), and the rule described at
    /// [`TcpListener::bind_balanced`] decides. Measured on 2 workers with one
    /// hot connection and many short ones: at a steady request rate, the
    /// short connections' p99 fell from 508 to 198 µs and the hot connection
    /// got 9% more done; with both workers saturated, p50 rose by 2 µs (3%)
    /// and requests per second fell about 2% (`bench/placement.sh`). Hence
    /// off by default.
    ///
    /// Linux only: elsewhere counts of tasks decide, as without it, and so
    /// they do for a worker whose CPU clock still reads 0 (gVisor counts a
    /// thread's CPU time in coarse steps, or not at all).
    ///
    /// [`TcpListener::bind_balanced`]: crate::net::TcpListener::bind_balanced
    pub fn balance_by_cpu_time(mut self, enable: bool) -> Self {
        self.by_cpu_time = enable;
        self
    }

    /// Report a worker that stays awake without moving on for `after`: a
    /// task that blocks its thread (a blocking call) or computes without
    /// awaiting (a long loop) holds up every other task and connection on
    /// that worker (default: off).
    ///
    /// A thread of the runtime's own, `giong-hang-guard`, looks at every
    /// worker four times per `after`, through the counters the workers keep
    /// for [`Handle::pulse`] anyway: the workers do no extra work for it.
    /// A worker that is awake and whose turns and task polls have not moved
    /// for `after` is reported once on stderr, as one JSON line, and once
    /// more when it moves again:
    ///
    /// ```text
    /// {"giong":"hang","code":"GIONG-E0027","worker":1,"blocked_ms":103,"task":"src/main.rs:40:9","cpu_ms":1,"syscall":"clock_nanosleep","fix":"a blocking call holds the worker: ...","docs":"..."}
    /// {"giong":"hang-end","code":"GIONG-E0027","worker":1,"blocked_ms":2004,"task":"src/main.rs:40:9","cpu_ms":1}
    /// ```
    ///
    /// `task` is where the task it is stuck in was spawned (`null` between
    /// tasks); on Linux, `cpu_ms` is the CPU time its thread used meanwhile
    /// (close to `blocked_ms` for a loop, near zero for a blocking call) and
    /// `syscall` the system call it waits in. `fix` says what to do:
    /// [`spawn_blocking`](crate::spawn_blocking) or giong's async form of the
    /// call for a blocking call, [`spawn_compute`](crate::spawn_compute) or
    /// [`yield_now`](crate::yield_now) in the loop for a computation
    /// ([`GIONG-E0027`](crate::error::Code::WorkerBlocked)).
    /// [`Handle::hangs`] lists the last hangs, and giong-mcp's `overview`
    /// shows them.
    ///
    /// `after` is at least 10 ms and at most a minute; `Duration::ZERO`
    /// turns the guard off. 100 ms suits most services: shorter stalls show
    /// in the latency of the requests they delay, and the time a crowded
    /// machine leaves a thread off its CPU stays well below it.
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// use std::time::Duration;
    ///
    /// giong::Builder::new()
    ///     .hang_guard(Duration::from_millis(100))
    ///     .build()?
    ///     .run(|_| async {
    ///         // Reported: blocks the worker for 200 ms.
    ///         std::thread::sleep(Duration::from_millis(200));
    ///     })
    /// # }
    /// ```
    pub fn hang_guard(mut self, after: Duration) -> Self {
        self.hang_guard = if after.is_zero() {
            Duration::ZERO
        } else {
            after.clamp(observe::HANG_MIN, observe::HANG_MAX)
        };
        self
    }

    /// Reports tasks that wait in [`giong::sync`](crate::sync) for `after`
    /// or longer, with the reason. Off by default.
    ///
    /// No thread is blocked and no task computes while a task waits for a
    /// lock that never comes, so the [hang guard](Self::hang_guard) sees
    /// nothing. A thread of the runtime, `giong-wait-guard`, looks four times
    /// per `after` and writes one JSON line on stderr per stuck lock, and
    /// another when nobody is stuck there any more:
    ///
    /// ```json
    /// {"giong":"stuck-wait","code":"GIONG-E0029","cause":"not-polled","on":"Mutex::lock","waited_ms":5003,"worker":0,"task":"src/main.rs:40:9","waiters":1,"value":"my_app::Cache","holder":{"worker":0,"task":"src/main.rs:40:9","same_task":true},"fix":"...","docs":"..."}
    /// {"giong":"stuck-wait-end","code":"GIONG-E0029","cause":"not-polled","on":"Mutex::lock","waited_ms":9120,"worker":0,"task":"src/main.rs:40:9"}
    /// ```
    ///
    /// [`Handle::stuck_waits`] lists the last ones, and giong-mcp's
    /// `overview` shows them. `cause` is one of
    /// ([`GIONG-E0029`](crate::error::Code::WaitStuck)):
    ///
    /// - `not-polled`, a *futurelock*: the lock, the permit or the free slot
    ///   of a bounded channel was handed to a future that its task keeps and
    ///   does not poll, such as the `&mut` arm of a `select!` while another
    ///   arm awaits. Everybody behind it waits, often the task itself.
    /// - `own-task`: the task waits for a mutex it took itself.
    /// - `circle`: tasks that took a mutex each wait for each other's.
    /// - `held`: the lock has been held all this time.
    /// - `busy`: the lock changes hands, but the queue is long.
    ///
    /// The first three seldom end by themselves. The guard knows tasks, not
    /// the branches of one: under `join!` or in a
    /// [`Scope`](crate::task::Scope), the branch that has the lock can still
    /// let it go. If the reason changes to a worse one, the report changes
    /// with it and is written again.
    ///
    /// A long wait for a semaphore or a channel is ordinary (idle workers
    /// waiting for jobs, a slow receiver), so for those only `not-polled` is
    /// reported.
    ///
    /// `after` is at least 20 ms and at most ten minutes; `Duration::ZERO`
    /// turns the guard off. Choose more than the longest time the program
    /// means to hold a lock; 5 seconds suits most services. While the guard
    /// runs, a worker notes which task it polls (some 35 instructions per
    /// turn of its loop, and a few per poll) and a wait that queues is entered
    /// in a list that all workers share (some 700 instructions); a lock taken
    /// at once costs what it does without a guard. A task that has
    /// waited a quarter of `after` for a mutex is woken once, to look again
    /// at who has it.
    ///
    /// The guard looks four times in `after` and reports what two looks agree
    /// on, so a report comes some time after the threshold, and later still on
    /// a loaded machine.
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// use std::time::Duration;
    ///
    /// giong::Builder::new()
    ///     .wait_guard(Duration::from_secs(5))
    ///     .build()?
    ///     .run(|_| async {
    ///         giong::shutdown_signal().await;
    ///     })
    /// # }
    /// ```
    pub fn wait_guard(mut self, after: Duration) -> Self {
        self.wait_guard = if after.is_zero() {
            Duration::ZERO
        } else {
            after.clamp(observe::WAIT_MIN, observe::WAIT_MAX)
        };
        self
    }

    /// Keeps the process under a memory limit of `bytes`, or under its
    /// cgroup's limit for `0` (a container's `--memory`, systemd's
    /// `MemoryMax=`). Off by default.
    ///
    /// A thread of the runtime, `giong-memory`, reads how much of the limit
    /// is left (every 50 ms, every 5 ms once half of it is used, every millisecond
    /// within 10%) and walks a ladder of reactions as it
    /// shrinks, so that the process slows down and refuses work instead
    /// of being killed by the kernel with every connection it holds.
    /// Nothing is counted per allocation: what is read is what the kernel
    /// keeps anyway, and the workers pay nothing for it.
    ///
    /// - What is used: in a cgroup, the cgroup's use less its inactive page
    ///   cache (the "working set" container runtimes go by: the active page
    ///   cache, the program's code among it, is what the kernel would have
    ///   to read again and again before it kills); for a limit given in
    ///   bytes, also the process's resident memory not mapped from files. With both, whichever leaves the
    ///   smaller share of its limit counts, so a limit above the cgroup's is
    ///   the cgroup's.
    /// - A cgroup's limit that changes under the running process (a
    ///   Kubernetes pod resized in place, `docker update --memory`) counts
    ///   within a tenth of a second, lowered or raised.
    ///   Lowered below what the process holds already, the kernel may kill
    ///   it before anything can be given back.
    /// - The stages ([`observe::MemoryStage`]), by the share of the limit
    ///   left: at 20% or under, or when the kernel reports memory pressure
    ///   (PSI) of 10% or more, every worker gives back the memory it keeps
    ///   for reuse and the heap is trimmed; at 10%, giong-http's servers
    ///   stop reading on connections that hold part of a request; at 5%
    ///   they refuse new connections and requests (`503` with
    ///   `Retry-After`, `REFUSED_STREAM`, `H3_REQUEST_REJECTED`;
    ///   [`GIONG-E0082`](crate::error::Code::MemoryLimitRefused)); at 2% and
    ///   rising they close the connection holding the most request bytes,
    ///   at most every 100 ms
    ///   ([`GIONG-E0083`](crate::error::Code::MemoryLimitCut)). A stage is
    ///   left once 2% more is free and it has held 100 ms, one stage at a
    ///   time, and after refusing, servers admit new work again over a
    ///   second, so that the clients refused meanwhile do not take the
    ///   memory back at once. The thresholds may change.
    /// - Bursts: what counts as left is what is left less twice the largest
    ///   growth seen within 20 ms lately (it halves every 5 s), so a service
    ///   whose requests each take a large share of the limit refuses early
    ///   enough for what one instant admits. Work admitted all in one
    ///   instant before any growth was seen (requests that together take
    ///   more than what is left, arriving at once) is past the limit before
    ///   any reading sees it: bound such work where it is made, with a
    ///   [`Budget`](crate::budget::Budget).
    /// - Each change of stage is one JSON line on stderr:
    ///
    /// ```text
    /// {"giong":"memory","code":"GIONG-E0082","stage":"refuse","was":"pause","limit":268435456,"used":256901120,"left_percent":4.3,"pressure_percent":2.1,"fix":"...","docs":"..."}
    /// ```
    ///
    /// [`Handle::memory`] says where the process stands, and giong-mcp's
    /// `overview` shows it.
    ///
    /// `memory_limit(0)` in a process without a cgroup memory limit makes
    /// [`build`](Self::build) and [`block_on`](Self::block_on) fail with
    /// [`GIONG-E0084`](crate::error::Code::MemoryLimitUnknown). Pressure is
    /// read on Linux only; macOS and Windows go by the process's resident
    /// (macOS) or private committed (Windows) memory against a limit given
    /// in bytes.
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// giong::Builder::new()
    ///     // The container's limit.
    ///     .memory_limit(0)
    ///     .build()?
    ///     .run(|_| async {
    ///         giong::shutdown_signal().await;
    ///     })
    /// # }
    /// ```
    pub fn memory_limit(mut self, bytes: u64) -> Self {
        self.memory_limit = Some(bytes);
        self
    }

    /// The state of [`memory_limit`](Self::memory_limit), its files open.
    fn memory_state(&self) -> io::Result<Option<Arc<observe::MemoryState>>> {
        self.memory_limit.map(observe::MemoryState::new).transpose()
    }

    /// Request a runtime shutdown when the process receives SIGINT or SIGTERM
    /// (default: `false`). Only applies to [`Runtime::run`].
    ///
    /// A second SIGINT or SIGTERM ends the process at once, as it would
    /// with no handler: a shutdown that hangs, or a main future that never
    /// returns, can still be stopped with a second Ctrl-C. A signal within
    /// 250 ms of the first counts as the same request, since one Ctrl-C can
    /// arrive twice (wrappers such as cargo-watch forward it to their child).
    pub fn shutdown_on_signals(mut self, enable: bool) -> Self {
        self.signals = enable;
        self
    }

    /// On Linux, raise the process's soft limit on open files
    /// (`RLIMIT_NOFILE`, `ulimit -n`) to its hard limit when the runtime is
    /// built (default: `true`). Every connection is a file descriptor, and the soft limit is
    /// often far below what the system allows: containerd, and so most
    /// Kubernetes nodes, starts containers at 1,024 soft and 524,288 hard,
    /// which would stop a server near a thousand connections. Go programs
    /// raise it the same way.
    ///
    /// It is raised once per process, by the first runtime built with this
    /// on, and never lowered; a limit the program set itself before that is
    /// raised too. Pass `false` to keep the soft limit as it is, for example
    /// for a program that starts children which use `select(2)`, whose
    /// descriptors must stay below 1,024 (children inherit the limit), or
    /// set it back for those children only, as `docs/DEPLOYMENT.md` shows
    /// (giong does not do that for every child: it would make each spawn a
    /// `fork`, which costs more the more memory the process has). A hard
    /// limit of `unlimited` is read as `fs.nr_open`, the most Linux allows.
    pub fn raise_open_files_limit(mut self, enable: bool) -> Self {
        self.open_files = enable;
        self
    }

    /// Graceful shutdown: once a worker's main future has completed, keep
    /// running that worker's remaining tasks for up to `grace`, so they can
    /// finish what they are doing. Tasks still alive after that are dropped.
    /// Default: zero, which drops the remaining tasks at once.
    ///
    /// While a worker drains, [`shutdown_signal`] and [`until_shutdown`]
    /// resolve on it, which is how a task learns that it should wrap up:
    ///
    /// ```no_run
    /// # use std::time::Duration;
    /// # async fn handle(_: &giong::net::TcpStream, _: &[u8]) {}
    /// giong::Builder::new()
    ///     .shutdown_on_signals(true)
    ///     .shutdown_grace(Duration::from_secs(10))
    ///     .build()?
    ///     .run(|_worker| async {
    ///         let listener = giong::net::TcpListener::bind("0.0.0.0:8080").expect("bind");
    ///         // Stop accepting as soon as a shutdown is requested...
    ///         while let Some(Ok(stream)) = giong::until_shutdown(listener.accept()).await {
    ///             giong::spawn(async move {
    ///                 // ...and let each connection finish the request it is
    ///                 // working on, then close instead of waiting for another.
    ///                 while let Some(Ok(data)) = giong::until_shutdown(stream.recv()).await {
    ///                     if data.is_empty() {
    ///                         return;
    ///                     }
    ///                     handle(&stream, &data).await;
    ///                 }
    ///             });
    ///         }
    ///     })?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn shutdown_grace(mut self, grace: Duration) -> Self {
        self.shutdown_grace = grace;
        self
    }

    /// The most threads of the blocking lane ([`spawn_blocking`](crate::spawn_blocking))
    /// at once (default: 128, at least 1).
    ///
    /// Threads start only when every thread is busy and end after 10 seconds
    /// idle, so a quiet process has none. A closure that finds every thread
    /// busy waits for one. Raise the limit for many slow blocking calls at
    /// once (each thread reserves a 2 MiB stack, touched only as used); lower
    /// it to bound what a hung dependency, such as an NFS mount, can tie up.
    pub fn max_blocking_threads(mut self, n: usize) -> Self {
        self.max_blocking_threads = n.max(1);
        self
    }

    /// The most threads of the compute lane ([`spawn_compute`](crate::spawn_compute))
    /// at once (at least 1).
    ///
    /// Defaults to the CPU budget of the process, the same number
    /// [`workers`](Self::workers) defaults to: its CPUs, or its cgroup CPU
    /// quota when that is lower. More threads than CPUs only add switching.
    /// Compute threads run at a lower priority than the workers (nice +10),
    /// so they use the CPU time the workers leave; see the
    /// [lane docs](crate::lane) for what that means under a CPU quota.
    pub fn compute_threads(mut self, n: usize) -> Self {
        self.compute_threads = Some(n.max(1));
        self
    }

    /// How many closures may wait for a compute thread before
    /// [`try_spawn_compute`](crate::try_spawn_compute) refuses new ones with
    /// `GIONG-E0014` (default: four per compute thread). Does not limit
    /// [`spawn_compute`](crate::spawn_compute), which always queues.
    ///
    /// Zero refuses whenever every compute thread is busy.
    pub fn compute_backlog(mut self, n: usize) -> Self {
        self.compute_backlog = Some(n);
        self
    }

    /// Runs the runtime in a sandbox that keeps io_uring: each worker's ring
    /// runs only the operations giong submits for what `sandbox` allows,
    /// and, on Linux 7.0, so does every ring a covered thread creates later
    /// (see [`crate::sandbox`] for the layers and which threads are
    /// covered). Operations by path that the sandbox does not allow fail
    /// with [`Code::SandboxDenied`](crate::error::Code::SandboxDenied).
    ///
    /// Off by default, and nothing is paid for it then. The kernel keeps
    /// the restrictions for the life of each covered thread, after the
    /// runtime ends, and sets `no_new_privs` on it with the per-task
    /// restrictions: a program it starts cannot gain privileges through
    /// set-user-ID files. [`Sandbox::require`](crate::sandbox::Sandbox::require)
    /// makes [`build`](Self::build)'s runtime fail to start, with
    /// [`Code::SandboxUnavailable`](crate::error::Code::SandboxUnavailable),
    /// on a kernel that lacks a layer it needs.
    ///
    /// Once start-up is done, [`sandbox::seal`](crate::sandbox::seal) adds
    /// the layers that also cover system calls (Landlock and seccomp, on
    /// every thread) and proves them.
    ///
    /// ```no_run
    /// use giong::sandbox::{FileAccess, Sandbox};
    ///
    /// giong::Builder::new()
    ///     .sandbox(Sandbox::best_effort().files(FileAccess::ReadOnly))
    ///     .block_on(async {
    ///         let report = giong::sandbox::report().expect("a sandbox");
    ///         println!("{report:?}");
    ///     })?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn sandbox(mut self, sandbox: crate::sandbox::Sandbox) -> Self {
        self.sandbox = Some(sandbox);
        self
    }

    /// Gives the process an effect manifest: `grant` names what the service
    /// may touch (directories and what it may do in them, the ports it may
    /// listen on and connect to), and [`sandbox::seal`](crate::sandbox::seal)
    /// turns it into kernel rules for every thread. Landlock refuses
    /// operations beneath any other path, and binding or connecting TCP
    /// sockets to any other port. It has no rule for a file's mode, owner,
    /// times and extended attributes: with a directory to write in, they can
    /// be set anywhere. Before the seal, giong checks its own
    /// operations by path against it. `unstable-grants`: not part of the 1.x
    /// API until it is stabilised.
    ///
    /// The runtime needs a [`sandbox`](Self::sandbox): its
    /// [`FileAccess`](crate::sandbox::FileAccess) is what stays allowed
    /// outside the manifest's directories (`FileAccess::ReadOnly` with
    /// `files("/srv/data", Access::ReadWrite)` reads anywhere and writes only
    /// beneath `/srv/data`). One manifest per process, as the seal covers
    /// the whole process. A rule with any port (`"host:*"`) leaves that
    /// direction's ports to giong's own check, since Landlock matches ports
    /// one by one. `run` rules stay giong's check: the seal refuses every
    /// `execve`.
    ///
    /// When every connect rule is an address or a range (`connect
    /// 10.0.0.7:5432`, `connect 10.0.0.0/8:5432`, no host names), Linux
    /// 7.2.11 also keeps the rings' connects to those addresses from
    /// start-up (a classic BPF filter on io_uring's `connect`), and the
    /// seal refuses `connect(2)` on an io_uring runtime, so the rings are
    /// the only way to connect: a library that connects with `std::net`
    /// after the seal gets `EPERM`. UDP datagrams sent to an address
    /// (`send_to`) are not filtered.
    ///
    /// Until the seal, a manifest that grants a directory more than the
    /// sandbox's `FileAccess` widens the start-up layers (the rings'
    /// restrictions, the open filters) everywhere, and only giong's own check
    /// keeps that access to the manifest's directories. That check is
    /// lexical: a symbolic link beneath a granted directory gets past it.
    /// Seal as soon as start-up is done; a runtime that ends unsealed says so
    /// on stderr.
    ///
    /// The kernel's rules are the same for the whole process. Outside the
    /// manifest's directories the seal leaves open what the sandbox of the
    /// runtime that seals allows, and no more than that of the first runtime
    /// with the manifest; the other runtimes lose the rest too. For one whose
    /// sandbox allows less than what the kernel leaves open, before the seal or
    /// after it, only giong's own check makes the difference: a symbolic link
    /// in a granted directory gets past it. Do not give the manifest to a
    /// runtime that must not reach what the first one may.
    ///
    /// To write the manifest, run the service (or its tests) with
    /// `GIONG_EFFECTS_LEARN=<file>`: the run refuses nothing (the sandbox
    /// is in audit mode) and adds each effect giong checks to `<file>` as a
    /// manifest line when the runtime ends, for [`GrantBuilder::rules`] and for
    /// `giong sandbox check <manifest> <file>`, which fails a CI run when
    /// the service's effects drift from its manifest.
    ///
    /// [`GrantBuilder::rules`]: crate::grant::GrantBuilder::rules
    ///
    /// ```no_run
    /// use giong::grant::{Access, Grant};
    /// use giong::sandbox::{FileAccess, Sandbox};
    ///
    /// # fn main() -> std::io::Result<()> {
    /// let manifest = Grant::builder("service")
    ///     .files("/srv/data", Access::ReadWrite)
    ///     .listen("0.0.0.0:8080")
    ///     .connect_private("db.internal:5432")
    ///     .build()?;
    /// giong::Builder::new()
    ///     .sandbox(Sandbox::require().files(FileAccess::ReadOnly))
    ///     .effects(manifest)
    ///     .block_on(async {
    ///         // Bind listeners, open pools, then:
    ///         giong::sandbox::seal().await?;
    ///         Ok::<(), std::io::Error>(())
    ///     })??;
    /// # Ok(())
    /// # }
    /// ```
    #[cfg(feature = "unstable-grants")]
    pub fn effects(mut self, grant: crate::grant::Grant) -> Self {
        self.effects = Some(grant);
        self
    }

    /// The sandbox, from the builder or the environment, with the effect
    /// manifest recorded and its directories let through the start-up
    /// layers.
    fn sandbox_with_effects(&self) -> io::Result<Option<crate::sandbox::Sandbox>> {
        #[allow(unused_mut)]
        let mut sandbox = match self.sandbox {
            Some(s) => Some(s),
            None => crate::sandbox::from_env()?,
        };
        #[cfg(feature = "unstable-grants")]
        if let Some(grant) = &self.effects {
            let Some(s) = sandbox.as_mut() else {
                return Err(crate::error::Error::new(
                    crate::error::Code::SandboxNotConfigured,
                    "Builder::effects was given without a sandbox: the manifest is enforced by \
                     the sandbox's layers",
                    "give the runtime a sandbox too: Builder::sandbox(Sandbox::require()...)",
                )
                .into());
            };
            crate::sandbox::effects::install(grant, s)?;
        }
        Ok(sandbox)
    }

    /// The lane settings, with the defaults filled in.
    /// Records what each worker sees into `dir`, one file per worker
    /// (`worker-<index>.giongrec`), for [`replay`](Self::replay): see
    /// [`crate::record`]. Without this, the `GIONG_RECORD` environment
    /// variable names the directory, so a deployed binary built with the
    /// feature can record without a change to its code.
    ///
    /// **Unstable** (feature `unstable-record`).
    ///
    /// The runtime fails to start with `GIONG-E0040`
    /// ([`Code::RecordFailed`]) if the directory or a file cannot be
    /// created.
    #[cfg(feature = "unstable-record")]
    pub fn record(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.record = Some(RecordChoice::Record(dir.into()));
        self
    }

    /// Replays the recording `file` (one worker's, as
    /// [`record`](Self::record) wrote it) instead of running against the
    /// kernel: see [`crate::record`]. The runtime gets as many workers as
    /// the recorded one had, and runs only the recorded worker. Without
    /// this, the `GIONG_REPLAY` environment variable names the file.
    ///
    /// **Unstable** (feature `unstable-record`).
    ///
    /// The runtime fails to start with `GIONG-E0041`
    /// ([`Code::RecordingInvalid`]) if the file is not a recording, and
    /// with `GIONG-E0043` ([`Code::ReplayUnsupported`]) on Windows.
    #[cfg(feature = "unstable-record")]
    pub fn replay(mut self, file: impl Into<std::path::PathBuf>) -> Self {
        self.record = Some(RecordChoice::Replay(file.into()));
        self
    }

    /// What [`record`](Self::record), [`replay`](Self::replay) or the
    /// environment asked for, with the recording read.
    #[cfg(feature = "unstable-record")]
    fn record_plan(&self) -> io::Result<Option<crate::record::Plan>> {
        use crate::record::Plan;
        let choice = match &self.record {
            Some(choice) => Some(choice.clone()),
            None => match (
                std::env::var_os("GIONG_RECORD"),
                std::env::var_os("GIONG_REPLAY"),
            ) {
                (_, Some(file)) if !file.is_empty() => Some(RecordChoice::Replay(file.into())),
                (Some(dir), _) if !dir.is_empty() => Some(RecordChoice::Record(dir.into())),
                _ => None,
            },
        };
        let Some(choice) = choice else {
            return Ok(None);
        };
        if cfg!(windows) {
            return Err(crate::error::Error::new(
                Code::ReplayUnsupported,
                "record and replay are not available on Windows yet",
                "record and replay on Linux or macOS.",
            )
            .into());
        }
        Ok(Some(match choice {
            RecordChoice::Record(dir) => Plan::Record(dir),
            RecordChoice::Replay(file) => {
                Plan::Replay(std::sync::Arc::new(crate::record::Recording::open(file)?))
            }
        }))
    }

    fn lane_config(&self) -> LaneConfig {
        let compute_threads = self
            .compute_threads
            .unwrap_or_else(|| default_workers(allowed_cpus().len(), parallelism()));
        LaneConfig {
            max_blocking: self.max_blocking_threads,
            compute_threads,
            compute_backlog: self
                .compute_backlog
                .unwrap_or(compute_threads * crate::lane::BACKLOG_PER_THREAD),
        }
    }

    /// The settings each worker starts from. Reads `GIONG_DRIVER` when no
    /// driver was named.
    fn config(&self) -> io::Result<Config> {
        #[cfg(feature = "unstable-record")]
        let record = self.record_plan()?;
        let (driver, chosen_by) = match self.driver {
            Some(kind) => (Some(kind), ChosenBy::Builder),
            None => match crate::driver::kind_from_env()? {
                Some(kind) => (Some(kind), ChosenBy::Environment),
                None => (None, ChosenBy::Automatic),
            },
        };
        // A replay asks no kernel for completions: the readiness driver
        // stands in, whatever recorded it (the program sees the recorded
        // kind).
        #[cfg(feature = "unstable-record")]
        let (driver, chosen_by) = match &record {
            Some(crate::record::Plan::Replay(_)) => (
                Some(if cfg!(target_os = "macos") {
                    DriverKind::Kqueue
                } else {
                    DriverKind::Epoll
                }),
                ChosenBy::Builder,
            ),
            _ => (driver, chosen_by),
        };
        if let Some(kind) = driver {
            crate::driver::check_exists(kind)?;
        }
        Ok(Config {
            driver,
            chosen_by,
            spin: self.spin,
            spin_busy: self.spin_busy,
            send_delay: self.send_delay,
            short_first: self.short_first,
            lifo_slot: self.lifo_slot.unwrap_or_else(lifo_slot_from_env),
            ring_entries: self.ring_entries,
            buf_count: self.buf_count,
            buf_size: self.buf_size,
            shutdown_grace: self.shutdown_grace,
            precise_timers: self.precise_timers,
            recv_bundles: self.recv_bundles,
            sandbox: self.sandbox_with_effects()?,
            #[cfg(feature = "unstable-record")]
            record,
        })
    }

    /// Creates the runtime. Nothing runs until [`Runtime::run`] is called.
    pub fn build(self) -> io::Result<Runtime> {
        let cfg = self.config()?;
        if self.open_files {
            raise_open_files_limit();
        }
        let workers = match self.workers {
            Some(n) => (n, "set"),
            None => {
                let allowed = allowed_cpus().len();
                let n = default_workers(allowed, parallelism());
                (n, default_from(n, allowed))
            }
        };
        #[cfg(feature = "unstable-record")]
        let workers = match &cfg.record {
            Some(crate::record::Plan::Replay(rec)) => (rec.workers(), "set"),
            _ => workers,
        };
        let shared = RuntimeShared::new(
            workers,
            self.lane_config(),
            self.by_cpu_time,
            !self.hang_guard.is_zero(),
            self.memory_state()?,
        )?;
        Ok(Runtime {
            builder: self,
            cfg,
            shared,
        })
    }

    /// Runs a single future on the current thread, using this configuration
    /// with one worker. The thread is not pinned.
    #[track_caller]
    pub fn block_on<F: Future>(self, fut: F) -> io::Result<F::Output> {
        let location = panic::Location::caller();
        let cfg = self.config()?;
        if self.open_files {
            raise_open_files_limit();
        }
        #[cfg(feature = "unstable-record")]
        if let Some(crate::record::Plan::Replay(rec)) = &cfg.record {
            if rec.workers() != 1 {
                return Err(crate::error::Error::new(
                    Code::ReplayUnsupported,
                    format!(
                        "this is a recording of worker {} of a runtime with {} workers, and \
                         block_on runs one",
                        rec.worker(),
                        rec.workers()
                    ),
                    "replay it with the program that recorded it, which starts the runtime \
                     with Runtime::run.",
                )
                .into());
            }
        }
        let rt = RuntimeShared::new(
            (1, "set"),
            self.lane_config(),
            self.by_cpu_time,
            !self.hang_guard.is_zero(),
            self.memory_state()?,
        )?;
        // Work sent through a `Handle` after the runtime is gone is cancelled
        // rather than left waiting, on every exit path.
        let _stop = Stop(rt.clone());
        let worker = Worker::new(0, rt.clone(), &cfg)?;
        let _memory = rt
            .memory
            .clone()
            .and_then(|state| observe::MemoryWatcher::start(rt.clone(), state));
        let _waits = start_wait_guard(&rt, self.wait_guard);
        let _guard = (!self.hang_guard.is_zero())
            .then(|| observe::HangGuard::start(rt, self.hang_guard))
            .flatten();
        Ok(worker.run(fut, location))
    }
}

/// Runs a future to completion on the current thread with a single-worker
/// runtime using the default configuration.
///
/// # Panics
///
/// Panics if the runtime cannot be created (for example on a kernel without
/// the required io_uring features) or if one is already running on this thread.
#[track_caller]
pub fn block_on<F: Future>(fut: F) -> F::Output {
    Builder::new()
        .block_on(fut)
        .expect("giong: failed to start the runtime")
}

/// What [`Builder::record`] or [`Builder::replay`] asked for.
#[cfg(feature = "unstable-record")]
#[derive(Clone, Debug)]
enum RecordChoice {
    Record(std::path::PathBuf),
    Replay(std::path::PathBuf),
}

/// A configured, not yet running, thread-per-core runtime.
pub struct Runtime {
    builder: Builder,
    cfg: Config,
    shared: Arc<RuntimeShared>,
}

impl Drop for Runtime {
    /// Runs when [`run`](Runtime::run) returns, or when the runtime is
    /// dropped without running: work sent to it through a [`Handle`] from now
    /// on, or still queued, is cancelled.
    fn drop(&mut self) {
        self.shared.stop();
    }
}

/// Stops a runtime when dropped (see [`RuntimeShared::stop`]).
struct Stop(Arc<RuntimeShared>);

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Lets all workers start together, or not at all.
struct Gate {
    state: Mutex<Option<bool>>,
    cond: Condvar,
}

impl Gate {
    fn open(&self, go: bool) {
        *lock(&self.state) = Some(go);
        self.cond.notify_all();
    }

    fn wait(&self) -> bool {
        let mut state = lock(&self.state);
        loop {
            if let Some(go) = *state {
                return go;
            }
            state = self.cond.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Runtime {
    /// A handle that can be sent to other threads to talk to this runtime.
    pub fn handle(&self) -> Handle {
        Handle {
            rt: self.shared.clone(),
        }
    }

    /// Starts one thread per worker and blocks until all of them finish.
    ///
    /// `f` is called once on each worker thread (with the worker's index) to
    /// build that worker's main future; a worker finishes when its main future
    /// completes, at which point its remaining tasks are dropped (after the
    /// grace period set with [`Builder::shutdown_grace`], if any). Because each
    /// future is created on the thread that runs it, it may be `!Send`.
    ///
    /// A panic in a worker's main future shuts the runtime down and is
    /// propagated to the caller.
    #[track_caller]
    pub fn run<F, Fut>(self, f: F) -> io::Result<()>
    where
        F: Fn(usize) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        let location = panic::Location::caller();
        let n = self.shared.workers.len();
        let cfg = self.cfg.clone();
        let cpus = allowed_cpus();
        let pin = self
            .builder
            .pin_cores
            .unwrap_or_else(|| sys::CAN_PIN && pin_by_default(cpus.len(), parallelism()));
        if pin && sys::CAN_PIN {
            UNPINNED.get_or_init(|| cpus.clone());
        }
        let f = Arc::new(f);
        let gate = Arc::new(Gate {
            state: Mutex::new(None),
            cond: Condvar::new(),
        });
        #[cfg(unix)]
        let signals = if self.builder.signals {
            Some(sys::SignalGuard::install()?)
        } else {
            None
        };
        #[cfg(unix)]
        let signal_fd = signals.as_ref().map(|s| s.fd());
        // Windows runs the handler of a console event on a thread of its
        // own, which may do what any thread may: it asks for the shutdown
        // itself, and no worker has to watch for it.
        #[cfg(windows)]
        let signals = if self.builder.signals {
            let handle = self.handle();
            Some(sys::SignalGuard::install(move || handle.shutdown())?)
        } else {
            None
        };

        // Started on a lane thread by work under a capability grant: every
        // worker is under it, as the one of `block_on` is.
        #[cfg(feature = "grants")]
        let grant = crate::grant::current_node();

        let (tx, rx) = mpsc::channel::<io::Result<()>>();
        let mut threads = Vec::with_capacity(n);
        let mut spawn_err = None;
        #[cfg(test)]
        let panic_on_start = self.builder.panic_on_start;
        let given = crate::sandbox::given_to_threads();
        for index in 0..n {
            // A replay runs the recorded worker only.
            #[cfg(feature = "unstable-record")]
            if let Some(crate::record::Plan::Replay(rec)) = &cfg.record {
                if rec.worker() != index {
                    continue;
                }
            }
            let (f, gate, tx, cfg) = (f.clone(), gate.clone(), tx.clone(), cfg.clone());
            let rt = self.shared.clone();
            let cpu = (pin && !cpus.is_empty()).then(|| cpus[index % cpus.len()]);
            #[cfg(feature = "grants")]
            let grant = grant.clone();
            let spawned = thread::Builder::new()
                .name(format!("giong-{index}"))
                .spawn(move || {
                    #[cfg(feature = "grants")]
                    let _grant = grant.as_ref().map(crate::grant::enter);
                    #[cfg(test)]
                    if panic_on_start == Some(index) {
                        panic!("worker {index} failed to start (test)");
                    }
                    crate::sandbox::note_given(given);
                    if let Some(cpu) = cpu {
                        pin_to_cpu(cpu);
                    }
                    let worker = match Worker::new(index, rt.clone(), &cfg) {
                        Ok(worker) => {
                            let _ = tx.send(Ok(()));
                            worker
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            return;
                        }
                    };
                    drop(tx);
                    if !gate.wait() {
                        return;
                    }
                    // If this worker dies, tell the others to stop.
                    struct StopOnPanic(Arc<RuntimeShared>);
                    impl Drop for StopOnPanic {
                        fn drop(&mut self) {
                            if thread::panicking() {
                                self.0.shutdown();
                            }
                        }
                    }
                    let _stop = StopOnPanic(rt);
                    worker.run(
                        async move {
                            // Every worker watches, so that signals are seen as
                            // long as any worker runs, not only while worker 0
                            // does.
                            #[cfg(unix)]
                            if let Some(fd) = signal_fd {
                                crate::spawn(watch_signals(fd));
                            }
                            f(index).await
                        },
                        location,
                    );
                });
            match spawned {
                Ok(t) => threads.push(t),
                Err(e) => {
                    spawn_err = Some(if out_of_threads(&e) {
                        thread_limit_error(index, n, e)
                    } else {
                        e
                    });
                    break;
                }
            }
        }
        drop(tx);

        let mut first_err = spawn_err;
        let mut reported = 0;
        for _ in 0..threads.len() {
            match rx.recv() {
                Ok(Ok(())) => reported += 1,
                Ok(Err(e)) => {
                    reported += 1;
                    first_err.get_or_insert(e);
                }
                Err(_) => break,
            }
        }
        // The calling thread is covered by the sandbox too, once every
        // worker has its own: it is the thread that started them.
        if first_err.is_none() {
            if let Some(s) = &cfg.sandbox {
                if let Err(e) = crate::sandbox::apply_thread(s).and_then(|lines| {
                    crate::sandbox::finish(s, vec![crate::sandbox::no_ring(s)], lines)
                }) {
                    first_err = Some(e);
                }
            }
        }
        // A thread that ended without reporting panicked while it started:
        // then no worker runs, and its panic is raised below, now rather
        // than when the others end.
        let go = first_err.is_none() && reported == threads.len();
        // Before any task runs, so that it knows of every wait.
        let waits = go
            .then(|| start_wait_guard(&self.shared, self.builder.wait_guard))
            .flatten();
        gate.open(go);
        // Stopped (and joined) once the workers have ended.
        let guard = (go && !self.builder.hang_guard.is_zero())
            .then(|| observe::HangGuard::start(self.shared.clone(), self.builder.hang_guard))
            .flatten();
        let memory = self
            .shared
            .memory
            .clone()
            .filter(|_| go)
            .and_then(|state| observe::MemoryWatcher::start(self.shared.clone(), state));

        let mut panic_payload = None;
        for t in threads {
            if let Err(payload) = t.join() {
                panic_payload.get_or_insert(payload);
            }
        }
        drop(memory);
        drop(waits);
        drop(guard);
        drop(signals);

        if let Some(e) = first_err {
            return Err(e);
        }
        if let Some(payload) = panic_payload {
            panic::resume_unwind(payload);
        }
        Ok(())
    }
}

/// Raises the soft `RLIMIT_NOFILE` to the hard one, once per process (see
/// [`Builder::raise_open_files_limit`]). Failure changes nothing: the
/// process keeps the limit it had.
#[cfg(all(target_os = "linux", not(miri)))]
fn raise_open_files_limit() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `getrlimit` fills the struct it is given, which is of its type.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
            return;
        }
        let mut max = lim.rlim_max;
        if max == libc::RLIM_INFINITY {
            // Linux refuses more than `fs.nr_open` descriptors per process.
            match std::fs::read_to_string("/proc/sys/fs/nr_open")
                .ok()
                .and_then(|n| n.trim().parse().ok())
            {
                Some(nr_open) => max = nr_open,
                None => return,
            }
        }
        if lim.rlim_cur >= max {
            return;
        }
        lim.rlim_cur = max;
        // SAFETY: `setrlimit` reads the struct it is given, which is of its type.
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) };
    });
}

/// Other systems keep their limit: their hard limits and caps differ from
/// Linux's, and each port decides for itself. Miri has no `getrlimit`.
#[cfg(any(not(target_os = "linux"), miri))]
fn raise_open_files_limit() {}

/// Gives back the memory a burst of tasks left behind: this worker's spare
/// task wakers and this thread's free task blocks (caches that a burst
/// fills, see `taskbox`), then the pages the C allocator holds free. glibc
/// keeps freed memory for reuse and returns only the top of its heap: the
/// blocks of thousands of tasks, freed while longer-lived allocations sit
/// between them, would otherwise stay resident for good.
///
/// The runtime calls it when a burst of tasks has ended (its task table is
/// trimmed, before the worker sleeps), and giong-http when a burst of idle
/// connections has parked. Not for the request path: `malloc_trim` walks
/// the free chunks of every arena, holding each arena's lock meanwhile
/// (about 35 ms on a fragmented 300 MiB heap, `bench/results/idle-park`).
/// So it runs at most once a second in the whole process, and waits
/// 1,000 times as long as the last one took before the next: on a
/// large heap the trims stay under 0.1% of one worker's time. Returns
/// `false` if the allocator was not asked this time (the caches were still
/// emptied), so that a caller with memory to give back can try again
/// later. A program with another global allocator keeps that allocator's
/// heap as it decides (glibc's own is then small). For the crates of this
/// workspace, not part of the API.
#[doc(hidden)]
pub fn release_free_memory() -> bool {
    crate::taskbox::release();
    trim_heap()
}

/// [`Worker::turn_end`]: datagrams wait in the worker's send queue.
pub(crate) const SENDS_WAITING: u8 = 1;
/// [`Worker::turn_end`]: tasks wait for the end of the batch.
pub(crate) const LATE_WAITING: u8 = 2;
/// [`Worker::turn_end`]: wake-ups wait in `Worker::owed`.
pub(crate) const WAKES_OWED: u8 = 4;

/// The shortest time between two `malloc_trim` calls of the process.
#[cfg(all(target_os = "linux", target_env = "gnu", not(miri)))]
const TRIM_GAP: Duration = Duration::from_secs(1);
/// How many times as long as a `malloc_trim` took the next one waits.
#[cfg(all(target_os = "linux", target_env = "gnu", not(miri)))]
const TRIM_SHARE: u64 = 1000;
/// The longest time between two `malloc_trim` calls of the process: a
/// thread stalled during one (a CPU quota running out, a busy host) would
/// otherwise hold off the next for a thousand times the stall.
#[cfg(all(target_os = "linux", target_env = "gnu", not(miri)))]
const TRIM_WAIT_MAX: Duration = Duration::from_secs(60);

/// When the next `malloc_trim` may run, on [`crate::observe::clock_ns`];
/// `u64::MAX` while one runs.
#[cfg(all(target_os = "linux", target_env = "gnu", not(miri)))]
static NEXT_TRIM_NS: AtomicU64 = AtomicU64::new(0);

#[cfg(all(target_os = "linux", target_env = "gnu", not(miri)))]
fn trim_heap() -> bool {
    let start = crate::observe::clock_ns();
    let next = NEXT_TRIM_NS.load(Ordering::Relaxed);
    // A wait is never longer than `TRIM_WAIT_MAX`, so a `next` further
    // ahead than that (with room for the clock readings of two threads)
    // was set on a clock that has since started again: giong-sim starts
    // every run at the same virtual time, in one process. Kept, it would
    // refuse every release of the next run.
    let waiting =
        next == u64::MAX || (start < next && next - start <= 2 * TRIM_WAIT_MAX.as_nanos() as u64);
    if waiting
        || NEXT_TRIM_NS
            .compare_exchange(next, u64::MAX, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return false;
    }
    // SAFETY: `malloc_trim` takes no pointers; it only gives back pages of
    // free memory, which no allocation uses.
    unsafe { libc::malloc_trim(0) };
    let end = crate::observe::clock_ns();
    let wait = end
        .saturating_sub(start)
        .saturating_mul(TRIM_SHARE)
        .clamp(TRIM_GAP.as_nanos() as u64, TRIM_WAIT_MAX.as_nanos() as u64);
    NEXT_TRIM_NS.store(end.saturating_add(wait), Ordering::Relaxed);
    true
}

/// Other allocators and systems return memory on their own terms.
#[cfg(not(all(target_os = "linux", target_env = "gnu", not(miri))))]
fn trim_heap() -> bool {
    true
}

/// Whether a worker thread could not be started because the process may not
/// have more threads: the kernel says only `EAGAIN` ("Resource temporarily
/// unavailable"), which is what a container's PID limit and `RLIMIT_NPROC`
/// give, as each thread counts against them. Any other error (`ENOMEM` for
/// the thread's stack, say) is returned as it is: raising a thread limit
/// would not help. Windows has no such limit.
fn out_of_threads(e: &io::Error) -> bool {
    #[cfg(unix)]
    return e.raw_os_error() == Some(libc::EAGAIN);
    #[cfg(not(unix))]
    {
        let _ = e;
        false
    }
}

/// The error for a worker thread that could not be started for want of
/// threads (see [`out_of_threads`]).
fn thread_limit_error(index: usize, workers: usize, e: io::Error) -> io::Error {
    let limit = thread_limit()
        .map(|(file, max)| format!("; {file} allows {max} threads and processes"))
        .unwrap_or_default();
    io::Error::new(
        e.kind(),
        crate::error::Error::new(
            Code::ThreadLimit,
            format!(
                "could not start worker thread {} of {workers} ({e}{limit})",
                index + 1
            ),
            "let the process have more threads: a container's PID limit counts each of \
             them (docker run --pids-limit, a Kubernetes pod's PID limit, TasksMax in a \
             systemd unit), and so does RLIMIT_NPROC (ulimit -u) for all processes of the \
             user. Or start fewer workers (Builder::workers); giong needs one thread per \
             worker, plus blocking threads for file operations on the epoll driver.",
        )
        .with_source(e),
    )
}

/// The cgroup PID limit that applies to this process, as the file it is
/// read from and its value, if it is not `max`. Inside a container, the
/// container's own cgroup is the mount's root.
fn thread_limit() -> Option<(&'static str, u64)> {
    ["/sys/fs/cgroup/pids.max", "/sys/fs/cgroup/pids/pids.max"]
        .into_iter()
        .find_map(|file| {
            let max = std::fs::read_to_string(file).ok()?.trim().parse().ok()?;
            Some((file.rsplit('/').next().unwrap_or(file), max))
        })
}

// --------------------------------------------------------------------- signals

/// Waits for the signal handler to poke the eventfd, then requests shutdown.
/// Runs on every worker; whichever reads the eventfd first requests the
/// shutdown, and the others see it and end.
///
/// Ends as soon as a shutdown is requested by any other means, or the worker
/// drains, so that it never keeps a draining worker alive.
#[cfg(unix)]
async fn watch_signals(fd: sys::RawFile) {
    until_shutdown(async {
        let mut buf: Vec<u8> = Vec::with_capacity(8);
        loop {
            let io = Io::ReadReady {
                fd,
                buf: buf.as_mut_ptr(),
                len: 8,
            };
            // SAFETY: `buf` points at the `Vec`'s heap buffer, which stays
            // put when the `Vec` moves.
            let (res, _, b) = unsafe { Op::new(io, buf) }.await;
            buf = b;
            if res > 0 {
                handle().shutdown();
                return;
            }
            if res != -sys::errno::EINTR && res != -sys::errno::EAGAIN {
                return;
            }
        }
    })
    .await;
}

// ---------------------------------------------------------------------- handle

/// A cloneable, thread-safe handle to a runtime.
#[derive(Clone)]
pub struct Handle {
    rt: Arc<RuntimeShared>,
}

impl Handle {
    /// Number of workers in the runtime.
    pub fn workers(&self) -> usize {
        self.rt.workers.len()
    }

    /// What decided that number: `set` by the program, or one per CPU the
    /// process may use, by its affinity mask (`cpus`) or a smaller CPU quota
    /// (`cpu_quota`). For giong-mcp, not part of the API.
    #[doc(hidden)]
    pub fn workers_from(&self) -> &'static str {
        self.rt.workers_from
    }

    /// Asks the runtime to shut down: every [`shutdown_signal`] future resolves.
    /// It is up to each worker's main future to return in response.
    pub fn shutdown(&self) {
        self.rt.shutdown();
    }

    /// `true` once a shutdown has been requested.
    pub fn is_shutdown(&self) -> bool {
        self.rt.shutdown.load(Ordering::SeqCst)
    }

    /// [`spawn_blocking`](crate::spawn_blocking) on this runtime's blocking
    /// lane, from any thread, including threads outside the runtime.
    ///
    /// A closure of the blocking lane that calls this must not block until
    /// the new closure has run: once the lane has no thread left, both wait
    /// for ever. See [the lane docs](crate::lane#a-closure-must-not-wait-for-another-closure-of-its-lane).
    pub fn spawn_blocking<F, T>(&self, f: F) -> BlockingHandle<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.rt.lanes.spawn_blocking(f)
    }

    /// [`spawn_compute`](crate::spawn_compute) on this runtime's compute
    /// lane, from any thread, including threads outside the runtime.
    ///
    /// A closure of the compute lane that calls this must not block until
    /// the new closure has run: once the lane has no thread left, which is
    /// at once where [`compute_threads`](Builder::compute_threads) is 1,
    /// both wait for ever. See [the lane docs](crate::lane#a-closure-must-not-wait-for-another-closure-of-its-lane).
    pub fn spawn_compute<F, T>(&self, f: F) -> BlockingHandle<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.rt.lanes.spawn_compute(f)
    }

    /// [`try_spawn_compute`](crate::try_spawn_compute) on this runtime's
    /// compute lane, from any thread.
    ///
    /// # Errors
    ///
    /// `GIONG-E0014` when the compute lane's backlog is full.
    pub fn try_spawn_compute<F, T>(&self, f: F) -> io::Result<BlockingHandle<T>>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        self.rt.lanes.try_spawn_compute(f)
    }

    /// Threads, busy threads and queued closures of the blocking and compute
    /// lanes, right now.
    pub fn lane_stats(&self) -> LaneStats {
        self.rt.lanes.stats()
    }

    /// Starts a task on the given worker and returns a handle to its result.
    ///
    /// `f` is sent to the worker and called there. The future it returns runs
    /// on that worker and never leaves it, so it need not be `Send`; only `f`
    /// and the output cross threads. Await the handle from any worker or
    /// thread, or drop it to let the task run on its own.
    ///
    /// The handle resolves to [`JoinError::Cancelled`] when the task is
    /// aborted, or when the worker has stopped or stops before the task
    /// finishes. It resolves to [`JoinError::Panic`] when `f` or the future
    /// panics; the worker carries on.
    ///
    /// ```no_run
    /// let rt = giong::Builder::new().workers(2).build()?;
    /// let handle = rt.handle();
    /// rt.run(move |worker| {
    ///     let handle = handle.clone();
    ///     async move {
    ///         if worker == 0 {
    ///             // Runs on worker 1; the result comes back here.
    ///             let id = handle.spawn_on(1, || async { giong::worker_id() }).await;
    ///             assert_eq!(id.unwrap(), 1);
    ///             handle.shutdown();
    ///         }
    ///         giong::shutdown_signal().await;
    ///     }
    /// })?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Panics
    ///
    /// Panics with [`Code::NoSuchWorker`] if `worker` is not below
    /// [`workers`](Self::workers).
    ///
    /// [`JoinError::Cancelled`]: crate::JoinError::Cancelled
    /// [`JoinError::Panic`]: crate::JoinError::Panic
    #[track_caller]
    pub fn spawn_on<F, Fut>(&self, worker: usize, f: F) -> RemoteJoinHandle<Fut::Output>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future + 'static,
        Fut::Output: Send + 'static,
    {
        let Some(shared) = self.rt.workers.get(worker) else {
            let workers = self.workers();
            panic!(
                "{}",
                crate::error::Error::new(
                    Code::NoSuchWorker,
                    format!("spawn_on was given worker {worker}, but the runtime has {workers} (0 to {})", workers.saturating_sub(1)),
                    "pass an index below Handle::workers(), such as `i % handle.workers()`.",
                )
            );
        };
        let (handle, job) = RemoteJoinHandle::new(f, panic::Location::caller());
        self.rt.sending(worker);
        // A stopped worker drops the job, which cancels the handle.
        if !shared.inject(Inject::Run(job)) {
            self.rt.received(worker);
        }
        handle
    }

    /// Starts a task on the first worker that has nothing else to run, and
    /// returns a handle to its result.
    ///
    /// Use it for work that may run anywhere, such as CPU-heavy jobs a
    /// request needs done: they go to idle workers rather than queueing
    /// behind the caller's other tasks. `f` waits in a queue shared by the
    /// runtime's workers; a worker whose own run queue is empty takes the
    /// next one, calls it, and runs the future it returns. An idle worker
    /// is woken for it. Busy workers also take one now and then, so a job
    /// is never stuck while every worker stays busy. Jobs start in the order
    /// they were queued.
    ///
    /// Only the start is balanced: the future stays on the worker that took
    /// `f` (giong never moves a running task, so tasks need not be `Send`).
    /// Otherwise it behaves like [`spawn_on`](Self::spawn_on): only `f` and
    /// the output cross threads, and the handle reports a panic or a
    /// cancellation the same way. Jobs still queued when the runtime stops,
    /// and jobs sent after it stopped (or to a runtime dropped without
    /// running), are dropped, which cancels their handles.
    ///
    /// ```no_run
    /// let rt = giong::Builder::new().workers(4).build()?;
    /// let handle = rt.handle();
    /// rt.run(move |worker| {
    ///     let handle = handle.clone();
    ///     async move {
    ///         if worker == 0 {
    ///             let jobs: Vec<_> = (0..8u64)
    ///                 .map(|n| handle.spawn_balanced(move || async move { (0..n * 1_000_000).sum::<u64>() }))
    ///                 .collect();
    ///             for job in jobs {
    ///                 job.await.unwrap();
    ///             }
    ///             handle.shutdown();
    ///         }
    ///         giong::shutdown_signal().await;
    ///     }
    /// })?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[track_caller]
    pub fn spawn_balanced<F, Fut>(&self, f: F) -> RemoteJoinHandle<Fut::Output>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future + 'static,
        Fut::Output: Send + 'static,
    {
        let (handle, job) = RemoteJoinHandle::new(f, panic::Location::caller());
        self.rt.push_job(job);
        handle
    }

    /// The index of the worker that looks least busy, for code that places
    /// work itself with [`spawn_on`](Self::spawn_on): a job, or the data a
    /// task on that worker needs. (giong's sockets and files stay on the
    /// worker that opened them; to spread new connections over the workers,
    /// bind each worker's listener with
    /// [`TcpListener::bind_balanced`](crate::net::TcpListener::bind_balanced).)
    ///
    /// The score is the worker's live tasks plus its runnable ones and the
    /// work sent to it that it has not started yet, plus one if it is awake
    /// (it is running something); the lowest wins, and ties
    /// favour the caller's own worker, then rotate. Each worker publishes
    /// these numbers between batches of tasks, so they can be slightly out
    /// of date. Calling this changes nothing; sending the work with
    /// [`spawn_on`](Self::spawn_on) counts it on the chosen worker at once,
    /// so that the next choice takes it into account.
    pub fn least_loaded_worker(&self) -> usize {
        self.rt.least_loaded(self.local_index())
    }

    /// How worker `worker` got its I/O driver (see [`DriverChoice`]), read
    /// from any thread; `None` until the worker has started.
    ///
    /// # Panics
    ///
    /// Panics with [`Code::NoSuchWorker`] if `worker` is not below
    /// [`workers`](Self::workers).
    pub fn driver_choice(&self, worker: usize) -> Option<DriverChoice> {
        let Some(shared) = self.rt.workers.get(worker) else {
            let workers = self.workers();
            panic!(
                "{}",
                crate::error::Error::new(
                    Code::NoSuchWorker,
                    format!(
                        "driver_choice was given worker {worker}, but the runtime has {workers} \
                         (0 to {})",
                        workers.saturating_sub(1)
                    ),
                    "pass an index below Handle::workers().",
                )
            );
        };
        shared.driver_choice.get().cloned()
    }

    /// What worker `worker` is doing and has done, read from any thread
    /// without disturbing it: see [`observe::Pulse`].
    ///
    /// # Panics
    ///
    /// Panics with [`Code::NoSuchWorker`] if `worker` is not below
    /// [`workers`](Self::workers).
    pub fn pulse(&self, worker: usize) -> Pulse {
        if worker >= self.rt.workers.len() {
            let workers = self.workers();
            panic!(
                "{}",
                crate::error::Error::new(
                    Code::NoSuchWorker,
                    format!(
                        "pulse was given worker {worker}, but the runtime has {workers} (0 to {})",
                        workers.saturating_sub(1)
                    ),
                    "pass an index below Handle::workers().",
                )
            );
        }
        self.rt.pulse_of(worker)
    }

    /// The hangs the runtime's hang guard has reported (see
    /// [`Builder::hang_guard`]), oldest first: the last 32, the one in
    /// progress included. Empty without a hang guard.
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// use std::time::Duration;
    ///
    /// let rt = giong::Builder::new()
    ///     .hang_guard(Duration::from_millis(100))
    ///     .build()?;
    /// let handle = rt.handle();
    /// rt.run(|_| async {
    ///     giong::shutdown_signal().await;
    /// })?;
    /// for hang in handle.hangs() {
    ///     println!("worker {} blocked {:?} in {:?}", hang.worker, hang.blocked, hang.task);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn hangs(&self) -> Vec<observe::Hang> {
        self.rt.hangs.list()
    }

    /// The waits the runtime's wait guard has reported (see
    /// [`Builder::wait_guard`]), oldest first: the last 32, of which those
    /// that are over give way first. Empty without a wait guard.
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// use std::time::Duration;
    ///
    /// let rt = giong::Builder::new()
    ///     .wait_guard(Duration::from_secs(5))
    ///     .build()?;
    /// let handle = rt.handle();
    /// rt.run(|_| async {
    ///     giong::shutdown_signal().await;
    /// })?;
    /// for wait in handle.stuck_waits() {
    ///     println!("{:?} waited {:?} for {:?}: {:?}", wait.task, wait.waited, wait.on, wait.cause);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn stuck_waits(&self) -> Vec<observe::StuckWait> {
        self.rt.waits.list()
    }

    /// The runtime's memory limit, what is used against it, the kernel's
    /// memory pressure and the stage giong is at (see
    /// [`Builder::memory_limit`]), as the runtime last read them: at most
    /// 50 ms old. Without a memory limit: no limit, nothing used, stage
    /// [`Normal`](observe::MemoryStage::Normal).
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// let rt = giong::Builder::new().memory_limit(256 << 20).build()?;
    /// let handle = rt.handle();
    /// rt.run(move |_| {
    ///     let handle = handle.clone();
    ///     async move {
    ///         let m = handle.memory();
    ///         println!("{} of {:?} bytes used, {:?}", m.used, m.limit, m.stage);
    ///     }
    /// })
    /// # }
    /// ```
    pub fn memory(&self) -> observe::Memory {
        self.rt
            .memory
            .as_ref()
            .map_or(observe::Memory::OFF, |m| m.memory())
    }

    /// Turns the timing of task polls on or off on every worker. While it is
    /// on, each worker reads the clock around every poll (two reads, some
    /// tens of nanoseconds) and adds the time to the place the task was
    /// spawned; [`observe::take_profile`] collects the result on a worker.
    /// Workers notice the change at their next batch of tasks.
    ///
    /// Under a capability grant (`giong::grant`, feature `grants`)
    /// it changes nothing: what is gathered is not that work's own.
    pub fn set_profiling(&self, on: bool) {
        if observe::by_granted_work() {
            return;
        }
        self.rt.set_measuring(PROFILING, on);
    }

    /// `true` while task polls are being timed (see
    /// [`set_profiling`](Self::set_profiling)).
    pub fn is_profiling(&self) -> bool {
        self.rt.profiling()
    }

    /// Turns request tracing on or off on every worker: see
    /// [`observe`](crate::observe#why-a-request-is-slow). While it is on,
    /// the protocol crates (`giong-http`) follow each request through its
    /// phases, the database clients time their waits, and every worker times
    /// each task poll to find the long ones; [`observe::take_requests`]
    /// collects the result on a worker. Turned off, it costs one read of a
    /// thread-local per request. Workers notice the change at their next
    /// batch of tasks; requests already in flight then are not traced, and
    /// requests still in flight when it is turned off are not counted.
    ///
    /// Under a capability grant (`giong::grant`, feature `grants`)
    /// it changes nothing, as [`set_profiling`](Self::set_profiling).
    ///
    /// ```
    /// let rt = giong::Builder::new().workers(1).build()?;
    /// let handle = rt.handle();
    /// handle.set_request_tracing(true);
    /// assert!(handle.is_request_tracing());
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn set_request_tracing(&self, on: bool) {
        if observe::by_granted_work() {
            return;
        }
        if on && !self.is_request_tracing() {
            self.rt.trace_window.fetch_add(1, Ordering::Relaxed);
        }
        self.rt.set_measuring(TRACING, on);
    }

    /// `true` while requests are traced (see
    /// [`set_request_tracing`](Self::set_request_tracing)).
    pub fn is_request_tracing(&self) -> bool {
        self.rt.measuring() & TRACING != 0
    }

    /// The caller's worker index, if it runs on a worker of this runtime.
    fn local_index(&self) -> Option<usize> {
        try_with_worker(|w| Arc::ptr_eq(&w.rt, &self.rt).then_some(w.index)).flatten()
    }
}

impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handle")
            .field("workers", &self.workers())
            .finish()
    }
}

/// A handle to the runtime the current task is running on.
///
/// # Panics
///
/// Panics when called outside of a giong runtime.
pub fn handle() -> Handle {
    with_worker(|w| Handle { rt: w.rt.clone() })
}

/// Index of the worker the current task is running on (`0..workers`).
///
/// # Panics
///
/// Panics when called outside of a giong runtime.
pub fn worker_id() -> usize {
    with_worker(|w| w.index)
}

/// [`Builder::lifo_slot`] for a builder that did not set it: `true` when
/// `GIONG_LIFO_SLOT=1`. A test and benchmark hook, like `GIONG_RECV_MODE`:
/// it runs a whole test suite (or a benchmark that builds its runtime with
/// `Builder::new()`) with the slot on, without rebuilding it.
fn lifo_slot_from_env() -> bool {
    std::env::var_os("GIONG_LIFO_SLOT").is_some_and(|v| v == "1")
}

/// [`Builder::max_send_delay`] for a worker on `kind`, in the driver's ticks.
fn send_delay_ticks(delay: Option<Duration>, kind: DriverKind) -> Option<u32> {
    #[cfg(target_os = "linux")]
    if matches!(kind, DriverKind::IoUring) {
        return delay.map(crate::driver::delay_ticks);
    }
    let _ = (delay, kind);
    None
}

/// The I/O driver of the worker the current task is running on: io_uring,
/// or epoll where io_uring is not available (see [`Builder::driver`]).
///
/// # Panics
///
/// Panics when called outside of a giong runtime.
pub fn driver_kind() -> DriverKind {
    with_worker(|w| w.driver_kind)
}

/// How the worker the current task is running on got its I/O driver: which
/// one, who chose it, why io_uring is not used if giong fell back to epoll,
/// and the kernel bugs giong works around. Its `Display` form is one line,
/// for a startup log:
///
/// ```no_run
/// giong::block_on(async {
///     println!("giong driver: {}", giong::driver_choice());
/// });
/// ```
///
/// # Panics
///
/// Panics when called outside of a giong runtime.
pub fn driver_choice() -> DriverChoice {
    with_worker(|w| {
        w.shared
            .driver_choice
            .get()
            .cloned()
            .expect("giong: a running worker has a driver")
    })
}

/// Index of the worker the current thread runs, or `None` outside of a giong
/// runtime. For code that may also run elsewhere, such as a log writer.
pub fn try_worker_id() -> Option<usize> {
    try_with_worker(|w| w.index)
}

/// Future returned by [`shutdown_signal`].
pub struct ShutdownSignal {
    /// Registration in the worker's waiter list, and that worker's uid. The
    /// runtime is reached through the worker: no reference of its own, so
    /// that a signal made for every wait (giong-http makes one per request
    /// on a keep-alive connection) touches no count shared by the workers.
    key: Option<(usize, usize)>,
    /// Registered with one worker thread.
    _not_send: PhantomData<*const ()>,
}

impl ShutdownSignal {
    fn unregister(&mut self) {
        if let Some((key, uid)) = self.key.take() {
            let waker = try_with_worker(|w| {
                // After a shutdown the waiter list has been emptied and the
                // key is stale.
                if w.shared.uid == uid && !w.draining.get() && !w.rt.shutdown.load(Ordering::SeqCst)
                {
                    w.shutdown_waiters
                        .try_borrow_mut()
                        .ok()
                        .and_then(|mut waiters| waiters.remove(key))
                } else {
                    None
                }
            });
            drop(waker);
        }
    }
}

impl Future for ShutdownSignal {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // The flag is set *before* the wake-up is injected into this worker,
        // and this thread drains injected work only after we return, so a
        // registration made here cannot miss it.
        let registered = self.key;
        let key = with_worker(|w| {
            if w.shutting_down() {
                return None;
            }
            // Declared first, so dropped once the list is not borrowed: the
            // last waker of a task may take a signal of its own with it.
            let _old;
            let uid = w.shared.uid;
            let mut waiters = w.shutdown_waiters.borrow_mut();
            if let Some((key, owner)) = registered {
                if owner == uid {
                    if let Some(waker) = waiters.get_mut(key) {
                        if !wakes_same(waker, cx.waker()) {
                            _old = mem::replace(waker, kept_waker(cx.waker()));
                        }
                        return Some((key, uid));
                    }
                }
            }
            Some((waiters.insert(kept_waker(cx.waker())), uid))
        });
        self.key = key;
        match key {
            Some(_) => Poll::Pending,
            None => Poll::Ready(()),
        }
    }
}

impl Drop for ShutdownSignal {
    fn drop(&mut self) {
        self.unregister();
    }
}

/// Resolves once a shutdown of the current runtime has been requested, via
/// [`Handle::shutdown`] or a signal (see [`Builder::shutdown_on_signals`]), or
/// once the current worker's main future has completed and the worker is
/// draining its remaining tasks (see [`Builder::shutdown_grace`]).
///
/// # Panics
///
/// Panics when called outside of a giong runtime.
pub fn shutdown_signal() -> ShutdownSignal {
    with_worker(|_| ());
    ShutdownSignal {
        key: None,
        _not_send: PhantomData,
    }
}

/// `true` once [`shutdown_signal`] would resolve on the current worker: a
/// shutdown has been requested, or the worker is draining its remaining tasks.
/// A cheap check for loops that are busy rather than waiting.
///
/// # Panics
///
/// Panics when called outside of a giong runtime.
pub fn is_shutting_down() -> bool {
    with_worker(|w| w.shutting_down())
}

/// Runs `fut` until it completes or a shutdown is requested, whichever comes
/// first. Returns `None` if the shutdown won.
///
/// ```no_run
/// # async fn demo(listener: giong::net::TcpListener) {
/// while let Some(conn) = giong::until_shutdown(listener.accept()).await {
///     // handle `conn`
/// }
/// # }
/// ```
///
/// # Panics
///
/// Panics when called outside of a giong runtime.
pub fn until_shutdown<F: Future>(fut: F) -> UntilShutdown<F> {
    UntilShutdown {
        fut,
        signal: shutdown_signal(),
    }
}

/// Future returned by [`until_shutdown`]: `Some` with the output of the
/// future it wraps, or `None` if a shutdown was requested first. Only as
/// large as the wrapped future plus a [`ShutdownSignal`].
#[must_use = "futures do nothing unless awaited"]
pub struct UntilShutdown<F> {
    /// Pinned with the `UntilShutdown`: never moved out.
    fut: F,
    signal: ShutdownSignal,
}

impl<F: Future> Future for UntilShutdown<F> {
    type Output = Option<F::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: `fut` is structurally pinned: it is only reached through
        // the pinned reference made here and never moved. `ShutdownSignal`
        // is `Unpin`.
        let this = unsafe { self.get_unchecked_mut() };
        if Pin::new(&mut this.signal).poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        // SAFETY: `fut` is structurally pinned (see above).
        unsafe { Pin::new_unchecked(&mut this.fut) }
            .poll(cx)
            .map(Some)
    }
}

impl<F> std::fmt::Debug for UntilShutdown<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UntilShutdown").finish_non_exhaustive()
    }
}

// ------------------------------------------------------------------- debugging

/// Counters of the current worker, read with
/// [`worker_stats`](crate::observe::worker_stats).
///
/// Cheap to take (a few loads), so tests can check that what they started
/// has ended: once every operation is done or dropped, `tracked_ops` and
/// `inflight` go back to what they were, and `free_recv_buffers` to
/// `recv_buffers`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct WorkerStats {
    /// Live tasks, including the caller.
    pub tasks: usize,
    /// Operations tracked by the driver (in flight or awaiting collection).
    pub tracked_ops: usize,
    /// SQEs whose final completion has not been seen yet.
    pub inflight: usize,
    /// Receive buffers not in use (lent to the kernel, or spare).
    pub free_recv_buffers: usize,
    /// Size of the receive buffer pool.
    pub recv_buffers: usize,
    /// Armed timers.
    pub timers: usize,
    /// Received bytes the driver moved from pool buffers to the heap so far,
    /// because their reader fell behind while the pool ran low.
    pub recv_copied: u64,
}

/// The current worker's [`WorkerStats`]: its live tasks, the I/O it
/// tracks, its receive buffers and timers.
///
/// ```
/// giong::block_on(async {
///     let before = giong::observe::worker_stats();
///     giong::time::sleep(std::time::Duration::from_millis(1)).await;
///     assert_eq!(giong::observe::worker_stats().timers, before.timers);
/// });
/// ```
///
/// # Panics
///
/// Panics when called outside of a giong runtime (`GIONG-E0011`).
pub fn worker_stats() -> WorkerStats {
    with_worker(|w| {
        let driver = w.driver.borrow();
        WorkerStats {
            tasks: w.tasks.borrow().len(),
            tracked_ops: driver.tracked_ops(),
            inflight: driver.inflight(),
            free_recv_buffers: w.pool.free(),
            recv_buffers: w.pool.count() as usize,
            timers: w.timers.borrow().len(),
            recv_copied: driver.recv_copied(),
        }
    })
}

// -------------------------------------------------------------------- affinity

/// How many CPUs the process may use, as the standard library sees it: the
/// affinity mask, lowered by a cgroup CPU quota. `None` if it cannot tell.
fn parallelism() -> Option<usize> {
    thread::available_parallelism().ok().map(|n| n.get())
}

/// The default worker count: one per CPU the process may use. `allowed` is
/// the number of CPUs in the affinity mask, `parallelism` what
/// [`parallelism`] found (the mask, or a CPU quota if that is lower).
fn default_workers(allowed: usize, parallelism: Option<usize>) -> usize {
    match parallelism {
        Some(p) => allowed.min(p),
        None => allowed,
    }
    .max(1)
}

/// What decided on `workers`, the [`default_workers`] with `allowed` CPUs in
/// the affinity mask (see [`Handle::workers_from`]).
fn default_from(workers: usize, allowed: usize) -> &'static str {
    if workers < allowed {
        "cpu_quota"
    } else {
        "cpus"
    }
}

/// Workers are pinned by default only where the process may use every CPU of
/// its affinity mask. Under a CPU quota smaller than the mask, the CPUs are
/// shared with other processes, and pinning would stack the workers of every
/// such process on the lowest-numbered CPUs.
fn pin_by_default(allowed: usize, parallelism: Option<usize>) -> bool {
    parallelism.map_or(true, |p| p >= allowed)
}

/// CPUs the calling thread is allowed to run on.
fn allowed_cpus() -> Vec<usize> {
    sys::allowed_cpus()
}

fn pin_to_cpu(cpu: usize) {
    sys::pin_to_cpu(cpu);
}

/// Tests only: CPU time of the workers' threads made up by a test instead
/// of read from the kernel, so that tests of balanced listeners do not
/// depend on how the machine schedules threads (a worker kept busy can get
/// no CPU for tens of milliseconds on a crowded runner, and then really is
/// idle).
#[cfg(all(test, target_os = "linux", not(miri)))]
pub(crate) mod fake_cpu {
    use std::sync::{Mutex, MutexGuard};

    /// CPU time of worker `i` started at `started`, in nanoseconds.
    type Cpu = fn(usize, u64) -> u64;

    static FAKE: Mutex<Option<Cpu>> = Mutex::new(None);
    /// Held by every test that reads workers' CPU time, faked or not.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    /// Until the guard is dropped, worker `i`'s thread has used
    /// `cpu(i, started)` nanoseconds of CPU time, `started` being when it
    /// started on `observe::clock_ns`; `None`: the real CPU time.
    pub(crate) fn set(cpu: Option<Cpu>) -> Guard {
        let one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        *FAKE.lock().unwrap_or_else(|e| e.into_inner()) = cpu;
        Guard { _one: one }
    }

    pub(crate) struct Guard {
        _one: MutexGuard<'static, ()>,
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            *FAKE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    pub(super) fn read(i: usize, started: u64) -> Option<u64> {
        let fake = *FAKE.lock().unwrap_or_else(|e| e.into_inner());
        fake.map(|cpu| cpu(i, started))
    }
}

/// The CPUs the process could use when a runtime first pinned its workers,
/// for giong's own threads to go back to.
static UNPINNED: OnceLock<Vec<usize>> = OnceLock::new();

/// Starts the wait guard of `rt` for waits of `after`, unless that is zero.
fn start_wait_guard(rt: &Arc<RuntimeShared>, after: Duration) -> Option<observe::WaitGuard> {
    if after.is_zero() {
        return None;
    }
    rt.set_measuring(WATCHING, true);
    observe::WaitGuard::start(rt.clone(), after)
}

/// Starts one of giong's own threads (blocking pools, the accept and signal
/// threads, a recording's writer) on every CPU the process could use before
/// workers were pinned. A thread inherits the CPUs of the thread that starts
/// it, and these start on demand, mostly from a worker: left as they are,
/// they would all run on that worker's one CPU and take turns with it
/// (#647). On Linux the starting thread widens its own CPUs around the
/// spawn ([`unpinned`]), so the new thread has every CPU from its first
/// instruction: setting them from inside the new thread left it on the
/// worker's CPU until it first ran, which a busy or slow machine can delay
/// past the moment it is needed.
pub(crate) fn spawn_helper<F, T>(
    builder: thread::Builder,
    f: F,
) -> io::Result<thread::JoinHandle<T>>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    #[cfg(target_os = "linux")]
    {
        unpinned(|| builder.spawn(f))
    }
    #[cfg(not(target_os = "linux"))]
    {
        builder.spawn(move || {
            if let Some(cpus) = UNPINNED.get() {
                sys::set_cpus(cpus);
            }
            f()
        })
    }
}

/// Runs `f`, which starts a child process or one of giong's own threads
/// ([`spawn_helper`]), with the calling thread on every CPU the process
/// could use before workers were pinned, then puts the thread back on the
/// CPUs it had. A Linux child process or thread inherits the CPUs of the
/// thread that starts it, and [`process::Command`] starts children from a
/// worker: left as it is, every program a service runs would run on that
/// worker's one CPU, and see one CPU (`nproc`) when it sizes its own
/// threads (#652). Costs three system calls next to the spawn's own when the
/// caller is pinned, one when it is not, and none when no worker was ever
/// pinned.
///
/// [`process::Command`]: crate::process::Command
#[cfg(target_os = "linux")]
pub(crate) fn unpinned<R>(f: impl FnOnce() -> R) -> R {
    /// Puts the thread back on its own CPUs, even if `f` panics.
    struct Back(Vec<usize>);
    impl Drop for Back {
        fn drop(&mut self) {
            sys::set_cpus(&self.0);
        }
    }
    let Some(cpus) = UNPINNED.get() else {
        return f();
    };
    let own = sys::allowed_cpus();
    if own == *cpus {
        return f();
    }
    sys::set_cpus(cpus);
    let _back = Back(own);
    f()
}

#[cfg(test)]
mod tests {
    use super::{
        default_from, default_workers, pin_by_default, thread_limit_error, Builder, Deferred,
    };
    use crate::error::{code, Code};
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn a_worker_that_panics_while_starting_fails_the_runtime_at_once() {
        let ran = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = ran.clone();
        let result = std::panic::catch_unwind(|| {
            let mut builder = super::Builder::new().workers(3);
            builder.panic_on_start = Some(1);
            builder.build().unwrap().run(move |_| {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            })
        });
        let payload = result.expect_err("the runtime ran with a worker fewer");
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .unwrap_or("");
        assert!(message.contains("failed to start"), "{message:?}");
        assert_eq!(ran.load(Ordering::SeqCst), 0, "workers ran user code");
    }

    /// Aborted tasks are done too: a server that drops its task groups has
    /// as much to give back as one whose tasks end by themselves.
    #[test]
    fn a_burst_of_aborted_tasks_counts_as_done() {
        crate::block_on(async {
            let looking = || super::with_worker(|w| w.park_work.get() & super::PARK_QUIET != 0);
            let tasks: Vec<_> = (0..super::QUIET_TASKS)
                .map(|_| crate::spawn(std::future::pending::<()>()))
                .collect();
            assert!(!looking());
            for task in &tasks {
                task.abort();
                // A second abort counts nothing.
                task.abort();
            }
            let done = super::with_worker(|w| w.tasks_done.get());
            assert_eq!(done, super::QUIET_TASKS);
            assert!(looking());
        });
    }

    /// The buffer of a burst of work from other threads is given back once
    /// the burst is over, neither buffer of the pair kept.
    #[test]
    fn a_burst_of_injected_work_leaves_no_large_buffer() {
        crate::block_on(async {
            for _ in 0..4 * super::INJECTED_KEPT {
                super::with_worker(|w| w.shared.inject(super::Inject::Poke));
            }
            // Each turn swaps the two buffers.
            for _ in 0..3 {
                super::with_worker(|w| w.shared.inject(super::Inject::Poke));
                crate::yield_now().await;
            }
            super::with_worker(|w| {
                let drained = w.injected.take();
                let room = drained
                    .capacity()
                    .max(super::lock(&w.shared.injector).capacity());
                assert!(room <= super::INJECTED_KEPT, "room for {room} items kept");
            });
        });
    }

    /// A server makes a shutdown signal for every wait: one that is dropped
    /// takes its place in the worker's list with it.
    #[test]
    fn a_dropped_shutdown_signal_leaves_the_list() {
        use std::future::Future;
        crate::block_on(async {
            let listed = || super::with_worker(|w| w.shutdown_waiters.borrow().len());
            let before = listed();
            for _ in 0..3 {
                let mut signal = std::pin::pin!(super::shutdown_signal());
                std::future::poll_fn(|cx| {
                    assert!(signal.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
                assert_eq!(listed(), before + 1);
            }
            assert_eq!(listed(), before);
        });
    }

    /// Every kind of deferred work keeps `close_deferred` from skipping the
    /// turn: on Windows a socket alone was ignored, and stayed open (#289).
    /// A burst of tasks and timers leaves neither table behind once it is
    /// over (#292): the worker gives them back before it sleeps.
    /// A burst of short tasks that is over gives its memory back within a
    /// few quiet seconds; a worker that keeps busy after it stops looking
    /// (its sleeps are its own again) until another burst is done.
    #[test]
    #[cfg_attr(miri, ignore = "sleeps for seconds")]
    fn a_quiet_second_after_a_burst_gives_memory_back() {
        use std::time::{Duration, Instant};
        super::Builder::new()
            .workers(1)
            .build()
            .unwrap()
            .run(|_| async {
                let looking = || super::with_worker(|w| w.park_work.get() & super::PARK_QUIET != 0);
                let burst = || async {
                    let tasks: Vec<_> = (0..super::QUIET_TASKS)
                        .map(|i| crate::spawn(async move { i }))
                        .collect();
                    for task in tasks {
                        task.await.unwrap();
                    }
                };
                assert!(!looking(), "looking before any burst");
                burst().await;
                assert!(looking(), "a burst of {} tasks", super::QUIET_TASKS);
                // Another release (a trimmed table, another test's worker)
                // may hold off the allocator for a while: wait it out.
                let start = Instant::now();
                while looking() {
                    assert!(
                        start.elapsed() < Duration::from_secs(70),
                        "never gave the burst's memory back"
                    );
                    crate::time::sleep(Duration::from_millis(250)).await;
                }
                assert!(
                    start.elapsed() >= super::QUIET,
                    "released before a quiet second"
                );

                // Busy (a poll a millisecond) with no task done: stops
                // looking after one second.
                burst().await;
                assert!(looking(), "a second burst");
                let start = Instant::now();
                while looking() {
                    assert!(
                        start.elapsed() < Duration::from_secs(5),
                        "a busy worker kept looking"
                    );
                    crate::time::sleep(Duration::from_millis(1)).await;
                }
                let done = super::with_worker(|w| w.tasks_done.get());
                assert_eq!(
                    super::with_worker(|w| w.quiet_from.get()),
                    done + super::QUIET_TASKS
                );
            })
            .unwrap();
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "50,000 tasks, minutes long under Miri; slab tests cover the trim"
    )]
    fn a_burst_of_tasks_and_timers_gives_its_tables_back() {
        use std::time::Duration;
        super::Builder::new()
            .workers(1)
            .build()
            .unwrap()
            .run(|_| async {
                let tables = || {
                    super::with_worker(|w| {
                        (
                            w.tasks.borrow().slots(),
                            w.queue.borrow().capacity(),
                            w.timers.borrow().slots(),
                        )
                    })
                };
                let burst = 50_000;
                let handles: Vec<_> = (0..burst)
                    .map(|_| {
                        crate::spawn(async {
                            crate::time::sleep(Duration::from_millis(20)).await;
                        })
                    })
                    .collect();
                // Every task runs once and sets its timer.
                crate::executor::yield_now().await;
                let (tasks, queue, timers) = tables();
                assert!(tasks >= burst, "{tasks}");
                assert!(queue >= burst, "{queue}");
                assert!(timers >= burst, "{timers}");
                for handle in handles {
                    handle.await.unwrap();
                }
                // Each try that leaves a table big (a live timer near its
                // end) waits twice as long for the next: a few sleeps.
                let mut left = tables();
                for _ in 0..64 {
                    crate::time::sleep(Duration::from_micros(100)).await;
                    left = tables();
                    if left.0 < 64 && left.1 < 64 && left.2 < 64 {
                        break;
                    }
                }
                assert!(left.0 < 64 && left.1 < 64 && left.2 < 64, "{left:?}");
            })
            .unwrap();
    }

    #[test]
    fn a_deferred_close_of_any_kind_is_work() {
        assert!(Deferred::default().is_empty());
        #[cfg(unix)]
        {
            let mut deferred = Deferred::default();
            deferred.closes.push(-1);
            assert!(!deferred.is_empty());
        }
        let mut deferred = Deferred::default();
        deferred.multis.push(0);
        assert!(!deferred.is_empty());
        #[cfg(windows)]
        {
            let mut deferred = Deferred::default();
            deferred.sock_closes.push(super::sys::RawSock::MAX);
            assert!(!deferred.is_empty());
            let mut deferred = Deferred::default();
            deferred.file_closes.push(std::ptr::null_mut());
            assert!(!deferred.is_empty());
        }
    }

    #[test]
    fn a_worker_thread_that_cannot_start_says_why() {
        // What the kernel says: `EAGAIN` on Unix. Windows has no such
        // number (11 is another error there), so the kind stands in for it.
        #[cfg(unix)]
        let eagain = io::Error::from_raw_os_error(libc::EAGAIN);
        #[cfg(windows)]
        let eagain = io::Error::from(io::ErrorKind::WouldBlock);
        let words = eagain.to_string();
        let e = thread_limit_error(2, 4, eagain);
        assert_eq!(code(&e), Some(Code::ThreadLimit));
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
        let text = e.to_string();
        assert!(
            text.starts_with("GIONG-E0020: could not start worker thread 3 of 4"),
            "{text}"
        );
        assert!(text.contains("--pids-limit"), "{text}");
        assert!(text.contains("Builder::workers"), "{text}");
        let source = std::error::Error::source(e.get_ref().unwrap()).unwrap();
        assert_eq!(source.to_string(), words);
    }

    #[test]
    #[cfg(unix)]
    fn only_eagain_is_a_thread_limit() {
        use super::out_of_threads;
        assert!(out_of_threads(&io::Error::from_raw_os_error(libc::EAGAIN)));
        // No memory for the thread's stack: no thread limit to raise.
        assert!(!out_of_threads(&io::Error::from_raw_os_error(libc::ENOMEM)));
        assert!(!out_of_threads(&io::Error::from(io::ErrorKind::WouldBlock)));
    }

    #[test]
    fn a_handle_says_what_decided_the_number_of_workers() {
        let from = |b: Builder| b.build().unwrap().handle().workers_from();
        assert_eq!(from(Builder::new().workers(1)), "set");
        assert_ne!(from(Builder::new()), "set");
        let one = Builder::new().block_on(async { crate::runtime::handle().workers_from() });
        assert_eq!(one.unwrap(), "set");
        assert_eq!(default_from(2, 64), "cpu_quota");
        assert_eq!(default_from(64, 64), "cpus");
        assert_eq!(default_from(1, 0), "cpus");
    }

    #[test]
    fn the_default_worker_count_follows_the_cpu_quota() {
        // No quota: one worker per CPU of the affinity mask.
        assert_eq!(default_workers(64, Some(64)), 64);
        // A container limited to 2 CPUs on a 64-core node (the affinity mask
        // still lists all 64): 2 workers, not 64 throttled ones.
        assert_eq!(default_workers(64, Some(2)), 2);
        // A cpuset of 4 CPUs: 4, whatever the quota says above that.
        assert_eq!(default_workers(4, Some(4)), 4);
        // The standard library cannot tell: the affinity mask.
        assert_eq!(default_workers(8, None), 8);
        // Never zero.
        assert_eq!(default_workers(0, None), 1);
        assert_eq!(default_workers(0, Some(1)), 1);
    }

    #[test]
    fn workers_are_pinned_by_default_only_on_cpus_of_their_own() {
        assert!(pin_by_default(64, Some(64)));
        assert!(pin_by_default(4, None));
        // Under a quota the CPUs are shared: leave the workers to the
        // scheduler rather than stack every process on CPUs 0 and 1.
        assert!(!pin_by_default(64, Some(2)));
    }

    /// A worker's CPU time is read from its thread's clock and grows while
    /// it works.
    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn a_working_worker_shows_cpu_time() {
        let _real = super::fake_cpu::set(None);
        let rt = crate::Builder::new()
            .workers(1)
            .balance_by_cpu_time(true)
            .build()
            .unwrap();
        let shared = rt.shared.clone();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let s = seen.clone();
        rt.run(move |_| {
            let (shared, seen) = (shared.clone(), s.clone());
            async move {
                // gVisor counts a thread's CPU time in coarse steps, and
                // can still read 0 (no figure) this early.
                let Some((before, _)) = shared.busy_ns_of(0) else {
                    eprintln!("skipped: no CPU time for this thread yet");
                    assert!(std::env::var_os("GIONG_TEST_GVISOR").is_some());
                    return;
                };
                // Linux moves the clock at once; up to a second for a
                // kernel that counts in ticks.
                let start = std::time::Instant::now();
                let mut after = before;
                while after <= before && start.elapsed() < std::time::Duration::from_secs(1) {
                    std::hint::spin_loop();
                    after = shared.busy_ns_of(0).map_or(before, |(cpu, _)| cpu);
                }
                *seen.lock().unwrap() = Some((before, after));
            }
        })
        .unwrap();
        let Some((before, after)) = *seen.lock().unwrap() else {
            return;
        };
        assert!(after > before, "{before} then {after}");
    }

    /// A thread CPU clock that reads 0, as gVisor's can, gives no figure,
    /// so that counts of tasks decide.
    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn a_cpu_clock_that_reads_zero_gives_no_figure() {
        let _fake = super::fake_cpu::set(Some(|_, _| 0));
        let rt = crate::Builder::new()
            .workers(1)
            .balance_by_cpu_time(true)
            .build()
            .unwrap();
        let shared = rt.shared.clone();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Some((0, 0))));
        let s = seen.clone();
        rt.run(move |_| {
            let (shared, seen) = (shared.clone(), s.clone());
            async move {
                *seen.lock().unwrap() = shared.busy_ns_of(0);
            }
        })
        .unwrap();
        assert_eq!(*seen.lock().unwrap(), None);
    }

    /// Time spent spinning for work is taken off a worker's CPU time.
    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn time_spent_spinning_for_work_is_not_busy() {
        const CPU: u64 = 1_000_000_000_000;
        let _fake = super::fake_cpu::set(Some(|_, _| CPU));
        let rt = crate::Builder::new()
            .workers(1)
            .balance_by_cpu_time(true)
            .spin_before_park(std::time::Duration::from_secs(10))
            .build()
            .unwrap();
        let shared = rt.shared.clone();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let s = seen.clone();
        rt.run(move |_| {
            let (shared, seen) = (shared.clone(), s.clone());
            async move {
                // Nothing to do until the timer: the worker spins.
                crate::time::sleep(std::time::Duration::from_millis(20)).await;
                let spun = shared.workers[0].counters.spin_ns();
                let (busy, _) = shared.busy_ns_of(0).unwrap();
                *seen.lock().unwrap() = Some((spun, busy));
            }
        })
        .unwrap();
        let (spun, busy) = seen.lock().unwrap().unwrap();
        assert!(spun > 0, "the worker did not spin");
        assert_eq!(busy, CPU - spun);
    }
    /// Nanoseconds a worker with `spin_when_busy(spin)` spent spinning while
    /// its main task slept `sleeps` in turn.
    #[cfg(all(target_os = "linux", not(miri)))]
    fn spun_when_busy(spin: std::time::Duration, sleeps: &'static [u64]) -> u64 {
        let _fake = super::fake_cpu::set(Some(|_, _| 1_000_000_000_000));
        let rt = crate::Builder::new()
            .workers(1)
            .balance_by_cpu_time(true)
            .spin_when_busy(spin)
            .build()
            .unwrap();
        let shared = rt.shared.clone();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let s = seen.clone();
        rt.run(move |_| {
            let (shared, seen) = (shared.clone(), s.clone());
            async move {
                for &ms in sleeps {
                    crate::time::sleep(std::time::Duration::from_millis(ms)).await;
                }
                *seen.lock().unwrap() = Some(shared.workers[0].counters.spin_ns());
            }
        })
        .unwrap();
        let spun = seen.lock().unwrap().take().unwrap();
        spun
    }

    /// A worker whose sleeps are longer than its `spin_when_busy` time
    /// sleeps at once, as without it.
    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn an_idle_worker_does_not_spin_when_busy() {
        assert_eq!(
            spun_when_busy(std::time::Duration::from_millis(5), &[20, 20, 20]),
            0
        );
    }

    /// A sleep that crosses a timer wheel's 64 ms boundary wakes the worker
    /// at the boundary to move the timer down a level, with no task to
    /// poll, and then sleeps the short rest: that rest is no sign of busy
    /// times (it made the worker spin on Linux 5.15 CI, where the slow start
    /// moved the second of three 20 ms sleeps across a boundary).
    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn a_timer_cascade_does_not_make_an_idle_worker_spin_when_busy() {
        // From the wheel's start: 40 ms, then 25 more, which wakes at 64 ms
        // and sleeps about 1 ms more, then 20 more.
        assert_eq!(
            spun_when_busy(std::time::Duration::from_millis(10), &[40, 25, 20]),
            0
        );
    }

    /// After a sleep shorter than its `spin_when_busy` time, a worker spins
    /// before the next one.
    #[cfg(all(target_os = "linux", not(miri)))]
    #[test]
    fn a_worker_with_short_sleeps_spins_when_busy() {
        let spun = spun_when_busy(std::time::Duration::from_millis(50), &[2, 2, 2]);
        assert!(spun > 0, "the worker did not spin");
    }
}
