//! How much memory the process has left before the kernel's out-of-memory
//! killer takes it: what the accept loop asks before it takes on a new
//! connection (`Server::min_free_memory`).
//!
//! Every connection is bounded, and so is their number per worker
//! (`max_connections`), but nothing ties those bounds to the memory the
//! process actually has. In a container of 512 MiB, idle HTTPS connections
//! raised past the default limit fill it at about 14 KiB each, kernel socket
//! memory included, and the process is killed with every connection it
//! holds. Here the accept loop refuses new connections while less than a
//! reserve is left, so that the process stays up and keeps serving the
//! connections it has.
//!
//! What is left is the smaller of what the process's cgroup allows (its
//! `memory.max`, or `memory.high` if lower, minus what the cgroup uses,
//! not counting the page cache the kernel would reclaim first) and what the
//! machine has (`MemAvailable`). Reading those costs a few microseconds, so
//! a worker reads them at most every 50 ms while far from the reserve, and
//! on every accept once it is near it.
//!
//! The cgroup's limit can change under a running process (a Kubernetes pod
//! resized in place, `docker update --memory`), so it is read again as well,
//! at most every 50 ms in the whole process ([`Limits`]), and the default
//! reserve and the default budget for requests (`budget::auto_limit`) go by
//! what it is then. The files are opened once, when the first server starts,
//! and kept, so a sandbox sealed after that does not hide them; one sealed
//! before keeps them open for a server that starts later
//! ([`giong::observe::open_file`]). One that is there and does not open (the
//! process has no descriptor left) is tried again with the next reading
//! ([`Kept`]).
//!
//! macOS has no cgroups: what is left there is what the machine has, its
//! free and inactive pages (the kernel's `host_statistics64`), the figure
//! `vm_stat` prints and monitoring tools call "available".
//!
//! Windows has no cgroups either. What is left there is the smaller of the
//! machine's available physical memory and, when the process runs in a job
//! object with a memory limit (a Windows container, a service manager that
//! caps memory), that limit minus what the process or the job has committed.

use std::cell::RefCell;
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::FileExt;
#[cfg(windows)]
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use giong::observe::open_file;

/// The smallest default reserve.
const MIN_RESERVE: u64 = 16 << 20;

/// The largest default reserve.
const MAX_RESERVE: u64 = 256 << 20;

/// `Server::min_free_memory` when it was not set: the reserve is
/// [`reserve_for`] the memory limit as it is now.
pub(crate) const AUTO: u64 = u64::MAX;

/// How often the limits are read again.
const LIMITS_EVERY: Duration = Duration::from_millis(50);

/// No limit, where a limit is stored as a number.
const NONE: u64 = u64::MAX;

/// The memory limits of the cgroups on the process's path, for all its
/// workers: the smallest one bounds the process.
#[derive(Debug)]
pub(crate) struct Limits {
    /// Where the cgroup file systems are mounted.
    root: PathBuf,
    /// The file that names the process's cgroups (`/proc/self/cgroup`).
    own: PathBuf,
    /// The process's own cgroup first, the hierarchy's root last. Not set
    /// while `own` cannot be read.
    levels: OnceLock<Vec<Level>>,
    /// The smallest limit when they were last read, or [`NONE`].
    least: AtomicU64,
    /// When to read them again, in nanoseconds since `start`.
    next: AtomicU64,
    start: Instant,
}

/// A cgroup that can limit its processes' memory, whether it does or not.
#[derive(Debug)]
struct Level {
    dir: PathBuf,
    /// cgroup v2 (`memory.current`, `memory.stat`), or v1
    /// (`memory.usage_in_bytes`, `memory.stat` with `total_` names).
    v2: bool,
    /// `memory.max` and `memory.high`, or `memory.limit_in_bytes`, those
    /// there are.
    limits: Vec<LimitFile>,
}

/// Whether `e` says that there is no such file, or none for this process (a
/// sandbox is not lifted again), and so will say it for good. Any other error
/// is one of the moment: no descriptor is left, say.
fn is_none(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
    )
}

/// A file kept open, to be read again and again. While it does not open,
/// that is tried again each time it is wanted, unless there is none
/// ([`is_none`]).
#[derive(Debug)]
struct Kept {
    path: PathBuf,
    /// Set once it is known: the file, or that there is none.
    file: OnceLock<Option<File>>,
}

impl Kept {
    /// `None` if there is no such file.
    fn open(path: PathBuf) -> Option<Self> {
        let file = OnceLock::new();
        let kept = Self { path, file };
        kept.get();
        (!matches!(kept.file.get(), Some(None))).then_some(kept)
    }

    fn get(&self) -> Option<&File> {
        if let Some(file) = self.file.get() {
            return file.as_ref();
        }
        let file = match open_file(&self.path) {
            Ok(file) => Some(file),
            Err(e) if is_none(&e) => None,
            Err(_) => return None,
        };
        self.file.get_or_init(|| file).as_ref()
    }
}

/// A file that holds a limit, and the limit it last held ([`NONE`] for
/// `max`): what counts while it cannot be read.
#[derive(Debug)]
struct LimitFile {
    file: Kept,
    last: AtomicU64,
}

impl LimitFile {
    fn read(&self) {
        let Some(file) = self.file.get() else {
            return;
        };
        let mut buf = [0; 32];
        #[cfg(unix)]
        let read = file.read_at(&mut buf, 0);
        #[cfg(windows)]
        let read = file.seek_read(&mut buf, 0);
        if let Some(limit) = read.ok().and_then(|n| parse_limit(&buf[..n])) {
            self.last.store(limit, Ordering::Relaxed);
        }
    }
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

impl Limits {
    /// The limits of this process, their files opened by the first call.
    fn get() -> &'static Self {
        static LIMITS: OnceLock<Limits> = OnceLock::new();
        LIMITS
            .get_or_init(|| Self::open(Path::new("/sys/fs/cgroup"), Path::new("/proc/self/cgroup")))
    }

