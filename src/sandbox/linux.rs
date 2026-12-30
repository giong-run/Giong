//! The Linux layers of the sandbox: io_uring restrictions on a ring
//! (`IORING_REGISTER_RESTRICTIONS`, Linux 5.10), per-task restrictions and
//! classic BPF filters on opens (Linux 7.0's "blind" `io_uring_register`
//! with no ring, and `IORING_REGISTER_BPF_FILTER`).
//!
//! The kernel's interfaces, from `include/uapi/linux/io_uring.h` and
//! `include/uapi/linux/io_uring/bpf_filter.h`:
//!
//! - restrictions are an array of `struct io_uring_restriction`, applied once
//!   to a ring created with `IORING_SETUP_R_DISABLED`, which is then enabled
//!   with `IORING_REGISTER_ENABLE_RINGS`; or, with the ring descriptor -1, a
//!   `struct io_uring_task_restriction` (a header and the same array) on the
//!   calling task, copied into every ring it creates later and into the
//!   tasks it starts. The task form needs `no_new_privs` or `CAP_SYS_ADMIN`
//!   and may be given once per task (`EPERM` after);
//! - a filter is a classic BPF program run on a `struct io_uring_bpf_ctx`
//!   for one opcode; it returns 0 to refuse the operation (`EACCES`) and 1
//!   to allow it. For `openat` and `openat2` the context holds the open's
//!   flags, mode and resolve flags. Filters only ever add up, and unlike
//!   restrictions they can be added to a task that has some.

use std::cell::Cell;
use std::io;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use crate::sys::uring::{op, sqe_flags};

use super::{FileAccess, Layer, LayerReport, LayerState};

const REGISTER_PROBE: u8 = 8;
const REGISTER_RESTRICTIONS: u8 = 11;
const REGISTER_ENABLE_RINGS: u8 = 12;
const REGISTER_RING_FDS: u8 = 20;
const UNREGISTER_RING_FDS: u8 = 21;
const REGISTER_PBUF_RING: u8 = 22;
const UNREGISTER_PBUF_RING: u8 = 23;
const REGISTER_SYNC_CANCEL: u8 = 24;
const REGISTER_BPF_FILTER: u8 = 37;

/// What giong registers on its rings after they are enabled: a probe for
/// zero-copy sends, the registered ring descriptor, the buffer rings, and
/// the cancellation at shutdown.
const RING_REGISTER_OPS: &[u8] = &[
    REGISTER_PROBE,
    REGISTER_RING_FDS,
    UNREGISTER_RING_FDS,
    REGISTER_PBUF_RING,
    UNREGISTER_PBUF_RING,
    REGISTER_SYNC_CANCEL,
];

/// What a thread with per-task restrictions may register. These apply to
/// every ring it creates later even while the ring is disabled, so they
/// hold what setting up a ring takes ([`RING_REGISTER_OPS`], enabling it)
/// and what only narrows (restrictions and filters, so that a later
/// runtime on the thread can probe and add its own).
const TASK_REGISTER_OPS: &[u8] = &[
    REGISTER_PROBE,
    REGISTER_RESTRICTIONS,
    REGISTER_ENABLE_RINGS,
    REGISTER_RING_FDS,
    UNREGISTER_RING_FDS,
    REGISTER_PBUF_RING,
    UNREGISTER_PBUF_RING,
    REGISTER_SYNC_CANCEL,
    REGISTER_BPF_FILTER,
];

/// `IORING_RESTRICTION_*`.
const RESTRICTION_REGISTER_OP: u16 = 0;
const RESTRICTION_SQE_OP: u16 = 1;
const RESTRICTION_SQE_FLAGS_ALLOWED: u16 = 2;

/// `struct io_uring_restriction`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct Restriction {
    opcode: u16,
    /// `register_op`, `sqe_op` or `sqe_flags`, by `opcode`.
    arg: u8,
    resv: u8,
    resv2: [u32; 3],
}

const _: () = assert!(std::mem::size_of::<Restriction>() == 16);

/// The most restrictions giong registers at once.
const MAX_RESTRICTIONS: usize = 40;

/// `struct io_uring_task_restriction` with room for [`MAX_RESTRICTIONS`].
#[repr(C)]
struct TaskRestriction {
    flags: u16,
    nr_res: u16,
    resv: [u32; 3],
    restrictions: [Restriction; MAX_RESTRICTIONS],
}

const _: () = assert!(std::mem::size_of::<TaskRestriction>() == 16 + 16 * MAX_RESTRICTIONS);

/// The operations giong submits whatever the sandbox allows: everything on
/// a descriptor the process already has. `statx` is one of them because
/// giong reads an open file's metadata with it (an empty path and
/// `AT_EMPTY_PATH`); the kernel cannot tell that from a `statx` by path,
/// which giong refuses itself under [`FileAccess::None`]. `LINK_TIMEOUT`
/// is the deadline a task scope links to an operation; it only cancels
/// the operation it is linked to.
fn descriptor_ops() -> [u8; 17] {
    [
        op::ACCEPT,
        op::ASYNC_CANCEL,
        op::CLOSE,
        op::CONNECT,
        op::FALLOCATE,
        op::FSYNC,
        op::LINK_TIMEOUT,
        op::POLL_ADD,
        op::READ,
        op::RECV,
        op::RECVMSG,
        op::SEND,
        op::SENDMSG,
        op::SENDMSG_ZC,
        op::SEND_ZC,
        op::STATX,
        op::WRITE,
    ]
}

/// The operations by path that reading needs.
fn read_path_ops() -> [u8; 2] {
    [op::OPENAT, op::OPENAT2]
}

/// The operations by path that only changing needs.
fn write_path_ops() -> [u8; 3] {
    [op::MKDIRAT, op::RENAMEAT, op::UNLINKAT]
}

/// The SQE opcodes a ring may run under `files`.
pub(crate) fn allowed_ops(files: FileAccess) -> Vec<u8> {
    let mut ops = descriptor_ops().to_vec();
    if files >= FileAccess::ReadOnly {
        ops.extend(read_path_ops());
    }
    if files >= FileAccess::ReadWrite {
        ops.extend(write_path_ops());
    }
    ops
}

/// The SQE flags giong sets: `BUFFER_SELECT` on receives from the buffer
/// rings, `ASYNC` on a close a test hands to a kernel worker, `IO_LINK` and
/// `SKIP_SUCCESS` on an operation with a linked deadline and its
/// `LINK_TIMEOUT`. None of them reaches anything the opcodes do not: a
/// link only orders two allowed entries.
pub(crate) fn allowed_sqe_flags() -> u8 {
    sqe_flags::BUFFER_SELECT | sqe_flags::ASYNC | sqe_flags::IO_LINK | sqe_flags::CQE_SKIP_SUCCESS
}

