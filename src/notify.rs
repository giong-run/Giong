//! The two lock-free handshakes between a worker and the threads that wake its
//! tasks, kept apart from the rest of the runtime so that `loom` can check them
//! (`RUSTFLAGS="--cfg loom" cargo test --release --lib notify`).
//!
//! * [`RunFlag`]: whether a task already sits in a run queue, so that each
//!   wake-up enqueues it once, and so that a wake-up that skips the enqueue
//!   is still seen by the poll that follows.
//! * [`Doorbell`]: whether the worker has injected work to collect, and
//!   whether it is asleep in the kernel and must be woken through its eventfd.
//! * [`JobCount`]: how many balanced jobs wait in the runtime's shared queue,
//!   checked by a worker before it sleeps, with the doorbell's sleeping flag
//!   telling the thread that queued a job which worker to wake.
//!
//! The models at the bottom drive these types with real threads under every
//! interleaving and every memory ordering outcome that loom explores, and fail
//! if a wake-up can be lost.

#[cfg(all(loom, test))]
use loom::sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering};
#[cfg(not(all(loom, test)))]
use std::sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering};

/// Run-queue membership of one task.
///
/// Two flags: `queued`, set by wakers on any thread with a swap, so that
/// each wake-up from another thread enqueues the task once and is seen by
/// the poll that follows; and `local`, set by wakers on the worker's own
/// thread with a plain store, so that a task waking another task of its
/// worker (or itself, as `yield_now` does) needs no read-modify-write.
/// The worker clears both before each poll.
///
/// The two never stand in for each other across threads: a waker on
/// another thread relies only on `queued`, which nothing but swaps and the
/// worker's own clearing ever writes, so the release sequence of its swap
/// is never broken by a plain store. (A plain `true` stored into `queued`
/// on the worker's thread did break it: loom found a waker whose swap read
/// `true` while the next poll's swap read the worker's plain store instead
/// of the waker's write, and so missed its event. On x86 that cannot
/// happen, on Arm it can.) A task woken from both sides between two polls
/// may be in the run queue twice and polled once more than it needed,
/// which a future must allow anyway (as after a stale wake-up).
pub(crate) struct RunFlag {
    queued: AtomicBool,
    /// Read and written only on the worker's thread; atomic for `Sync`
    /// alone (relaxed loads and stores are plain moves).
    local: AtomicBool,
}

impl RunFlag {
    pub(crate) fn new(queued: bool) -> Self {
        Self {
            queued: AtomicBool::new(queued),
            local: AtomicBool::new(false),
        }
    }

    /// Called by a waker after it has published the task's new state.
    /// Returns `true` if the caller must put the task in the run queue.
    pub(crate) fn try_enqueue(&self) -> bool {
        !self.queued.swap(true, Ordering::AcqRel)
    }

    /// [`try_enqueue`](Self::try_enqueue) for a waker on the worker's own
    /// thread: two loads, and a store when the task is not queued yet.
    ///
    /// Every write of `false` to either flag is the worker's own, made on
    /// this thread before the poll it precedes, so neither load can read a
    /// value older than the last of them: a `true` either reads was set
    /// after the task's last poll began, by a waker that enqueued the task
    /// (or will, through the injector), and the poll that follows on this
    /// thread sees what the caller published. Otherwise the caller pushes
    /// the task onto the local run queue; `queued` is left alone, so a
    /// waker on another thread may enqueue it as well (see [`RunFlag`]).
    pub(crate) fn try_enqueue_here(&self) -> bool {
        if self.local.load(Ordering::Relaxed) || self.queued.load(Ordering::Relaxed) {
            return false;
        }
        self.local.store(true, Ordering::Relaxed);
        true
    }

    /// Called by the worker right before it polls the task.
    ///
    /// This must be a read-modify-write, not a plain store. A waker on another
    /// thread publishes the task's new state and then swaps the flag; if that
    /// swap still sees `true`, it relies on this poll to observe the new state.
    /// Only a swap guarantees that: it reads the waker's `true` and so
    /// synchronises with it. With a store the poll could read state from before
    /// the wake-up while the waker skipped the enqueue, and the task would
    /// sleep forever. On x86 that happened about 70 times per million
    /// cross-thread wake-ups of a task waiting on a lock-free flag; the
    /// `run_flag` model below finds it at once.
    pub(crate) fn begin_poll(&self) {
        self.local.store(false, Ordering::Relaxed);
        self.queued.swap(false, Ordering::AcqRel);
    }

