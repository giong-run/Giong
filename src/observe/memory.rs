//! The memory limit ([`Builder::memory_limit`](crate::Builder::memory_limit)):
//! a thread that watches how much of the limit the process has left and
//! walks a ladder of reactions as it shrinks, before the kernel's
//! out-of-memory killer takes the process with every connection it holds.
//!
//! Nothing is counted per allocation, so the hot path pays nothing: the
//! thread reads what the kernel already keeps. In a cgroup that is the
//! cgroup's use less its inactive page cache (the "working set" container
//! runtimes go by), and its pressure (PSI `memory.pressure`,
//! the share of time tasks waited for memory). For a limit given in bytes it
//! is also the process's own resident memory, not counting what is mapped
//! from files. Whichever leaves the smaller share of its limit decides.
//!
//! The stages, by the share of the limit left:
//!
//! | Stage | When | What giong does |
//! |---|---|---|
//! | `Normal` | more than 20% left, pressure under 10% | nothing |
//! | `GiveBack` | 20% left or less, or pressure 10% or more | every worker empties its caches and the heap is trimmed, at most once a second |
//! | `Pause` | 10% left or less | giong-http stops reading on connections that hold part of a request |
//! | `Refuse` | 5% left or less | giong-http refuses new connections and requests ([`GIONG-E0082`](crate::error::Code::MemoryLimitRefused)) |
//! | `Cut` | 2% left or less, and use still rising | giong-http closes the connection holding the most request bytes, at most every 100 ms ([`GIONG-E0083`](crate::error::Code::MemoryLimitCut)) |
//!
//! What counts as left is what is left less twice the largest growth of
//! use seen within 20 ms lately (halving every 5 s): requests that each take
//! a large share of the limit can take it all between two readings, so the
//! thresholds move back by what such an instant has taken before. `Cut`
//! goes by what is really left. A stage is left only once 2% more of the
//! limit is free than it took to enter it (and pressure is under half its
//! threshold), and it has held 100 ms, one stage at a time, so that the
//! stage does not flap at a threshold and memory freed at once does not
//! open the doors at once. The thresholds are not part of the API.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::{Code, Error};
use crate::runtime::RuntimeShared;

/// How often the thread reads while far from the limit.
const FAR: Duration = Duration::from_millis(50);
/// How often it reads near the limit (less than [`NEAR`] left, or past
/// `Normal`).
const CLOSE: Duration = Duration::from_millis(5);
/// How often it reads at the edge (10% left or less, or refusing): what is
/// admitted between two readings must fit in what is left.
const EDGE: Duration = Duration::from_millis(1);
/// The shortest time a stage holds before the stage below it: memory
/// freed at once (requests ending) does not open the doors at once.
const DWELL: Duration = Duration::from_millis(100);
/// The time over which growth of use counts as one burst (see
/// [`Ladder::step`]): a handler filling a large buffer takes a few
/// milliseconds.
const BURST_WINDOW: Duration = Duration::from_millis(20);
/// How fast a burst is forgotten.
const BURST_HALF_LIFE: Duration = Duration::from_secs(5);
/// How many of the largest recent burst the stages keep in reserve.
const BURST_HEADROOM: f64 = 2.0;
/// The share of the limit left below which readings come every [`CLOSE`]:
/// with less left, a burst of work admitted in 50 ms could take it all.
const NEAR: f64 = 0.50;
/// How much more of the limit must be free to leave a stage than to enter
/// it.
const MARGIN: f64 = 0.02;
/// How often the workers give memory back while past `Normal`.
const GIVE_BACK_EVERY: Duration = Duration::from_secs(1);
/// Pressure (PSI some avg10, in percent) from which memory is given back
/// whatever is left.
const PRESSURE_GIVE_BACK: f32 = 10.0;
/// How often the cgroups' limits are read again, however often what is used
/// is.
const LIMITS_EVERY: Duration = FAR;
/// No limit, where a limit is stored as a number.
const NONE: u64 = u64::MAX;

/// How close the process is to its memory limit: see
/// [`Builder::memory_limit`](crate::Builder::memory_limit). The stages are
/// ordered: each one does what the ones before it do, and more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum MemoryStage {
    /// More than a fifth of the limit is left: nothing to do.
    Normal,
    /// A fifth of the limit or less is left, or the kernel is reclaiming
    /// hard: workers give back the memory they keep for reuse.
    GiveBack,
    /// A tenth or less is left: servers stop reading on connections that
    /// hold part of a request, so that clients wait (TCP back-pressure)
    /// instead of filling memory. Nothing is lost.
    Pause,
    /// A twentieth or less is left: servers refuse new connections and new
    /// requests ([`GIONG-E0082`](crate::error::Code::MemoryLimitRefused)).
    Refuse,
    /// A fiftieth or less is left and use is still rising: servers close
    /// the connection holding the most request bytes
    /// ([`GIONG-E0083`](crate::error::Code::MemoryLimitCut)).
    Cut,
}

impl MemoryStage {
    /// The stage's name in giong's JSON lines and in giong-mcp: `normal`,
    /// `give-back`, `pause`, `refuse` or `cut`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::GiveBack => "give-back",
            Self::Pause => "pause",
            Self::Refuse => "refuse",
            Self::Cut => "cut",
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::GiveBack,
            2 => Self::Pause,
            3 => Self::Refuse,
            4 => Self::Cut,
            _ => Self::Normal,
        }
    }
}

/// The memory limit, use, pressure and stage of a runtime, as its memory
/// thread last read them: see [`Handle::memory`](crate::Handle::memory).
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct Memory {
    /// The limit the runtime keeps to, in bytes: the one given to
    /// [`Builder::memory_limit`](crate::Builder::memory_limit), or the
    /// cgroup's, as it is now, when that leaves less. `None` without a
    /// memory limit, and while the cgroup has none any more.
    pub limit: Option<u64>,
    /// The memory used against [`limit`](Self::limit), in bytes: the
    /// cgroup's use less its inactive page cache (its working set), or the
    /// process's resident memory not mapped from files. 0 without a limit.
    pub used: u64,
    /// The share of the last ten seconds in which tasks of the process's
    /// cgroup (or of the machine) waited for memory, in percent: Linux's
    /// PSI `some avg10`. 0 where the kernel does not say.
    pub pressure_percent: f32,
    /// What giong does about it now.
    pub stage: MemoryStage,
}

impl Memory {
    pub(crate) const OFF: Self = Self {
        limit: None,
        used: 0,
        pressure_percent: 0.0,
        stage: MemoryStage::Normal,
    };
}

/// What a runtime with a memory limit shares between its memory thread and
/// everyone who asks.
#[derive(Debug)]
pub(crate) struct State {
    /// [`NONE`] while the cgroup it is taken from has none.
    limit: AtomicU64,
    used: AtomicU64,
    /// An `f32`, as bits.
    pressure: AtomicU32,
    stage: AtomicU8,
    /// What the thread reads, opened when the runtime is built (before a
    /// sandbox could refuse new opens); taken by the thread when it starts.
    sources: Mutex<Option<Sources>>,
}