/// The opcodes a kernel has, from `IORING_REGISTER_PROBE` on a ring: the
/// kernel refuses restrictions that name an opcode it does not know (Linux
/// 6.0 has no `IORING_OP_SENDMSG_ZC`), and giong never submits one it does
/// not have.
pub(crate) type Supported = Box<[bool; 256]>;

/// Probes the ring `fd` for the opcodes its kernel has; `None` if the probe
/// fails (then every opcode is named).
fn probe_ops(fd: RawFd) -> Option<Supported> {
    // `struct io_uring_probe`: a 16-byte header, then 256 entries of 8
    // bytes (`op`, `resv`, `flags`, `resv2`).
    let mut buf = vec![0u64; 2 + 256];
    register(fd, REGISTER_PROBE, buf.as_mut_ptr().cast(), 256).ok()?;
    let bytes: Vec<u8> = buf.iter().flat_map(|w| w.to_ne_bytes()).collect();
    let ops_len = bytes[1] as usize;
    let mut supported = Box::new([false; 256]);
    for i in 0..ops_len.min(256) {
        let entry = &bytes[16 + 8 * i..16 + 8 * i + 8];
        // `IO_URING_OP_SUPPORTED`.
        let flags = u16::from_ne_bytes([entry[2], entry[3]]);
        supported[entry[0] as usize] = flags & 1 != 0;
    }
    Some(supported)
}

fn restrictions(
    files: FileAccess,
    register_ops: &[u8],
    supported: Option<&Supported>,
) -> Vec<Restriction> {
    let entry = |opcode, arg| Restriction {
        opcode,
        arg,
        ..Restriction::default()
    };
    let mut res: Vec<Restriction> = allowed_ops(files)
        .into_iter()
        .filter(|&op| match supported {
            Some(s) => s[op as usize],
            None => true,
        })
        .map(|op| entry(RESTRICTION_SQE_OP, op))
        .collect();
    res.push(entry(RESTRICTION_SQE_FLAGS_ALLOWED, allowed_sqe_flags()));
    res.extend(
        register_ops
            .iter()
            .map(|&op| entry(RESTRICTION_REGISTER_OP, op)),
    );
    debug_assert!(res.len() <= MAX_RESTRICTIONS);
    res
}

/// How many SQE opcodes `res` allows.
fn sqe_ops(res: &[Restriction]) -> usize {
    res.iter()
        .filter(|r| r.opcode == RESTRICTION_SQE_OP)
        .count()
}

/// `io_uring_register(2)`: the result, or the error number.
fn register(fd: RawFd, op: u8, arg: *const libc::c_void, nr: u32) -> Result<i32, i32> {
    // SAFETY: every caller passes an `arg` that points at what `op` reads
    // (`nr` items of it), alive for the call, or null where the kernel
    // reads nothing or where the call is a probe that must fail with
    // `EFAULT`; the kernel writes back only into `io_uring_bpf`, which the
    // callers own mutably.
    let ret = unsafe { libc::syscall(libc::SYS_io_uring_register, fd, op as u32, arg, nr) };
    if ret < 0 {
        Err(io::Error::last_os_error().raw_os_error().unwrap_or(0))
    } else {
        Ok(ret as i32)
    }
}

fn errno_name(e: i32) -> String {
    let name = match e {
        libc::EINVAL => "EINVAL",
        libc::EBADF => "EBADF",
        libc::EPERM => "EPERM",
        libc::EACCES => "EACCES",
        libc::EBUSY => "EBUSY",
        libc::EFAULT => "EFAULT",
        libc::EMSGSIZE => "EMSGSIZE",
        libc::ENOSYS => "ENOSYS",
        libc::ENOMEM => "ENOMEM",
        _ => return format!("error {e}"),
    };
    name.to_string()
}