    /// The limits of a process whose `/proc/self/cgroup` is `own`, with the
    /// cgroup file systems mounted at `root`.
    pub(crate) fn open(root: &Path, own: &Path) -> Self {
        let limits = Self {
            root: root.to_path_buf(),
            own: own.to_path_buf(),
            levels: OnceLock::new(),
            least: AtomicU64::new(NONE),
            next: AtomicU64::new(LIMITS_EVERY.as_nanos() as u64),
            start: Instant::now(),
        };
        limits.read();
        limits
    }

    /// The cgroups of a process whose `/proc/self/cgroup` reads `own`, with
    /// the cgroup file systems mounted at `root`: cgroup v2's `memory.max`
    /// and `memory.high`, or v1's `memory.limit_in_bytes` under
    /// `root/memory`. In a container the path in `own` may not exist (it
    /// names the host's cgroup) and the container's own cgroup is the
    /// mount's root: every directory from the path up to the root counts.
    fn find(root: &Path, own: &str) -> Vec<Level> {
        let mut levels = Vec::new();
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
                let limits: Vec<LimitFile> = files
                    .iter()
                    .filter_map(|name| Kept::open(dir.join(name)))
                    .map(|file| LimitFile {
                        file,
                        last: AtomicU64::new(NONE),
                    })
                    .collect();
                if !limits.is_empty() {
                    levels.push(Level {
                        dir: dir.clone(),
                        v2,
                        limits,
                    });
                }
                if dir == base || !dir.pop() || !dir.starts_with(&base) {
                    break;
                }
            }
        }
        levels
    }

    /// The cgroups found so far.
    fn levels(&self) -> &[Level] {
        self.levels.get().map_or(&[], Vec::as_slice)
    }

    /// Reads the limits again if that was [`LIMITS_EVERY`] ago by `now`. One
    /// thread does, and the others go by what was read before.
    fn follow(&self, now: Instant) {
        let now = now.saturating_duration_since(self.start).as_nanos() as u64;
        let next = self.next.load(Ordering::Relaxed);
        if now >= next
            && self
                .next
                .compare_exchange(
                    next,
                    now + LIMITS_EVERY.as_nanos() as u64,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_ok()
        {
            self.read();
        }
    }

    fn read(&self) {
        if self.levels.get().is_none() {
            let own = match read_text(&self.own) {
                Ok(own) => own,
                // A system without cgroups.
                Err(e) if is_none(&e) => String::new(),
                Err(_) => return,
            };
            self.levels.get_or_init(|| Self::find(&self.root, &own));
        }
        let files = self.levels().iter().flat_map(|level| &level.limits);
        files.for_each(LimitFile::read);
        let least = self.bound().map_or(NONE, |(limit, _)| limit);
        self.least.store(least, Ordering::Relaxed);
    }

    /// The smallest limit when they were last read, if there is one.
    pub(crate) fn least(&self) -> Option<u64> {
        Some(self.least.load(Ordering::Relaxed)).filter(|&limit| limit != NONE)
    }

    /// The smallest limit when they were last read, and the place in
    /// `levels` of the cgroup that sets it (the innermost of equals).
    fn bound(&self) -> Option<(u64, usize)> {
        let limits = self.levels().iter().enumerate().flat_map(|(at, level)| {
            let files = level.limits.iter();
            files.map(move |file| (file.last.load(Ordering::Relaxed), at))
        });
        limits.min().filter(|&(limit, _)| limit != NONE)
    }
}

/// Opens what [`low`] with this `reserve` and [`limit`] read, unless that was
/// done: a server calls it as it starts, since a sandbox sealed later
/// ([`giong::sandbox::seal`]) can refuse to open files, and has only one
/// descriptor of each for all workers to share.
pub(crate) fn open(reserve: u64) {
    let limits = Limits::get();
    // Whoever asked first may have come when none could be opened.
    limits.read();
    if reserve != 0 {
        // The machine's memory is read here too.
        auto_reserve(None);
        let _ = WATCH.try_with(|watch| {
            watch
                .borrow_mut()
                .get_or_insert_with(|| Watch::open(limits));
        });
    }
}

/// The process's cgroup memory limit as it was last read: a relaxed load.
/// `None` without one.
pub(crate) fn limit() -> Option<u64> {
    Limits::get().least()
}

/// Reads the limit again for [`limit`] if the last reading is
/// [`LIMITS_EVERY`] old.
pub(crate) fn follow_limit() {
    Limits::get().follow(Instant::now());
}

/// The reserve when `Server::min_free_memory` was not set, with the
/// cgroup's `limit` as it is now: a tenth of it, or of the machine's memory
/// without one, but at least 16 MiB and at most 256 MiB, and never more than
/// a quarter of the memory.
fn auto_reserve(limit: Option<u64>) -> u64 {
    static MACHINE: OnceLock<u64> = OnceLock::new();
    // Asked again until it is known.
    let machine = || match MACHINE.get() {
        Some(&total) => Some(total),
        None => machine_total().map(|total| *MACHINE.get_or_init(|| total)),
    };
    limit.or_else(machine).map_or(MIN_RESERVE, reserve_for)
}

/// The machine's memory (on Windows the job object's limit, if lower).
fn machine_total() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = read_text(Path::new("/proc/meminfo")).ok()?;
        field(&text, "MemTotal:").map(|kib| kib * 1024)
    }
    #[cfg(target_os = "macos")]
    {
        mac::total()
    }
    #[cfg(windows)]
    {
        win::total()
    }
}