impl State {
    /// The state for a limit of `bytes` (0: the cgroup's), with its files
    /// opened. Fails with [`Code::MemoryLimitUnknown`] for 0 when the
    /// process has no cgroup memory limit.
    pub(crate) fn new(bytes: u64) -> io::Result<Arc<Self>> {
        let sources = Sources::open(bytes)?;
        let cgroup = sources.cgroup.bound().map_or(NONE, |(limit, _)| limit);
        let limit = sources.explicit.unwrap_or(NONE).min(cgroup);
        Ok(Arc::new(Self {
            limit: AtomicU64::new(limit),
            used: AtomicU64::new(0),
            pressure: AtomicU32::new(0f32.to_bits()),
            stage: AtomicU8::new(MemoryStage::Normal as u8),
            sources: Mutex::new(Some(sources)),
        }))
    }

    pub(crate) fn stage(&self) -> MemoryStage {
        MemoryStage::from_u8(self.stage.load(Ordering::Relaxed))
    }

    pub(crate) fn memory(&self) -> Memory {
        // The stage first, so that the figures are those it was decided by or
        // newer ones (see `publish`): never a stage that nothing explains yet.
        let stage = MemoryStage::from_u8(self.stage.load(Ordering::Acquire));
        Memory {
            limit: Some(self.limit.load(Ordering::Relaxed)).filter(|&limit| limit != NONE),
            used: self.used.load(Ordering::Relaxed),
            pressure_percent: f32::from_bits(self.pressure.load(Ordering::Relaxed)),
            stage,
        }
    }

    fn publish(&self, r: &Reading, stage: MemoryStage) {
        self.limit.store(r.limit, Ordering::Relaxed);
        self.used.store(r.used, Ordering::Relaxed);
        self.pressure.store(r.pressure.to_bits(), Ordering::Relaxed);
        // Last: whoever sees the stage in `memory` sees the figures above too.
        self.stage.store(stage as u8, Ordering::Release);
    }
}

/// The stage of the memory limit of the runtime a worker runs in, cheap to
/// read: for the crates of this workspace (giong-http), see
/// [`memory_gauge`](crate::observe::memory_gauge). Not part of the API.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct MemoryGauge(pub(crate) Arc<State>);

impl MemoryGauge {
    /// The stage now: one relaxed load.
    #[inline]
    pub fn stage(&self) -> MemoryStage {
        self.0.stage()
    }

    /// The limit, use, pressure and stage now.
    pub fn memory(&self) -> Memory {
        self.0.memory()
    }
}