pub(crate) fn kernel_release() -> String {
    // SAFETY: `uname` fills the struct, all-zero being a valid start.
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    // SAFETY: `u` is a valid, writable `utsname`.
    if unsafe { libc::uname(&mut u) } != 0 {
        return "unknown".into();
    }
    // SAFETY: the kernel NUL-terminates `release`.
    unsafe { std::ffi::CStr::from_ptr(u.release.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

/// The running kernel's version, from its release: `7.1.8-arch1` is
/// `(7, 1, 8)`; what cannot be read is 0.
pub(crate) fn kernel_version() -> (u32, u32, u32) {
    parse_version(&kernel_release())
}

fn parse_version(release: &str) -> (u32, u32, u32) {
    let mut parts = release.split(|c: char| !c.is_ascii_digit());
    let mut next = || parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    (next(), next(), next())
}

fn line(layer: Layer, state: LayerState, detail: impl Into<String>) -> LayerReport {
    LayerReport {
        layer,
        state,
        detail: detail.into(),
    }
}

/// Restricts the ring `fd`, created with `IORING_SETUP_R_DISABLED`, to what
/// `files` allows, adds the open filters [`FileAccess::ReadOnly`] needs, and
/// enables it. Returns the report lines for [`Layer::RingRestrictions`] and,
/// for read-only access, [`Layer::OpenFilters`]. A restriction the kernel
/// refuses is reported, not an error: the ring is enabled without it. Fails
/// only when the ring cannot be enabled.
pub(crate) fn restrict_ring(fd: RawFd, files: FileAccess) -> io::Result<Vec<LayerReport>> {
    came_restricted();
    let supported = probe_ops(fd);
    let res = restrictions(files, RING_REGISTER_OPS, supported.as_ref());
    let mut lines = vec![match register(
        fd,
        REGISTER_RESTRICTIONS,
        res.as_ptr().cast(),
        res.len() as u32,
    ) {
        Ok(_) => line(
            Layer::RingRestrictions,
            LayerState::Applied,
            format!(
                "the worker's ring runs only the {} operations giong submits for \
                 FileAccess::{files:?}",
                sqe_ops(&res)
            ),
        ),
        // A thread with per-task restrictions creates rings that already
        // have them: this sandbox's, or those of whoever restricted the
        // thread first, which may allow more.
        Err(libc::EBUSY) if restricted_for(files) => line(
            Layer::RingRestrictions,
            LayerState::Applied,
            "the worker's ring was created restricted by its thread's per-task restrictions",
        ),
        Err(libc::EBUSY) => op_filters(fd, files, Layer::RingRestrictions, "the worker's ring"),
        Err(e) => line(
            Layer::RingRestrictions,
            LayerState::Unavailable,
            format!(
                "Linux {} refused IORING_REGISTER_RESTRICTIONS ({})",
                kernel_release(),
                errno_name(e)
            ),
        ),
    }];
    if files == FileAccess::ReadOnly {
        lines.push(open_filters(fd, "the worker's ring"));
    }
    #[cfg(feature = "unstable-grants")]
    lines.extend(connect_filters(fd, "the worker's ring"));
    register(fd, REGISTER_ENABLE_RINGS, std::ptr::null(), 0)
        .map_err(io::Error::from_raw_os_error)?;
    Ok(lines)
}

/// Whether this process had per-task restrictions before giong gave it any:
/// the process that started it had them, and they may allow more than this
/// process's sandbox. (They outlive `execve`: from Linux 7.1.8 on always,
/// before it unless the thread that calls it has used io_uring itself, which
/// the child of a `fork` has not.) Asked once, before giong restricts the
/// first ring or thread; what a thread is found with later is then taken for
/// giong's own. (It is not where another library of this process restricts a
/// thread: the kernel does not say who did, and to filter every such thread
/// would be to filter those that a covered thread starts once more.)
fn came_restricted() -> bool {
    static CAME: OnceLock<bool> = OnceLock::new();
    *CAME.get_or_init(|| matches!(task_support(), TaskSupport::AlreadyRestricted))
}

/// What giong put on a thread's new rings, as bits of [`GIVEN`]: these
/// filters, ...
const OPENS: u8 = 1;
#[cfg(feature = "unstable-grants")]
const CONNECTS: u8 = 2;
/// ... those on each operation that a sandbox does not allow, in two bits for
/// the files that it does, ...
const OPS: Bits = Bits(2);
#[cfg(feature = "unstable-grants")]
const FILTERS: u8 = 0b1111;
/// ... and per-task restrictions, in two bits as well.
const TASK: Bits = Bits(4);

thread_local! {
    /// What the calling thread is known to have, and with it every ring it
    /// creates: from giong, or from the thread that started it. The kernel
    /// cannot be asked, and would take, keep and run the same filter any
    /// number of times. So it does where nobody tells: a thread that the
    /// program starts itself, and a process that a sandboxed one starts or
    /// becomes by `execve`, may get their filters once more (some 0.3 MB of
    /// the kernel's memory for all of them, for as long as a process that
    /// comes after lives).
    static GIVEN: Cell<u8> = const { Cell::new(0) };
}

/// Two bits of [`GIVEN`], with a [`FileAccess`] or nothing in them.
struct Bits(u32);

impl Bits {
    fn get(&self) -> Option<FileAccess> {
        super::decode((GIVEN.get() >> self.0) & 3)
    }

    fn set(&self, files: FileAccess) {
        let others = GIVEN.get() & !(3 << self.0);
        GIVEN.set(others | (super::encode(files) << self.0));
    }
}

/// Set once a thread has the restrictions of a sandbox that is not the
/// process's: work under a grant had a runtime of its own with it.
static OTHERS: AtomicBool = AtomicBool::new(false);

/// Whether the per-task restrictions of the calling thread are those of a
/// sandbox with `files`. A thread that the program started tells nothing:
/// its restrictions are giong's for the process where no others are known.
fn restricted_for(files: FileAccess) -> bool {
    match TASK.get() {
        Some(own) => own == files,
        None => {
            !came_restricted()
                && !OTHERS.load(Ordering::Acquire)
                && super::thread_policy() == Some(files)
        }
    }
}

/// What a thread the caller starts has from it, for [`note_given`].
pub(crate) fn thread_filters() -> u8 {
    GIVEN.get()
}

/// Notes on a thread that giong started what [`thread_filters`] said on the
/// one that started it.
pub(crate) fn note_given(given: u8) {
    GIVEN.set(given);
}

/// Sets `no_new_privs` on the calling thread, which per-task restrictions
/// and filters need. A thread somebody else restricted may not have it: with
/// `CAP_SYS_ADMIN` they need none.
fn set_no_new_privs() -> io::Result<()> {
    // SAFETY: plain prctl with integer arguments.
    match unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// How a probe for per-task restrictions went.
enum TaskSupport {
    /// The kernel has them.
    Yes,
    /// The thread has them already, from the thread that started it.
    AlreadyRestricted,
    /// No ring can be created here at all: a seccomp profile (Docker's
    /// default) or `kernel.io_uring_disabled` refuses `io_uring_setup`.
    Blocked,
    /// The kernel does not have them: its error.
    No(i32),
}

/// Asks the kernel whether it has per-task restrictions, without applying
/// any: a null argument makes a kernel that has them fail with `EFAULT`
/// (or `EACCES` without `no_new_privs`) where one that does not fails with
/// `EINVAL` (blind registration but no restrictions) or `EBADF` (no blind
/// registration, before 6.13).
///
/// No ring is created to ask. Every thread of the runtime asks, and the
/// kernel interrupts a thread once more when it frees a ring that thread
/// had, some milliseconds after the close: a blocking socket read with a
/// timeout in [`spawn_blocking`](crate::spawn_blocking) then failed with
/// `EINTR` (issue #1157).
fn task_support() -> TaskSupport {
    if rings_blocked() {
        return TaskSupport::Blocked;
    }
    match register(-1, REGISTER_RESTRICTIONS, std::ptr::null(), 1) {
        Err(libc::EFAULT | libc::EACCES) => TaskSupport::Yes,
        Err(libc::EPERM) => TaskSupport::AlreadyRestricted,
        Err(e) => TaskSupport::No(e),
        // A kernel that accepted a null array: nothing to go on.
        Ok(_) => TaskSupport::No(0),
    }
}

/// Whether `io_uring_setup` is refused to this thread (`EPERM`, `EACCES` or
/// `ENOSYS`). Asked with null parameters: a kernel that would create a ring
/// fails with `EFAULT` when it reads them, after its checks of who may have
/// one.
fn rings_blocked() -> bool {
    // SAFETY: the kernel reads the parameters before anything else it does
    // with them, and fails on the null pointer; no ring is created.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_io_uring_setup,
            1u32,
            std::ptr::null_mut::<libc::c_void>(),
        )
    };
    ret < 0
        && matches!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM | libc::EACCES | libc::ENOSYS)
        )
}

