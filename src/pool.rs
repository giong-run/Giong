//! A pool of plain threads that grows on demand and shrinks when idle.
//!
//! The blocking and compute lanes of [`crate::lane`] use it; the drivers'
//! file pool (`driver::blocking`) has its own, which also starts threads
//! past its limit when every thread is stuck. A thread starts whenever more jobs are queued than idle
//! threads can take, up to the pool's limit, and ends after its idle time
//! without work: a job that blocks for a long time holds up only its own
//! thread.
//!
//! A pool with [`PoolConfig::fair`] (the compute lane) keeps one queue per
//! class of jobs, a [`Budget`](crate::budget::Budget) each, and gives the
//! next free thread to the class that has used the least thread time for
//! its weight (start-time fair queueing, as Linux's CFS does for threads):
//! a class with long jobs cannot make another class's short jobs wait for
//! more than about one of its jobs per thread. Other pools are plain FIFOs.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use crate::runtime::lock;

pub(crate) type Job = Box<dyn FnOnce() + Send>;

/// How a pool behaves.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PoolConfig {
    /// The name of its threads, as `top -H` and debuggers show it.
    pub(crate) name: &'static str,
    /// The most threads at once.
    pub(crate) max_threads: usize,
    /// How long a thread waits for work before it ends.
    pub(crate) idle: Duration,
    /// How far above the workers' nice value its threads' is, set on start
    /// (0: the workers' own). On Linux the nice value belongs to each
    /// thread; on macOS, where it belongs to the process, the threads take a
    /// lower quality-of-service class instead (see
    /// `sys::lower_thread_priority`).
    pub(crate) nice: i32,
    /// Stack size of its threads; `None` for the standard library's default.
    pub(crate) stack_size: Option<usize>,
    /// One queue per class, served by thread time used for the class's
    /// weight, instead of one FIFO.
    pub(crate) fair: bool,
}

/// The class of jobs queued with [`Pool::spawn`]: no budget.
pub(crate) const NO_CLASS: u64 = 0;

/// Virtual time is thread time in nanoseconds times this, over the weight.
const WEIGHT_SCALE: u64 = 1024;

/// Classes remembered before the first sweep of the idle ones (see
/// [`Queue::sweep`]).
const SWEEP_MIN: usize = 64;

/// What a class belongs to (its budget): once nothing holds it, no job of
/// the class can come again. `None` for [`NO_CLASS`], which lives as long
/// as the pool.
pub(crate) type Owner = Option<Weak<dyn Send + Sync>>;

struct Class {
    jobs: VecDeque<Job>,
    /// Thread time this class has used, scaled by [`WEIGHT_SCALE`] over its
    /// weight. Only compared with other classes' virtual time.
    vtime: u64,
    weight: u64,
    /// Jobs of the class running now.
    running: usize,
    owner: Owner,
}

/// The queue of a pool: one FIFO, or one per class served fairly.
#[derive(Default)]
struct Queue {
    /// The single FIFO of a pool that is not fair.
    fifo: VecDeque<Job>,
    classes: HashMap<u64, Class>,
    /// Classes with queued jobs, by virtual time.
    ready: BTreeSet<(u64, u64)>,
    /// The virtual time of the job started last: a class that had nothing
    /// queued starts from here, so time it spent idle is no credit.
    floor: u64,
    len: usize,
    /// Remembered classes at which the next sweep runs.
    sweep_at: usize,
}

impl Queue {
    fn push(&mut self, fair: bool, class: u64, weight: u32, owner: Owner, job: Job) {
        self.len += 1;
        if !fair {
            self.fifo.push_back(job);
            return;
        }
        if self.classes.len() >= self.sweep_at.max(SWEEP_MIN) && !self.classes.contains_key(&class)
        {
            self.sweep();
        }
        let floor = self.floor;
        let c = self.classes.entry(class).or_insert_with(|| Class {
            jobs: VecDeque::new(),
            vtime: floor,
            weight: 1,
            running: 0,
            owner,
        });
        c.weight = u64::from(weight.max(1));
        if c.jobs.is_empty() {
            c.vtime = c.vtime.max(floor);
            self.ready.insert((c.vtime, class));
        }
        c.jobs.push_back(job);
    }

    fn pop(&mut self, fair: bool) -> Option<(u64, Job)> {
        if !fair {
            let job = self.fifo.pop_front()?;
            self.len -= 1;
            return Some((NO_CLASS, job));
        }
        let (vtime, class) = self.ready.pop_first()?;
        let c = self.classes.get_mut(&class).expect("a ready class exists");
        let job = c.jobs.pop_front().expect("a ready class has a job");
        c.running += 1;
        if !c.jobs.is_empty() {
            self.ready.insert((vtime, class));
        }
        self.floor = self.floor.max(vtime);
        self.len -= 1;
        Some((class, job))
    }