    /// [`begin_poll`](Self::begin_poll) for a task that no waker outside the
    /// worker can reach: the caller has seen the task's waker state with no
    /// reference but its own, then issued an acquire fence. No thread can
    /// wake the task concurrently then, and every thread that woke it before
    /// dropping its reference did so before the fence, so a plain store does
    /// what the swap does, without a read-modify-write. A task's first poll
    /// is always such a poll (no waker of it exists yet), and so is the poll
    /// after a `yield_now`, which wakes through the borrowed waker.
    pub(crate) fn begin_poll_unshared(&self) {
        self.local.store(false, Ordering::Relaxed);
        self.queued.store(false, Ordering::Relaxed);
    }
}

/// Injected-work signalling between other threads and one worker: a
/// Dekker-style handshake in which at least one side always sees the other.
///
/// Each side stores its own flag, then issues a `SeqCst` fence, then reads the
/// other side's flag. The two fences are totally ordered, so whichever comes
/// second sees the store made before the first: either the worker sees
/// `pending` and does not sleep, or the waker sees `sleeping` and writes the
/// eventfd.
///
/// Two choices are there for loom's sake and cost nothing measurable (a park
/// is a system call anyway; the old code used `SeqCst` stores, which are an
/// `xchg` on x86 too):
///
/// * fences rather than `SeqCst` loads and stores: loom models `SeqCst`
///   fences exactly but treats `SeqCst` accesses as acquire/release;
/// * every write to the two flags is a swap: loom keeps only a partial
///   modification order between a plain store and a concurrent
///   read-modify-write, and with plain stores it reports a lost wake-up
///   that the C++ memory model rules out.
pub(crate) struct Doorbell {
    /// Something is waiting in the worker's injector.
    pending: AtomicBool,
    /// The worker is (about to be) blocked in the kernel.
    sleeping: AtomicBool,
}

impl Doorbell {
    pub(crate) fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            sleeping: AtomicBool::new(false),
        }
    }

    /// Called by another thread after it has pushed work into the injector.
    /// Returns `true` if the worker is asleep and the caller must write its
    /// eventfd.
    pub(crate) fn ring(&self) -> bool {
        self.pending.swap(true, Ordering::Release);
        fence(Ordering::SeqCst);
        // Only one waker needs to write the eventfd: the swap elects it.
        self.sleeping.load(Ordering::Relaxed) && self.sleeping.swap(false, Ordering::Relaxed)
    }

    /// Called by the worker before it takes the injector's contents. Returns
    /// `false` if there is nothing to take.
    ///
    /// The worker calls this once per turn of its event loop, and almost
    /// always finds nothing: a plain load first keeps the line shared with
    /// the threads that read the doorbell and saves the turn a
    /// read-modify-write. A load that misses a ring made just before costs
    /// nothing either: the ring is still there for the next turn, and a
    /// worker about to sleep reads `pending` after the fence of
    /// [`prepare_park`](Self::prepare_park), which sees it (and this load,
    /// later on the same thread, cannot read an older value than that one).
    pub(crate) fn take(&self) -> bool {
        self.pending.load(Ordering::Relaxed) && self.pending.swap(false, Ordering::Acquire)
    }

    /// A cheap look for a busy-polling worker; it re-checks with [`take`].
    ///
    /// [`take`]: Doorbell::take
    pub(crate) fn peek(&self) -> bool {
        self.pending.load(Ordering::Relaxed)
    }

    /// Called by the worker right before it blocks in the kernel. Returns
    /// `true` if work arrived in the meantime, in which case it must not block.
    pub(crate) fn prepare_park(&self) -> bool {
        self.sleeping.swap(true, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        self.pending.load(Ordering::Relaxed)
    }

    /// Called by the worker once it is back from the kernel.
    pub(crate) fn unpark(&self) {
        self.sleeping.swap(false, Ordering::Relaxed);
    }

    /// Whether the worker looks asleep in the kernel: a hint for choosing
    /// where to send work, never part of a handshake.
    pub(crate) fn looks_asleep(&self) -> bool {
        self.sleeping.load(Ordering::Relaxed)
    }
}