/// Applies per-task restrictions (and, for read-only access, the open
/// filters) to the calling thread. Returns the report lines for
/// [`Layer::TaskRestrictions`] and [`Layer::OpenFilters`].
pub(crate) fn apply_thread(files: FileAccess) -> Vec<LayerReport> {
    came_restricted();
    #[cfg(feature = "unstable-grants")]
    let had = GIVEN.get();
    let mut lines = Vec::with_capacity(3);
    // Whether new rings are restricted, so that filters can be added.
    let restricted;
    match task_support() {
        TaskSupport::No(e) => {
            restricted = false;
            lines.push(line(
                Layer::TaskRestrictions,
                LayerState::Unavailable,
                format!(
                    "Linux {} has no per-task io_uring restrictions (Linux 7.0 has them; the \
                     kernel said {}): rings created after start are not restricted",
                    kernel_release(),
                    errno_name(e)
                ),
            ));
        }
        TaskSupport::Blocked => {
            return vec![
                line(
                    Layer::TaskRestrictions,
                    LayerState::NotNeeded,
                    "io_uring is blocked for this process (a seccomp profile or \
                     kernel.io_uring_disabled): no ring can be created to restrict",
                ),
                line(
                    Layer::OpenFilters,
                    LayerState::NotNeeded,
                    "io_uring is blocked for this process",
                ),
                #[cfg(feature = "unstable-grants")]
                line(
                    Layer::ConnectFilters,
                    LayerState::NotNeeded,
                    "io_uring is blocked for this process",
                ),
            ];
        }
        TaskSupport::AlreadyRestricted => {
            restricted = true;
            lines.push(if !restricted_for(files) {
                // Should it fail, the filters say why they do.
                let _ = set_no_new_privs();
                op_filters(-1, files, Layer::TaskRestrictions, "new rings")
            } else {
                line(
                    Layer::TaskRestrictions,
                    LayerState::Applied,
                    "the thread already has per-task restrictions, from the thread that \
                     started it",
                )
            });
        }
        TaskSupport::Yes => {
            let task = restrict_task(files);
            restricted = task.state == LayerState::Applied;
            lines.push(task);
        }
    }
    lines.push(if files != FileAccess::ReadOnly {
        line(
            Layer::OpenFilters,
            LayerState::NotNeeded,
            "only FileAccess::ReadOnly needs open filters",
        )
    } else if restricted {
        open_filters(-1, "new rings")
    } else {
        line(
            Layer::OpenFilters,
            LayerState::Unavailable,
            "they come with per-task restrictions",
        )
    });
    #[cfg(feature = "unstable-grants")]
    lines.extend(new_rings_connect_filter(restricted, had));
    lines
}

/// What the calling thread gets for a sandbox with `files` when a runtime of
/// this process gave its threads restrictions for other files (`other`),
/// which cannot be replaced. The report lines that go with the one that says
/// so: opens on new rings are as `other` has them, and connects as the effect
/// manifest has them, which is the whole process's.
pub(crate) fn apply_beside(files: FileAccess, other: FileAccess) -> Vec<LayerReport> {
    let mut lines = Vec::new();
    if files == FileAccess::ReadOnly {
        lines.push(line(
            Layer::OpenFilters,
            LayerState::Unavailable,
            format!("new rings have the restrictions of FileAccess::{other:?}"),
        ));
    }
    #[cfg(feature = "unstable-grants")]
    {
        let restricted = matches!(task_support(), TaskSupport::AlreadyRestricted);
        if restricted {
            let _ = set_no_new_privs();
        }
        lines.extend(new_rings_connect_filter(restricted, GIVEN.get()));
    }
    lines
}

/// Puts the connect filter on the rings the calling thread creates from now
/// on, if it is `restricted`. `had`: the filters it had when a runtime started
/// on it.
#[cfg(feature = "unstable-grants")]
fn new_rings_connect_filter(restricted: bool, had: u8) -> Option<LayerReport> {
    let missing = match connect_nets()? {
        Err(line) => return Some(line),
        Ok(_) if !restricted => {
            "rings created after start get no connect filter: it comes with per-task \
             restrictions"
        }
        // Until 7.3 a process shares the filters of the thread that started
        // it for as long as it adds none itself, those that come later too.
        Ok(_) if had & FILTERS != 0 && had & CONNECTS == 0 && kernel_version() < (7, 3, 0) => {
            "rings created after start get no connect filter: an earlier runtime gave this \
             thread filters, and before Linux 7.3 one more would reach the processes it has \
             started since"
        }
        Ok(_) => return connect_filters(-1, "new rings"),
    };
    Some(connect_unavailable(missing))
}

fn restrict_task(files: FileAccess) -> LayerReport {
    if let Err(e) = set_no_new_privs() {
        return line(
            Layer::TaskRestrictions,
            LayerState::Unavailable,
            format!("PR_SET_NO_NEW_PRIVS failed ({e}), which per-task restrictions need"),
        );
    }
    // Every kernel with per-task restrictions knows every opcode giong
    // submits, so none has to be left out (`opcodes_are_older_than_task_restrictions`).
    let res = restrictions(files, TASK_REGISTER_OPS, None);
    let mut task = TaskRestriction {
        flags: 0,
        nr_res: res.len() as u16,
        resv: [0; 3],
        restrictions: [Restriction::default(); MAX_RESTRICTIONS],
    };
    task.restrictions[..res.len()].copy_from_slice(&res);
    match register(
        -1,
        REGISTER_RESTRICTIONS,
        (&task as *const TaskRestriction).cast(),
        1,
    ) {
        Ok(_) | Err(libc::EPERM) => {
            TASK.set(files);
            if super::thread_policy() != Some(files) {
                OTHERS.store(true, Ordering::Release);
            }
            line(
                Layer::TaskRestrictions,
                LayerState::Applied,
                format!(
                    "every ring this thread or a thread it starts creates from now on runs only \
                     the {} operations giong submits for FileAccess::{files:?} \
                     (no_new_privs is set)",
                    sqe_ops(&res)
                ),
            )
        }
        Err(e) => line(
            Layer::TaskRestrictions,
            LayerState::Unavailable,
            format!(
                "Linux {} refused the per-task restrictions ({})",
                kernel_release(),
                errno_name(e)
            ),
        ),
    }
}

/// `IO_URING_BPF_CMD_FILTER`.
const BPF_CMD_FILTER: u16 = 1;
/// `IO_URING_BPF_FILTER_SZ_STRICT`: fail where the kernel does not fill in
/// the open's flags for the filter, rather than run it on zeros.
const BPF_FILTER_SZ_STRICT: u32 = 2;
/// The size of the context's `open` member: flags, mode, resolve.
const OPEN_PDU_SIZE: u8 = 24;
/// Where the low 32 bits of `open.flags` are in `struct io_uring_bpf_ctx`:
/// the union starts at byte 16, and a filter loads aligned 32-bit words in
/// the machine's byte order.
const OPEN_FLAGS_LOW: u32 = if cfg!(target_endian = "little") {
    16
} else {
    20
};

/// `struct io_uring_bpf_filter`.
#[repr(C)]
#[derive(Default)]
struct BpfFilter {
    opcode: u32,
    flags: u32,
    filter_len: u32,
    pdu_size: u8,
    resv: [u8; 3],
    filter_ptr: u64,
    resv2: [u64; 5],
}

/// `struct io_uring_bpf`.
#[repr(C)]
#[derive(Default)]
struct IoUringBpf {
    cmd_type: u16,
    cmd_flags: u16,
    resv: u32,
    filter: BpfFilter,
}

const _: () = assert!(std::mem::size_of::<IoUringBpf>() == 72);

/// `BPF_LD | BPF_W | BPF_ABS` (`BPF_LD` and `BPF_W` are 0).
const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JMP_JSET_K: u16 = 0x05 | 0x40; // BPF_JMP | BPF_JSET | BPF_K
const BPF_RET_K: u16 = 0x06; // BPF_RET | BPF_K