/// The running memory thread: stops it when dropped.
pub(crate) struct Watcher {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Watcher {
    /// Starts the memory thread of `rt`, whose limit is `state`. `None` if
    /// the thread could not be started: the runtime runs without its limit
    /// rather than not at all, and says so on stderr.
    pub(crate) fn start(rt: Arc<RuntimeShared>, state: Arc<State>) -> Option<Self> {
        let sources = lock(&state.sources).take()?;
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let flag = stop.clone();
        let spawned = crate::runtime::spawn_helper(
            thread::Builder::new().name("giong-memory".into()),
            move || watch(&rt, &state, sources, &flag),
        );
        match spawned {
            Ok(thread) => Some(Self {
                stop,
                thread: Some(thread),
            }),
            Err(e) => {
                eprintln!(
                    "giong: the memory limit could not start its thread ({e}); running without it"
                );
                None
            }
        }
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        *lock(&self.stop.0) = true;
        self.stop.1.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn watch(rt: &RuntimeShared, state: &State, mut sources: Sources, stop: &(Mutex<bool>, Condvar)) {
    let mut ladder = Ladder::default();
    let mut gave_back: Option<Instant> = None;
    let mut every = Duration::ZERO;
    let mut stopped = lock(&stop.0);
    loop {
        stopped = stop
            .1
            .wait_timeout(stopped, every)
            .unwrap_or_else(|e| e.into_inner())
            .0;
        if *stopped {
            return;
        }
        let now = Instant::now();
        let Some(reading) = sources.read(now) else {
            every = Duration::from_secs(1);
            continue;
        };
        let before = ladder.stage;
        let stage = ladder.step(&reading, now);
        state.publish(&reading, stage);
        if stage != before {
            eprintln!("{}", stage_line(stage, before, &reading));
        }
        if stage >= MemoryStage::GiveBack
            && gave_back.map_or(true, |t| t.elapsed() >= GIVE_BACK_EVERY)
        {
            gave_back = Some(Instant::now());
            rt.run_on_each(|| {
                crate::runtime::release_free_memory();
            });
        }
        every = if stage >= MemoryStage::Refuse || reading.left_share() <= 0.10 {
            EDGE
        } else if stage == MemoryStage::Normal && reading.left_share() > NEAR {
            FAR
        } else {
            CLOSE
        };
    }
}

/// One reading of the memory the process has against its limit.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Reading {
    /// [`NONE`] while the cgroup it is taken from has none.
    limit: u64,
    used: u64,
    pressure: f32,
    /// More is used than at the last reading.
    rising: bool,
    /// The largest burst of growth seen lately ([`Growth::read`]), in bytes.
    burst: f64,
}

impl Reading {
    /// The share of the limit left, from 0 to 1.
    fn left_share(&self) -> f64 {
        if self.limit == 0 {
            return 0.0;
        }
        self.limit.saturating_sub(self.used) as f64 / self.limit as f64
    }
}

/// How what is used grows: of the cgroup and of the process itself apart,
/// since going from the one to the other is no growth.
#[derive(Debug)]
struct Growth {
    /// The limit the use counts against, and the cgroup that sets it.
    of: (u64, usize),
    /// Use at the last reading.
    last_used: u64,
    /// The readings of the last [`BURST_WINDOW`], oldest first.
    recent: VecDeque<(Instant, u64)>,
    /// The largest growth of use seen within [`BURST_WINDOW`], in bytes,
    /// halving every [`BURST_HALF_LIFE`] since.
    burst: f64,
    /// When `burst` was last brought up to date.
    burst_at: Option<Instant>,
}

impl Default for Growth {
    fn default() -> Self {
        Self {
            of: (0, 0),
            last_used: 0,
            recent: VecDeque::with_capacity(64),
            burst: 0.0,
            burst_at: None,
        }
    }
}

impl Growth {
    /// Takes in that `used` counts against the limit `of` at `now`. Returns
    /// whether that is more than at the last reading, and the burst: the
    /// largest growth of use within [`BURST_WINDOW`] seen lately, halving
    /// every [`BURST_HALF_LIFE`].
    fn read(&mut self, of: (u64, usize), used: u64, now: Instant) -> (bool, f64) {
        // What counts as used changes with the limit, without any growth:
        // it may be another cgroup's use now, or include the page cache
        // that counted as free nearer to the limit.
        if self.of != of {
            self.of = of;
            self.last_used = used;
            self.recent.clear();
        }
        let rising = used > self.last_used;
        self.last_used = used;
        while self
            .recent
            .front()
            .is_some_and(|&(t, _)| now.saturating_duration_since(t) > BURST_WINDOW)
        {
            self.recent.pop_front();
        }
        if self.recent.len() == self.recent.capacity() {
            self.recent.pop_front();
        }
        self.recent.push_back((now, used));
        let lowest = self.recent.iter().map(|&(_, u)| u).min().unwrap_or(used);
        let growth = used.saturating_sub(lowest) as f64;
        if let Some(at) = self.burst_at {
            let gone = now.saturating_duration_since(at).as_secs_f64();
            self.burst *= 0.5f64.powf(gone / BURST_HALF_LIFE.as_secs_f64());
        }
        self.burst_at = Some(now);
        self.burst = self.burst.max(growth);
        (rising, self.burst)
    }
}

/// The stage, and what it takes to move on from it.
#[derive(Debug)]
struct Ladder {
    stage: MemoryStage,
    /// When the stage last changed.
    since: Option<Instant>,
}

impl Default for Ladder {
    fn default() -> Self {
        Self {
            stage: MemoryStage::Normal,
            since: None,
        }
    }
}

impl Ladder {
    /// The stage for reading `r`, taken at `now`: up at once, down by one
    /// stage at a time and only once the stage has held [`DWELL`], and only
    /// as far as a reading with [`MARGIN`] less left would allow.
    ///
    /// What counts as left is what is left less twice the largest burst of
    /// growth seen lately (see [`Growth::read`]): work admitted in the
    /// instant before a reading, each piece taking a large share of the
    /// limit, is past a fixed threshold before any reading sees it, so the
    /// thresholds move back by what such an instant has taken before.
    fn step(&mut self, r: &Reading, now: Instant) -> MemoryStage {
        let left = if r.limit == 0 {
            0.0
        } else {
            (r.limit.saturating_sub(r.used) as f64 - BURST_HEADROOM * r.burst) / r.limit as f64
        };
        let real = r.left_share();
        let raw = classify(left, real, r.pressure, r.rising);
        let next = if raw >= self.stage {
            raw
        } else if self
            .since
            .is_some_and(|t| now.saturating_duration_since(t) < DWELL)
        {
            self.stage
        } else {
            let relaxed =
                classify(left - MARGIN, real - MARGIN, r.pressure * 2.0, r.rising).max(raw);
            relaxed.max(below(self.stage)).min(self.stage)
        };
        if next != self.stage {
            self.stage = next;
            self.since = Some(now);
        }
        self.stage
    }
}

/// The stage below `stage`.
fn below(stage: MemoryStage) -> MemoryStage {
    match stage {
        MemoryStage::Cut => MemoryStage::Refuse,
        MemoryStage::Refuse => MemoryStage::Pause,
        MemoryStage::Pause => MemoryStage::GiveBack,
        _ => MemoryStage::Normal,
    }
}

/// The stage for `left`, the share of the limit counted as left (less the
/// reserve for bursts), `raw`, the share really left, and `pressure`:
/// `Cut`, which closes connections, only near the real end.
fn classify(left: f64, raw: f64, pressure: f32, rising: bool) -> MemoryStage {
    if raw <= 0.02 && rising {
        MemoryStage::Cut
    } else if left <= 0.05 {
        MemoryStage::Refuse
    } else if left <= 0.10 {
        MemoryStage::Pause
    } else if left <= 0.20 || pressure >= PRESSURE_GIVE_BACK {
        MemoryStage::GiveBack
    } else {
        MemoryStage::Normal
    }
}

/// The JSON line that says the stage moved from `before` to `stage`.
fn stage_line(stage: MemoryStage, before: MemoryStage, r: &Reading) -> String {
    let mut line = String::from("{\"giong\":\"memory\"");
    let code = match stage {
        MemoryStage::Refuse => Some(Code::MemoryLimitRefused),
        MemoryStage::Cut => Some(Code::MemoryLimitCut),
        _ => None,
    };
    if let Some(code) = code {
        let _ = write!(line, ",\"code\":\"{code}\"");
    }
    let _ = write!(
        line,
        ",\"stage\":\"{}\",\"was\":\"{}\",\"limit\":{},\"used\":{},\"left_percent\":{:.1},\"pressure_percent\":{:.1}",
        stage.as_str(),
        before.as_str(),
        match r.limit {
            NONE => "null".to_owned(),
            limit => limit.to_string(),
        },
        r.used,
        r.left_share() * 100.0,
        r.pressure,
    );
    if let Some(code) = code {
        let _ = write!(
            line,
            ",\"fix\":{},\"docs\":{}",
            crate::sandbox::json_string(stage_fix(stage)),
            crate::sandbox::json_string(&code.url()),
        );
    }
    line.push('}');
    line
}

/// What to do about a stage that refuses or cuts.
fn stage_fix(stage: MemoryStage) -> &'static str {
    if stage == MemoryStage::Cut {
        "the process is about to run out of memory: find what holds it (giong-mcp's \
         overview, Handle::memory), lower max_buffered_request_bytes or the connection \
         limits, or raise the limit"
    } else {
        "new work is refused until memory is given back: raise the limit, or lower what \
         each connection and request may hold (max_buffered_request_bytes, max_connections)"
    }
}

/// The memory limits of the cgroups on the process's path. The smallest one
/// bounds the process, and any of them can change while it runs (a
/// Kubernetes pod resized in place, `docker update --memory`, `systemctl
/// set-property MemoryMax=`), so they are read again every
/// [`LIMITS_EVERY`]. Their files are opened when the runtime is built and
/// kept open, for a sandbox sealed later may refuse to open them.
#[derive(Debug, Default)]
struct Cgroups {
    /// The process's own cgroup first, the hierarchy's root last.
    levels: Vec<Level>,
    /// When to read the limits again.
    next: Option<Instant>,
}

/// A cgroup that can limit its processes' memory, whether it does or not.
#[derive(Debug)]
struct Level {
    /// `memory.max` and `memory.high`, or `memory.limit_in_bytes`, each with
    /// the limit it last held ([`NONE`] for `max`): what counts while it
    /// cannot be read.
    limits: Vec<(File, u64)>,
    usage: File,
    stat: Option<File>,
    /// `memory.pressure` (cgroup v2).
    #[cfg(target_os = "linux")]
    pressure: Option<File>,
    /// cgroup v2 (`memory.current`, `memory.stat`), or v1
    /// (`memory.usage_in_bytes`, `memory.stat` with `total_` names).
    v2: bool,
}

impl Cgroups {
    /// The cgroups of this process.
    fn own() -> Self {
        #[cfg(target_os = "linux")]
        {
            let own = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
            Self::open(Path::new("/sys/fs/cgroup"), &own)
        }
        #[cfg(not(target_os = "linux"))]
        Self::default()
    }

    /// The cgroups of a process whose `/proc/self/cgroup` reads `own`, with
    /// the cgroup file systems mounted at `root`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn open(root: &Path, own: &str) -> Self {
        let mut found = Self::default();
        for (dir, v2) in cgroup_dirs(root, own) {
            found.levels.extend(Level::open(&dir, v2));
        }
        found.read_limits(&mut Vec::with_capacity(64));
        found
    }

    /// Reads the limits again if that was [`LIMITS_EVERY`] ago by `now`.
    fn follow(&mut self, now: Instant, buf: &mut Vec<u8>) {
        if self.next.map_or(true, |next| now >= next) {
            self.next = Some(now + LIMITS_EVERY);
            self.read_limits(buf);
        }
    }

    fn read_limits(&mut self, buf: &mut Vec<u8>) {
        for (file, last) in self.levels.iter_mut().flat_map(|level| &mut level.limits) {
            if let Some(limit) = read_all(file, buf).ok().and_then(parse_limit) {
                *last = limit;
            }
        }
    }

    /// The smallest limit when they were last read and the place in `levels`
    /// of the cgroup that sets it (the innermost of equals); `None` if none
    /// of them has one.
    fn bound(&self) -> Option<(u64, usize)> {
        let limits = self.levels.iter().enumerate().flat_map(|(at, level)| {
            let files = level.limits.iter();
            files.map(move |&(_, last)| (last, at))
        });
        limits.min().filter(|&(limit, _)| limit != NONE)
    }
}