/// The number of balanced jobs waiting in the runtime's shared queue.
///
/// The same handshake as [`Doorbell`], with the count as the "pending" side
/// shared by every worker: the thread that queues a job raises the count,
/// fences, then looks for a worker that is asleep and rings its doorbell; a
/// worker about to sleep marks itself sleeping and fences
/// ([`Doorbell::prepare_park`]), then reads the count. Either the worker sees
/// the job and does not sleep, or the thread sees the worker asleep.
pub(crate) struct JobCount(AtomicUsize);

impl JobCount {
    pub(crate) fn new() -> Self {
        Self(AtomicUsize::new(0))
    }

    /// Called after a job was put in the queue, before looking for a worker
    /// to wake.
    pub(crate) fn added(&self) {
        self.0.fetch_add(1, Ordering::Release);
        fence(Ordering::SeqCst);
    }

    /// Called after a job was taken out of the queue.
    pub(crate) fn taken(&self) {
        self.0.fetch_sub(1, Ordering::Release);
    }

    /// Whether any job waits. After [`Doorbell::prepare_park`], this is the
    /// check that makes sleeping safe.
    pub(crate) fn any(&self) -> bool {
        self.0.load(Ordering::Acquire) > 0
    }
}

#[cfg(all(test, loom))]
mod models {
    //! Each model ends with the worker blocked forever if a wake-up is lost;
    //! loom reports that as a deadlock.

    use super::*;
    use loom::sync::atomic::AtomicUsize;
    use loom::sync::{Arc, Condvar, Mutex};
    use loom::thread;

    /// A counting eventfd: `write` adds, `read` blocks until non-zero and
    /// takes everything.
    struct EventFd {
        count: Mutex<u64>,
        ready: Condvar,
    }

    impl EventFd {
        fn new() -> Self {
            Self {
                count: Mutex::new(0),
                ready: Condvar::new(),
            }
        }

        fn write(&self) {
            *self.count.lock().unwrap() += 1;
            self.ready.notify_one();
        }

        fn read(&self) {
            let mut count = self.count.lock().unwrap();
            while *count == 0 {
                count = self.ready.wait(count).unwrap();
            }
            *count = 0;
        }
    }

    /// The worker side of `Worker::drive` and `WorkerShared::inject`, reduced
    /// to the doorbell: collect injected items until `want` have arrived,
    /// sleeping in the "kernel" (the eventfd) whenever there is nothing to do.
    fn worker(bell: &Doorbell, injector: &Mutex<Vec<usize>>, eventfd: &EventFd, want: usize) {
        let mut got = 0;
        loop {
            if bell.take() {
                got += std::mem::take(&mut *injector.lock().unwrap()).len();
            }
            if got == want {
                return;
            }
            if !bell.prepare_park() {
                eventfd.read();
            }
            bell.unpark();
        }
    }

    fn inject(bell: &Doorbell, injector: &Mutex<Vec<usize>>, eventfd: &EventFd, item: usize) {
        injector.lock().unwrap().push(item);
        if bell.ring() {
            eventfd.write();
        }
    }

    #[test]
    fn doorbell_one_injector() {
        loom::model(|| {
            let bell = Arc::new(Doorbell::new());
            let injector = Arc::new(Mutex::new(Vec::new()));
            let eventfd = Arc::new(EventFd::new());
            let t = {
                let (bell, injector, eventfd) = (bell.clone(), injector.clone(), eventfd.clone());
                thread::spawn(move || {
                    inject(&bell, &injector, &eventfd, 1);
                    inject(&bell, &injector, &eventfd, 2);
                })
            };
            worker(&bell, &injector, &eventfd, 2);
            t.join().unwrap();
        });
    }