/// The filter for an open: refused (0) when any of
/// [`write_open_flags`](super::write_open_flags) is set, allowed (1)
/// otherwise.
fn read_only_open_program() -> [libc::sock_filter; 4] {
    let insn = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    [
        insn(BPF_LD_W_ABS, 0, 0, OPEN_FLAGS_LOW),
        insn(BPF_JMP_JSET_K, 1, 0, super::write_open_flags() as u32),
        insn(BPF_RET_K, 0, 0, 1),
        insn(BPF_RET_K, 0, 0, 0),
    ]
}

/// Adds `program` to what the ring `fd`, or the calling task when `fd` is
/// -1, runs on every `opcode`. `pdu_size` is the size of the context's part
/// for the opcode that the program was written for: a kernel with another
/// one refuses it with `EMSGSIZE`.
fn add_filter(
    fd: RawFd,
    opcode: u8,
    pdu_size: Option<u8>,
    program: &[libc::sock_filter],
) -> Result<(), i32> {
    let mut arg = IoUringBpf {
        cmd_type: BPF_CMD_FILTER,
        filter: BpfFilter {
            opcode: opcode as u32,
            flags: pdu_size.map_or(0, |_| BPF_FILTER_SZ_STRICT),
            filter_len: program.len() as u32,
            pdu_size: pdu_size.unwrap_or(0),
            filter_ptr: program.as_ptr() as u64,
            ..BpfFilter::default()
        },
        ..IoUringBpf::default()
    };
    let arg = (&mut arg as *mut IoUringBpf).cast();
    register(fd, REGISTER_BPF_FILTER, arg, 1).map(|_| ())
}

/// Has the calling thread the filters `bit`? The ring it has just created
/// then has them too.
fn has_filters(bit: u8) -> bool {
    GIVEN.get() & bit != 0
}

fn note_filters(fd: RawFd, bit: u8) {
    if fd == -1 {
        GIVEN.set(GIVEN.get() | bit);
    }
}

/// Refuses every operation that giong does not submit for `files`, with a
/// filter on each, on the ring `fd` or, when `fd` is -1, on the rings the
/// calling thread creates from now on. For a thread somebody else restricted:
/// restrictions can be given once, filters can be added. The report line is
/// `layer`'s.
fn op_filters(fd: RawFd, files: FileAccess, layer: Layer, place: &str) -> LayerReport {
    let allowed = allowed_ops(files);
    if OPS.get() != Some(files) {
        let refuse = [libc::sock_filter {
            code: BPF_RET_K,
            jt: 0,
            jf: 0,
            k: 0,
        }];
        // Every opcode the kernel has, those newer than this code too: the
        // first it does not have is refused with `EINVAL`.
        let mut refused = 0;
        for op in (0..=u8::MAX).filter(|op| !allowed.contains(op)) {
            match add_filter(fd, op, None, &refuse) {
                Ok(()) => refused += 1,
                Err(libc::EINVAL) if refused > 0 => break,
                Err(e) => {
                    return line(
                        layer,
                        LayerState::Unavailable,
                        format!(
                            "{place} had restrictions before this sandbox, which may allow more \
                             than FileAccess::{files:?}, and Linux {} refused a filter to narrow \
                             them ({})",
                            kernel_release(),
                            errno_name(e)
                        ),
                    );
                }
            }
        }
        if fd == -1 {
            OPS.set(files);
        }
    }
    line(
        layer,
        LayerState::Applied,
        format!(
            "{place} had restrictions before this sandbox: filters keep them to the {} \
             operations giong submits for FileAccess::{files:?}",
            allowed.len()
        ),
    )
}

/// Registers the read-only open filter for `openat` and `openat2` on the
/// ring `fd`, or on the calling task when `fd` is -1. `place` names it in
/// the report.
fn open_filters(fd: RawFd, place: &str) -> LayerReport {
    let program = read_only_open_program();
    if !has_filters(OPENS) {
        for op in [op::OPENAT, op::OPENAT2] {
            if let Err(e) = add_filter(fd, op, Some(OPEN_PDU_SIZE), &program) {
                let why = match e {
                    libc::EMSGSIZE => "it does not give filters the flags of an open".to_string(),
                    libc::EINVAL => "it has no io_uring BPF filters (EINVAL)".to_string(),
                    e => format!("it refused the filter ({})", errno_name(e)),
                };
                return line(
                    Layer::OpenFilters,
                    LayerState::Unavailable,
                    format!(
                        "Linux {} cannot refuse opens for writing on {place}: {why} (Linux 7.0 \
                         with CONFIG_IO_URING_BPF can)",
                        kernel_release()
                    ),
                );
            }
        }
        note_filters(fd, OPENS);
    }
    line(
        Layer::OpenFilters,
        LayerState::Applied,
        format!("opens for writing, creating or truncating are refused on {place}"),
    )
}

/// The first release whose io_uring connect filters see the whole
/// address: before 7.2.11, a 24-byte `sockaddr_in6` reached the filter
/// with the end of its address zeroed (CVE-2026-99042).
#[cfg(feature = "unstable-grants")]
const CONNECT_FILTER_FIXED: (u32, u32, u32) = (7, 2, 11);

/// The size of the context's `connect` member: family, port, padding and
/// the address.
#[cfg(feature = "unstable-grants")]
const CONNECT_PDU_SIZE: u8 = 24;

/// Offsets in `struct io_uring_bpf_ctx` of the `connect` member's family,
/// port (with its padding: one word) and address.
#[cfg(feature = "unstable-grants")]
const CONNECT_FAMILY: u32 = 16;
#[cfg(feature = "unstable-grants")]
const CONNECT_PORT: u32 = 20;
#[cfg(feature = "unstable-grants")]
const CONNECT_ADDR: u32 = 24;

/// The most address rules a connect filter takes; a manifest with more is
/// left to Landlock's ports.
#[cfg(feature = "unstable-grants")]
const CONNECT_RULES_MAX: usize = 64;

#[cfg(feature = "unstable-grants")]
fn connect_unavailable(why: &str) -> LayerReport {
    line(Layer::ConnectFilters, LayerState::Unavailable, why)
}

/// An address rule of the effect manifest: range, prefix, port.
#[cfg(feature = "unstable-grants")]
type Net = (std::net::IpAddr, u8, Option<u16>);