fn reserve_for(total: u64) -> u64 {
    (total / 10).clamp(MIN_RESERVE, MAX_RESERVE).min(total / 4)
}

/// What a worker knows of the process's memory.
struct Watch {
    /// When to read the files again.
    next: Instant,
    /// Less than the reserve was left when they were last read.
    low: bool,
    /// The reserve that went by.
    reserve: u64,
    limits: &'static Limits,
    /// The files that say what the cgroup that bounds the process uses.
    usage: Option<Usage>,
    #[cfg(target_os = "linux")]
    meminfo: Option<Kept>,
    buf: Vec<u8>,
}

/// The files that say what a cgroup uses. Kept open, by each worker for
/// itself: the kernel reads a file for one thread at a time. (A server
/// started in a sealed sandbox shares them between its workers.)
struct Usage {
    /// The cgroup's place in [`Limits::levels`].
    at: usize,
    usage: File,
    stat: Option<Kept>,
}

impl Usage {
    fn open(limits: &Limits, at: usize) -> Option<Self> {
        let level = limits.levels().get(at)?;
        let usage = if level.v2 {
            "memory.current"
        } else {
            "memory.usage_in_bytes"
        };
        Some(Self {
            at,
            usage: open_file(&level.dir.join(usage)).ok()?,
            stat: Kept::open(level.dir.join("memory.stat")),
        })
    }
}

thread_local! {
    static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
}

/// Whether less than `reserve` bytes of memory are left to the process, as
/// last read on this worker. `0` is never; [`AUTO`] goes by the limit.
pub(crate) fn low(reserve: u64) -> bool {
    if reserve == 0 {
        return false;
    }
    WATCH
        .try_with(|watch| {
            let mut watch = watch.borrow_mut();
            let watch = watch.get_or_insert_with(|| Watch::open(Limits::get()));
            let now = Instant::now();
            if now < watch.next {
                return watch.low;
            }
            watch.limits.follow(now);
            let reserve = match reserve {
                AUTO => auto_reserve(watch.limits.least()),
                bytes => bytes,
            };
            let free = watch.free(reserve);
            watch.low = free.is_some_and(|free| free < reserve);
            watch.reserve = reserve;
            watch.next = now + recheck_after(free, reserve);
            watch.low
        })
        .unwrap_or(false)
}

/// The reserve [`low`] last went by on this worker.
pub(crate) fn last_reserve() -> u64 {
    WATCH
        .try_with(|watch| watch.borrow().as_ref().map_or(0, |watch| watch.reserve))
        .unwrap_or(0)
}

/// How long the last reading holds: 50 ms while more than four times the
/// reserve is left, 5 ms while more than twice, and not at all below that,
/// where every accept reads again. Between two readings a worker cannot take
/// on more than what was left over the reserve: even at 100,000 connections
/// a second, 5 ms are 500 connections, about 7 MiB over HTTPS.
fn recheck_after(free: Option<u64>, reserve: u64) -> Duration {
    match free {
        None => Duration::from_secs(1),
        Some(free) if free / 4 >= reserve => Duration::from_millis(50),
        Some(free) if free / 2 >= reserve => Duration::from_millis(5),
        Some(_) => Duration::ZERO,
    }
}

impl Watch {
    fn open(limits: &'static Limits) -> Self {
        // Without a limit, the process's own cgroup: where one set later is
        // most likely to be.
        let at = limits.bound().map_or(0, |(_, at)| at);
        Self {
            next: Instant::now(),
            low: false,
            reserve: 0,
            limits,
            usage: Usage::open(limits, at),
            #[cfg(target_os = "linux")]
            meminfo: Kept::open("/proc/meminfo".into()),
            buf: Vec::with_capacity(8 * 1024),
        }
    }

    /// Bytes left to the process: the smaller of the cgroup's and the
    /// machine's. `None` if neither can be read.
    fn free(&mut self, reserve: u64) -> Option<u64> {
        let cgroup = self.cgroup_free(reserve);
        let machine = self.machine_free();
        match (cgroup, machine) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn cgroup_free(&mut self, reserve: u64) -> Option<u64> {
        let (limit, at) = self.limits.bound()?;
        if self.usage.as_ref().map_or(true, |usage| usage.at != at) {
            // Another cgroup of the path bounds the process now. If a
            // sandbox keeps its files from being opened, the use of the one
            // before says more than nothing.
            if let Some(usage) = Usage::open(self.limits, at) {
                self.usage = Some(usage);
            }
        }
        let files = self.usage.as_ref()?;
        let usage = read_all(&files.usage, &mut self.buf).ok()?;
        let usage = std::str::from_utf8(usage).ok()?.lines().next()?;
        let usage: u64 = usage.trim().parse().ok()?;
        // Far from the limit even counting the page cache: no need to read
        // what of it the kernel could reclaim.
        if limit.saturating_sub(usage) / 2 >= reserve {
            return Some(limit.saturating_sub(usage));
        }
        let reclaimable = match files.stat.as_ref().and_then(Kept::get) {
            Some(stat) => {
                let text = read_all(stat, &mut self.buf).ok()?;
                let v2 = self.limits.levels()[files.at].v2;
                reclaimable(std::str::from_utf8(text).ok()?, v2)
            }
            None => 0,
        };
        Some(limit.saturating_sub(usage.saturating_sub(reclaimable)))
    }

    #[cfg(target_os = "macos")]
    fn machine_free(&mut self) -> Option<u64> {
        mac::available()
    }

    #[cfg(windows)]
    fn machine_free(&mut self) -> Option<u64> {
        win::available()
    }

    #[cfg(target_os = "linux")]
    fn machine_free(&mut self) -> Option<u64> {
        let text = read_all(self.meminfo.as_ref()?.get()?, &mut self.buf).ok()?;
        field(std::str::from_utf8(text).ok()?, "MemAvailable:").map(|kib| kib * 1024)
    }
}

/// The machine's memory on macOS, from the kernel.
#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{c_char, c_int, c_void};
    use std::sync::OnceLock;