    /// A job of `class` ran for `took`.
    fn charge(&mut self, class: u64, took: Duration) {
        let floor = self.floor;
        let Some(c) = self.classes.get_mut(&class) else {
            return;
        };
        c.running -= 1;
        let nanos = u64::try_from(took.as_nanos()).unwrap_or(u64::MAX);
        let next = c
            .vtime
            .saturating_add(nanos.saturating_mul(WEIGHT_SCALE) / c.weight);
        if !c.jobs.is_empty() {
            self.ready.remove(&(c.vtime, class));
            self.ready.insert((next, class));
        }
        c.vtime = next;
        if c.jobs.is_empty() && c.running == 0 && c.vtime <= floor {
            // Nothing to remember: it would start from the floor anyway.
            self.classes.remove(&class);
        }
    }

    /// Forgets the idle classes that no longer matter: those whose virtual
    /// time the floor has passed (they would start from the floor anyway),
    /// and those whose budget is gone, so no job of theirs can come again.
    /// An idle class is otherwise remembered after its last job (so that
    /// going idle for a moment is no credit), and a server that makes a
    /// budget per tenant and drops it later would leave one entry per budget
    /// for ever. Runs when the classes have doubled since the last sweep, so
    /// it costs O(1) per new class.
    fn sweep(&mut self) {
        let floor = self.floor;
        self.classes.retain(|_, c| {
            !c.jobs.is_empty()
                || c.running > 0
                || (c.vtime > floor && c.owner.as_ref().map_or(true, |o| o.strong_count() > 0))
        });
        self.sweep_at = self.classes.len() * 2;
    }

    fn take_all(&mut self) -> VecDeque<Job> {
        let mut jobs = std::mem::take(&mut self.fifo);
        for c in self.classes.values_mut() {
            jobs.append(&mut c.jobs);
        }
        self.ready.clear();
        self.len = 0;
        jobs
    }
}

struct State {
    jobs: Queue,
    threads: usize,
    idle: usize,
    /// Jobs finished, for [`PoolStats`].
    completed: u64,
    /// No new job is taken: [`Pool::stop`] was called.
    stopped: bool,
}

/// What a pool is doing right now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolStats {
    /// Threads alive, busy or idle.
    pub threads: usize,
    /// Threads running a job.
    pub busy: usize,
    /// Jobs waiting for a thread.
    pub queued: usize,
    /// Jobs finished since the pool was created. A job is counted just
    /// after its handle has been given its value.
    pub completed: u64,
    /// The most threads the pool may have.
    pub max_threads: usize,
}

/// The highest nice value there is (the lowest priority).
const NICE_MAX: i32 = 19;

pub(crate) struct Pool {
    state: Mutex<State>,
    work: Condvar,
    cfg: PoolConfig,
    /// The nice value of the thread that made the pool (the one that built
    /// the runtime, whose nice value the workers have too): what the pool's
    /// threads run at, plus `cfg.nice`, wherever they were started.
    base_nice: i32,
}