/// The address rules a connect filter is built from: `None` when the
/// process has no manifest (or is learning one), `Err` with the report line
/// when no filter can be used here.
#[cfg(feature = "unstable-grants")]
fn connect_nets() -> Option<Result<Vec<Net>, LayerReport>> {
    let e = super::effects::get().filter(|e| !e.learning())?;
    let Some(nets) = e.grant.kernel_rules().connect_nets else {
        return Some(Err(line(
            Layer::ConnectFilters,
            LayerState::NotNeeded,
            "the effect manifest names hosts, whose addresses are not known in advance: \
             Landlock keeps connects to the manifest's ports",
        )));
    };
    if nets.len() > CONNECT_RULES_MAX {
        return Some(Err(line(
            Layer::ConnectFilters,
            LayerState::NotNeeded,
            format!(
                "the effect manifest has {} address rules, more than the {CONNECT_RULES_MAX} \
                 a filter takes: Landlock keeps connects to the manifest's ports",
                nets.len()
            ),
        )));
    }
    if kernel_version() < CONNECT_FILTER_FIXED {
        return Some(Err(connect_unavailable(&format!(
            "Linux {} has no io_uring connect filters that see the whole address (Linux \
             7.2.11 has them; CVE-2026-99042 before it): Landlock keeps connects to the \
             manifest's ports",
            kernel_release()
        ))));
    }
    Some(Ok(nets))
}

/// Registers, on the ring `fd` (or the calling task for -1), the filter
/// that keeps `connect` operations to the effect manifest's addresses.
/// `None` when the process has no manifest (or is learning one).
#[cfg(feature = "unstable-grants")]
fn connect_filters(fd: RawFd, place: &str) -> Option<LayerReport> {
    let nets = match connect_nets()? {
        Ok(nets) => nets,
        Err(line) => return Some(line),
    };
    if !has_filters(CONNECTS) {
        let program = connect_program(&nets);
        if let Err(e) = add_filter(fd, op::CONNECT, Some(CONNECT_PDU_SIZE), &program) {
            return Some(connect_unavailable(&format!(
                "Linux {} refused the connect filter on {place} ({}): Landlock keeps connects \
                 to the manifest's ports",
                kernel_release(),
                errno_name(e)
            )));
        }
        note_filters(fd, CONNECTS);
    }
    Some(line(
        Layer::ConnectFilters,
        LayerState::Applied,
        format!(
            "connects on {place} reach only the effect manifest's {} address rules (and Unix \
             sockets)",
            nets.len()
        ),
    ))
}

/// `BPF_ALU | BPF_AND | BPF_K`, `BPF_JMP | BPF_JEQ | BPF_K` and
/// `BPF_JMP | BPF_JA`.
#[cfg(feature = "unstable-grants")]
const BPF_ALU_AND_K: u16 = 0x54;
#[cfg(feature = "unstable-grants")]
const BPF_JMP_JEQ_K: u16 = 0x15;
#[cfg(feature = "unstable-grants")]
const BPF_JMP_JA: u16 = 0x05;

/// The words a filter loads at `CONNECT_ADDR` for an address, with the
/// masks of a prefix: each word as the machine loads it (the bytes are in
/// network order in the context).
#[cfg(feature = "unstable-grants")]
fn address_words(ip: std::net::IpAddr, prefix: u8) -> Vec<(u32, u32)> {
    let (bytes, mask): (Vec<u8>, Vec<u8>) = match ip {
        std::net::IpAddr::V4(v4) => (
            v4.octets().to_vec(),
            u32::MAX
                .checked_shl(32 - u32::from(prefix))
                .unwrap_or(0)
                .to_be_bytes()
                .to_vec(),
        ),
        std::net::IpAddr::V6(v6) => (
            v6.octets().to_vec(),
            u128::MAX
                .checked_shl(128 - u32::from(prefix))
                .unwrap_or(0)
                .to_be_bytes()
                .to_vec(),
        ),
    };
    let word = |b: &[u8]| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]);
    bytes
        .chunks(4)
        .zip(mask.chunks(4))
        .map(|(b, m)| (word(m), word(b) & word(m)))
        .collect()
}

