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
use std::sync::{Arc, Condvar, Mutex};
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
    /// cgroup's when that leaves less. `None` without a memory limit.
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
        let limit = sources.explicit.unwrap_or(0);
        let limit = match &sources.cgroup {
            Some(cg) if limit == 0 || cg.limit < limit => cg.limit,
            _ => limit,
        };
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
        Memory {
            limit: Some(self.limit.load(Ordering::Relaxed)),
            used: self.used.load(Ordering::Relaxed),
            pressure_percent: f32::from_bits(self.pressure.load(Ordering::Relaxed)),
            stage: self.stage(),
        }
    }

    fn publish(&self, r: &Reading, stage: MemoryStage) {
        self.limit.store(r.limit, Ordering::Relaxed);
        self.used.store(r.used, Ordering::Relaxed);
        self.pressure.store(r.pressure.to_bits(), Ordering::Relaxed);
        self.stage.store(stage as u8, Ordering::Relaxed);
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
        let Some(reading) = sources.read() else {
            every = Duration::from_secs(1);
            continue;
        };
        let before = ladder.stage;
        let stage = ladder.step(&reading, Instant::now());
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
    limit: u64,
    used: u64,
    pressure: f32,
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

/// The stage, and what it takes to move on from it.
#[derive(Debug)]
struct Ladder {
    stage: MemoryStage,
    /// Use at the last reading.
    last_used: u64,
    /// When the stage last changed.
    since: Option<Instant>,
    /// The readings of the last [`BURST_WINDOW`], oldest first.
    recent: VecDeque<(Instant, u64)>,
    /// The largest growth of use seen within [`BURST_WINDOW`], in bytes,
    /// halving every [`BURST_HALF_LIFE`] since.
    burst: f64,
    /// When `burst` was last brought up to date.
    burst_at: Option<Instant>,
}

impl Default for Ladder {
    fn default() -> Self {
        Self {
            stage: MemoryStage::Normal,
            last_used: 0,
            since: None,
            recent: VecDeque::with_capacity(64),
            burst: 0.0,
            burst_at: None,
        }
    }
}

impl Ladder {
    /// The stage for reading `r`, taken at `now`: up at once, down by one
    /// stage at a time and only once the stage has held [`DWELL`], and only
    /// as far as a reading with [`MARGIN`] less left would allow.
    ///
    /// What counts as left is what is left less twice the largest burst of
    /// growth seen lately (see [`burst`](Self::burst)): work admitted in the
    /// instant before a reading, each piece taking a large share of the
    /// limit, is past a fixed threshold before any reading sees it, so the
    /// thresholds move back by what such an instant has taken before.
    fn step(&mut self, r: &Reading, now: Instant) -> MemoryStage {
        let rising = r.used > self.last_used;
        self.last_used = r.used;
        let burst = self.burst(r.used, now);
        let left = if r.limit == 0 {
            0.0
        } else {
            (r.limit.saturating_sub(r.used) as f64 - BURST_HEADROOM * burst) / r.limit as f64
        };
        let real = r.left_share();
        let raw = classify(left, real, r.pressure, rising);
        let next = if raw >= self.stage {
            raw
        } else if self
            .since
            .is_some_and(|t| now.saturating_duration_since(t) < DWELL)
        {
            self.stage
        } else {
            let relaxed = classify(left - MARGIN, real - MARGIN, r.pressure * 2.0, rising).max(raw);
            relaxed.max(below(self.stage)).min(self.stage)
        };
        if next != self.stage {
            self.stage = next;
            self.since = Some(now);
        }
        self.stage
    }

    /// Takes in a reading of `used` at `now` and returns the burst: the
    /// largest growth of use within [`BURST_WINDOW`] seen lately, halving
    /// every [`BURST_HALF_LIFE`].
    fn burst(&mut self, used: u64, now: Instant) -> f64 {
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
        self.burst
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
        r.limit,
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

/// The process's cgroup memory limit and the files that say its use.
#[derive(Debug)]
struct CgroupFiles {
    limit: u64,
    usage: File,
    stat: Option<File>,
    v2: bool,
}

/// What the memory thread reads, kept open.
#[derive(Debug)]
pub(crate) struct Sources {
    /// The limit given to `Builder::memory_limit` (`None`: the cgroup's).
    explicit: Option<u64>,
    cgroup: Option<CgroupFiles>,
    /// The process's resident memory (`/proc/self/statm`), for a limit
    /// given in bytes.
    #[cfg(target_os = "linux")]
    statm: Option<File>,
    /// PSI of the cgroup, or of the machine.
    #[cfg(target_os = "linux")]
    pressure: Option<File>,
    buf: Vec<u8>,
}

impl Sources {
    fn open(bytes: u64) -> io::Result<Self> {
        let files = cgroup().and_then(|cg| {
            let usage = if cg.v2 {
                "memory.current"
            } else {
                "memory.usage_in_bytes"
            };
            Some(CgroupFiles {
                limit: cg.limit,
                usage: File::open(cg.dir.join(usage)).ok()?,
                stat: File::open(cg.dir.join("memory.stat")).ok(),
                v2: cg.v2,
            })
        });
        if bytes == 0 && files.is_none() {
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
            #[cfg(target_os = "linux")]
            pressure: cgroup()
                .filter(|cg| cg.v2)
                .and_then(|cg| File::open(cg.dir.join("memory.pressure")).ok())
                .or_else(|| File::open("/proc/pressure/memory").ok()),
            cgroup: files,
            #[cfg(target_os = "linux")]
            statm: (bytes != 0)
                .then(|| File::open("/proc/self/statm").ok())
                .flatten(),
            buf: Vec::with_capacity(8 * 1024),
        })
    }

    /// The reading whose share of its limit left is the smaller: the
    /// cgroup's or the process's own. `None` if neither could be read.
    fn read(&mut self) -> Option<Reading> {
        let pressure = self.pressure().unwrap_or(0.0);
        let cgroup = self.cgroup_used().map(|(limit, used)| Reading {
            limit,
            used,
            pressure,
        });
        let own = match self.explicit {
            Some(limit) => self.own_used().map(|used| Reading {
                limit,
                used,
                pressure,
            }),
            None => None,
        };
        match (cgroup, own) {
            (Some(a), Some(b)) => Some(if a.left_share() < b.left_share() {
                a
            } else {
                b
            }),
            (a, b) => a.or(b),
        }
    }

    fn cgroup_used(&mut self) -> Option<(u64, u64)> {
        let cg = self.cgroup.as_ref()?;
        let usage = read_all(&cg.usage, &mut self.buf).ok()?;
        let usage: u64 = std::str::from_utf8(usage).ok()?.trim().parse().ok()?;
        let reclaimable = match cg.stat.as_ref() {
            // Far from the limit even counting all its page cache: what of it
            // is inactive changes no stage, and reading memory.stat costs
            // tens of microseconds (it sums every CPU's counters).
            Some(_) if usage <= cg.limit / 10 * 7 => 0,
            Some(stat) => {
                let text = read_all(stat, &mut self.buf).ok()?;
                reclaimable(std::str::from_utf8(text).ok()?, cg.v2)
            }
            None => 0,
        };
        Some((cg.limit, usage.saturating_sub(reclaimable)))
    }

    #[cfg(target_os = "linux")]
    fn pressure(&mut self) -> Option<f32> {
        let text = read_all(self.pressure.as_ref()?, &mut self.buf).ok()?;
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

/// The cgroup that bounds the process's memory: the one with the smallest
/// limit along its path.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Cgroup {
    pub(crate) limit: u64,
    dir: PathBuf,
    /// cgroup v2 (`memory.current`, `memory.stat`), or v1
    /// (`memory.usage_in_bytes`, `memory.stat` with `total_` names).
    v2: bool,
}

/// The process's cgroup memory limit, found once. `None` without one.
pub(crate) fn cgroup() -> Option<&'static Cgroup> {
    static CGROUP: std::sync::OnceLock<Option<Cgroup>> = std::sync::OnceLock::new();
    CGROUP
        .get_or_init(|| {
            #[cfg(target_os = "linux")]
            {
                let own = std::fs::read_to_string("/proc/self/cgroup").ok()?;
                cgroup_in(Path::new("/sys/fs/cgroup"), &own)
            }
            #[cfg(not(target_os = "linux"))]
            None
        })
        .as_ref()
}

/// The cgroup that bounds a process whose `/proc/self/cgroup` reads `own`,
/// with the cgroup file systems mounted at `root`: cgroup v2's `memory.max`
/// (or `memory.high`, if lower), or v1's `memory.limit_in_bytes` under
/// `root/memory`. In a container the path in `own` may not exist (it names
/// the host's cgroup) and the container's own cgroup is the mount's root:
/// every directory from the path up to the root is read, and the smallest
/// limit wins.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn cgroup_in(root: &Path, own: &str) -> Option<Cgroup> {
    let mut found: Option<Cgroup> = None;
    for line in own.lines() {
        let mut fields = line.splitn(3, ':');
        let (Some(_), Some(controllers), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let (base, files, v2): (PathBuf, &[&str], bool) = if controllers.is_empty() {
            (root.to_path_buf(), &["memory.max", "memory.high"], true)
        } else if controllers.split(',').any(|c| c == "memory") {
            (root.join("memory"), &["memory.limit_in_bytes"], false)
        } else {
            continue;
        };
        let mut dir: PathBuf = base.join(path.trim_start_matches('/'));
        loop {
            for file in files {
                if let Some(limit) = read_limit(&dir.join(file)) {
                    if found.as_ref().map_or(true, |f| limit < f.limit) {
                        found = Some(Cgroup {
                            limit,
                            dir: dir.clone(),
                            v2,
                        });
                    }
                }
            }
            if dir == base || !dir.pop() || !dir.starts_with(&base) {
                break;
            }
        }
    }
    found
}

/// A limit file: a number of bytes, or `max` (v2) or a number near
/// `i64::MAX` (v1) for none.
fn read_limit(file: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(file).ok()?;
    let limit: u64 = text.trim().parse().ok()?;
    (limit < 1 << 60).then_some(limit)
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

    /// Steps `l` with readings a second apart, past every dwell.
    fn step(l: &mut Ladder, r: &Reading) -> MemoryStage {
        let now = l
            .burst_at
            .map_or_else(Instant::now, |t| t + Duration::from_secs(1));
        l.step(r, now)
    }

    fn reading(limit: u64, used: u64, pressure: f32) -> Reading {
        Reading {
            limit,
            used,
            pressure,
        }
    }

    #[test]
    fn the_stages_follow_the_share_left() {
        let mut l = Ladder::default();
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
        let mut l = Ladder::default();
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
        let mut l = Ladder::default();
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
        let mut l = Ladder::default();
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
        let mut steady = Ladder::default();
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
        let mut l = Ladder::default();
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

    #[test]
    fn the_cgroup_is_the_one_with_the_smallest_limit() {
        let root = std::env::temp_dir().join(format!("giong-memlimit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let service = root.join("system.slice/app.service");
        std::fs::create_dir_all(&service).unwrap();
        std::fs::write(root.join("system.slice/memory.max"), "1073741824\n").unwrap();
        std::fs::write(service.join("memory.max"), "max\n").unwrap();
        std::fs::write(service.join("memory.high"), "536870912\n").unwrap();
        assert_eq!(
            cgroup_in(&root, "0::/system.slice/app.service\n"),
            Some(Cgroup {
                limit: 512 << 20,
                dir: service.clone(),
                v2: true
            })
        );
        let v1 = root.join("memory/docker/abc");
        std::fs::create_dir_all(&v1).unwrap();
        std::fs::write(v1.join("memory.limit_in_bytes"), "67108864\n").unwrap();
        assert_eq!(
            cgroup_in(&root, "5:memory:/docker/abc\n4:cpu:/docker/abc\n"),
            Some(Cgroup {
                limit: 64 << 20,
                dir: v1,
                v2: false
            })
        );
        assert_eq!(cgroup_in(&root, "0::/nowhere\n"), None);
        let _ = std::fs::remove_dir_all(&root);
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
    }
}
