//! The hang guard ([`Builder::hang_guard`](crate::Builder::hang_guard)): a
//! thread that watches every worker's pulse and reports a worker that stays
//! awake without moving on, the sign of a task that blocks its thread or
//! computes without awaiting.
//!
//! Workers do nothing for it: it reads the counters they keep for
//! [`Handle::pulse`](crate::Handle::pulse) anyway (turns of the event loop,
//! task polls, the task being polled). A worker that is awake and whose
//! turns and polls have not moved for the guard's threshold is stuck in the
//! task it is polling, or, between tasks, in the worker's own code.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use super::{Location, WorkerState};
use crate::error::Code;
use crate::runtime::RuntimeShared;

/// The shortest threshold [`Builder::hang_guard`](crate::Builder::hang_guard)
/// takes: below it, the time a busy machine leaves a thread off its CPU
/// would be reported as hangs.
pub(crate) const MIN_AFTER: Duration = Duration::from_millis(10);
/// The longest threshold it takes.
pub(crate) const MAX_AFTER: Duration = Duration::from_secs(60);
/// How many hangs [`Handle::hangs`](crate::Handle::hangs) keeps.
const KEEP: usize = 32;

/// A worker that stayed awake without moving on for the hang guard's
/// threshold: see [`Builder::hang_guard`](crate::Builder::hang_guard) and
/// [`Handle::hangs`](crate::Handle::hangs).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Hang {
    /// The worker's index.
    pub worker: usize,
    /// Where the task it was stuck in was spawned; `None` when it was stuck
    /// between tasks, in the worker's own code (a `Drop` of a task's state,
    /// a system call the driver made).
    pub task: Option<Location>,
    /// When the worker was last seen moving, as near as the guard can tell:
    /// within a quarter of the threshold.
    pub began: SystemTime,
    /// How long the worker has been stuck: until it moved again once
    /// [`ended`](Self::ended), else until the guard's last look.
    pub blocked: Duration,
    /// The worker moved again.
    pub ended: bool,
    /// CPU time the worker's thread used while stuck (Linux): close to
    /// [`blocked`](Self::blocked) for a task that computes without awaiting,
    /// near zero for one that waits in a blocking call. `None` where the
    /// thread's CPU time cannot be read.
    pub cpu: Option<Duration>,
    /// The system call the worker's thread was waiting in when the guard
    /// reported it, such as `"futex"` (a lock or a condition variable) or
    /// `"clock_nanosleep"` (`std::thread::sleep`), read from `/proc`
    /// (Linux); `None` when it was running its own code or where that cannot
    /// be read. A call without a name here reads as `"syscall 123"`.
    /// `"restart_syscall"` is a sleep, poll or futex wait with a timeout
    /// that the kernel interrupted and resumed, which hides the original
    /// call.
    pub syscall: Option<String>,
}

/// The hangs a runtime's guard has reported, newest last.
#[derive(Debug, Default)]
pub(crate) struct Reports {
    list: Mutex<VecDeque<Hang>>,
}

impl Reports {
    pub(crate) fn list(&self) -> Vec<Hang> {
        lock(&self.list).iter().cloned().collect()
    }

    fn push(&self, hang: Hang) {
        let mut list = lock(&self.list);
        if list.len() == KEEP {
            list.pop_front();
        }
        list.push_back(hang);
    }