    #[test]
    fn doorbell_two_injectors() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let bell = Arc::new(Doorbell::new());
            let injector = Arc::new(Mutex::new(Vec::new()));
            let eventfd = Arc::new(EventFd::new());
            let threads: Vec<_> = (0..2)
                .map(|i| {
                    let (bell, injector, eventfd) =
                        (bell.clone(), injector.clone(), eventfd.clone());
                    thread::spawn(move || inject(&bell, &injector, &eventfd, i))
                })
                .collect();
            worker(&bell, &injector, &eventfd, 2);
            for t in threads {
                t.join().unwrap();
            }
        });
    }

    /// A run queue the worker blocks on when it is empty.
    struct RunQueue {
        len: Mutex<usize>,
        ready: Condvar,
    }

    impl RunQueue {
        fn push(&self) {
            *self.len.lock().unwrap() += 1;
            self.ready.notify_one();
        }

        fn pop(&self) {
            let mut len = self.len.lock().unwrap();
            while *len == 0 {
                len = self.ready.wait(len).unwrap();
            }
            *len -= 1;
        }
    }

    /// A task whose state is a lock-free counter, woken from other threads
    /// the way `executor::waker_wake_by_ref` (and `TaskWaker::wake_by_ref`,
    /// the main future's) does it. Each waker publishes its
    /// event and then wakes; the worker polls until it has seen every event.
    fn run_flag_model(wakers: usize) {
        let flag = Arc::new(RunFlag::new(true));
        let events = Arc::new(AtomicUsize::new(0));
        let queue = Arc::new(RunQueue {
            len: Mutex::new(1),
            ready: Condvar::new(),
        });
        let threads: Vec<_> = (0..wakers)
            .map(|_| {
                let (flag, events, queue) = (flag.clone(), events.clone(), queue.clone());
                thread::spawn(move || {
                    events.fetch_add(1, Ordering::Release);
                    if flag.try_enqueue() {
                        queue.push();
                    }
                })
            })
            .collect();
        loop {
            queue.pop();
            flag.begin_poll();
            // The poll: the task is done once it has seen every event.
            if events.load(Ordering::Acquire) == wakers {
                break;
            }
        }
        for t in threads {
            t.join().unwrap();
        }
    }

    /// `run_flag_model` with the worker's side as `executor::start_poll`
    /// (and `TaskWaker::start_poll`) has it: each waker holds a count of the
    /// task's block (`taskbox::Head::wakers`, or the main future's `Arc`: a
    /// release decrement when a waker is dropped, a relaxed load of the
    /// count), and the worker takes the plain store of `begin_poll_unshared`
    /// when it sees only its own reference.
    fn run_flag_unshared_model(wakers: usize) {
        let flag = Arc::new(RunFlag::new(true));
        let events = Arc::new(AtomicUsize::new(0));
        let refs = Arc::new(AtomicUsize::new(1 + wakers));
        let queue = Arc::new(RunQueue {
            len: Mutex::new(1),
            ready: Condvar::new(),
        });
        let threads: Vec<_> = (0..wakers)
            .map(|_| {
                let (flag, events, refs, queue) =
                    (flag.clone(), events.clone(), refs.clone(), queue.clone());
                thread::spawn(move || {
                    events.fetch_add(1, Ordering::Relaxed);
                    if flag.try_enqueue() {
                        queue.push();
                    }
                    // The waker is dropped.
                    refs.fetch_sub(1, Ordering::Release);
                })
            })
            .collect();
        loop {
            queue.pop();
            if refs.load(Ordering::Relaxed) == 1 {
                fence(Ordering::Acquire);
                flag.begin_poll_unshared();
            } else {
                flag.begin_poll();
            }
            if events.load(Ordering::Relaxed) == wakers {
                break;
            }
        }
        for t in threads {
            t.join().unwrap();
        }
    }

    /// `run_flag_model` with the task waking itself on the worker's thread
    /// (`executor::waker_wake_by_ref` there, as `yield_now` does) while wakers on
    /// other threads wake it too. A wake-up may enqueue the task twice; the
    /// model only checks that none is lost.
    fn run_flag_here_model(wakers: usize, unshared: bool) {
        let flag = Arc::new(RunFlag::new(true));
        let events = Arc::new(AtomicUsize::new(0));
        let refs = Arc::new(AtomicUsize::new(1 + wakers));
        let queue = Arc::new(RunQueue {
            len: Mutex::new(1),
            ready: Condvar::new(),
        });
        let threads: Vec<_> = (0..wakers)
            .map(|_| {
                let (flag, events, refs, queue) =
                    (flag.clone(), events.clone(), refs.clone(), queue.clone());
                thread::spawn(move || {
                    events.fetch_add(1, Ordering::Release);
                    if flag.try_enqueue() {
                        queue.push();
                    }
                    refs.fetch_sub(1, Ordering::Release);
                })
            })
            .collect();
        let mut woke_self = false;
        loop {
            queue.pop();
            if unshared && refs.load(Ordering::Relaxed) == 1 {
                fence(Ordering::Acquire);
                flag.begin_poll_unshared();
            } else {
                flag.begin_poll();
            }
            // The poll: wakes itself once, then waits for every event.
            if !woke_self {
                woke_self = true;
                events.fetch_add(1, Ordering::Relaxed);
                if flag.try_enqueue_here() {
                    queue.push();
                }
                continue;
            }
            if events.load(Ordering::Acquire) == wakers + 1 {
                break;
            }
        }
        for t in threads {
            t.join().unwrap();
        }
    }

    #[test]
    fn run_flag_here_one_waker() {
        loom::model(|| run_flag_here_model(1, false));
    }

    #[test]
    fn run_flag_here_one_waker_unshared() {
        loom::model(|| run_flag_here_model(1, true));
    }

    #[test]
    fn run_flag_here_two_wakers() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| run_flag_here_model(2, false));
    }

    #[test]
    fn run_flag_here_two_wakers_unshared() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| run_flag_here_model(2, true));
    }

    /// The whole protocol of a spawned task's block (`taskbox::Head`), as
    /// `executor::{waker_wake_by_ref, start_poll}` and `TaskRef`'s drop use
    /// it: the head's waker count (1 for the executor's references, plus one
    /// per waker: a relaxed increment when a poll clones the borrowed waker,
    /// a release decrement when a waker is dropped), both halves of the run
    /// flag, and the mark that makes a waker kept past the task's end inert.
    ///
    /// The first poll (no waker exists yet: the plain store of
    /// `begin_poll_unshared`) clones a waker for each other thread and, with
    /// `timer`, one that stays on the worker's thread (a timer's), then
    /// wakes the task itself, through the timer's waker or the borrowed one.
    /// The task ends once it has seen every event. Its `TaskRef` is then
    /// dropped, which sets `queued` while a waker remains, and the timer's
    /// waker, used after that on the worker's thread, must find the task
    /// queued: a push would put a finished task in the run queue (an entry
    /// that points to its block, which the poll loop then skips: wasted,
    /// not unsound, as the entry holds a count of the block).
    fn task_head_model(wakers: usize, timer: bool) {
        let flag = Arc::new(RunFlag::new(true));
        let events = Arc::new(AtomicUsize::new(0));
        let count = Arc::new(AtomicUsize::new(1));
        let queue = Arc::new(RunQueue {
            len: Mutex::new(1),
            ready: Condvar::new(),
        });
        let mut threads = Vec::new();
        let mut first = true;
        loop {
            queue.pop();
            // `start_poll`.
            if count.load(Ordering::Relaxed) == 1 {
                fence(Ordering::Acquire);
                flag.begin_poll_unshared();
            } else {
                flag.begin_poll();
            }
            if first {
                first = false;
                // `Head::clone_waker`, on the waker lent to this poll.
                count.fetch_add(wakers + usize::from(timer), Ordering::Relaxed);
                for _ in 0..wakers {
                    let (flag, events, count, queue) =
                        (flag.clone(), events.clone(), count.clone(), queue.clone());
                    threads.push(thread::spawn(move || {
                        events.fetch_add(1, Ordering::Release);
                        if flag.try_enqueue() {
                            queue.push();
                        }
                        // `Head::drop_waker`.
                        count.fetch_sub(1, Ordering::Release);
                    }));
                }
                events.fetch_add(1, Ordering::Relaxed);
                if flag.try_enqueue_here() {
                    queue.push();
                }
                continue;
            }
            if events.load(Ordering::Acquire) == wakers + 1 {
                break;
            }
        }
        // `TaskRef`'s drop: the task will not be polled again.
        if count.load(Ordering::Relaxed) != 1 {
            let _ = flag.try_enqueue();
        }
        if timer {
            assert!(
                !flag.try_enqueue_here(),
                "a waker kept past its task's end enqueued it"
            );
            count.fetch_sub(1, Ordering::Release);
        }
        for t in threads {
            t.join().unwrap();
        }
    }

    #[test]
    fn task_head_one_waker() {
        loom::model(|| task_head_model(1, true));
    }

    #[test]
    fn task_head_one_waker_borrowed() {
        loom::model(|| task_head_model(1, false));
    }

    #[test]
    fn task_head_two_wakers() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| task_head_model(2, true));
    }

    #[test]
    fn run_flag_unshared_one_waker() {
        loom::model(|| run_flag_unshared_model(1));
    }

    #[test]
    fn run_flag_unshared_two_wakers() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| run_flag_unshared_model(2));
    }

    #[test]
    fn run_flag_one_waker() {
        loom::model(|| run_flag_model(1));
    }

    #[test]
    fn run_flag_two_wakers() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| run_flag_model(2));
    }

    /// `RuntimeShared::push_job` and the worker's side of `Worker::drive`,
    /// reduced to the doorbell and the job count: the worker takes jobs
    /// until `want` have been taken, sleeping whenever there is nothing.
    fn job_worker(
        bell: &Doorbell,
        count: &JobCount,
        jobs: &Mutex<usize>,
        eventfd: &EventFd,
        want: usize,
    ) {
        let mut got = 0;
        loop {
            // A poke carries nothing; collecting it just clears the flag.
            bell.take();
            if count.any() {
                let mut queued = jobs.lock().unwrap();
                if *queued > 0 {
                    *queued -= 1;
                    count.taken();
                    got += 1;
                }
            }
            if got == want {
                return;
            }
            if !bell.prepare_park() && !count.any() {
                eventfd.read();
            }
            bell.unpark();
        }
    }

    fn push_job(bell: &Doorbell, count: &JobCount, jobs: &Mutex<usize>, eventfd: &EventFd) {
        *jobs.lock().unwrap() += 1;
        count.added();
        if bell.looks_asleep() && bell.ring() {
            eventfd.write();
        }
    }

    #[test]
    fn jobs_one_pusher() {
        // The worker's loop spins while a ring is pending; without a bound
        // loom explores every interleaving of those spins and never ends.
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let bell = Arc::new(Doorbell::new());
            let count = Arc::new(JobCount::new());
            let jobs = Arc::new(Mutex::new(0));
            let eventfd = Arc::new(EventFd::new());
            let t = {
                let (bell, count, jobs, eventfd) =
                    (bell.clone(), count.clone(), jobs.clone(), eventfd.clone());
                thread::spawn(move || {
                    push_job(&bell, &count, &jobs, &eventfd);
                    push_job(&bell, &count, &jobs, &eventfd);
                })
            };
            job_worker(&bell, &count, &jobs, &eventfd, 2);
            t.join().unwrap();
        });
    }

    #[test]
    fn jobs_two_pushers() {
        let mut builder = loom::model::Builder::new();
        builder.preemption_bound = Some(3);
        builder.check(|| {
            let bell = Arc::new(Doorbell::new());
            let count = Arc::new(JobCount::new());
            let jobs = Arc::new(Mutex::new(0));
            let eventfd = Arc::new(EventFd::new());
            let threads: Vec<_> = (0..2)
                .map(|_| {
                    let (bell, count, jobs, eventfd) =
                        (bell.clone(), count.clone(), jobs.clone(), eventfd.clone());
                    thread::spawn(move || push_job(&bell, &count, &jobs, &eventfd))
                })
                .collect();
            job_worker(&bell, &count, &jobs, &eventfd, 2);
            for t in threads {
                t.join().unwrap();
            }
        });
    }
}