impl Pool {
    pub(crate) fn new(cfg: PoolConfig) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                jobs: Queue::default(),
                threads: 0,
                idle: 0,
                completed: 0,
                stopped: false,
            }),
            work: Condvar::new(),
            cfg: PoolConfig {
                max_threads: cfg.max_threads.max(1),
                ..cfg
            },
            base_nice: crate::sys::thread_nice(),
        })
    }

    /// Queues `job`. Gives it back if the pool was stopped.
    pub(crate) fn spawn(self: &Arc<Self>, job: Job) -> Result<(), Job> {
        self.spawn_if(job, |_| true)
    }

    /// Queues `job` in `class` with `weight` (a fair pool's share). Gives it
    /// back if the pool was stopped.
    pub(crate) fn spawn_in(
        self: &Arc<Self>,
        class: u64,
        weight: u32,
        owner: Owner,
        job: Job,
    ) -> Result<(), Job> {
        self.queue(class, weight, owner, job, |_| true)
    }

    /// Queues `job` if `admit(jobs already waiting)` agrees, under the same
    /// lock that queues it. Gives the job back if the pool was stopped or
    /// `admit` said no.
    pub(crate) fn spawn_if(
        self: &Arc<Self>,
        job: Job,
        admit: impl FnOnce(usize) -> bool,
    ) -> Result<(), Job> {
        self.queue(NO_CLASS, 1, None, job, admit)
    }

    fn queue(
        self: &Arc<Self>,
        class: u64,
        weight: u32,
        owner: Owner,
        job: Job,
        admit: impl FnOnce(usize) -> bool,
    ) -> Result<(), Job> {
        let mut state = lock(&self.state);
        if state.stopped || !admit(state.jobs.len) {
            return Err(job);
        }
        state.jobs.push(self.cfg.fair, class, weight, owner, job);
        // Each queued job needs a thread of its own. An idle thread is
        // counted as idle until it runs again, so jobs queued before it wakes
        // up must not all count on it: one that blocks would hold up the
        // rest.
        if state.jobs.len <= state.idle {
            drop(state);
            self.work.notify_one();
            return Ok(());
        }
        if state.threads >= self.cfg.max_threads {
            // Every thread is busy: the job waits its turn.
            return Ok(());
        }
        state.threads += 1;
        drop(state);
        let mut builder = thread::Builder::new().name(self.cfg.name.into());
        if let Some(size) = self.cfg.stack_size {
            builder = builder.stack_size(size);
        }
        let pool = self.clone();
        let given = crate::sandbox::given_to_threads();
        if crate::runtime::spawn_helper(builder, move || pool.work(given)).is_err() {
            let mut state = lock(&self.state);
            state.threads -= 1;
            if state.threads == 0 {
                // No thread will ever take them: dropping them cancels each
                // job's handle rather than leave it waiting.
                let jobs = state.jobs.take_all();
                drop(state);
                drop(jobs);
            }
        }
        Ok(())
    }

    /// The life of a pool thread. `given`: what the sandbox says it has from
    /// the thread that started it.
    fn work(self: Arc<Self>, given: u8) {
        // A thread started by a thread the sandbox does not cover (a
        // `Handle` used from elsewhere) gets the sandbox here.
        crate::sandbox::cover_thread(given);
        // A thread inherits the nice value of the thread that started it,
        // which for a lane thread is whichever thread queued a job when
        // every lane thread was busy: a compute-lane closure that calls
        // `Handle::spawn_blocking` starts a blocking thread at nice +10.
        // Back to the pool's priority, then; raising it may need a privilege
        // the process lacks, and a thread left below it serves the jobs
        // queued now and ends instead of waiting for more.
        let lowered = if self.cfg.nice != 0 {
            // From the workers' nice value, not from 0: a process started
            // at nice 15 would otherwise run these threads above its
            // workers. And not from this thread's own, which is already the
            // lane's when a lane thread started it.
            let nice = (self.base_nice + self.cfg.nice).min(NICE_MAX);
            crate::sys::lower_thread_priority(nice);
            false
        } else {
            !crate::sys::set_thread_nice(self.base_nice)
        };
        let mut state = lock(&self.state);
        loop {
            if let Some((class, job)) = state.jobs.pop(self.cfg.fair) {
                drop(state);
                let start = self.cfg.fair.then(Instant::now);
                // A job catches its closure's panics, but not those of what
                // it drops afterwards (the closure's value when its handle
                // is gone, a panic payload) or of a waker it wakes. A thread
                // unwound by one would stay counted as busy here, and once
                // `max_threads` had, no job would ever run again.
                let _ = panic::catch_unwind(AssertUnwindSafe(job));
                state = lock(&self.state);
                if let Some(start) = start {
                    state.jobs.charge(class, start.elapsed());
                }
                state.completed += 1;
                continue;
            }
            if state.stopped || lowered {
                state.threads -= 1;
                return;
            }
            state.idle += 1;
            let (next, timeout) = self
                .work
                .wait_timeout(state, self.cfg.idle)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
            state.idle -= 1;
            if timeout.timed_out() && state.jobs.len == 0 {
                state.threads -= 1;
                return;
            }
        }
    }

    /// Takes no new job from now on and hands back the jobs still queued, so
    /// the caller can drop them outside the lock. Running jobs finish on
    /// their threads, which then end. Idempotent.
    pub(crate) fn stop(&self) -> VecDeque<Job> {
        let jobs = {
            let mut state = lock(&self.state);
            state.stopped = true;
            state.jobs.take_all()
        };
        self.work.notify_all();
        jobs
    }

    pub(crate) fn stats(&self) -> PoolStats {
        let state = lock(&self.state);
        PoolStats {
            threads: state.threads,
            busy: state.threads - state.idle,
            queued: state.jobs.len,
            completed: state.completed,
            max_threads: self.cfg.max_threads,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two jobs queued before an idle thread wakes up need two threads: the
    /// first may wait for the second.
    #[test]
    fn jobs_queued_together_do_not_share_one_idle_thread() {
        // The idle thread may wake up between the two: several goes.
        for _ in 0..20 {
            let pool = Pool::new(PoolConfig {
                name: "test-pool",
                max_threads: 4,
                idle: Duration::from_secs(60),
                nice: 0,
                fair: false,
                stack_size: None,
            });
            assert!(pool.spawn(Box::new(|| {})).is_ok());
            while pool.stats().threads != 1 || pool.stats().busy != 0 {
                thread::yield_now();
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let (done, ended) = std::sync::mpsc::channel();
            let waits = move || {
                let _ = done.send(rx.recv_timeout(Duration::from_secs(20)));
            };
            let sends = move || {
                let _ = tx.send(());
            };
            assert!(pool.spawn(Box::new(waits)).is_ok());
            assert!(pool.spawn(Box::new(sends)).is_ok());
            assert_eq!(ended.recv(), Ok(Ok(())), "the second job had no thread");
            pool.stop();
        }
    }

    fn run_one(q: &mut Queue, class: u64, owner: Owner) {
        q.push(true, class, 1, owner, Box::new(|| {}));
        let (c, job) = q.pop(true).expect("just queued");
        job();
        q.charge(c, Duration::from_millis(1));
    }

    /// A server that makes a budget per tenant, runs a closure or two in it
    /// and drops it leaves nothing behind in the compute lane; budgets that
    /// live on keep their place.
    #[test]
    fn the_classes_of_dropped_budgets_are_forgotten() {
        // 2 000 under Miri, still 15 sweeps past SWEEP_MIN: the whole run took
        // minutes there.
        let n: u64 = if cfg!(miri) { 2_000 } else { 10_000 };
        let mut q = Queue::default();
        let mut live = Vec::new();
        for class in 1..=n {
            let budget: Arc<dyn Send + Sync> = Arc::new(class);
            run_one(&mut q, class, Some(Arc::downgrade(&budget)));
            if class % 100 == 0 {
                live.push((class, budget));
            }
        }
        // Before the fix: all 10 000, for ever.
        assert!(
            q.classes.len() <= 2 * SWEEP_MIN + live.len(),
            "{}",
            q.classes.len()
        );
        for (class, _) in &live {
            let c = &q.classes[class];
            assert!(c.vtime > q.floor, "a live idle class keeps what it used");
        }
        // Work outside any budget is remembered as long as the pool lives.
        run_one(&mut q, NO_CLASS, None);
        for class in n + 1..=2 * n {
            let budget: Arc<dyn Send + Sync> = Arc::new(class);
            run_one(&mut q, class, Some(Arc::downgrade(&budget)));
        }
        assert!(q.classes.contains_key(&NO_CLASS));
        assert!(
            q.classes.len() <= 2 * SWEEP_MIN + live.len() + 1,
            "{}",
            q.classes.len()
        );
    }

    /// Weights share the thread by the time each class used. With every
    /// job charged the same, weights of 3 and 1 give the heavy class 9 of
    /// the first 12 jobs: the light one runs once for every three of its.
    #[test]
    fn weights_share_the_thread_by_time_used() {
        let mut q = Queue::default();
        let (heavy, light) = (1u64, 2u64);
        for _ in 0..12 {
            q.push(true, heavy, 3, None, Box::new(|| {}));
            q.push(true, light, 1, None, Box::new(|| {}));
        }
        let mut order = Vec::new();
        while let Some((class, job)) = q.pop(true) {
            job();
            q.charge(class, Duration::from_millis(2));
            order.push(if class == heavy { 'a' } else { 'b' });
        }
        let order: String = order.into_iter().collect();
        // Equal virtual times go to the lower class: the heavy one.
        assert_eq!(order, "abaaabaaabaaabaabbbbbbbb");
        assert_eq!(order[..12].matches('a').count(), 9);
    }

    /// A class whose budget is dropped while one of its jobs runs is not
    /// forgotten until that job is charged.
    #[test]
    fn a_class_with_a_job_running_is_kept() {
        let mut q = Queue::default();
        let budget: Arc<dyn Send + Sync> = Arc::new(0u8);
        q.push(true, 1, 1, Some(Arc::downgrade(&budget)), Box::new(|| {}));
        let (c, job) = q.pop(true).expect("queued");
        drop(budget);
        for class in 2..=(4 * SWEEP_MIN as u64) {
            run_one(&mut q, class, None);
        }
        assert!(q.classes.contains_key(&1));
        job();
        q.charge(c, Duration::from_millis(1));
        for class in (4 * SWEEP_MIN as u64 + 1)..=(40 * SWEEP_MIN as u64) {
            let b: Arc<dyn Send + Sync> = Arc::new(class);
            run_one(&mut q, class, Some(Arc::downgrade(&b)));
        }
        assert!(!q.classes.contains_key(&1));
    }
}