    /// `HOST_VM_INFO64`.
    const VM_INFO64: c_int = 4;

    /// `vm_statistics64`, as the 32-bit words `host_statistics64` counts
    /// in: `free_count` is word 0 and `inactive_count` word 2. Larger than
    /// the structure of any release so far (40 words on macOS 26); the
    /// kernel fills what it has and says how much that was.
    #[repr(C, align(8))]
    struct Statistics([u32; 64]);

    extern "C" {
        fn mach_host_self() -> u32;
        fn host_statistics64(host: u32, flavor: c_int, info: *mut u32, count: *mut u32) -> c_int;
        fn sysctlbyname(
            name: *const c_char,
            old: *mut c_void,
            old_len: *mut usize,
            new: *mut c_void,
            new_len: usize,
        ) -> c_int;
        /// The kernel's page size, which `host_statistics64` counts in. It
        /// can differ from the process's (`getpagesize`): 16 KiB against
        /// 4 KiB for an x86_64 process under Rosetta on Apple silicon.
        static vm_kernel_page_size: usize;
    }

    /// The memory installed (`hw.memsize`).
    pub(super) fn total() -> Option<u64> {
        let mut bytes: u64 = 0;
        let mut len = std::mem::size_of::<u64>();
        // SAFETY: the name is NUL-terminated; the kernel writes at most
        // `len` bytes, the size of `bytes`.
        let res = unsafe {
            sysctlbyname(
                c"hw.memsize".as_ptr(),
                std::ptr::addr_of_mut!(bytes).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        (res == 0 && len == std::mem::size_of::<u64>() && bytes > 0).then_some(bytes)
    }

    /// The memory the kernel can hand out without paging to disk first: free
    /// pages and inactive ones.
    pub(super) fn available() -> Option<u64> {
        // The port of the host is asked for once: every call adds a
        // reference to it that is never given back.
        static HOST: OnceLock<u32> = OnceLock::new();
        // SAFETY: no arguments; returns a port name.
        let host = *HOST.get_or_init(|| unsafe { mach_host_self() });
        let mut stats = Statistics([0; 64]);
        let mut count = stats.0.len() as u32;
        // SAFETY: the kernel writes at most `count` words into `stats`.
        let res = unsafe { host_statistics64(host, VM_INFO64, stats.0.as_mut_ptr(), &mut count) };
        if res != 0 || count < 3 {
            return None;
        }
        let pages = u64::from(stats.0[0]) + u64::from(stats.0[2]);
        // SAFETY: a constant the system sets before the process starts.
        let page = u64::try_from(unsafe { vm_kernel_page_size }).ok()?;
        Some(pages * page)
    }
}

/// The machine's memory on Windows, and the limit of the job object the
/// process may run in.
#[cfg(windows)]
mod win {
    use std::mem::{size_of, zeroed};
    use std::ptr::{addr_of_mut, null_mut};

    use windows_sys::Win32::System::JobObjects::{
        JobObjectExtendedLimitInformation, QueryInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_JOB_MEMORY,
        JOB_OBJECT_LIMIT_PROCESS_MEMORY,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    /// The physical memory installed, and what of it is available now.
    fn machine() -> Option<(u64, u64)> {
        // SAFETY: all-zero is a valid value of this plain structure.
        let mut status: MEMORYSTATUSEX = unsafe { zeroed() };
        status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: a structure of the size its first field gives.
        let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
        (ok != 0 && status.ullTotalPhys > 0).then_some((status.ullTotalPhys, status.ullAvailPhys))
    }

    /// The memory limit of the job object the process runs in: the
    /// smaller of its limit per process and its limit for the whole job.
    /// `None` outside a job or in one without a memory limit.
    fn job_limit() -> Option<u64> {
        // SAFETY: all-zero is a valid value of this plain structure.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        // SAFETY: a null job handle asks about the job of the calling
        // process; the structure is of the size given. Outside a job the
        // call succeeds with no limit flags.
        let ok = unsafe {
            QueryInformationJobObject(
                null_mut(),
                JobObjectExtendedLimitInformation,
                addr_of_mut!(info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                null_mut(),
            )
        };
        if ok == 0 {
            return None;
        }
        let flags = info.BasicLimitInformation.LimitFlags;
        let process = (flags & JOB_OBJECT_LIMIT_PROCESS_MEMORY != 0)
            .then_some(info.ProcessMemoryLimit as u64);
        let job = (flags & JOB_OBJECT_LIMIT_JOB_MEMORY != 0).then_some(info.JobMemoryLimit as u64);
        match (process, job) {
            (Some(p), Some(j)) => Some(p.min(j)),
            (p, j) => p.or(j),
        }
    }

    /// The memory the process has committed (its private bytes).
    fn committed() -> Option<u64> {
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

    /// The memory the process may use at most: the job's limit, or the
    /// machine's memory.
    pub(super) fn total() -> Option<u64> {
        let machine = machine().map(|(total, _)| total);
        match (job_limit(), machine) {
            (Some(limit), Some(total)) => Some(limit.min(total)),
            (Some(limit), None) => Some(limit),
            (None, total) => total,
        }
    }

    /// The memory left to the process: what the machine has available, and
    /// under a job's limit what the limit leaves. A limit on the whole job
    /// is compared with this process's commit, which is all of the job's
    /// for a service alone in its container.
    pub(super) fn available() -> Option<u64> {
        let machine = machine().map(|(_, available)| available);
        let job = job_limit().and_then(|limit| Some(limit.saturating_sub(committed()?)));
        match (machine, job) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

/// The whole of a small `/proc` file. (A cgroup can have a name that is not
/// UTF-8: its files are not found then, and those of its parents are.)
fn read_text(path: &Path) -> io::Result<String> {
    let mut text = Vec::new();
    read_all(&open_file(path)?, &mut text)?;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

/// The whole of a small file kept open (a cgroup or `/proc` file, which
/// is generated on each read from offset 0). If workers share it (see
/// [`open_file`]), the last read, which finds the end, can get the end of a
/// longer text made for another worker since: go by the first lines.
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
        let read = file.seek_read(&mut buf[at..], at as u64);
        match read {
            Ok(0) => {
                buf.truncate(at);
                return Ok(buf);
            }
            Ok(n) => buf.truncate(at + n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => buf.truncate(at),
            Err(e) => return Err(e),
        }
    }
}

/// What of a cgroup's usage is page cache the kernel can drop or write back
/// to make room, from its `memory.stat`: file pages, less those of tmpfs and
/// shared memory, which cannot be dropped.
fn reclaimable(stat: &str, v2: bool) -> u64 {
    let (file, shmem) = if v2 {
        ("file ", "shmem ")
    } else {
        ("total_cache ", "total_shmem ")
    };
    let value = |name: &str| {
        stat.lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0)
    };
    value(file).saturating_sub(value(shmem))
}

/// A `/proc/meminfo` field, in KiB.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn field(meminfo: &str, name: &str) -> Option<u64> {
    let line = meminfo.lines().find_map(|line| line.strip_prefix(name))?;
    line.trim().trim_end_matches("kB").trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use std::sync::Mutex;

    #[test]
    fn the_reserve_is_a_tenth_between_16_and_256_mib() {
        assert_eq!(reserve_for(512 << 20), (512 << 20) / 10);
        assert_eq!(reserve_for(128 << 20), 16 << 20);
        assert_eq!(reserve_for(32 << 20), 8 << 20, "never more than a quarter");
        assert_eq!(reserve_for(64 << 30), 256 << 20);
    }

    #[test]
    fn page_cache_is_reclaimable_but_not_shared_memory() {
        let v2 = "anon 1000\nfile 5000\nkernel 300\nsock 4096\nshmem 1200\nfile_mapped 10\n";
        assert_eq!(reclaimable(v2, true), 3800);
        let v1 = "cache 1\nrss 2\ntotal_cache 7000\ntotal_rss 100\ntotal_shmem 500\n";
        assert_eq!(reclaimable(v1, false), 6500);
        assert_eq!(reclaimable("", true), 0);
    }

    #[test]
    fn meminfo_fields_are_in_kib() {
        let text = "MemTotal:       16384000 kB\nMemFree:  1 kB\nMemAvailable:    8192000 kB\n";
        assert_eq!(field(text, "MemTotal:"), Some(16384000));
        assert_eq!(field(text, "MemAvailable:"), Some(8192000));
        assert_eq!(field(text, "SwapTotal:"), None);
    }

    #[test]
    fn readings_come_more_often_near_the_reserve() {
        let r = 50 << 20;
        assert_eq!(recheck_after(Some(400 << 20), r), Duration::from_millis(50));
        assert_eq!(recheck_after(Some(150 << 20), r), Duration::from_millis(5));
        assert_eq!(recheck_after(Some(60 << 20), r), Duration::ZERO);
        assert_eq!(recheck_after(None, r), Duration::from_secs(1));
    }

    #[test]
    fn a_reserve_of_zero_is_never_low() {
        assert!(!low(0));
        // This machine is not out of memory.
        assert!(!low(1));
    }

    /// A directory for a test that stands in for `/sys/fs/cgroup`, removed
    /// when dropped.
    struct Root(PathBuf);

    impl Root {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("giong-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            Self(root)
        }

        /// Writes `text` to `file` of the cgroup `dir`.
        fn write(&self, dir: &str, file: &str, text: &str) {
            let dir = self.0.join(dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(file), text).unwrap();
        }

        /// The limits of a process in `own`.
        fn limits(&self, own: &str) -> &'static Limits {
            self.write("", "own", own);
            keep(Limits::open(&self.0, &self.0.join("own")))
        }
    }

    /// A [`Watch`] keeps limits for good, as it does the process's, so they
    /// stay reachable from here: no leak for LeakSanitizer to report.
    fn keep(limits: Limits) -> &'static Limits {
        static KEPT: Mutex<Vec<&'static Limits>> = Mutex::new(Vec::new());
        let limits: &'static Limits = Box::leak(Box::new(limits));
        KEPT.lock().unwrap().push(limits);
        limits
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_cgroup_is_the_one_with_the_smallest_limit() {
        let root = Root::new("memcg");
        root.write("system.slice", "memory.max", "1073741824\n");
        root.write("system.slice/app.service", "memory.max", "max\n");
        root.write("system.slice/app.service", "memory.high", "536870912\n");
        let limits = root.limits("0::/system.slice/app.service\n");
        assert_eq!(limits.bound(), Some((512 << 20, 0)));
        assert!(limits.levels()[0].v2);
        root.write("memory/docker/abc", "memory.limit_in_bytes", "67108864\n");
        let limits = root.limits("4:memory:/docker/abc\n");
        assert_eq!(limits.bound(), Some((64 << 20, 0)));
        assert!(!limits.levels()[0].v2);
        assert_eq!(limits.least(), Some(64 << 20));
        assert_eq!(root.limits("4:cpu:/docker/abc\n").least(), None);
    }

    /// The limits are read again once the last reading is old enough, and
    /// not before.
    #[test]
    fn a_limit_that_changes_is_followed() {
        let root = Root::new("memcg-follow");
        let limit = |text: &str| root.write("app", "memory.max", text);
        limit("536870912\n");
        root.write("", "memory.max", "max\n");
        let limits = root.limits("0::/app\n");
        assert_eq!(limits.least(), Some(512 << 20));
        // Lowered: a Kubernetes pod resized in place, `docker update`.
        limit("268435456\n");
        limits.follow(limits.start);
        assert_eq!(limits.least(), Some(512 << 20), "read a moment ago");
        let mut now = limits.start;
        let mut later = || {
            now += LIMITS_EVERY;
            limits.follow(now);
            limits.bound()
        };
        assert_eq!(later(), Some((256 << 20, 0)));
        // Raised.
        limit("1073741824\n");
        assert_eq!(later(), Some((1 << 30, 0)));
        // Not a limit: the last one counts, never none.
        limit("");
        assert_eq!(later(), Some((1 << 30, 0)));
        // A smaller one on the parent, then only that one, then none.
        root.write("", "memory.max", "134217728\n");
        assert_eq!(later(), Some((128 << 20, 1)));
        limit("max\n");
        assert_eq!(later(), Some((128 << 20, 1)));
        root.write("", "memory.max", "max\n");
        assert_eq!(later(), None);
        assert_eq!(limits.least(), None);
        // And the first one set on a process that started without.
        limit("67108864\n");
        assert_eq!(later(), Some((64 << 20, 0)));
        assert_eq!(limits.least(), Some(64 << 20));
    }

    /// What is left goes by the limit now, with what the cgroup that sets
    /// it uses.
    #[test]
    fn what_is_left_follows_the_limit() {
        let root = Root::new("memcg-left");
        let mib = |n: u64| (n << 20).to_string();
        root.write("pod/app", "memory.max", &mib(512));
        root.write("pod/app", "memory.current", &mib(200));
        root.write("pod/app", "memory.stat", "file 10485760\nshmem 0\n");
        root.write("pod", "memory.max", "max");
        root.write("pod", "memory.current", &mib(300));
        let limits = root.limits("0::/pod/app\n");
        let mut watch = Watch::open(limits);
        assert_eq!(watch.cgroup_free(16 << 20), Some(312 << 20));
        root.write("pod/app", "memory.max", &mib(256));
        limits.read();
        assert_eq!(watch.cgroup_free(16 << 20), Some(56 << 20));
        // Near the reserve the page cache counts as left.
        assert_eq!(watch.cgroup_free(50 << 20), Some(66 << 20));
        // The parent's limit is the smaller, and what the parent uses counts.
        root.write("pod/app", "memory.max", "max");
        root.write("pod", "memory.max", &mib(400));
        limits.read();
        assert_eq!(watch.cgroup_free(16 << 20), Some(100 << 20));
        root.write("pod", "memory.max", "max");
        limits.read();
        assert_eq!(watch.cgroup_free(16 << 20), None);
    }

    /// Every kind of limit file is read again, not only `memory.max`.
    #[test]
    fn every_kind_of_limit_is_followed() {
        for (own, dir, file) in [
            ("0::/app\n", "app", "memory.max"),
            ("0::/app\n", "app", "memory.high"),
            ("4:memory:/app\n", "memory/app", "memory.limit_in_bytes"),
        ] {
            let root = Root::new("memcg-kinds");
            root.write(dir, "memory.max", "max\n");
            root.write(dir, file, "536870912\n");
            let limits = root.limits(own);
            root.write(dir, file, "268435456\n");
            limits.follow(limits.start + LIMITS_EVERY);
            assert_eq!(limits.least(), Some(256 << 20), "{file}");
        }
    }

    /// A link to itself stands in for what cannot be opened for the moment:
    /// an error, and not that there is no such file.
    #[cfg(unix)]
    #[test]
    fn a_file_that_does_not_open_yet_is_tried_again() {
        let root = Root::new("memcg-later");
        let link = |file: &str| {
            fs::create_dir_all(root.0.join("app")).unwrap();
            let file = root.0.join("app").join(file);
            std::os::unix::fs::symlink(&file, &file).unwrap();
            assert!(!is_none(&File::open(&file).unwrap_err()));
            file
        };
        let max = link("memory.max");
        let stat = link("memory.stat");
        root.write("app", "memory.current", "209715200\n");
        root.write("", "memory.max", "1073741824\n");
        let own = link("own");
        let limits = keep(Limits::open(&root.0, &own));
        assert_eq!(limits.least(), None);

        // At most once in a while.
        let mut now = limits.start;
        fs::remove_file(&own).unwrap();
        fs::write(&own, "0::/app\n").unwrap();
        limits.follow(now);
        assert_eq!(limits.least(), None, "tried a moment ago");
        let mut later = || {
            now += LIMITS_EVERY;
            limits.follow(now);
            limits.bound()
        };
        assert_eq!(later(), Some((1 << 30, 1)), "the parent's");
        fs::remove_file(max).unwrap();
        root.write("app", "memory.max", "268435456\n");
        assert_eq!(later(), Some((256 << 20, 0)));

        // Near the reserve, what of the use is page cache matters.
        let mut watch = Watch::open(limits);
        assert_eq!(watch.cgroup_free(50 << 20), Some(56 << 20));
        fs::remove_file(stat).unwrap();
        root.write("app", "memory.stat", "file 104857600\nshmem 0\n");
        assert_eq!(watch.cgroup_free(50 << 20), Some(156 << 20));
    }

    /// What is not there is not looked for again: without a cgroup, a reading
    /// costs no system call.
    #[test]
    fn a_file_that_is_not_there_is_not_tried_again() {
        let root = Root::new("memcg-none");
        root.write("", "memory.max", "1073741824\n");
        let own = root.0.join("own");
        let none = Limits::open(&root.0, &own);
        root.write("", "own", "0::/\n");
        none.follow(none.start + LIMITS_EVERY);
        assert_eq!(none.least(), None);

        let limits = Limits::open(&root.0, &own);
        assert_eq!(limits.least(), Some(1 << 30));
        root.write("", "memory.high", "268435456\n");
        limits.follow(limits.start + LIMITS_EVERY);
        assert_eq!(limits.least(), Some(1 << 30));
    }

    /// However many accepts and workers ask, the files are read once in
    /// [`LIMITS_EVERY`].
    #[test]
    fn the_limits_are_read_once_for_all_who_ask() {
        let root = Root::new("memcg-once");
        root.write("app", "memory.max", "536870912\n");
        let limits = root.limits("0::/app\n");
        let read = limits.start + LIMITS_EVERY;
        limits.follow(read);
        root.write("app", "memory.max", "268435456\n");
        limits.follow(read + LIMITS_EVERY - Duration::from_nanos(1));
        assert_eq!(limits.least(), Some(512 << 20), "read a moment ago");
        limits.follow(read + LIMITS_EVERY);
        assert_eq!(limits.least(), Some(256 << 20));
    }

    /// What an accept asks: the default reserve goes by the limit now, a
    /// reserve that was set stays as set, and both by what is left now.
    #[test]
    fn an_accept_goes_by_the_limit_now() {
        let root = Root::new("memcg-low");
        let mib = |n: u64| (n << 20).to_string();
        root.write("app", "memory.max", &mib(256));
        root.write("app", "memory.current", &mib(120));
        let limits = root.limits("0::/app\n");
        WATCH.with(|watch| *watch.borrow_mut() = Some(Watch::open(limits)));
        // As if the last readings were old.
        let low_later = |reserve| {
            limits.next.store(0, Ordering::Relaxed);
            WATCH.with(|watch| watch.borrow_mut().as_mut().unwrap().next = Instant::now());
            (low(reserve), last_reserve())
        };
        assert_eq!(low_later(AUTO), (false, (256 << 20) / 10));
        // Lowered: 8 MiB are left.
        root.write("app", "memory.max", &mib(128));
        assert_eq!(low_later(10 << 20), (true, 10 << 20));
        assert_eq!(low_later(1 << 20), (false, 1 << 20));
        assert_eq!(low_later(AUTO), (true, 16 << 20));
        // Raised again.
        root.write("app", "memory.max", &mib(256));
        assert_eq!(low_later(AUTO), (false, (256 << 20) / 10));
        WATCH.with(|watch| *watch.borrow_mut() = None);
    }

    /// A sandbox sealed after the start hides every file not open by then:
    /// the use read before still counts against the limit now.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_limit_is_kept_to_when_no_more_files_open() {
        let root = Root::new("memcg-sealed");
        let mib = |n: u64| (n << 20).to_string();
        root.write("pod/app", "memory.max", "max");
        root.write("pod/app", "memory.current", &mib(200));
        root.write("pod", "memory.max", "max");
        let limits = root.limits("0::/pod/app\n");
        let mut watch = Watch::open(limits);
        assert_eq!(watch.cgroup_free(16 << 20), None);
        fs::remove_file(root.0.join("pod/app/memory.current")).unwrap();
        // The first limit there is, on the process's own cgroup.
        root.write("pod/app", "memory.max", &mib(256));
        limits.read();
        assert_eq!(watch.cgroup_free(16 << 20), Some(56 << 20));
        // A smaller one on the parent, whose use was never opened.
        root.write("pod", "memory.max", &mib(210));
        limits.read();
        assert_eq!(watch.cgroup_free(16 << 20), Some(10 << 20));
    }

    /// Runs the test `name` again in a process of its own, for what a process
    /// cannot undo. True in that process.
    #[cfg(target_os = "linux")]
    fn alone(name: &str) -> bool {
        const CHILD: &str = "GIONG_HTTP_TEST_MEMORY_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        // LeakSanitizer attaches with ptrace, which a seal refuses.
        let asan = std::env::var("ASAN_OPTIONS").unwrap_or_default();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("memory::tests::{name}"), "--nocapture"])
            .env(CHILD, "1")
            .env("ASAN_OPTIONS", format!("{asan} detect_leaks=0"))
            .env_remove("GIONG_SANDBOX")
            .output()
            .unwrap();
        let ran = String::from_utf8_lossy(&out.stdout).contains("1 passed");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && ran, "{err}");
        false
    }