/// The connect filter: allows (1) a Unix socket, and an IPv4 or IPv6
/// address inside one of `nets` on its port; refuses (0) everything else,
/// other families included. An IPv4 range also allows its IPv4-mapped IPv6
/// form, and those are in no IPv6 range. Nor are the other addresses that a
/// range does not give (see `grant::net`): the rules for one address come
/// first, then the refusal of these, then the ranges. Every comparison is of
/// whole masked words, so a field the kernel left zero fails closed.
#[cfg(feature = "unstable-grants")]
fn connect_program(nets: &[Net]) -> Vec<libc::sock_filter> {
    use crate::grant::net::{full, CARRIERS, METADATA};
    use std::net::IpAddr;
    let insn = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    // Per rule: the (mask, value) of each address word, and the port.
    type Rule = (Vec<(u32, u32)>, Option<u16>);
    // The rules of one kind: for IPv4, for the mapped forms of the same, and
    // for IPv6.
    #[derive(Default)]
    struct Rules {
        v4: Vec<Rule>,
        mapped: Vec<Rule>,
        v6: Vec<Rule>,
    }
    impl Rules {
        fn add(&mut self, (net, prefix, port): Net) {
            if let IpAddr::V4(a) = net {
                self.v4.push((address_words(net, prefix), port));
                let mapped = IpAddr::V6(a.to_ipv6_mapped());
                self.mapped.push((address_words(mapped, prefix + 96), port));
            } else {
                self.v6.push((address_words(net, prefix), port));
            }
        }
    }
    let (mut one, mut never, mut ranges) = (Rules::default(), Rules::default(), Rules::default());
    for &(net, prefix, port) in nets {
        if prefix == full(net) {
            one.add((net, prefix, port));
        } else {
            ranges.add((net, prefix, port));
        }
    }
    for ip in METADATA {
        never.add((ip, full(ip), None));
    }
    // All mapped forms are among these.
    never
        .v6
        .extend(CARRIERS.map(|(net, prefix)| (address_words(net, prefix), None)));
    // One block per rule: each word loaded, masked and compared, the port
    // the same way, then the verdict. A mismatch jumps past the rest of the
    // block, to the next rule.
    let block = |rule: &Rule, verdict: u32| {
        let (words, port) = rule;
        let mut checks: Vec<(u32, u32, u32)> = words
            .iter()
            .enumerate()
            .filter(|(_, (mask, _))| *mask != 0)
            .map(|(i, &(mask, value))| (CONNECT_ADDR + 4 * i as u32, mask, value))
            .collect();
        if let Some(p) = port {
            let b = p.to_be_bytes();
            checks.push((
                CONNECT_PORT,
                u32::from_ne_bytes([0xff, 0xff, 0, 0]),
                u32::from_ne_bytes([b[0], b[1], 0, 0]),
            ));
        }
        let mut out = Vec::new();
        let len = checks.len() * 3 + 1;
        for (i, (offset, mask, value)) in checks.into_iter().enumerate() {
            // Instructions left in the block after this comparison.
            let rest = (len - 3 * (i + 1)) as u8;
            out.push(insn(BPF_LD_W_ABS, 0, 0, offset));
            out.push(insn(BPF_ALU_AND_K, 0, 0, mask));
            out.push(insn(BPF_JMP_JEQ_K, 0, rest, value));
        }
        out.push(insn(BPF_RET_K, 0, 0, verdict));
        out
    };
    let code = |kinds: &[(&[Rule], u32)]| -> Vec<_> {
        let rules = kinds.iter();
        let rules = rules.flat_map(|(rules, verdict)| rules.iter().map(|r| (r, *verdict)));
        rules.flat_map(|(r, verdict)| block(r, verdict)).collect()
    };
    let v4_code = code(&[(&one.v4, 1), (&never.v4, 0), (&ranges.v4, 1)]);
    let v6_code = code(&[
        (&one.mapped, 1),
        (&never.mapped, 0),
        (&ranges.mapped, 1),
        (&one.v6, 1),
        (&never.v6, 0),
        (&ranges.v6, 1),
    ]);
    let mut p = vec![
        insn(BPF_LD_W_ABS, 0, 0, CONNECT_FAMILY),
        insn(BPF_JMP_JEQ_K, 0, 1, libc::AF_UNIX as u32),
        insn(BPF_RET_K, 0, 0, 1),
        insn(BPF_JMP_JEQ_K, 0, 1, libc::AF_INET as u32),
        // To the IPv4 rules, just after the next three instructions.
        insn(BPF_JMP_JA, 0, 0, 3),
        insn(BPF_JMP_JEQ_K, 0, 1, libc::AF_INET6 as u32),
        // To the IPv6 rules, past the IPv4 ones and their final refusal.
        insn(BPF_JMP_JA, 0, 0, v4_code.len() as u32 + 2),
        insn(BPF_RET_K, 0, 0, 0),
    ];
    p.extend(v4_code);
    p.push(insn(BPF_RET_K, 0, 0, 0));
    p.extend(v6_code);
    p.push(insn(BPF_RET_K, 0, 0, 0));
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_read_from_releases() {
        assert_eq!(parse_version("7.1.8-arch1-1"), (7, 1, 8));
        assert_eq!(parse_version("7.0.0-1020-azure"), (7, 0, 0));
        assert_eq!(parse_version("7.4-rc5"), (7, 4, 0));
        assert_eq!(parse_version("6.18.44-fc-v1252"), (6, 18, 44));
        assert_eq!(parse_version(""), (0, 0, 0));
    }

    #[test]
    fn restrictions_fit_the_task_struct() {
        for files in [
            FileAccess::None,
            FileAccess::ReadOnly,
            FileAccess::ReadWrite,
        ] {
            assert!(restrictions(files, TASK_REGISTER_OPS, None).len() <= MAX_RESTRICTIONS);
        }
    }

    /// `restrict_task` names every opcode without asking the kernel, which
    /// refuses the whole list for one it does not know. The last opcode of
    /// Linux 7.0, the first with per-task restrictions, is 64
    /// (`IORING_OP_URING_CMD128`).
    #[test]
    fn opcodes_are_older_than_task_restrictions() {
        let newest = allowed_ops(FileAccess::ReadWrite).into_iter().max();
        assert!(newest.unwrap() <= 64, "{newest:?}");
    }

    #[test]
    fn access_levels_add_path_operations() {
        let none = allowed_ops(FileAccess::None);
        let read = allowed_ops(FileAccess::ReadOnly);
        let write = allowed_ops(FileAccess::ReadWrite);
        assert!(!none.contains(&op::OPENAT));
        assert!(read.contains(&op::OPENAT));
        assert!(!read.contains(&op::UNLINKAT));
        assert!(write.contains(&op::RENAMEAT));
        assert!(none.contains(&op::SEND));
    }

    /// Runs a classic BPF program of the instructions giong's filters use
    /// on a context.
    #[cfg(feature = "unstable-grants")]
    fn run_bpf(p: &[libc::sock_filter], ctx: &[u8; 64]) -> u32 {
        let mut a = 0u32;
        let mut pc = 0usize;
        loop {
            let i = p[pc];
            pc += 1;
            match i.code {
                BPF_LD_W_ABS => {
                    let k = i.k as usize;
                    assert_eq!(k % 4, 0, "unaligned load");
                    a = u32::from_ne_bytes(ctx[k..k + 4].try_into().unwrap());
                }
                BPF_ALU_AND_K => a &= i.k,
                BPF_JMP_JEQ_K => pc += if a == i.k { i.jt } else { i.jf } as usize,
                BPF_JMP_JA => pc += i.k as usize,
                BPF_RET_K => return i.k,
                c => panic!("unexpected instruction {c:#x}"),
            }
        }
    }

    /// The context the kernel gives a connect filter for `addr`.
    #[cfg(feature = "unstable-grants")]
    fn connect_ctx(addr: std::net::SocketAddr) -> [u8; 64] {
        let mut ctx = [0u8; 64];
        let family = if addr.is_ipv4() {
            libc::AF_INET
        } else {
            libc::AF_INET6
        };
        ctx[16..20].copy_from_slice(&(family as u32).to_ne_bytes());
        ctx[20..22].copy_from_slice(&addr.port().to_be_bytes());
        match addr.ip() {
            std::net::IpAddr::V4(v4) => ctx[24..28].copy_from_slice(&v4.octets()),
            std::net::IpAddr::V6(v6) => ctx[24..40].copy_from_slice(&v6.octets()),
        }
        ctx
    }

    #[test]
    #[cfg(feature = "unstable-grants")]
    fn the_connect_filter_allows_only_the_manifests_addresses() {
        let nets = [
            ("10.0.0.0".parse().unwrap(), 8, Some(5432)),
            ("192.168.1.7".parse().unwrap(), 32, None),
            ("fd00::".parse().unwrap(), 8, Some(443)),
            ("2001:db8::1".parse().unwrap(), 128, Some(80)),
        ];
        let p = connect_program(&nets);
        let run = |a: &str| run_bpf(&p, &connect_ctx(a.parse().unwrap()));
        for ok in [
            "10.1.2.3:5432",
            "10.255.255.255:5432",
            "192.168.1.7:1",
            "192.168.1.7:65535",
            "[::ffff:10.9.9.9]:5432",
            "[::ffff:192.168.1.7]:22",
            "[fd12:3456::1]:443",
            "[2001:db8::1]:80",
        ] {
            assert_eq!(run(ok), 1, "{ok}");
        }
        for refused in [
            "10.1.2.3:5433",
            "11.0.0.1:5432",
            "192.168.1.8:1",
            "127.0.0.1:5432",
            "0.0.0.0:5432",
            "[::ffff:11.0.0.1]:5432",
            "[fe00::1]:443",
            "[fd12::1]:444",
            "[2001:db8::2]:80",
            "[::]:80",
        ] {
            assert_eq!(run(refused), 0, "{refused}");
        }
        // Unix sockets pass; other families do not.
        let mut ctx = [0u8; 64];
        ctx[16..20].copy_from_slice(&(libc::AF_UNIX as u32).to_ne_bytes());
        assert_eq!(run_bpf(&p, &ctx), 1);
        ctx[16..20].copy_from_slice(&(libc::AF_NETLINK as u32).to_ne_bytes());
        assert_eq!(run_bpf(&p, &ctx), 0);
        ctx[16..20].copy_from_slice(&0u32.to_ne_bytes());
        assert_eq!(run_bpf(&p, &ctx), 0);
        // A zeroed end of an IPv6 address (CVE-2026-99042) fails closed.
        let mut ctx = connect_ctx("[2001:db8::1]:80".parse().unwrap());
        ctx[36..40].fill(0);
        assert_eq!(run_bpf(&p, &ctx), 0);
    }

    #[test]
    #[cfg(feature = "unstable-grants")]
    fn a_manifest_without_addresses_refuses_every_ip_connect() {
        let p = connect_program(&[]);
        assert_eq!(run_bpf(&p, &connect_ctx("1.2.3.4:80".parse().unwrap())), 0);
        assert_eq!(run_bpf(&p, &connect_ctx("[::1]:80".parse().unwrap())), 0);
        let any: [Net; 1] = [("1.0.0.0".parse().unwrap(), 8, None)];
        let p = connect_program(&any);
        assert_eq!(run_bpf(&p, &connect_ctx("1.2.3.4:80".parse().unwrap())), 1);
        assert_eq!(run_bpf(&p, &connect_ctx("[::1]:80".parse().unwrap())), 0);
    }

    /// The kernel and giong's own check give the same answer to every address:
    /// those at the edges of the rules, of what no range gives, and others.
    #[test]
    #[cfg(feature = "unstable-grants")]
    fn the_connect_filter_agrees_with_the_grant() {
        use std::net::{IpAddr, SocketAddr};
        let targets = [
            "10.0.0.0/8:80",
            "10.0.0.0/8:443",
            "10.1.0.0/16:*",
            "8.0.0.0/7:80",
            "100.64.0.0/10:*",
            "168.0.0.0/8:80",
            "100.100.100.200:80",
            "168.63.129.16:443",
            "192.0.0.192:80",
            "127.0.0.1:80",
            "169.254.169.254:80",
            "10.1.2.3:443",
            "[::1]:80",
            "[::fffe:0:0/95]:*",
            "[::ffff:0:0:0/95]:*",
            "[64:ff9a::/31]:80",
            "[64:ff9b::a00:7]:80",
            "[2000::/3]:80",
            "[2002:a00:7::1]:443",
            "[2606:4700::/32]:*",
            "[fd00::/8]:*",
            "[fd00:ec2::254]:80",
            "[fd20:ce::/64]:443",
            "[fe80::1]:80",
        ];
        let mut addrs: Vec<IpAddr> = crate::grant::net::METADATA.to_vec();
        for ip in [
            "0.0.0.0",
            "1.2.3.4",
            "8.8.8.8",
            "10.0.0.0",
            "10.1.2.3",
            "10.255.255.255",
            "100.64.0.1",
            "100.100.100.201",
            "127.0.0.1",
            "168.63.129.17",
            "169.254.169.254",
            "255.255.255.255",
        ] {
            let v4: std::net::Ipv4Addr = ip.parse().unwrap();
            let [a, b, c, d] = v4.octets();
            addrs.push(v4.into());
            addrs.push(v4.to_ipv6_mapped().into());
            for form in [
                "::",
                "::fffe:",
                "::ffff:0:",
                "::ffff:1:",
                "64:ff9b::",
                "64:ff9b:1::",
                "64:ff9b:1:2:3:4:",
            ] {
                let last = format!("{a:x}{b:02x}:{c:x}{d:02x}");
                addrs.push(format!("{form}{last}").parse().unwrap());
            }
            addrs.push(
                format!("2002:{a:x}{b:02x}:{c:x}{d:02x}::1")
                    .parse()
                    .unwrap(),
            );
        }
        for ip in [
            "64:ff9a::1",
            "64:ff9a:ffff::",
            "2001:db8::1",
            "2003::1",
            "2606:4700::1111",
            "3fff::1",
            "4000::1",
            "fd00::1",
            "fd20:ce::1",
            "fdff::1",
            "fe80::1",
            "ff02::1",
        ] {
            addrs.push(ip.parse().unwrap());
        }
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let (mut allowed, mut asked) = (0, 0);
        for _ in 0..300 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            // Three to five rules, in any order.
            let count = 3 + (seed >> 60) % 3;
            let picked = (0..count).map(|i| targets[(seed >> (8 * i)) as usize % targets.len()]);
            let grant = crate::grant::Grant::builder("t");
            let grant = picked.fold(grant, |g, to| g.connect(to)).build().unwrap();
            let p = connect_program(&grant.kernel_rules().connect_nets.unwrap());
            for &ip in &addrs {
                for port in [80, 443] {
                    let addr = SocketAddr::new(ip, port);
                    let own = u32::from(grant.gives(addr));
                    let kernel = run_bpf(&p, &connect_ctx(addr));
                    assert_eq!(kernel, own, "{addr} under\n{}", grant.rules());
                    allowed += own;
                    asked += 1;
                }
            }
        }
        assert!(allowed > 1_000 && asked > 50_000, "{allowed} of {asked}");
    }

    #[test]
    fn the_open_filter_tests_the_write_flags() {
        let p = read_only_open_program();
        // A tiny interpreter for the four instructions, on a context whose
        // open flags are `flags`.
        let run = |flags: u32| {
            let mut ctx = [0u8; 64];
            ctx[16..24].copy_from_slice(&(flags as u64).to_ne_bytes());
            let mut a = 0u32;
            let mut pc = 0usize;
            loop {
                let i = p[pc];
                match i.code {
                    BPF_LD_W_ABS => {
                        let k = i.k as usize;
                        a = u32::from_ne_bytes(ctx[k..k + 4].try_into().unwrap());
                        pc += 1;
                    }
                    BPF_JMP_JSET_K => {
                        pc += 1 + if a & i.k != 0 { i.jt } else { i.jf } as usize;
                    }
                    BPF_RET_K => return i.k,
                    c => panic!("unexpected instruction {c:#x}"),
                }
            }
        };
        assert_eq!(run(libc::O_RDONLY as u32), 1);
        assert_eq!(
            run((libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECTORY) as u32),
            1
        );
        assert_eq!(run(libc::O_WRONLY as u32), 0);
        assert_eq!(run(libc::O_RDWR as u32), 0);
        assert_eq!(run((libc::O_RDONLY | libc::O_CREAT) as u32), 0);
        assert_eq!(run((libc::O_RDONLY | libc::O_TRUNC) as u32), 0);
        assert_eq!(run((libc::O_RDWR | libc::O_TMPFILE) as u32), 0);
    }
}