impl Level {
    /// The cgroup `dir`, if it can limit memory and says what it uses.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn open(dir: &Path, v2: bool) -> Option<Self> {
        let (limits, usage) = cgroup_files(v2);
        let limits: Vec<(File, u64)> = limits
            .iter()
            .filter_map(|name| Some((File::open(dir.join(name)).ok()?, NONE)))
            .collect();
        if limits.is_empty() {
            return None;
        }
        Some(Self {
            limits,
            usage: File::open(dir.join(usage)).ok()?,
            stat: File::open(dir.join("memory.stat")).ok(),
            #[cfg(target_os = "linux")]
            pressure: File::open(dir.join("memory.pressure")).ok(),
            v2,
        })
    }
}

/// The directories of the memory cgroups of a process whose
/// `/proc/self/cgroup` reads `own`, its own first, with the cgroup file
/// systems mounted at `root`, and whether each is cgroup v2's (v1's are under
/// `root/memory`). In a container the path in `own` may not exist (it names
/// the host's cgroup) and the container's own cgroup is the mount's root:
/// every directory from the path up to the root counts.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn cgroup_dirs(root: &Path, own: &str) -> Vec<(PathBuf, bool)> {
    let mut dirs = Vec::new();
    for line in own.lines() {
        let mut fields = line.splitn(3, ':');
        let (Some(_), Some(controllers), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let v2 = controllers.is_empty();
        let base = if v2 {
            root.to_path_buf()
        } else if controllers.split(',').any(|c| c == "memory") {
            root.join("memory")
        } else {
            continue;
        };
        let mut dir = base.join(path.trim_start_matches('/'));
        loop {
            dirs.push((dir.clone(), v2));
            if dir == base || !dir.pop() || !dir.starts_with(&base) {
                break;
            }
        }
    }
    dirs
}

/// The files of a cgroup that hold its memory limits, and the one that says
/// what it uses.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn cgroup_files(v2: bool) -> (&'static [&'static str], &'static str) {
    if v2 {
        (&["memory.max", "memory.high"], "memory.current")
    } else {
        (&["memory.limit_in_bytes"], "memory.usage_in_bytes")
    }
}

/// What [`keep_files`] opened, by path.
static KEPT: OnceLock<Vec<(PathBuf, File)>> = OnceLock::new();

/// Opens the files that say how much memory the process may use and does
/// use, and keeps them for [`memory_file`]: `sandbox::seal` calls it before
/// it takes away the right to open them.
pub(crate) fn keep_files() {
    #[cfg(target_os = "linux")]
    KEPT.get_or_init(|| {
        let own = Path::new("/proc/self/cgroup");
        let mut paths = vec![own.to_path_buf(), PathBuf::from("/proc/meminfo")];
        let own = std::fs::read_to_string(own).unwrap_or_default();
        for (dir, v2) in cgroup_dirs(Path::new("/sys/fs/cgroup"), &own) {
            let (limits, usage) = cgroup_files(v2);
            let names = limits.iter().chain([&usage, &"memory.stat"]);
            paths.extend(names.map(|name| dir.join(name)));
        }
        let open = |path: PathBuf| File::open(&path).ok().map(|file| (path, file));
        paths.into_iter().filter_map(open).collect()
    });
}

/// Opens `path`, one of the files that say how much memory the process may
/// use and does use (`/proc/meminfo`, `/proc/self/cgroup` and its cgroups'
/// files), also in a sealed sandbox that lets no file be opened: there it is
/// another descriptor for the one [`keep_files`] opened. Those share a file
/// position and the text the kernel made for the last read at offset 0, so
/// read by offset (`read_at`), with a buffer that holds the whole at once.
/// For giong-http, whose server may start after the seal; not part of the
/// API.
#[doc(hidden)]
pub fn memory_file(path: &Path) -> io::Result<File> {
    File::open(path).or_else(|e| {
        let mut kept = KEPT.get().into_iter().flatten();
        let kept = kept.find(|(at, _)| at == path);
        kept.map_or(Err(e), |(_, file)| file.try_clone())
    })
}

/// What the memory thread reads, kept open.
#[derive(Debug)]
pub(crate) struct Sources {
    /// The limit given to `Builder::memory_limit` (`None`: the cgroup's).
    explicit: Option<u64>,
    cgroup: Cgroups,
    /// The process's resident memory (`/proc/self/statm`), for a limit
    /// given in bytes.
    #[cfg(target_os = "linux")]
    statm: Option<File>,
    /// PSI of the machine, for a cgroup without one.
    #[cfg(target_os = "linux")]
    pressure: Option<File>,
    cgroup_growth: Growth,
    own_growth: Growth,
    buf: Vec<u8>,
}

impl Sources {
    fn open(bytes: u64) -> io::Result<Self> {
        let cgroup = Cgroups::own();
        if bytes == 0 && cgroup.bound().is_none() {
            return Err(Error::new(
                Code::MemoryLimitUnknown,
                "memory_limit(0) asks for the limit of the process's cgroup, and the process \
                 has none (no memory.max, memory.high or memory.limit_in_bytes on its path)",
                "pass the limit in bytes, such as memory_limit(512 << 20), or run the process \
                 in a cgroup with a memory limit (a container's --memory, systemd's MemoryMax=).",
            )
            .into());
        }
        Ok(Self {
            explicit: (bytes != 0).then_some(bytes),
            cgroup,
            #[cfg(target_os = "linux")]
            pressure: File::open("/proc/pressure/memory").ok(),
            #[cfg(target_os = "linux")]
            statm: (bytes != 0)
                .then(|| File::open("/proc/self/statm").ok())
                .flatten(),
            cgroup_growth: Growth::default(),
            own_growth: Growth::default(),
            buf: Vec::with_capacity(8 * 1024),
        })
    }

    /// The reading whose share of its limit left is the smaller: the
    /// cgroup's, by its limit at `now`, or the process's own. `None` if
    /// neither could be read.
    fn read(&mut self, now: Instant) -> Option<Reading> {
        self.cgroup.follow(now, &mut self.buf);
        let pressure = self.pressure().unwrap_or(0.0);
        let reading = |growth: &mut Growth, limit, at, used| {
            let (rising, burst) = growth.read((limit, at), used, now);
            Reading {
                limit,
                used,
                pressure,
                rising,
                burst,
            }
        };
        let cgroup = self
            .cgroup_used()
            .map(|(limit, at, used)| reading(&mut self.cgroup_growth, limit, at, used));
        let own = match self.explicit {
            Some(limit) => self
                .own_used()
                .map(|used| reading(&mut self.own_growth, limit, 0, used)),
            None => None,
        };
        match (cgroup, own) {
            (Some(a), Some(b)) => Some(if a.left_share() < b.left_share() {
                a
            } else {
                b
            }),
            // The cgroup's limit was all there was to keep to, and it was
            // lifted: the stages must not stay where they were.
            (None, None) if self.explicit.is_none() && self.cgroup.bound().is_none() => {
                Some(Reading {
                    limit: NONE,
                    used: 0,
                    pressure,
                    rising: false,
                    burst: 0.0,
                })
            }
            (a, b) => a.or(b),
        }
    }