    /// Updates the newest report of `worker` that has not ended.
    fn update(&self, worker: usize, f: impl FnOnce(&mut Hang)) {
        let mut list = lock(&self.list);
        if let Some(hang) = list
            .iter_mut()
            .rev()
            .find(|h| h.worker == worker && !h.ended)
        {
            f(hang);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The running guard: stops its thread when dropped.
pub(crate) struct Guard {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Guard {
    /// Starts the guard thread for `rt`, reporting workers stuck for
    /// `after`. `None` if the thread could not be started: the runtime runs
    /// without a guard rather than not at all, and says so on stderr.
    pub(crate) fn start(rt: Arc<RuntimeShared>, after: Duration) -> Option<Self> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let flag = stop.clone();
        let spawned = crate::runtime::spawn_helper(
            thread::Builder::new().name("giong-hang-guard".into()),
            move || watch(&rt, after, &flag),
        );
        match spawned {
            Ok(thread) => Some(Self {
                stop,
                thread: Some(thread),
            }),
            Err(e) => {
                crate::error::say(format_args!(
                    "giong: the hang guard could not start its thread ({e}); running without it"
                ));
                None
            }
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        *lock(&self.stop.0) = true;
        self.stop.1.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What the guard knows of one worker.
#[derive(Default)]
struct Seen {
    ticks: u64,
    polls: u64,
    /// When the worker was last seen moving (or asleep).
    moved: Option<Instant>,
    /// Its CPU time when it was first seen not moving, in nanoseconds.
    cpu_from: Option<u64>,
    /// The stall in progress has been reported.
    reported: bool,
    /// `/proc/self/task/<tid>/syscall` of the worker's thread, opened at
    /// the guard's first look, so that it can still be read once
    /// `sandbox::seal` refuses new opens.
    #[cfg(all(target_os = "linux", not(miri)))]
    syscall_file: Option<std::fs::File>,
}

/// How often the guard looks: four times per threshold, so that a hang is
/// reported at most a quarter of the threshold late.
pub(crate) fn interval(after: Duration) -> Duration {
    after / 4
}

fn watch(rt: &RuntimeShared, after: Duration, stop: &(Mutex<bool>, Condvar)) {
    let every = interval(after);
    let mut seen: Vec<Seen> = (0..rt.worker_count()).map(|_| Seen::default()).collect();
    let mut stopped = lock(&stop.0);
    loop {
        stopped = stop
            .1
            .wait_timeout(stopped, every)
            .unwrap_or_else(|e| e.into_inner())
            .0;
        // A last look once the workers have ended, so that a stall that
        // lasted until its worker stopped is reported as over.
        let last = *stopped;
        let now = Instant::now();
        for (i, s) in seen.iter_mut().enumerate() {
            look(rt, i, s, after, now);
        }
        if last {
            return;
        }
    }
}

/// Looks at worker `i` once.
fn look(rt: &RuntimeShared, i: usize, s: &mut Seen, after: Duration, now: Instant) {
    let pulse = rt.pulse_of(i);
    let moved = pulse.state != WorkerState::Running
        || pulse.ticks != s.ticks
        || pulse.polls != s.polls
        // Busy-polling for work (`Builder::spin_before_park`) is waiting,
        // not a hang.
        || rt.spinning(i);
    #[cfg(all(target_os = "linux", not(miri)))]
    if s.moved.is_none() {
        s.syscall_file = rt
            .thread_id(i)
            .and_then(|tid| std::fs::File::open(format!("/proc/self/task/{tid}/syscall")).ok());
    }
    if moved || s.moved.is_none() {
        if s.reported {
            let blocked = s.moved.map_or(Duration::ZERO, |m| now - m);
            let cpu = cpu_since(rt, i, s.cpu_from);
            rt.hangs.update(i, |h| {
                h.blocked = blocked;
                h.ended = true;
                h.cpu = cpu.or(h.cpu);
            });
            crate::error::say(format_args!("{}", ended_line(i, blocked, &rt.hangs, cpu)));
        }
        s.ticks = pulse.ticks;
        s.polls = pulse.polls;
        s.moved = Some(now);
        s.cpu_from = None;
        s.reported = false;
        return;
    }
    let Some(since) = s.moved else { return };
    if s.cpu_from.is_none() {
        s.cpu_from = rt.busy_ns_of(i).map(|(cpu, _)| cpu);
    }
    let blocked = now - since;
    if s.reported {
        let cpu = cpu_since(rt, i, s.cpu_from);
        rt.hangs.update(i, |h| {
            h.blocked = blocked;
            h.cpu = cpu.or(h.cpu);
        });
        return;
    }
    if blocked < after {
        return;
    }
    s.reported = true;
    let hang = Hang {
        worker: i,
        task: pulse.polling,
        began: SystemTime::now()
            .checked_sub(blocked)
            .unwrap_or(SystemTime::UNIX_EPOCH),
        blocked,
        ended: false,
        cpu: cpu_since(rt, i, s.cpu_from),
        syscall: waiting_in(s),
    };
    crate::error::say(format_args!("{}", hang_line(&hang)));
    rt.hangs.push(hang);
}

/// CPU time worker `i` used since `from` (nanoseconds of its thread's CPU
/// time, less spinning).
fn cpu_since(rt: &RuntimeShared, i: usize, from: Option<u64>) -> Option<Duration> {
    let from = from?;
    let (now, _) = rt.busy_ns_of(i)?;
    Some(Duration::from_nanos(now.saturating_sub(from)))
}

/// Whether a stall looks like computing: the thread used at least half of
/// the time on its CPU.
fn computing(hang: &Hang) -> Option<bool> {
    let cpu = hang.cpu?;
    Some(cpu * 2 >= hang.blocked)
}

/// What to do about `hang`, for its report.
pub(crate) fn fix(hang: &Hang) -> &'static str {
    if hang.task.is_none() {
        return "the worker is stuck outside any task, in a Drop of a task's state or a system \
                call of the worker's own: look for a slow Drop or a blocking call there";
    }
    match (computing(hang), hang.syscall.is_some()) {
        (Some(true), _) => {
            "the task computes without awaiting: move the work to giong::spawn_compute, or call \
             giong::yield_now().await inside its loop"
        }
        (_, true) | (Some(false), false) => {
            "a blocking call holds the worker: use giong's async form of it (giong::time::sleep, \
             giong::fs, giong::sync, giong's clients), or run it with giong::spawn_blocking"
        }
        (None, false) => {
            "a blocking call or a long computation holds the worker: move blocking calls to \
             giong::spawn_blocking and computations to giong::spawn_compute"
        }
    }
}

/// The JSON line that reports `hang`.
fn hang_line(hang: &Hang) -> String {
    let mut line = format!(
        "{{\"giong\":\"hang\",\"code\":\"{}\",\"worker\":{},\"blocked_ms\":{},\"task\":{}",
        Code::WorkerBlocked,
        hang.worker,
        hang.blocked.as_millis(),
        task_json(hang.task),
    );
    if let Some(cpu) = hang.cpu {
        let _ = write!(line, ",\"cpu_ms\":{}", cpu.as_millis());
    }
    if let Some(call) = &hang.syscall {
        let _ = write!(line, ",\"syscall\":{}", crate::sandbox::json_string(call));
    }
    let _ = write!(
        line,
        ",\"fix\":{},\"docs\":{}}}",
        crate::sandbox::json_string(fix(hang)),
        crate::sandbox::json_string(&Code::WorkerBlocked.url()),
    );
    line
}

/// The JSON line that says worker `i` moved again.
fn ended_line(i: usize, blocked: Duration, hangs: &Reports, cpu: Option<Duration>) -> String {
    let task = lock(&hangs.list)
        .iter()
        .rev()
        .find(|h| h.worker == i)
        .and_then(|h| h.task);
    let mut line = format!(
        "{{\"giong\":\"hang-end\",\"code\":\"{}\",\"worker\":{i},\"blocked_ms\":{},\"task\":{}",
        Code::WorkerBlocked,
        blocked.as_millis(),
        task_json(task),
    );
    if let Some(cpu) = cpu {
        let _ = write!(line, ",\"cpu_ms\":{}", cpu.as_millis());
    }
    line.push('}');
    line
}

fn task_json(task: Option<Location>) -> String {
    match task {
        Some(l) => {
            crate::sandbox::json_string(&format!("{}:{}:{}", l.file(), l.line(), l.column()))
        }
        None => "null".into(),
    }
}

/// The system call the worker's thread waits in, from
/// `/proc/self/task/<tid>/syscall`: `None` while it runs its own code, or
/// where that file cannot be read.
#[cfg(all(target_os = "linux", not(miri)))]
fn waiting_in(s: &Seen) -> Option<String> {
    use std::os::unix::fs::FileExt;
    let mut buf = [0u8; 256];
    let n = s.syscall_file.as_ref()?.read_at(&mut buf, 0).ok()?;
    parse_syscall(std::str::from_utf8(&buf[..n]).ok()?)
}

#[cfg(not(all(target_os = "linux", not(miri))))]
fn waiting_in(_s: &Seen) -> Option<String> {
    None
}

/// Reads the first field of a `/proc/<pid>/task/<tid>/syscall` line: a
/// system call number, `running` (in user space), or `-1` (blocked, not in
/// a system call).
#[cfg_attr(not(all(target_os = "linux", not(miri))), allow(dead_code))]
fn parse_syscall(text: &str) -> Option<String> {
    let first = text.split_whitespace().next()?;
    let number: i64 = first.parse().ok()?;
    if number < 0 {
        return None;
    }
    Some(match syscall_name(number) {
        Some(name) => name.to_string(),
        None => format!("syscall {number}"),
    })
}

/// The names of the system calls a blocked task is most often found in.
#[cfg(target_os = "linux")]
fn syscall_name(n: i64) -> Option<&'static str> {
    use libc::*;
    #[cfg(target_arch = "x86_64")]
    {
        let older = [
            (SYS_poll, "poll"),
            (SYS_select, "select"),
            (SYS_epoll_wait, "epoll_wait"),
            (SYS_open, "open"),
            (SYS_stat, "stat"),
            (SYS_pause, "pause"),
            (SYS_wait4, "wait4"),
        ];
        if let Some((_, name)) = older.iter().find(|(s, _)| *s == n) {
            return Some(name);
        }
    }
    let names = [
        (SYS_read, "read"),
        (SYS_write, "write"),
        (SYS_readv, "readv"),
        (SYS_writev, "writev"),
        (SYS_pread64, "pread64"),
        (SYS_pwrite64, "pwrite64"),
        (SYS_openat, "openat"),
        (SYS_close, "close"),
        (SYS_fsync, "fsync"),
        (SYS_fdatasync, "fdatasync"),
        (SYS_flock, "flock"),
        (SYS_fcntl, "fcntl"),
        (SYS_futex, "futex"),
        (SYS_nanosleep, "nanosleep"),
        (SYS_clock_nanosleep, "clock_nanosleep"),
        (SYS_ppoll, "ppoll"),
        (SYS_pselect6, "pselect6"),
        (SYS_epoll_pwait, "epoll_pwait"),
        (SYS_connect, "connect"),
        (SYS_accept, "accept"),
        (SYS_accept4, "accept4"),
        (SYS_recvfrom, "recvfrom"),
        (SYS_sendto, "sendto"),
        (SYS_recvmsg, "recvmsg"),
        (SYS_sendmsg, "sendmsg"),
        (SYS_waitid, "waitid"),
        (SYS_io_uring_enter, "io_uring_enter"),
        (SYS_sched_yield, "sched_yield"),
        (SYS_getrandom, "getrandom"),
        // A sleep, poll or futex wait with a timeout that was interrupted
        // (by a stop, a signal without a handler, or io_uring task work
        // after a ring the thread used was closed) and that the kernel
        // resumed: the original call's number is gone.
        (SYS_restart_syscall, "restart_syscall"),
    ];
    names.iter().find(|(s, _)| *s == n).map(|(_, name)| *name)
}

#[cfg(not(target_os = "linux"))]
#[allow(dead_code)]
fn syscall_name(_n: i64) -> Option<&'static str> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hang(task: bool, blocked_ms: u64, cpu_ms: Option<u64>, syscall: Option<&str>) -> Hang {
        Hang {
            worker: 3,
            task: task.then(|| std::panic::Location::caller()),
            began: SystemTime::now(),
            blocked: Duration::from_millis(blocked_ms),
            ended: false,
            cpu: cpu_ms.map(Duration::from_millis),
            syscall: syscall.map(str::to_string),
        }
    }

    #[test]
    fn the_fix_follows_what_the_thread_did() {
        assert!(fix(&hang(true, 200, Some(190), None)).contains("spawn_compute"));
        assert!(fix(&hang(true, 200, Some(1), Some("futex"))).contains("spawn_blocking"));
        assert!(fix(&hang(true, 200, Some(1), None)).contains("spawn_blocking"));
        assert!(fix(&hang(false, 200, Some(1), None)).contains("outside any task"));
        let unknown = fix(&hang(true, 200, None, None));
        assert!(unknown.contains("spawn_compute"), "{unknown}");
    }

    #[test]
    fn the_report_is_one_json_line() {
        let line = hang_line(&hang(true, 205, Some(3), Some("clock_nanosleep")));
        assert!(!line.contains('\n'));
        // Windows writes the path with backslashes, escaped in JSON.
        let line_unix = line.replace("\\\\", "/");
        assert!(
            line_unix.starts_with("{\"giong\":\"hang\",\"code\":\"GIONG-E0027\",\"worker\":3,\"blocked_ms\":205,\"task\":\"src/observe/hang.rs:"),
            "{line}"
        );
        assert!(
            line.contains("\"cpu_ms\":3,\"syscall\":\"clock_nanosleep\",\"fix\":\"a blocking call"),
            "{line}"
        );
        assert!(line.ends_with("E0027.md\"}"), "{line}");
        let line = hang_line(&hang(false, 50, None, None));
        assert!(line.contains("\"task\":null,\"fix\""), "{line}");
    }

    #[test]
    fn syscall_lines_are_read() {
        #[cfg(target_os = "linux")]
        {
            let futex = format!(
                "{} 0x7f00 0x80 0x0 0x0 0x0 0x0 0x7ffd 0x7f00\n",
                libc::SYS_futex
            );
            assert_eq!(parse_syscall(&futex).as_deref(), Some("futex"));
            let resumed = format!("{} 0x0 0x0", libc::SYS_restart_syscall);
            assert_eq!(parse_syscall(&resumed).as_deref(), Some("restart_syscall"));
        }
        assert_eq!(parse_syscall("running\n"), None);
        assert_eq!(parse_syscall("-1 0x7ffd 0x7f00\n"), None);
        assert_eq!(parse_syscall("").as_deref(), None);
        assert_eq!(
            parse_syscall("100000 0x0").as_deref(),
            Some("syscall 100000")
        );
    }

    #[test]
    fn reports_keep_the_newest() {
        let reports = Reports::default();
        for i in 0..KEEP + 5 {
            let mut h = hang(true, 100, None, None);
            h.worker = i;
            reports.push(h);
        }
        let list = reports.list();
        assert_eq!(list.len(), KEEP);
        assert_eq!(list[0].worker, 5);
        reports.update(KEEP + 4, |h| h.ended = true);
        assert!(reports.list().last().unwrap().ended);
    }
}