    /// The limits of this process, looked up anew.
    #[cfg(target_os = "linux")]
    fn this_process() -> Limits {
        let own = Path::new("/proc/self/cgroup");
        Limits::open(Path::new("/sys/fs/cgroup"), own)
    }

    /// All descriptors are in use when a request or a server asks for the
    /// first time: that says nothing of what the files hold, and the next
    /// server finds it.
    #[cfg(target_os = "linux")]
    #[test]
    fn what_could_not_be_opened_is_opened_later() {
        if !alone("what_could_not_be_opened_is_opened_later") {
            return;
        }
        let files = |limits: &Limits| -> Vec<usize> {
            let open = |level: &Level| level.limits.iter().filter_map(|l| l.file.get()).count();
            limits.levels().iter().map(open).collect()
        };
        let there = this_process();
        let there = (files(&there), there.least());
        // SAFETY: `setrlimit` reads the struct given.
        unsafe {
            let few = libc::rlimit {
                rlim_cur: 64,
                rlim_max: 64,
            };
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &few), 0);
        }
        let mut all = Vec::new();
        while let Ok(file) = File::open("/dev/null") {
            all.push(file);
        }
        assert_eq!(limit(), None);
        open(AUTO);
        assert_eq!(auto_reserve(None), MIN_RESERVE);
        assert_eq!(crate::server::open_files_limits(), None);
        drop(all);

        open(AUTO);
        assert!(crate::server::open_files_limits().is_some());
        assert_eq!((files(Limits::get()), limit()), there);
        assert_eq!(auto_reserve(None), reserve_for(machine_total().unwrap()));
        assert!(low(AUTO - 1), "it knows what is left");
        let machine = |watch: &mut Option<Watch>| watch.as_mut().unwrap().machine_free();
        assert!(WATCH.with_borrow_mut(machine).is_some());
    }

    /// `giong::sandbox::seal` keeps every file open that a server opens, for
    /// one that starts after it. A sealed process stays sealed.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_seal_keeps_the_files_a_server_opens() {
        use std::os::unix::fs::MetadataExt;

        use giong::sandbox::{self, Sandbox};
        if !alone("a_seal_keeps_the_files_a_server_opens") {
            return;
        }
        // The files of each cgroup that open, by inode.
        let open = |limits: &'static Limits| {
            let ino = |file: &File| file.metadata().unwrap().ino();
            let kept = |file: &Kept| file.get().map(ino);
            let levels = limits.levels().iter().enumerate().map(|(at, level)| {
                let usage = Usage::open(limits, at);
                let stat = |files: &Usage| files.stat.as_ref().and_then(kept);
                let usage = usage.map(|files| (ino(&files.usage), stat(&files)));
                let limits = level.limits.iter().map(|limit| kept(&limit.file));
                (level.dir.clone(), limits.collect::<Vec<_>>(), usage)
            });
            let machine = Watch::open(limits).machine_free().is_some();
            (levels.collect::<Vec<_>>(), machine, machine_total())
        };
        let before = open(Box::leak(Box::new(this_process())));
        giong::Builder::new()
            .sandbox(Sandbox::best_effort())
            .block_on(async {
                sandbox::seal().await.unwrap();
                File::open("/proc/meminfo").unwrap_err();
                // Twice, for two workers.
                for _ in 0..2 {
                    assert_eq!(open(Limits::get()), before);
                }
            })
            .unwrap();
        assert!(before.1 && before.2.is_some(), "{before:?}");
    }

    /// A server opens what its accepts read as it starts, unless it has no
    /// reserve.
    #[test]
    fn a_server_with_a_reserve_opens_its_files_at_the_start() {
        let opened = || WATCH.with(|watch| watch.borrow_mut().take().is_some());
        opened();
        open(0);
        assert!(!opened());
        open(AUTO);
        assert!(opened());
    }

    /// A server may start under a capability grant, which has no rule for
    /// these files: it goes by the same ones there.
    #[cfg(all(target_os = "linux", feature = "unstable-grants"))]
    #[test]
    fn a_grant_leaves_a_server_its_files() {
        let open = || {
            let own = Path::new("/proc/self/cgroup");
            let limits = Limits::open(Path::new("/sys/fs/cgroup"), own);
            let levels = limits.levels().iter().enumerate().map(|(at, level)| {
                let usage = Usage::open(&limits, at).map(|files| files.stat.is_some());
                (level.dir.clone(), level.limits.len(), usage)
            });
            (levels.collect::<Vec<_>>(), machine_total())
        };
        let outside = open();
        assert!(outside.1.is_some());
        let grant = giong::grant::Grant::builder("nothing").build().unwrap();
        let inside = giong::block_on(grant.scope(|| async { open() }));
        assert_eq!(inside, outside);
    }

    /// Requests on connections that stay open bring no accept: a worker that
    /// refuses one, or holds many of their bytes, has the limit read again
    /// itself.
    #[test]
    fn requests_without_an_accept_follow_the_limit() {
        let next = &Limits::get().next;
        next.store(0, Ordering::Relaxed);
        crate::budget::note_refused(1);
        assert_ne!(next.load(Ordering::Relaxed), 0);
        let mut held = crate::budget::Charge::none();
        assert!(held.grow_to(1 << 20, u64::MAX));
        next.store(0, Ordering::Relaxed);
        crate::budget::auto_limit(1);
        assert_ne!(next.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn the_reserve_goes_by_the_limit_now() {
        assert_eq!(auto_reserve(Some(512 << 20)), (512 << 20) / 10);
        assert_eq!(auto_reserve(Some(128 << 20)), 16 << 20);
        // Without a limit, by the machine's memory.
        let machine = auto_reserve(None);
        assert!((8 << 20..=MAX_RESERVE).contains(&machine), "{machine}");
    }

    /// Reading this process's own files works, and twice from one open file
    /// gives the whole file both times.
    #[cfg(target_os = "linux")]
    #[test]
    fn files_kept_open_read_whole_every_time() {
        let file = File::open("/proc/meminfo").unwrap();
        let mut buf = Vec::with_capacity(16);
        let first = read_all(&file, &mut buf).unwrap().to_vec();
        let second = read_all(&file, &mut buf).unwrap().to_vec();
        assert!(field(std::str::from_utf8(&first).unwrap(), "MemTotal:").is_some());
        assert_eq!(first.len(), second.len());
        let mut watch = Watch::open(Limits::get());
        assert!(watch.free(MIN_RESERVE).is_some_and(|free| free > 0));
    }

    /// The kernel says how much memory the machine has and how much of it
    /// is left: less than all of it, and more than nothing.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_machine_s_memory_is_read_from_the_kernel() {
        let total = mac::total().unwrap();
        let available = mac::available().unwrap();
        assert!(total >= 1 << 30, "{total}");
        assert!(available > 0 && available < total, "{available} of {total}");
        let mut watch = Watch::open(Limits::get());
        assert!(watch.free(MIN_RESERVE).is_some());
        assert!(auto_reserve(None) >= MIN_RESERVE);
    }
}