    /// The cgroup's limit, which cgroup sets it, and what that one uses.
    fn cgroup_used(&mut self) -> Option<(u64, usize, u64)> {
        let (limit, at) = self.cgroup.bound()?;
        let cg = &self.cgroup.levels[at];
        let usage = read_all(&cg.usage, &mut self.buf).ok()?;
        let usage: u64 = std::str::from_utf8(usage).ok()?.trim().parse().ok()?;
        let reclaimable = match cg.stat.as_ref() {
            // Far from the limit even counting all its page cache: what of it
            // is inactive changes no stage, and reading memory.stat costs
            // tens of microseconds (it sums every CPU's counters).
            Some(_) if usage <= limit / 10 * 7 => 0,
            Some(stat) => {
                let text = read_all(stat, &mut self.buf).ok()?;
                reclaimable(std::str::from_utf8(text).ok()?, cg.v2)
            }
            None => 0,
        };
        Some((limit, at, usage.saturating_sub(reclaimable)))
    }

    #[cfg(target_os = "linux")]
    fn pressure(&mut self) -> Option<f32> {
        let bound = self.cgroup.bound();
        let cgroup = bound.and_then(|(_, at)| self.cgroup.levels[at].pressure.as_ref());
        let text = read_all(cgroup.or(self.pressure.as_ref())?, &mut self.buf).ok()?;
        some_avg10(std::str::from_utf8(text).ok()?)
    }

    #[cfg(not(target_os = "linux"))]
    fn pressure(&mut self) -> Option<f32> {
        None
    }

    /// The process's resident memory not mapped from files: what it would
    /// have to give back itself.
    #[cfg(target_os = "linux")]
    fn own_used(&mut self) -> Option<u64> {
        let text = read_all(self.statm.as_ref()?, &mut self.buf).ok()?;
        let pages = statm_anon(std::str::from_utf8(text).ok()?)?;
        Some(pages * page_size())
    }

    #[cfg(target_os = "macos")]
    fn own_used(&mut self) -> Option<u64> {
        mac::resident()
    }

    #[cfg(windows)]
    fn own_used(&mut self) -> Option<u64> {
        win::private()
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    fn own_used(&mut self) -> Option<u64> {
        None
    }
}

#[cfg(target_os = "linux")]
fn page_size() -> u64 {
    // SAFETY: no arguments; returns a positive constant or -1.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    u64::try_from(size).ok().filter(|&s| s > 0).unwrap_or(4096)
}

/// Resident pages less shared ones (mapped from files, or shared memory),
/// from `/proc/self/statm`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn statm_anon(statm: &str) -> Option<u64> {
    let mut fields = statm.split_ascii_whitespace().skip(1);
    let resident: u64 = fields.next()?.parse().ok()?;
    let shared: u64 = fields.next()?.parse().ok()?;
    Some(resident.saturating_sub(shared))
}

/// `some avg10=` of a PSI file, in percent.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn some_avg10(psi: &str) -> Option<f32> {
    let line = psi.lines().find(|l| l.starts_with("some "))?;
    let value = line
        .split_ascii_whitespace()
        .find_map(|f| f.strip_prefix("avg10="))?;
    value.parse().ok()
}

/// What a limit file says: a number of bytes, or `max` (v2) or a number near
/// `i64::MAX` (v1) for [`NONE`]. `None` if it is neither.
fn parse_limit(text: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(text).ok()?.trim();
    if text == "max" {
        return Some(NONE);
    }
    let limit: u64 = text.parse().ok()?;
    Some(if limit < 1 << 60 { limit } else { NONE })
}

/// What of a cgroup's use the kernel reclaims first: the inactive page
/// cache. The active page cache (the program's own code among it) counts
/// as used: near the limit the kernel reclaims it too, and the process then
/// reads its code from disk again and again before it is killed. Use less
/// this is the "working set" container runtimes go by (Kubernetes evicts on
/// it).
fn reclaimable(stat: &str, v2: bool) -> u64 {
    let name = if v2 {
        "inactive_file "
    } else {
        "total_inactive_file "
    };
    stat.lines()
        .find_map(|line| line.strip_prefix(name))
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn read_all<'a>(file: &File, buf: &'a mut Vec<u8>) -> io::Result<&'a [u8]> {
    buf.clear();
    loop {
        if buf.len() == buf.capacity() {
            buf.reserve(buf.capacity().max(4096));
        }
        let at = buf.len();
        let cap = buf.capacity();
        buf.resize(cap, 0);
        #[cfg(unix)]
        let read = file.read_at(&mut buf[at..], at as u64);
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(file, &mut buf[at..], at as u64);
        match read {
            Ok(0) => {
                buf.truncate(at);
                return Ok(buf);
            }
            Ok(n) => buf.truncate(at + n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => buf.truncate(at),
            Err(e) => {
                buf.truncate(at);
                return Err(e);
            }
        }
    }
}

/// The process's resident memory on macOS (`proc_pidinfo`).
#[cfg(target_os = "macos")]
mod mac {
    pub(super) fn resident() -> Option<u64> {
        // SAFETY: all-zero is a valid value of this plain structure.
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        // SAFETY: the kernel writes at most `size` bytes into `info`.
        let n = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDTASKINFO,
                0,
                std::ptr::addr_of_mut!(info).cast(),
                size,
            )
        };
        (n == size).then_some(info.pti_resident_size)
    }
}

/// The process's private committed memory on Windows.
#[cfg(windows)]
mod win {
    use std::mem::{size_of, zeroed};
    use std::ptr::addr_of_mut;

    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    pub(super) fn private() -> Option<u64> {
        // SAFETY: all-zero is a valid value of this plain structure.
        let mut counters: PROCESS_MEMORY_COUNTERS_EX = unsafe { zeroed() };
        let size = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        // SAFETY: the pseudo handle of this process, and a structure of the
        // size given, which extends the one the call is declared with.
        let ok = unsafe {
            K32GetProcessMemoryInfo(
                GetCurrentProcess(),
                addr_of_mut!(counters).cast::<PROCESS_MEMORY_COUNTERS>(),
                size,
            )
        };
        (ok != 0).then_some(counters.PrivateUsage as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ladder that goes by the growth of the readings it is given.
    #[derive(Default)]
    struct Steps {
        growth: Growth,
        ladder: Ladder,
    }

    impl Steps {
        fn step(&mut self, r: &Reading, now: Instant) -> MemoryStage {
            let (rising, burst) = self.growth.read((r.limit, 0), r.used, now);
            let r = Reading {
                rising,
                burst,
                ..*r
            };
            self.ladder.step(&r, now)
        }
    }

    /// Steps `l` with readings a second apart, past every dwell.
    fn step(l: &mut Steps, r: &Reading) -> MemoryStage {
        let now = l
            .growth
            .burst_at
            .map_or_else(Instant::now, |t| t + Duration::from_secs(1));
        l.step(r, now)
    }

    fn reading(limit: u64, used: u64, pressure: f32) -> Reading {
        Reading {
            limit,
            used,
            pressure,
            rising: false,
            burst: 0.0,
        }
    }

    #[test]
    fn the_stages_follow_the_share_left() {
        let mut l = Steps::default();
        assert_eq!(step(&mut l, &reading(100, 50, 0.0)), MemoryStage::Normal);
        assert_eq!(step(&mut l, &reading(100, 81, 0.0)), MemoryStage::GiveBack);
        assert_eq!(step(&mut l, &reading(100, 91, 0.0)), MemoryStage::Pause);
        assert_eq!(step(&mut l, &reading(100, 96, 0.0)), MemoryStage::Refuse);
        assert_eq!(step(&mut l, &reading(100, 99, 0.0)), MemoryStage::Cut);
        // Not rising any more: refuse, but cut no more.
        assert_eq!(step(&mut l, &reading(100, 99, 0.0)), MemoryStage::Refuse);
    }

    #[test]
    fn a_stage_is_left_only_with_a_margin() {
        let mut l = Steps::default();
        assert_eq!(step(&mut l, &reading(1000, 950, 0.0)), MemoryStage::Refuse);
        // 6% left: above the 5% to enter, below 7% to leave.
        assert_eq!(step(&mut l, &reading(1000, 940, 0.0)), MemoryStage::Refuse);
        assert_eq!(step(&mut l, &reading(1000, 920, 0.0)), MemoryStage::Pause);
        // Down one stage at a time when much is free.
        assert_eq!(
            step(&mut l, &reading(1000, 100, 0.0)),
            MemoryStage::GiveBack
        );
        assert_eq!(step(&mut l, &reading(1000, 100, 0.0)), MemoryStage::Normal);
    }

    #[test]
    fn a_stage_holds_for_its_dwell_before_going_down() {
        let mut l = Steps::default();
        let t = Instant::now();
        assert_eq!(l.step(&reading(100, 96, 0.0), t), MemoryStage::Refuse);
        let freed = reading(100, 10, 0.0);
        assert_eq!(l.step(&freed, t + DWELL / 2), MemoryStage::Refuse);
        assert_eq!(l.step(&freed, t + DWELL), MemoryStage::Pause);
        assert_eq!(l.step(&freed, t + DWELL + DWELL / 2), MemoryStage::Pause);
        assert_eq!(l.step(&freed, t + DWELL * 2), MemoryStage::GiveBack);
        assert_eq!(l.step(&freed, t + DWELL * 3), MemoryStage::Normal);
        // Up at once, whatever the dwell.
        assert_eq!(
            l.step(&reading(100, 97, 0.0), t + DWELL * 4),
            MemoryStage::Refuse
        );
    }

    #[test]
    fn a_burst_of_growth_moves_the_thresholds_back() {
        let mut l = Steps::default();
        let t = Instant::now();
        let ms = Duration::from_millis(1);
        assert_eq!(l.step(&reading(1000, 500, 0.0), t), MemoryStage::Normal);
        // 100 taken within a few milliseconds: 400 left, but twice that
        // burst is kept in reserve, as if 200 were left.
        assert_eq!(
            l.step(&reading(1000, 550, 0.0), t + ms),
            MemoryStage::Normal
        );
        assert_eq!(
            l.step(&reading(1000, 600, 0.0), t + ms * 2),
            MemoryStage::GiveBack
        );
        // Steady growth of the same size over a second is no burst.
        let mut steady = Steps::default();
        for i in 0..=100 {
            let at = t + Duration::from_millis(i * 10);
            assert_eq!(
                steady.step(&reading(1000, 500 + i, 0.0), at),
                MemoryStage::Normal
            );
        }
        // Forgotten over time.
        let later = t + BURST_HALF_LIFE * 10;
        assert_eq!(l.step(&reading(1000, 600, 0.0), later), MemoryStage::Normal);
    }

    #[test]
    fn pressure_alone_gives_memory_back() {
        let mut l = Steps::default();
        assert_eq!(step(&mut l, &reading(100, 10, 12.5)), MemoryStage::GiveBack);
        // Back under half the threshold to leave.
        assert_eq!(step(&mut l, &reading(100, 10, 7.0)), MemoryStage::GiveBack);
        assert_eq!(step(&mut l, &reading(100, 10, 4.0)), MemoryStage::Normal);
    }

    #[test]
    fn psi_and_statm_are_read() {
        let psi = "some avg10=12.34 avg60=1.00 avg300=0.10 total=123\n\
                   full avg10=3.00 avg60=0.50 avg300=0.00 total=45\n";
        assert_eq!(some_avg10(psi), Some(12.34));
        assert_eq!(some_avg10("full avg10=1.0\n"), None);
        assert_eq!(statm_anon("5000 1200 300 10 0 900 0\n"), Some(900));
        assert_eq!(statm_anon("5000\n"), None);
    }

    #[test]
    fn only_the_inactive_page_cache_is_reclaimable() {
        let v2 = "anon 1000\nfile 5000\nshmem 1200\nactive_file 3000\ninactive_file 2000\n";
        assert_eq!(reclaimable(v2, true), 2000);
        let v1 = "cache 1\ninactive_file 9\ntotal_cache 7000\ntotal_active_file 4000\n\
                  total_inactive_file 3000\n";
        assert_eq!(reclaimable(v1, false), 3000);
        assert_eq!(reclaimable("", true), 0);
    }

    /// A directory for a test that stands in for `/sys/fs/cgroup`, removed
    /// when dropped.
    struct Root(PathBuf);

    impl Root {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("giong-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            Self(root)
        }

        /// Writes `text` to `file` of the cgroup `dir`.
        fn write(&self, dir: &str, file: &str, text: &str) {
            let dir = self.0.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(file), text).unwrap();
        }

        /// What the memory thread reads, with these cgroups and without the
        /// machine's pressure, for a process whose `/proc/self/cgroup` reads
        /// `own`.
        fn sources(&self, explicit: Option<u64>, own: &str) -> Sources {
            Sources {
                explicit,
                cgroup: Cgroups::open(&self.0, own),
                #[cfg(target_os = "linux")]
                statm: File::open("/proc/self/statm").ok(),
                #[cfg(target_os = "linux")]
                pressure: None,
                cgroup_growth: Growth::default(),
                own_growth: Growth::default(),
                buf: Vec::new(),
            }
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_cgroup_is_the_one_with_the_smallest_limit() {
        let root = Root::new("memlimit");
        let bound = |own: &str| {
            let cgroups = Cgroups::open(&root.0, own);
            let bound = cgroups.bound();
            bound.map(|(limit, at)| (limit, cgroups.levels[at].v2))
        };
        root.write("system.slice", "memory.max", "1073741824\n");
        root.write("system.slice", "memory.current", "0\n");
        root.write("system.slice/app.service", "memory.max", "max\n");
        root.write("system.slice/app.service", "memory.high", "536870912\n");
        root.write("system.slice/app.service", "memory.current", "0\n");
        assert_eq!(
            bound("0::/system.slice/app.service\n"),
            Some((512 << 20, true))
        );
        root.write("memory/docker/abc", "memory.limit_in_bytes", "67108864\n");
        root.write("memory/docker/abc", "memory.usage_in_bytes", "0\n");
        assert_eq!(
            bound("5:memory:/docker/abc\n4:cpu:/docker/abc\n"),
            Some((64 << 20, false))
        );
        root.write(
            "memory/docker/abc",
            "memory.limit_in_bytes",
            "9223372036854771712\n",
        );
        assert_eq!(bound("5:memory:/docker/abc\n"), None);
        assert_eq!(bound("0::/nowhere\n"), None);
    }

    /// The limit can change while the process runs. The stage follows it: up
    /// at once when it is lowered under what is used, back down when it is
    /// raised or lifted, with what the cgroup that sets it uses.
    #[test]
    fn a_limit_that_changes_is_followed() {
        let root = Root::new("memlimit-follow");
        let mib = |n: u64| (n << 20).to_string();
        root.write("pod", "memory.max", "max\n");
        root.write("pod", "memory.current", &mib(300));
        root.write("pod/app", "memory.max", &mib(512));
        root.write("pod/app", "memory.current", &mib(245));
        let mut sources = root.sources(None, "0::/pod/app\n");
        let mut ladder = Ladder::default();
        let mut now = Instant::now();
        let mut later = |time: Duration| {
            now += time;
            let reading = sources.read(now).unwrap();
            let stage = ladder.step(&reading, now);
            (reading.limit, reading.used >> 20, stage)
        };
        let normal = MemoryStage::Normal;
        assert_eq!(later(Duration::ZERO), (512 << 20, 245, normal));
        // 256 MiB: 4% are left.
        root.write("pod/app", "memory.max", &mib(256));
        assert_eq!(
            later(Duration::ZERO),
            (512 << 20, 245, normal),
            "read a moment ago"
        );
        let refuse = MemoryStage::Refuse;
        assert_eq!(later(LIMITS_EVERY), (256 << 20, 245, refuse));
        // Not a limit: the last one counts, never none.
        root.write("pod/app", "memory.max", "");
        assert_eq!(later(DWELL), (256 << 20, 245, refuse));
        // Raised: down again, a stage at a time.
        root.write("pod/app", "memory.max", &mib(1024));
        assert_eq!(later(DWELL).0, 1 << 30);
        later(DWELL);
        assert_eq!(later(DWELL), (1 << 30, 245, normal));
        // The parent's limit is the smaller, and what the parent uses counts.
        root.write("pod", "memory.max", &mib(310));
        assert_eq!(later(DWELL), (310 << 20, 300, refuse));
        // No limit left: nothing to refuse for.
        root.write("pod", "memory.max", "max\n");
        root.write("pod/app", "memory.max", "max\n");
        assert_eq!(later(DWELL).0, NONE);
        later(DWELL);
        assert_eq!(later(DWELL), (NONE, 0, normal));
        // And one again.
        root.write("pod/app", "memory.max", &mib(256));
        assert_eq!(later(DWELL), (256 << 20, 245, refuse));
    }

    /// A limit given in bytes stays what it is, whatever the cgroup's does.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_limit_given_in_bytes_is_kept_beside_the_cgroups() {
        let root = Root::new("memlimit-given");
        root.write("app", "memory.max", "max\n");
        root.write("app", "memory.current", &(96u64 << 20).to_string());
        let mut sources = root.sources(Some(1 << 40), "0::/app\n");
        let now = Instant::now();
        assert_eq!(sources.read(now).unwrap().limit, 1 << 40);
        // A cgroup limit set later counts too, if it leaves less.
        root.write("app", "memory.max", &(100u64 << 20).to_string());
        let reading = sources.read(now + LIMITS_EVERY).unwrap();
        assert_eq!((reading.limit, reading.used), (100 << 20, 96 << 20));
        root.write("app", "memory.max", "max\n");
        let reading = sources.read(now + LIMITS_EVERY * 2).unwrap();
        assert_eq!(reading.limit, 1 << 40);
    }

    /// Raising one cgroup's limit until another one of the path counts is no
    /// growth of use, though that one's limit is the same: 41% of it is left,
    /// so nothing is held back.
    #[test]
    fn another_cgroup_s_use_is_no_burst() {
        let root = Root::new("memlimit-switch");
        let mib = |n: u64| (n << 20).to_string();
        root.write("pod", "memory.max", &mib(512));
        root.write("pod", "memory.current", &mib(300));
        root.write("pod/app", "memory.max", &mib(512));
        root.write("pod/app", "memory.current", &mib(200));
        let mut sources = root.sources(None, "0::/pod/app\n");
        let mut ladder = Ladder::default();
        let start = Instant::now();
        // The thread reads every 5 ms when less than half is left.
        for i in 0..40 {
            if i == 20 {
                root.write("pod/app", "memory.max", &mib(1024));
            }
            let now = start + CLOSE * i;
            let reading = sources.read(now).unwrap();
            assert_eq!(reading.used, if i < 20 { 200 << 20 } else { 300 << 20 });
            let stage = ladder.step(&reading, now);
            assert_eq!(stage, MemoryStage::Normal, "{reading:?}");
        }
    }

    /// Every kind of limit file is read again, not only `memory.max`.
    #[test]
    fn every_kind_of_limit_is_followed() {
        for (own, dir, limit, usage) in [
            ("0::/app\n", "app", "memory.max", "memory.current"),
            ("0::/app\n", "app", "memory.high", "memory.current"),
            (
                "4:memory:/app\n",
                "memory/app",
                "memory.limit_in_bytes",
                "memory.usage_in_bytes",
            ),
        ] {
            let root = Root::new("memlimit-kinds");
            root.write(dir, "memory.max", "max\n");
            root.write(dir, limit, "536870912\n");
            root.write(dir, usage, "0\n");
            let mut cgroups = Cgroups::open(&root.0, own);
            let now = Instant::now();
            let mut buf = Vec::new();
            cgroups.follow(now, &mut buf);
            root.write(dir, limit, "268435456\n");
            cgroups.follow(now + LIMITS_EVERY, &mut buf);
            let bound = cgroups.bound().map(|(limit, _)| limit);
            assert_eq!(bound, Some(256 << 20), "{limit}");
        }
    }

    /// Use that cannot be read gives no reading: only a limit that was
    /// lifted is no limit, or the stages would open the doors.
    #[cfg(target_os = "linux")]
    #[test]
    fn use_that_cannot_be_read_is_no_lifted_limit() {
        let root = Root::new("memlimit-unread");
        root.write("app", "memory.max", "268435456\n");
        root.write("app", "memory.current", "");
        let mut sources = root.sources(None, "0::/app\n");
        let now = Instant::now();
        assert_eq!(sources.read(now), None);
        // Nor is a limit given in bytes gone with the cgroup's.
        sources.explicit = Some(1 << 30);
        sources.statm = None;
        root.write("app", "memory.max", "max\n");
        assert_eq!(sources.read(now + LIMITS_EVERY), None);
    }

    /// The pressure and the page cache are those of the cgroup whose limit
    /// counts now.
    #[cfg(target_os = "linux")]
    #[test]
    fn pressure_and_page_cache_are_of_the_cgroup_that_sets_the_limit() {
        let root = Root::new("memlimit-pressure");
        for (dir, limit, inactive, avg10) in [("pod", "max\n", 30, 12), ("pod/app", "100\n", 10, 1)]
        {
            root.write(dir, "memory.max", limit);
            root.write(dir, "memory.current", "90\n");
            root.write(dir, "memory.stat", &format!("inactive_file {inactive}\n"));
            let psi = format!("some avg10={avg10}.00 avg60=0.00 avg300=0.00 total=1\n");
            root.write(dir, "memory.pressure", &psi);
        }
        let mut sources = root.sources(None, "0::/pod/app\n");
        let now = Instant::now();
        assert_eq!(sources.read(now), Some(reading(100, 80, 1.0)));
        root.write("pod", "memory.max", "95\n");
        let later = sources.read(now + LIMITS_EVERY);
        assert_eq!(later, Some(reading(95, 60, 12.0)));
    }

    /// `Handle::memory` says the limit there is now, and `None` once it was
    /// lifted.
    #[test]
    fn the_limit_published_is_the_one_now() {
        let state = State {
            limit: AtomicU64::new(512),
            used: AtomicU64::new(0),
            pressure: AtomicU32::new(0),
            stage: AtomicU8::new(0),
            sources: Mutex::new(None),
        };
        assert_eq!(state.memory().limit, Some(512));
        for (limit, published) in [(256, Some(256)), (NONE, None), (1024, Some(1024))] {
            state.publish(&reading(limit, 0, 0.0), MemoryStage::Normal);
            assert_eq!(state.memory().limit, published);
        }
    }

    /// A stage that `Handle::memory` tells comes with the figures that led to
    /// it, also to a thread that asks while they are published.
    #[test]
    fn a_stage_never_comes_before_its_figures() {
        let rounds = if cfg!(miri) { 50 } else { 10_000 };
        let state = State {
            limit: AtomicU64::new(NONE),
            used: AtomicU64::new(0),
            pressure: AtomicU32::new(0),
            stage: AtomicU8::new(MemoryStage::Normal as u8),
            sources: Mutex::new(None),
        };
        // Every reading has another stage than the one before it.
        let stage = |n: u64| [MemoryStage::Normal, MemoryStage::Refuse][n as usize % 2];
        let seen = AtomicU64::new(0);
        let mut older = Vec::new();
        thread::scope(|s| {
            s.spawn(|| {
                for n in 1..=rounds {
                    state.publish(&reading(4096 + n, n, n as f32), stage(n));
                    while seen.load(Ordering::Acquire) < n {
                        thread::yield_now();
                    }
                }
            });
            for n in 1..=rounds {
                let m = loop {
                    let m = state.memory();
                    if m.stage == stage(n) {
                        break m;
                    }
                    thread::yield_now();
                };
                if (m.limit, m.used, m.pressure_percent) != (Some(4096 + n), n, n as f32) {
                    older.push((n, m));
                }
                seen.store(n, Ordering::Release);
            }
        });
        assert!(
            older.is_empty(),
            "{} times, first {:?}",
            older.len(),
            older[0]
        );
    }

    /// Whatever the cgroup's limit is, a smaller one given in bytes holds
    /// from the start. (Says something only in a cgroup with a limit.)
    #[test]
    fn a_smaller_limit_given_in_bytes_holds_from_the_start() {
        assert_eq!(State::new(4096).unwrap().memory().limit, Some(4096));
    }

    /// A limit given in bytes that leaves less than the cgroup's is the one
    /// kept to, also once the cgroup's changes.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_smaller_limit_given_in_bytes_is_not_overridden() {
        let root = Root::new("memlimit-smaller");
        root.write("app", "memory.max", "1073741824\n");
        root.write("app", "memory.current", "0\n");
        // One page: less than the process holds.
        let mut sources = root.sources(Some(4096), "0::/app\n");
        let now = Instant::now();
        assert_eq!(sources.read(now).unwrap().limit, 4096);
        root.write("app", "memory.max", "536870912\n");
        assert_eq!(sources.read(now + LIMITS_EVERY).unwrap().limit, 4096);
    }

    /// Nor is the page cache that counts as used once a raised limit is far
    /// enough away.
    #[test]
    fn page_cache_that_counts_under_a_raised_limit_is_no_burst() {
        let root = Root::new("memlimit-raised");
        let mib = |n: u64| (n << 20).to_string();
        root.write("app", "memory.max", &mib(512));
        root.write("app", "memory.current", &mib(510));
        let stat = format!("inactive_file {}\n", mib(210));
        root.write("app", "memory.stat", &stat);
        let mut sources = root.sources(None, "0::/app\n");
        let mut ladder = Ladder::default();
        let start = Instant::now();
        for i in 0..40 {
            if i == 20 {
                root.write("app", "memory.max", &mib(750));
            }
            let now = start + CLOSE * i;
            let reading = sources.read(now).unwrap();
            assert_eq!(reading.used, if i < 20 { 300 << 20 } else { 510 << 20 });
            let stage = ladder.step(&reading, now);
            assert_eq!(stage, MemoryStage::Normal, "{reading:?}");
        }
    }

    /// The process's own use and the cgroup's, each against its limit, can
    /// leave the smaller share in turns. That is no growth, and the growth
    /// there is still counts.
    #[cfg(target_os = "linux")]
    #[test]
    fn two_limits_that_take_turns_are_no_burst_and_hide_none() {
        const OWN: u64 = 250_000;
        const CGROUP: u64 = 256_000;
        let root = Root::new("memlimit-turns");
        let page = page_size();
        // `share` of each limit is used, a little more of the one or of the
        // other.
        let hold = |i: u32, share: f64| {
            let more = if i % 2 == 0 { 0.0001 } else { -0.0001 };
            let own = (OWN as f64 * (share + more)) as u64;
            let cgroup = (CGROUP as f64 * (share - more)) as u64;
            root.write("", "statm", &format!("0 {own} 0 0 0 0 0\n"));
            root.write("app", "memory.current", &(cgroup * page).to_string());
        };
        root.write("app", "memory.max", &(CGROUP * page).to_string());
        hold(0, 0.78);
        // One reading a millisecond, as near the limit.
        let run = |share: &dyn Fn(u32) -> f64| {
            let mut sources = root.sources(Some(OWN * page), "0::/app\n");
            sources.statm = File::open(root.0.join("statm")).ok();
            let mut ladder = Ladder::default();
            let mut burst = 0.0;
            let start = Instant::now();
            let stages = (0..60).map(|i| {
                hold(i, share(i));
                let now = start + EDGE * i;
                let reading = sources.read(now).unwrap();
                let limit = if i % 2 == 0 { OWN } else { CGROUP };
                assert_eq!(reading.limit, limit * page);
                burst = reading.burst;
                ladder.step(&reading, now)
            });
            let highest = stages.max().unwrap();
            (highest, burst / page as f64)
        };
        // 22% left all the time: a burst of the difference between the two
        // would hold work back.
        let (highest, burst) = run(&|_| 0.78);
        assert_eq!(highest, MemoryStage::Normal);
        assert!(burst < 100.0, "{burst} pages");
        // From 3% left to 0.35%.
        let (highest, burst) = run(&|i| 0.97 + 0.0265 * f64::from(i) / 59.0);
        assert_eq!(highest, MemoryStage::Cut);
        assert!((2000.0..2600.0).contains(&burst), "{burst} pages");
    }

    #[test]
    fn the_stage_line_is_json() {
        let line = stage_line(
            MemoryStage::Refuse,
            MemoryStage::Pause,
            &reading(100 << 20, 96 << 20, 1.5),
        );
        assert!(line.starts_with("{\"giong\":\"memory\",\"code\":\"GIONG-E0082\",\"stage\":\"refuse\",\"was\":\"pause\""), "{line}");
        assert!(line.contains("\"left_percent\":4.0"), "{line}");
        assert!(line.ends_with('}'));
        let quiet = stage_line(
            MemoryStage::Normal,
            MemoryStage::GiveBack,
            &reading(100, 10, 0.0),
        );
        assert!(!quiet.contains("code"), "{quiet}");
        let lifted = stage_line(
            MemoryStage::Pause,
            MemoryStage::Refuse,
            &reading(NONE, 0, 0.0),
        );
        assert!(lifted.contains("\"limit\":null,\"used\":0,"), "{lifted}");
    }
}
