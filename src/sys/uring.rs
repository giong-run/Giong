//! giong's own io_uring binding: the ring (setup, the shared memory, the
//! submission and completion queues), the submission entries giong builds,
//! and the few register operations the driver needs beyond those it already
//! makes itself.
//!
//! Everything here is the kernel's ABI from `include/uapi/linux/io_uring.h`,
//! written out for what giong uses and nothing more. It replaces the
//! `io-uring` crate: entries are plain 64-byte values that the driver fills
//! field by field, the queues are fields of one [`Ring`] (no borrowed queue
//! views that reload the shared indices each time one is made), and a new
//! kernel feature needs only its constants and a constructor here.
//!
//! The system calls go through `libc::syscall`, as before, so the simulated
//! kernel in `sim/` still sees `SYS_io_uring_setup` and answers that there is
//! no io_uring.
//!
//! Memory ordering, the same contract liburing follows: giong is the only
//! writer of the submission tail and the completion head; it publishes the
//! tail with a release store after writing the entry, and reads the
//! kernel's submission head and completion tail with acquire loads before
//! it reuses a slot or reads a completion.

use std::io;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU32, Ordering};

// ------------------------------------------------------------------ ABI

/// `IORING_SETUP_*`: flags of `io_uring_setup`.
pub(crate) mod setup {
    pub(crate) const CQSIZE: u32 = 1 << 3;
    pub(crate) const CLAMP: u32 = 1 << 4;
    pub(crate) const R_DISABLED: u32 = 1 << 6;
    pub(crate) const SUBMIT_ALL: u32 = 1 << 7;
    pub(crate) const COOP_TASKRUN: u32 = 1 << 8;
    pub(crate) const TASKRUN_FLAG: u32 = 1 << 9;
    pub(crate) const SINGLE_ISSUER: u32 = 1 << 12;
    pub(crate) const DEFER_TASKRUN: u32 = 1 << 13;
}

/// `IORING_FEAT_*`: what the kernel reports in `io_uring_params.features`.
pub(crate) mod feat {
    pub(crate) const SINGLE_MMAP: u32 = 1 << 0;
    pub(crate) const RECVSEND_BUNDLE: u32 = 1 << 14;
    /// `IORING_ENTER_NO_IOWAIT` is understood (Linux 6.15).
    pub(crate) const NO_IOWAIT: u32 = 1 << 17;
}

/// `IOSQE_*`: flags of one submission entry.
pub(crate) mod sqe_flags {
    pub(crate) const IO_LINK: u8 = 1 << 2;
    pub(crate) const ASYNC: u8 = 1 << 4;
    pub(crate) const BUFFER_SELECT: u8 = 1 << 5;
    pub(crate) const CQE_SKIP_SUCCESS: u8 = 1 << 6;
}

/// `IORING_OP_*`: the operations giong submits.
pub(crate) mod op {
    pub(crate) const NOP: u8 = 0;
    pub(crate) const FSYNC: u8 = 3;
    pub(crate) const POLL_ADD: u8 = 6;
    pub(crate) const SENDMSG: u8 = 9;
    pub(crate) const RECVMSG: u8 = 10;
    pub(crate) const ACCEPT: u8 = 13;
    pub(crate) const ASYNC_CANCEL: u8 = 14;
    pub(crate) const LINK_TIMEOUT: u8 = 15;
    pub(crate) const CONNECT: u8 = 16;
    pub(crate) const FALLOCATE: u8 = 17;
    pub(crate) const OPENAT: u8 = 18;
    pub(crate) const CLOSE: u8 = 19;
    pub(crate) const STATX: u8 = 21;
    pub(crate) const READ: u8 = 22;
    pub(crate) const WRITE: u8 = 23;
    pub(crate) const SEND: u8 = 26;
    pub(crate) const RECV: u8 = 27;
    pub(crate) const OPENAT2: u8 = 28;
    pub(crate) const RENAMEAT: u8 = 35;
    pub(crate) const UNLINKAT: u8 = 36;
    pub(crate) const MKDIRAT: u8 = 37;
    /// Never in a sandbox's rules: the self-proof checks that it is refused.
    pub(crate) const SOCKET: u8 = 45;
    pub(crate) const SEND_ZC: u8 = 47;
    pub(crate) const SENDMSG_ZC: u8 = 48;
}

/// `IORING_RECV_MULTISHOT`, in `ioprio` of a receive.
const RECV_MULTISHOT: u16 = 1 << 1;
/// `IORING_RECVSEND_BUNDLE`, in `ioprio` of a receive.
const RECVSEND_BUNDLE: u16 = 1 << 4;
/// `IORING_POLL_ADD_MULTI`, in `len` of a poll request.
const POLL_ADD_MULTI: u32 = 1 << 0;
/// `IORING_ACCEPT_MULTISHOT`, in `ioprio` of an accept.
const ACCEPT_MULTISHOT: u16 = 1 << 0;
/// `IORING_FSYNC_DATASYNC`.
const FSYNC_DATASYNC: u32 = 1 << 0;
/// `IORING_TIMEOUT_ABS`.
pub(crate) const TIMEOUT_ABS: u32 = 1 << 0;
/// `IORING_ASYNC_CANCEL_ALL` and `IORING_ASYNC_CANCEL_ANY`.
const ASYNC_CANCEL_ALL: u32 = 1 << 0;
const ASYNC_CANCEL_ANY: u32 = 1 << 2;

/// `IORING_SQ_*`: flags the kernel sets in the submission ring.
const SQ_CQ_OVERFLOW: u32 = 1 << 1;
const SQ_TASKRUN: u32 = 1 << 2;

/// `IORING_CQE_F_BUFFER`, `IORING_CQE_F_MORE` and `IORING_CQE_BUFFER_SHIFT`.
const CQE_F_BUFFER: u32 = 1 << 0;
const CQE_F_MORE: u32 = 1 << 1;
const CQE_BUFFER_SHIFT: u32 = 16;

/// `IORING_OFF_*`: where `mmap` finds each region of the ring.
const OFF_SQ_RING: libc::off_t = 0;
const OFF_CQ_RING: libc::off_t = 0x0800_0000;
const OFF_SQES: libc::off_t = 0x1000_0000;

/// `IORING_REGISTER_PROBE` and `IORING_REGISTER_SYNC_CANCEL`.
const REGISTER_PROBE: libc::c_uint = 8;
const REGISTER_SYNC_CANCEL: libc::c_uint = 24;
/// `IO_URING_OP_SUPPORTED`.
const OP_SUPPORTED: u16 = 1 << 0;

/// `struct io_sqring_offsets`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct SqOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    flags: u32,
    dropped: u32,
    array: u32,
    resv1: u32,
    user_addr: u64,
}

/// `struct io_cqring_offsets`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct CqOffsets {
    head: u32,
    tail: u32,
    ring_mask: u32,
    ring_entries: u32,
    overflow: u32,
    cqes: u32,
    flags: u32,
    resv1: u32,
    user_addr: u64,
}

/// `struct io_uring_params`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Params {
    sq_entries: u32,
    cq_entries: u32,
    flags: u32,
    sq_thread_cpu: u32,
    sq_thread_idle: u32,
    features: u32,
    wq_fd: u32,
    resv: [u32; 3],
    sq_off: SqOffsets,
    cq_off: CqOffsets,
}

const _: () = assert!(mem::size_of::<Params>() == 120);

impl Params {
    /// The `IORING_SETUP_*` flags the ring was made with.
    pub(crate) fn flags(&self) -> u32 {
        self.flags
    }

    /// The `IORING_FEAT_*` flags the kernel reported.
    pub(crate) fn features(&self) -> u32 {
        self.features
    }

    /// How many completions the ring holds.
    pub(crate) fn cq_entries(&self) -> u32 {
        self.cq_entries
    }
}

/// `struct __kernel_timespec`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Timespec {
    pub(crate) tv_sec: i64,
    pub(crate) tv_nsec: i64,
}

/// `struct io_uring_sync_cancel_reg`.
#[repr(C)]
#[derive(Default)]
struct SyncCancelReg {
    addr: u64,
    fd: i32,
    flags: u32,
    timeout: Timespec,
    opcode: u8,
    pad: [u8; 7],
    pad2: [u64; 3],
}

const _: () = assert!(mem::size_of::<SyncCancelReg>() == 64);

/// `struct io_uring_cqe` (16 bytes; giong never asks for `CQE32`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct RawCqe {
    user_data: u64,
    res: i32,
    flags: u32,
}

/// `IORING_CQE_F_BUFFER`: the buffer the kernel chose for this completion,
/// if it chose one.
#[inline]
pub(crate) fn buffer_select(flags: u32) -> Option<u16> {
    if flags & CQE_F_BUFFER != 0 {
        Some((flags >> CQE_BUFFER_SHIFT) as u16)
    } else {
        None
    }
}

/// `IORING_CQE_F_MORE`: more completions of the same multishot operation
/// follow.
#[inline]
pub(crate) fn more(flags: u32) -> bool {
    flags & CQE_F_MORE != 0
}

// ------------------------------------------------------------------ SQE

/// `struct io_uring_sqe`, with the unions named by the one member giong
/// uses in each:
///
/// | offset | field | kernel name(s) |
/// |---|---|---|
/// | 0 | `opcode` | `opcode` |
/// | 1 | `flags` | `flags` (`IOSQE_*`) |
/// | 2 | `ioprio` | `ioprio` (receive/accept/send-zc flags) |
/// | 4 | `fd` | `fd` |
/// | 8 | `off` | `off`, `addr2` |
/// | 16 | `addr` | `addr` |
/// | 24 | `len` | `len` |
/// | 28 | `op_flags` | `rw_flags`, `msg_flags`, `open_flags`, ... |
/// | 32 | `user_data` | `user_data` |
/// | 40 | `buf_index` | `buf_index`, `buf_group` |
/// | 42 | `personality` | `personality` |
/// | 44 | `addr_len` | `addr_len` (or the low half of `file_index`) |
/// | 46 | `pad3` | `__pad3` |
/// | 48 | `addr3` | `addr3` |
/// | 56 | `pad2` | `__pad2` |
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct Sqe {
    pub(crate) opcode: u8,
    pub(crate) flags: u8,
    pub(crate) ioprio: u16,
    pub(crate) fd: i32,
    pub(crate) off: u64,
    pub(crate) addr: u64,
    pub(crate) len: u32,
    pub(crate) op_flags: u32,
    pub(crate) user_data: u64,
    pub(crate) buf_index: u16,
    pub(crate) personality: u16,
    pub(crate) addr_len: u16,
    pub(crate) pad3: u16,
    pub(crate) addr3: u64,
    pub(crate) pad2: u64,
}

const _: () = assert!(mem::size_of::<Sqe>() == 64);

impl Sqe {
    #[inline]
    fn new(opcode: u8, fd: RawFd) -> Self {
        Self {
            opcode,
            fd,
            ..Self::default()
        }
    }

    /// Sets `user_data`, which comes back in the completion.
    #[inline]
    pub(crate) fn user_data(mut self, user_data: u64) -> Self {
        self.user_data = user_data;
        self
    }

    /// Adds `IOSQE_*` flags.
    #[inline]
    pub(crate) fn flags(mut self, flags: u8) -> Self {
        self.flags |= flags;
        self
    }

    /// `IORING_OP_NOP`.
    pub(crate) fn nop() -> Self {
        Self::new(op::NOP, -1)
    }

    /// `IORING_OP_READ`, `pread(2)` at `offset` (0 for a socket, a pipe or
    /// an eventfd).
    #[inline]
    pub(crate) fn read(fd: RawFd, buf: *mut u8, len: u32, offset: u64) -> Self {
        Self {
            addr: buf as u64,
            len,
            off: offset,
            ..Self::new(op::READ, fd)
        }
    }

    /// `IORING_OP_WRITE`, `pwrite(2)` at `offset`.
    #[inline]
    pub(crate) fn write(fd: RawFd, buf: *const u8, len: u32, offset: u64) -> Self {
        Self {
            addr: buf as u64,
            len,
            off: offset,
            ..Self::new(op::WRITE, fd)
        }
    }

    /// `IORING_OP_FSYNC`, with `IORING_FSYNC_DATASYNC` if `datasync`.
    #[inline]
    pub(crate) fn fsync(fd: RawFd, datasync: bool) -> Self {
        Self {
            op_flags: if datasync { FSYNC_DATASYNC } else { 0 },
            ..Self::new(op::FSYNC, fd)
        }
    }

    /// `IORING_OP_POLL_ADD`, one shot, for `events` (`POLLIN`, `POLLOUT`).
    #[inline]
    pub(crate) fn poll_add(fd: RawFd, events: u32) -> Self {
        // `poll32_events` is stored with its halves swapped on big-endian
        // machines (the kernel reads it as two 16-bit fields there).
        #[cfg(target_endian = "big")]
        let events = events.rotate_left(16);
        Self {
            op_flags: events,
            ..Self::new(op::POLL_ADD, fd)
        }
    }

    /// [`Sqe::poll_add`] that goes on (`IORING_POLL_ADD_MULTI`): a completion
    /// for what there is at once, then one each time the file wakes those
    /// that poll it.
    #[inline]
    pub(crate) fn poll_add_multi(fd: RawFd, events: u32) -> Self {
        Self {
            len: POLL_ADD_MULTI,
            ..Self::poll_add(fd, events)
        }
    }

    /// `IORING_OP_CONNECT`.
    #[inline]
    pub(crate) fn connect(fd: RawFd, addr: *const libc::sockaddr, len: libc::socklen_t) -> Self {
        Self {
            addr: addr as u64,
            off: u64::from(len),
            ..Self::new(op::CONNECT, fd)
        }
    }

    /// `IORING_OP_RECV` into `buf`.
    #[inline]
    pub(crate) fn recv(fd: RawFd, buf: *mut u8, len: u32) -> Self {
        Self {
            addr: buf as u64,
            len,
            ..Self::new(op::RECV, fd)
        }
    }

    /// `IORING_OP_RECV`, one shot, into a buffer the kernel picks from the
    /// provided buffer ring `group` once data is there.
    #[inline]
    pub(crate) fn recv_select(fd: RawFd, group: u16) -> Self {
        Self {
            flags: sqe_flags::BUFFER_SELECT,
            buf_index: group,
            ..Self::new(op::RECV, fd)
        }
    }

    /// `IORING_OP_RECV` with `IORING_RECV_MULTISHOT`: a completion per
    /// buffer the kernel fills from ring `group`, until it stops.
    #[inline]
    pub(crate) fn recv_multi(fd: RawFd, group: u16) -> Self {
        Self {
            flags: sqe_flags::BUFFER_SELECT,
            ioprio: RECV_MULTISHOT,
            buf_index: group,
            ..Self::new(op::RECV, fd)
        }
    }

    /// [`Sqe::recv_multi`] taking bundles (`IORING_RECVSEND_BUNDLE`, Linux
    /// 6.10): one completion may cover several consecutive buffers.
    #[inline]
    pub(crate) fn recv_multi_bundle(fd: RawFd, group: u16) -> Self {
        Self {
            ioprio: RECV_MULTISHOT | RECVSEND_BUNDLE,
            ..Self::recv_multi(fd, group)
        }
    }

    /// `IORING_OP_RECVMSG` with `IORING_RECV_MULTISHOT`, buffers from ring
    /// `group`, laid out as `msg` (only its name and control lengths count).
    #[inline]
    pub(crate) fn recvmsg_multi(fd: RawFd, msg: *const libc::msghdr, group: u16) -> Self {
        Self {
            flags: sqe_flags::BUFFER_SELECT,
            ioprio: RECV_MULTISHOT,
            addr: msg as u64,
            len: 1,
            buf_index: group,
            ..Self::new(op::RECVMSG, fd)
        }
    }

    /// `IORING_OP_SEND` with `msg_flags`.
    #[inline]
    pub(crate) fn send(fd: RawFd, buf: *const u8, len: u32, msg_flags: i32) -> Self {
        Self {
            addr: buf as u64,
            len,
            op_flags: msg_flags as u32,
            ..Self::new(op::SEND, fd)
        }
    }

    /// The destination of a send on an unconnected socket (Linux 6.0 takes
    /// it on `IORING_OP_SEND_ZC`, 6.10 on `IORING_OP_SEND`).
    #[inline]
    pub(crate) fn dest(mut self, addr: *const libc::sockaddr, len: libc::socklen_t) -> Self {
        self.off = addr as u64;
        self.addr_len = len as u16;
        self
    }

    /// `IORING_OP_SEND_ZC` with `msg_flags`; `zc_flags` go in `ioprio`
    /// (`IORING_SEND_ZC_REPORT_USAGE`).
    #[inline]
    pub(crate) fn send_zc(
        fd: RawFd,
        buf: *const u8,
        len: u32,
        msg_flags: i32,
        zc_flags: u16,
    ) -> Self {
        Self {
            opcode: op::SEND_ZC,
            ioprio: zc_flags,
            ..Self::send(fd, buf, len, msg_flags)
        }
    }

    /// `IORING_OP_SENDMSG`.
    #[inline]
    pub(crate) fn sendmsg(fd: RawFd, msg: *const libc::msghdr, msg_flags: u32) -> Self {
        Self {
            addr: msg as u64,
            len: 1,
            op_flags: msg_flags,
            ..Self::new(op::SENDMSG, fd)
        }
    }

    /// `IORING_OP_SENDMSG_ZC`; `zc_flags` go in `ioprio`.
    #[inline]
    pub(crate) fn sendmsg_zc(
        fd: RawFd,
        msg: *const libc::msghdr,
        msg_flags: u32,
        zc_flags: u16,
    ) -> Self {
        Self {
            opcode: op::SENDMSG_ZC,
            ioprio: zc_flags,
            ..Self::sendmsg(fd, msg, msg_flags)
        }
    }

    /// `IORING_OP_RECVMSG` into the buffers `msg` names.
    #[inline]
    pub(crate) fn recvmsg(fd: RawFd, msg: *mut libc::msghdr, msg_flags: u32) -> Self {
        Self {
            addr: msg as u64,
            len: 1,
            op_flags: msg_flags,
            ..Self::new(op::RECVMSG, fd)
        }
    }

    /// `IORING_OP_ACCEPT` with `IORING_ACCEPT_MULTISHOT`: a completion per
    /// accepted connection; `flags` as for `accept4(2)`.
    #[inline]
    pub(crate) fn accept_multi(fd: RawFd, flags: i32) -> Self {
        Self {
            ioprio: ACCEPT_MULTISHOT,
            op_flags: flags as u32,
            ..Self::new(op::ACCEPT, fd)
        }
    }

    /// `IORING_OP_OPENAT`.
    #[inline]
    pub(crate) fn openat(dir: RawFd, path: *const libc::c_char, flags: i32, mode: u32) -> Self {
        Self {
            addr: path as u64,
            len: mode,
            op_flags: flags as u32,
            ..Self::new(op::OPENAT, dir)
        }
    }

    /// `IORING_OP_OPENAT2`, with `how` pointing at a `struct open_how`
    /// (three `u64`s).
    #[inline]
    pub(crate) fn openat2(dir: RawFd, path: *const libc::c_char, how: *const [u64; 3]) -> Self {
        Self {
            addr: path as u64,
            len: mem::size_of::<[u64; 3]>() as u32,
            off: how as u64,
            ..Self::new(op::OPENAT2, dir)
        }
    }

    /// `IORING_OP_SOCKET`: a new socket of `domain`, `ty` and `protocol`.
    pub(crate) fn socket(domain: i32, ty: i32, protocol: i32) -> Self {
        Self {
            off: ty as u64,
            len: protocol as u32,
            ..Self::new(op::SOCKET, domain)
        }
    }

    /// `IORING_OP_CLOSE`.
    #[inline]
    pub(crate) fn close(fd: RawFd) -> Self {
        Self::new(op::CLOSE, fd)
    }

    /// `IORING_OP_STATX`.
    #[inline]
    pub(crate) fn statx(
        dir: RawFd,
        path: *const libc::c_char,
        flags: i32,
        mask: u32,
        out: *mut libc::statx,
    ) -> Self {
        Self {
            addr: path as u64,
            len: mask,
            off: out as u64,
            op_flags: flags as u32,
            ..Self::new(op::STATX, dir)
        }
    }

    /// `IORING_OP_FALLOCATE`, mode 0.
    #[inline]
    pub(crate) fn fallocate(fd: RawFd, offset: u64, len: u64) -> Self {
        Self {
            addr: len,
            off: offset,
            ..Self::new(op::FALLOCATE, fd)
        }
    }

    /// `IORING_OP_UNLINKAT`.
    #[inline]
    pub(crate) fn unlinkat(dir: RawFd, path: *const libc::c_char, flags: i32) -> Self {
        Self {
            addr: path as u64,
            op_flags: flags as u32,
            ..Self::new(op::UNLINKAT, dir)
        }
    }

    /// `IORING_OP_MKDIRAT`.
    #[inline]
    pub(crate) fn mkdirat(dir: RawFd, path: *const libc::c_char, mode: u32) -> Self {
        Self {
            addr: path as u64,
            len: mode,
            ..Self::new(op::MKDIRAT, dir)
        }
    }

    /// `IORING_OP_RENAMEAT`, no flags.
    #[inline]
    pub(crate) fn renameat(
        old_dir: RawFd,
        from: *const libc::c_char,
        new_dir: RawFd,
        to: *const libc::c_char,
    ) -> Self {
        Self {
            addr: from as u64,
            len: new_dir as u32,
            off: to as u64,
            ..Self::new(op::RENAMEAT, old_dir)
        }
    }

    /// `IORING_OP_LINK_TIMEOUT` at `ts`; `flags` such as [`TIMEOUT_ABS`].
    #[inline]
    pub(crate) fn link_timeout(ts: *const Timespec, flags: u32) -> Self {
        Self {
            addr: ts as u64,
            len: 1,
            op_flags: flags,
            ..Self::new(op::LINK_TIMEOUT, -1)
        }
    }

    /// `IORING_OP_ASYNC_CANCEL` of the operation submitted with
    /// `user_data`.
    #[inline]
    pub(crate) fn async_cancel(user_data: u64) -> Self {
        Self {
            addr: user_data,
            ..Self::new(op::ASYNC_CANCEL, -1)
        }
    }
}

// ------------------------------------------------------------------ ring

/// One `mmap`ed region of the ring, unmapped on drop.
struct Region {
    addr: NonNull<u8>,
    len: usize,
}

impl Region {
    fn map(fd: RawFd, offset: libc::off_t, len: usize) -> io::Result<Self> {
        // SAFETY: a fresh shared mapping of the ring's own memory; nothing
        // else refers to the address until it is returned.
        let addr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_POPULATE,
                fd,
                offset,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            addr: NonNull::new(addr.cast()).expect("mmap never returns null on success"),
            len,
        })
    }

    /// The address `offset` bytes into the region.
    fn at<T>(&self, offset: u32) -> *mut T {
        debug_assert!(offset as usize + mem::size_of::<T>() <= self.len);
        // SAFETY: inside the mapping (checked above in debug builds; the
        // kernel gives the offsets and the sizes they fit in).
        unsafe { self.addr.as_ptr().add(offset as usize).cast() }
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: the region was mapped with this address and length, and
        // nothing uses it once the ring is dropped.
        unsafe { libc::munmap(self.addr.as_ptr().cast(), self.len) };
    }
}

/// An io_uring instance: its descriptor, its shared memory and giong's
/// side of both queues. One thread uses it; it is `Send` so a worker can be
/// built on one thread and run on another, never shared.
pub(crate) struct Ring {
    // Submission queue.
    sq_head: *const AtomicU32,
    sq_tail: *const AtomicU32,
    sq_flags: *const AtomicU32,
    sq_mask: u32,
    sq_entries: u32,
    /// giong's copy of the tail: it is the only writer.
    sq_tail_local: u32,
    sqes: *mut Sqe,
    // Completion queue.
    cq_head: *const AtomicU32,
    cq_tail: *const AtomicU32,
    cq_mask: u32,
    cqes: *const RawCqe,
    /// giong's copy of the head: it is the only writer.
    cq_head_local: u32,
    params: Params,
    // Dropped in this order: the mappings, then the descriptor.
    _sqe_region: Region,
    _cq_region: Option<Region>,
    _sq_region: Region,
    fd: OwnedFd,
}

// SAFETY: the raw pointers point into mappings the `Ring` owns; a `Ring` is
// used by one thread at a time (it is not `Sync`).
unsafe impl Send for Ring {}

impl Ring {
    /// `io_uring_setup` with `entries` submission entries, `cq_entries`
    /// completion entries (with `IORING_SETUP_CQSIZE` in `flags`) and the
    /// other `IORING_SETUP_*` flags, then maps the ring.
    pub(crate) fn new(entries: u32, flags: u32, cq_entries: u32) -> io::Result<Self> {
        let mut p = Params {
            flags,
            cq_entries,
            ..Params::default()
        };
        // SAFETY: `p` is a valid `io_uring_params` for the call to fill.
        let ret = unsafe {
            libc::syscall(
                libc::SYS_io_uring_setup,
                entries as libc::c_long,
                &mut p as *mut Params,
            )
        };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new descriptor the call returned, owned from here on.
        let fd = unsafe { OwnedFd::from_raw_fd(ret as RawFd) };
        Self::map(fd, p)
    }

    fn map(fd: OwnedFd, p: Params) -> io::Result<Self> {
        let raw = fd.as_raw_fd();
        let sq_len = p.sq_off.array as usize + p.sq_entries as usize * mem::size_of::<u32>();
        let cq_len = p.cq_off.cqes as usize + p.cq_entries as usize * mem::size_of::<RawCqe>();
        let sqe_region = Region::map(raw, OFF_SQES, p.sq_entries as usize * mem::size_of::<Sqe>())?;
        let (sq_region, cq_region) = if p.features & feat::SINGLE_MMAP != 0 {
            (Region::map(raw, OFF_SQ_RING, sq_len.max(cq_len))?, None)
        } else {
            (
                Region::map(raw, OFF_SQ_RING, sq_len)?,
                Some(Region::map(raw, OFF_CQ_RING, cq_len)?),
            )
        };
        let cq = cq_region.as_ref().unwrap_or(&sq_region);
        // SAFETY: the offsets come from the kernel and lie inside the
        // regions mapped with the lengths computed from them.
        let ring = unsafe {
            let sq_mask = sq_region.at::<u32>(p.sq_off.ring_mask).read();
            let sq_entries = sq_region.at::<u32>(p.sq_off.ring_entries).read();
            // The indirection array, filled once with the identity: entry
            // `i` of the array names SQE `i`, so a push writes only the SQE.
            let array = sq_region.at::<u32>(p.sq_off.array);
            for i in 0..sq_entries {
                array.add(i as usize).write_volatile(i);
            }
            let sq_tail = sq_region.at::<AtomicU32>(p.sq_off.tail);
            Ring {
                sq_head: sq_region.at(p.sq_off.head),
                sq_tail,
                sq_flags: sq_region.at(p.sq_off.flags),
                sq_mask,
                sq_entries,
                sq_tail_local: (*sq_tail).load(Ordering::Relaxed),
                sqes: sqe_region.addr.as_ptr().cast(),
                cq_head: cq.at(p.cq_off.head),
                cq_tail: cq.at(p.cq_off.tail),
                cq_mask: cq.at::<u32>(p.cq_off.ring_mask).read(),
                cqes: cq.at(p.cq_off.cqes),
                cq_head_local: (*cq.at::<AtomicU32>(p.cq_off.head)).load(Ordering::Relaxed),
                params: p,
                _sqe_region: sqe_region,
                _cq_region: cq_region,
                _sq_region: sq_region,
                fd,
            }
        };
        Ok(ring)
    }

    /// What the kernel reported at setup.
    #[inline]
    pub(crate) fn params(&self) -> &Params {
        &self.params
    }

    // -------------------------------------------------- submission queue

    /// The kernel's submission head: entries before it were consumed.
    #[inline]
    fn sq_head(&self) -> u32 {
        // SAFETY: inside the ring's mapping for the ring's lifetime.
        unsafe { (*self.sq_head).load(Ordering::Acquire) }
    }

    /// Entries the submission queue holds in all.
    #[inline]
    pub(crate) fn sq_capacity(&self) -> usize {
        self.sq_entries as usize
    }

    /// Entries pushed and not yet consumed by the kernel.
    #[inline]
    pub(crate) fn sq_len(&self) -> usize {
        self.sq_tail_local.wrapping_sub(self.sq_head()) as usize
    }

    #[inline]
    pub(crate) fn sq_is_empty(&self) -> bool {
        self.sq_len() == 0
    }

    /// The submission tail: how many entries were pushed so far, wrapping.
    /// A mark for [`sq_holds`](Self::sq_holds) right after a push.
    #[inline]
    pub(crate) fn sq_pushed(&self) -> u32 {
        self.sq_tail_local
    }

    /// `true` if the entry whose push made the tail `mark` (see
    /// [`sq_pushed`](Self::sq_pushed)) still waits for the kernel: it lies
    /// between the kernel's head and the tail. A mark the head has passed,
    /// however long ago, is `false` (short of 2^32 pushes later, when it
    /// can read `true` again for a while: a conservative answer).
    #[inline]
    pub(crate) fn sq_holds(&self, mark: u32) -> bool {
        mark.wrapping_sub(self.sq_head()).wrapping_sub(1) < self.sq_entries
    }

    /// The queued entry whose push made the tail `mark`, if the kernel has
    /// not taken it yet ([`sq_holds`](Self::sq_holds)). The kernel reads an
    /// entry only inside `io_uring_enter`, so until then it can be rewritten.
    #[inline]
    pub(crate) fn queued_sqe(&mut self, mark: u32) -> Option<&mut Sqe> {
        if !self.sq_holds(mark) || self.sq_tail_local.wrapping_sub(mark) >= self.sq_entries {
            return None;
        }
        let index = (mark.wrapping_sub(1) & self.sq_mask) as usize;
        // SAFETY: `index` is inside the mapped array of `sq_entries` SQEs,
        // which only this thread writes, and the kernel is not reading it:
        // this thread is not inside `io_uring_enter`.
        Some(unsafe { &mut *self.sqes.add(index) })
    }

    /// Queues `sqe` and publishes it to the kernel, which takes it at the
    /// next `io_uring_enter`. `false` if the queue is full.
    ///
    /// # Safety
    ///
    /// Everything the entry points at must stay valid until its completion
    /// (or, for a timespec, until the kernel took the entry).
    #[inline]
    pub(crate) unsafe fn push(&mut self, sqe: &Sqe) -> bool {
        let tail = self.sq_tail_local;
        if tail.wrapping_sub(self.sq_head()) >= self.sq_entries {
            return false;
        }
        // SAFETY: the slot is inside the SQE array, and the kernel consumed
        // it (the head is past it): it reads it again only after the tail
        // below moves past it.
        self.sqes.add((tail & self.sq_mask) as usize).write(*sqe);
        let tail = tail.wrapping_add(1);
        self.sq_tail_local = tail;
        // Release: the entry is written before the kernel can see the tail.
        (*self.sq_tail).store(tail, Ordering::Release);
        true
    }

    /// The submission ring's flags.
    #[inline]
    fn sq_flags(&self) -> u32 {
        // SAFETY: inside the ring's mapping for the ring's lifetime.
        unsafe { (*self.sq_flags).load(Ordering::Acquire) }
    }

    /// `IORING_SQ_TASKRUN`: task work is waiting for the next enter that
    /// asks for completions (`IORING_SETUP_TASKRUN_FLAG`).
    #[inline]
    pub(crate) fn taskrun(&self) -> bool {
        self.sq_flags() & SQ_TASKRUN != 0
    }

    /// `IORING_SQ_TASKRUN` or `IORING_SQ_CQ_OVERFLOW`, in one load of the
    /// flags: only an enter that asks for completions turns either into
    /// completions.
    #[inline]
    pub(crate) fn kernel_holds_work(&self) -> bool {
        self.sq_flags() & (SQ_TASKRUN | SQ_CQ_OVERFLOW) != 0
    }

    // -------------------------------------------------- completion queue

    /// The kernel's completion tail.
    #[inline]
    fn cq_tail(&self) -> u32 {
        // SAFETY: inside the ring's mapping for the ring's lifetime.
        unsafe { (*self.cq_tail).load(Ordering::Acquire) }
    }

    #[inline]
    pub(crate) fn cq_is_empty(&self) -> bool {
        self.cq_head_local == self.cq_tail()
    }

    /// How many completions wait in the completion queue.
    #[inline]
    pub(crate) fn cq_len(&self) -> u32 {
        self.cq_tail().wrapping_sub(self.cq_head_local)
    }

    /// The kernel's completion tail, for [`next_cqe`](Self::next_cqe):
    /// completions up to it are written.
    #[inline]
    pub(crate) fn cq_ready(&self) -> u32 {
        self.cq_tail()
    }

    /// `true` if no completion lies before `tail` (from
    /// [`cq_ready`](Self::cq_ready)).
    #[inline]
    pub(crate) fn cq_done_to(&self, tail: u32) -> bool {
        self.cq_head_local == tail
    }

    /// Takes the next completion before `tail` (from
    /// [`cq_ready`](Self::cq_ready)), as `(user_data, res, flags)`, and
    /// gives its slot back to the kernel at once. `None` once the head has
    /// reached `tail`, or passed it: the caller may reap again while it
    /// handles a completion (a full submission queue enters the kernel, and
    /// a busy completion queue then needs room), and that reap moves the
    /// head on.
    #[inline]
    pub(crate) fn next_cqe(&mut self, tail: u32) -> Option<(u64, i32, u32)> {
        let head = self.cq_head_local;
        if tail.wrapping_sub(head) as i32 <= 0 {
            return None;
        }
        // SAFETY: the slot lies between the head and a tail read with
        // acquire ordering: the kernel wrote it, and does not reuse it
        // before the head moves past it, which happens below, after the
        // copy.
        let cqe = unsafe { self.cqes.add((head & self.cq_mask) as usize).read() };
        let head = head.wrapping_add(1);
        self.cq_head_local = head;
        // Release: the completion is read before the kernel may reuse its
        // slot.
        // SAFETY: inside the ring's mapping for the ring's lifetime.
        unsafe { (*self.cq_head).store(head, Ordering::Release) };
        Some((cqe.user_data, cqe.res, cqe.flags))
    }

    /// The `user_data` of the completions between the head and `tail`, up
    /// to `max` of them, read without taking them, for prefetching: none if
    /// there is only one, which is about to be read anyway.
    #[inline]
    pub(crate) fn peek_user_data(&self, tail: u32, max: usize) -> impl Iterator<Item = u64> + '_ {
        let head = self.cq_head_local;
        let n = match tail.wrapping_sub(head) as usize {
            0 | 1 => 0,
            n => n.min(max),
        };
        (0..n as u32).map(move |i| {
            // SAFETY: as in `next_cqe`; only read.
            unsafe {
                (*self
                    .cqes
                    .add((head.wrapping_add(i) & self.cq_mask) as usize))
                .user_data
            }
        })
    }

    /// Takes every completion waiting, as `(user_data, res, flags)`, into
    /// `out`, and gives their slots back to the kernel.
    #[cfg(test)]
    pub(crate) fn drain_cq(&mut self, out: &mut Vec<(u64, i32, u32)>) {
        let tail = self.cq_tail();
        let mut head = self.cq_head_local;
        if head == tail {
            return;
        }
        out.reserve(tail.wrapping_sub(head) as usize);
        while head != tail {
            // SAFETY: slots between the head and the acquired tail hold
            // completions the kernel wrote; the kernel does not reuse them
            // before the head moves past them.
            let cqe = unsafe { self.cqes.add((head & self.cq_mask) as usize).read() };
            out.push((cqe.user_data, cqe.res, cqe.flags));
            head = head.wrapping_add(1);
        }
        self.cq_head_local = head;
        // Release: the completions are read before the kernel may reuse
        // their slots.
        // SAFETY: inside the ring's mapping for the ring's lifetime.
        unsafe { (*self.cq_head).store(head, Ordering::Release) };
    }

    /// `io_uring_enter`: submits what is queued and waits for `want`
    /// completions. The driver enters itself (through its registered ring
    /// and with a timeout); this is for tests.
    #[cfg(test)]
    pub(crate) fn submit_and_wait(&mut self, want: u32) -> io::Result<usize> {
        /// `IORING_ENTER_GETEVENTS`.
        const GETEVENTS: u32 = 1 << 0;
        // SAFETY: no argument pointer; the queued entries are complete.
        let ret = unsafe {
            libc::syscall(
                libc::SYS_io_uring_enter,
                self.fd.as_raw_fd(),
                self.sq_len() as u32,
                want,
                if want > 0 { GETEVENTS } else { 0 },
                ptr::null::<libc::c_void>(),
                0usize,
            )
        };
        if ret < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(ret as usize)
        }
    }

    // -------------------------------------------------- register

    /// `io_uring_register`.
    fn register(&self, opcode: libc::c_uint, arg: *const libc::c_void, nr: u32) -> io::Result<()> {
        // SAFETY: `arg` points at what `opcode` expects, `nr` of them; the
        // callers below make sure of it.
        let ret = unsafe {
            libc::syscall(
                libc::SYS_io_uring_register,
                self.fd.as_raw_fd(),
                opcode,
                arg,
                nr,
            )
        };
        if ret < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// `IORING_REGISTER_PROBE`: whether the kernel supports every one of
    /// `ops`. `false` if the probe itself fails (Linux before 5.6).
    pub(crate) fn supports(&self, ops: &[u8]) -> bool {
        /// `struct io_uring_probe` with room for every opcode.
        #[repr(C)]
        struct Probe {
            last_op: u8,
            ops_len: u8,
            resv: u16,
            resv2: [u32; 3],
            ops: [ProbeOp; 256],
        }
        /// `struct io_uring_probe_op`.
        #[repr(C)]
        #[derive(Clone, Copy)]
        struct ProbeOp {
            op: u8,
            resv: u8,
            flags: u16,
            resv2: u32,
        }
        let mut probe = Box::new(Probe {
            last_op: 0,
            ops_len: 0,
            resv: 0,
            resv2: [0; 3],
            ops: [ProbeOp {
                op: 0,
                resv: 0,
                flags: 0,
                resv2: 0,
            }; 256],
        });
        let arg: *mut Probe = &mut *probe;
        if self.register(REGISTER_PROBE, arg.cast(), 256).is_err() {
            return false;
        }
        ops.iter().all(|&op| {
            op <= probe.last_op
                && probe
                    .ops
                    .get(usize::from(op))
                    .is_some_and(|o| o.flags & OP_SUPPORTED != 0)
        })
    }

    /// `IORING_REGISTER_SYNC_CANCEL` of every request in flight
    /// (`IORING_ASYNC_CANCEL_ANY | IORING_ASYNC_CANCEL_ALL`), waiting at
    /// most `timeout` for them to finish.
    pub(crate) fn cancel_all_sync(&self, timeout: std::time::Duration) -> io::Result<()> {
        let reg = SyncCancelReg {
            fd: -1,
            flags: ASYNC_CANCEL_ANY | ASYNC_CANCEL_ALL,
            timeout: Timespec {
                tv_sec: timeout.as_secs().min(i64::MAX as u64) as i64,
                tv_nsec: i64::from(timeout.subsec_nanos()),
            },
            ..SyncCancelReg::default()
        };
        self.register(
            REGISTER_SYNC_CANCEL,
            (&reg as *const SyncCancelReg).cast(),
            1,
        )
    }
}

impl AsRawFd for Ring {
    #[inline]
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every SQE giong builds is byte for byte the one the `io-uring` crate
    /// (the binding giong used before, kept as a test dependency for this
    /// comparison) builds for the same operation.
    #[test]
    fn entries_match_the_io_uring_crate() {
        use io_uring::{opcode, squeue, types};

        fn bytes(e: squeue::Entry) -> [u8; 64] {
            // SAFETY: `Entry` is `repr(C)` around the 64-byte
            // `io_uring_sqe`.
            unsafe { mem::transmute::<squeue::Entry, [u8; 64]>(e) }
        }
        fn ours(e: Sqe) -> [u8; 64] {
            // SAFETY: `Sqe` is `repr(C)`, 64 bytes, no padding.
            unsafe { mem::transmute::<Sqe, [u8; 64]>(e) }
        }

        let fd = 7;
        let fdt = types::Fd(fd);
        let buf = 0x1000 as *mut u8;
        let addr = 0x2000 as *const libc::sockaddr;
        let msg = 0x3000 as *mut libc::msghdr;
        let path = 0x4000 as *const libc::c_char;
        let path2 = 0x5000 as *const libc::c_char;
        let cwd = libc::AT_FDCWD;
        let ts = 0x6000 as *const Timespec;
        let how = 0x7000 as *const [u64; 3];
        let statx = 0x8000 as *mut libc::statx;
        let ud = 0xdead_beef_u64;

        let cases: Vec<(&str, squeue::Entry, Sqe)> = vec![
            ("nop", opcode::Nop::new().build(), Sqe::nop()),
            (
                "read",
                opcode::Read::new(fdt, buf, 100).offset(9).build(),
                Sqe::read(fd, buf, 100, 9),
            ),
            (
                "read at 0",
                opcode::Read::new(fdt, buf, 8).build(),
                Sqe::read(fd, buf, 8, 0),
            ),
            (
                "write",
                opcode::Write::new(fdt, buf, 100).offset(9).build(),
                Sqe::write(fd, buf, 100, 9),
            ),
            (
                "fsync",
                opcode::Fsync::new(fdt).build(),
                Sqe::fsync(fd, false),
            ),
            (
                "fdatasync",
                opcode::Fsync::new(fdt)
                    .flags(types::FsyncFlags::DATASYNC)
                    .build(),
                Sqe::fsync(fd, true),
            ),
            (
                "poll in",
                opcode::PollAdd::new(fdt, libc::POLLIN as u32).build(),
                Sqe::poll_add(fd, libc::POLLIN as u32),
            ),
            (
                "poll out",
                opcode::PollAdd::new(fdt, libc::POLLOUT as u32).build(),
                Sqe::poll_add(fd, libc::POLLOUT as u32),
            ),
            (
                "poll out multi",
                opcode::PollAdd::new(fdt, libc::POLLOUT as u32)
                    .multi(true)
                    .build(),
                Sqe::poll_add_multi(fd, libc::POLLOUT as u32),
            ),
            (
                "connect",
                opcode::Connect::new(fdt, addr, 16).build(),
                Sqe::connect(fd, addr, 16),
            ),
            (
                "recv",
                opcode::Recv::new(fdt, buf, 100).build(),
                Sqe::recv(fd, buf, 100),
            ),
            (
                "recv select",
                opcode::Recv::new(fdt, ptr::null_mut(), 0)
                    .buf_group(3)
                    .build()
                    .flags(squeue::Flags::BUFFER_SELECT),
                Sqe::recv_select(fd, 3),
            ),
            (
                "recv multi",
                opcode::RecvMulti::new(fdt, 2).build(),
                Sqe::recv_multi(fd, 2),
            ),
            (
                "recv multi bundle",
                opcode::RecvMultiBundle::new(fdt, 2).build(),
                Sqe::recv_multi_bundle(fd, 2),
            ),
            (
                "recvmsg multi",
                opcode::RecvMsgMulti::new(fdt, msg, 1).build(),
                Sqe::recvmsg_multi(fd, msg, 1),
            ),
            (
                "send",
                opcode::Send::new(fdt, buf, 100)
                    .flags(libc::MSG_NOSIGNAL)
                    .build(),
                Sqe::send(fd, buf, 100, libc::MSG_NOSIGNAL),
            ),
            (
                "send to",
                opcode::Send::new(fdt, buf, 100)
                    .dest_addr(addr)
                    .dest_addr_len(28)
                    .flags(libc::MSG_NOSIGNAL)
                    .build(),
                Sqe::send(fd, buf, 100, libc::MSG_NOSIGNAL).dest(addr, 28),
            ),
            (
                "send zc",
                opcode::SendZc::new(fdt, buf, 100)
                    .flags(libc::MSG_NOSIGNAL | libc::MSG_MORE)
                    .zc_flags(1 << 3)
                    .build(),
                Sqe::send_zc(fd, buf, 100, libc::MSG_NOSIGNAL | libc::MSG_MORE, 1 << 3),
            ),
            (
                "sendmsg",
                opcode::SendMsg::new(fdt, msg).flags(5).build(),
                Sqe::sendmsg(fd, msg, 5),
            ),
            (
                "sendmsg zc",
                opcode::SendMsgZc::new(fdt, msg)
                    .flags(5)
                    .ioprio(1 << 3)
                    .build(),
                Sqe::sendmsg_zc(fd, msg, 5, 1 << 3),
            ),
            (
                "recvmsg",
                opcode::RecvMsg::new(fdt, msg).flags(6).build(),
                Sqe::recvmsg(fd, msg, 6),
            ),
            (
                "accept multi",
                opcode::AcceptMulti::new(fdt)
                    .flags(libc::SOCK_CLOEXEC)
                    .build(),
                Sqe::accept_multi(fd, libc::SOCK_CLOEXEC),
            ),
            (
                "openat",
                opcode::OpenAt::new(types::Fd(cwd), path)
                    .flags(libc::O_RDONLY | libc::O_CLOEXEC)
                    .mode(0o644)
                    .build(),
                Sqe::openat(cwd, path, libc::O_RDONLY | libc::O_CLOEXEC, 0o644),
            ),
            (
                "openat2",
                opcode::OpenAt2::new(fdt, path, how.cast::<types::OpenHow>()).build(),
                Sqe::openat2(fd, path, how),
            ),
            ("close", opcode::Close::new(fdt).build(), Sqe::close(fd)),
            (
                "statx",
                opcode::Statx::new(fdt, path, statx.cast())
                    .flags(libc::AT_EMPTY_PATH)
                    .mask(libc::STATX_ALL)
                    .build(),
                Sqe::statx(fd, path, libc::AT_EMPTY_PATH, libc::STATX_ALL, statx),
            ),
            (
                "fallocate",
                opcode::Fallocate::new(fdt, 4096).offset(512).build(),
                Sqe::fallocate(fd, 512, 4096),
            ),
            (
                "unlinkat",
                opcode::UnlinkAt::new(types::Fd(cwd), path)
                    .flags(libc::AT_REMOVEDIR)
                    .build(),
                Sqe::unlinkat(cwd, path, libc::AT_REMOVEDIR),
            ),
            (
                "mkdirat",
                opcode::MkDirAt::new(types::Fd(cwd), path)
                    .mode(0o755)
                    .build(),
                Sqe::mkdirat(cwd, path, 0o755),
            ),
            (
                "renameat",
                opcode::RenameAt::new(types::Fd(cwd), path, types::Fd(cwd), path2).build(),
                Sqe::renameat(cwd, path, cwd, path2),
            ),
            (
                "link timeout",
                opcode::LinkTimeout::new(ts.cast::<types::Timespec>())
                    .flags(types::TimeoutFlags::ABS)
                    .build(),
                Sqe::link_timeout(ts, TIMEOUT_ABS),
            ),
            (
                "async cancel",
                opcode::AsyncCancel::new(ud).build(),
                Sqe::async_cancel(ud),
            ),
            (
                "flags and user data",
                opcode::Read::new(fdt, buf, 1)
                    .build()
                    .flags(squeue::Flags::IO_LINK)
                    .flags(squeue::Flags::SKIP_SUCCESS | squeue::Flags::ASYNC)
                    .user_data(ud),
                Sqe::read(fd, buf, 1, 0)
                    .flags(sqe_flags::IO_LINK)
                    .flags(sqe_flags::CQE_SKIP_SUCCESS | sqe_flags::ASYNC)
                    .user_data(ud),
            ),
        ];
        for (name, theirs, mine) in cases {
            assert_eq!(bytes(theirs), ours(mine), "{name}");
        }

        // The opcode constants the sandbox names.
        assert_eq!(op::ACCEPT, opcode::Accept::CODE);
        assert_eq!(op::ACCEPT, opcode::AcceptMulti::CODE);
        assert_eq!(op::SEND_ZC, opcode::SendZc::CODE);
        assert_eq!(op::SENDMSG_ZC, opcode::SendMsgZc::CODE);
        assert_eq!(op::OPENAT2, opcode::OpenAt2::CODE);
        assert_eq!(op::RENAMEAT, opcode::RenameAt::CODE);
        assert_eq!(op::MKDIRAT, opcode::MkDirAt::CODE);
    }

    #[test]
    fn cqe_flags() {
        assert_eq!(buffer_select(0), None);
        assert_eq!(buffer_select(CQE_F_BUFFER | (42 << 16)), Some(42));
        assert!(more(CQE_F_MORE));
        assert!(!more(CQE_F_BUFFER));
    }

    /// `next_cqe` takes completions in order and stops at a tail the head
    /// has passed (a nested reap), and `sq_holds` follows the kernel's head.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn completions_are_taken_in_place_and_marks_track_the_queue() {
        let mut ring = match Ring::new(8, setup::CLAMP, 0) {
            Ok(ring) => ring,
            Err(e) => {
                eprintln!("skipped: io_uring unavailable here: {e}");
                return;
            }
        };
        let mark = ring.sq_pushed();
        assert!(!ring.sq_holds(mark), "nothing pushed yet");
        // SAFETY: no-ops point at nothing.
        unsafe {
            assert!(ring.push(&Sqe::nop().user_data(1)));
            assert!(ring.push(&Sqe::nop().user_data(2)));
        }
        let first = ring.sq_pushed().wrapping_sub(1);
        let second = ring.sq_pushed();
        assert!(ring.sq_holds(first) && ring.sq_holds(second));
        assert_eq!(ring.submit_and_wait(2).unwrap(), 2);
        assert!(
            !ring.sq_holds(first) && !ring.sq_holds(second),
            "taken by the kernel"
        );
        let old = ring.cq_ready();
        assert!(!ring.cq_done_to(old));
        assert_eq!(ring.peek_user_data(old, 16).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(ring.next_cqe(old), Some((1, 0, 0)));
        // One left: nothing to prefetch.
        assert_eq!(ring.peek_user_data(old, 16).count(), 0);
        // Taken by a reap nested in the handling of the first (`old` is
        // its tail), and two more after it.
        // SAFETY: as above.
        unsafe {
            assert!(ring.push(&Sqe::nop().user_data(3)));
            assert!(ring.push(&Sqe::nop().user_data(4)));
        }
        assert_eq!(ring.submit_and_wait(2).unwrap(), 2);
        let new = ring.cq_ready();
        let mut got = Vec::new();
        while let Some((user_data, ..)) = ring.next_cqe(new) {
            got.push(user_data);
        }
        assert_eq!(got, [2, 3, 4]);
        assert!(ring.cq_done_to(new) && ring.cq_is_empty());
        // The outer reap's tail is behind the head now: it takes nothing.
        assert_eq!(ring.next_cqe(old), None);
    }

    /// A ring that runs a no-op and a read of a pipe through both queues,
    /// wrapping the indices several times.
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run io_uring")]
    fn a_ring_submits_and_completes() {
        let mut ring = match Ring::new(4, setup::CLAMP, 0) {
            Ok(ring) => ring,
            Err(e) => {
                eprintln!("skipped: io_uring unavailable here: {e}");
                return;
            }
        };
        assert_eq!(ring.sq_capacity(), 4);
        assert!(ring.sq_is_empty() && ring.cq_is_empty());
        let mut fds = [0; 2];
        // SAFETY: a valid array of two descriptors for pipe2 to fill.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let (r, w) = (fds[0], fds[1]);
        let mut got = Vec::new();
        for round in 0..10u64 {
            let mut byte = 0u8;
            // SAFETY: `byte` outlives the completion, reaped below.
            unsafe {
                assert!(ring.push(&Sqe::nop().user_data(round * 2)));
                assert!(ring.push(&Sqe::read(r, &mut byte, 1, 0).user_data(round * 2 + 1)));
            }
            assert_eq!(ring.sq_len(), 2);
            let b = round as u8;
            // SAFETY: one byte from a live variable.
            assert_eq!(unsafe { libc::write(w, (&b as *const u8).cast(), 1) }, 1);
            assert_eq!(ring.submit_and_wait(2).unwrap(), 2);
            assert!(ring.sq_is_empty());
            got.clear();
            ring.drain_cq(&mut got);
            got.sort_unstable();
            assert_eq!(got, [(round * 2, 0, 0), (round * 2 + 1, 1, 0)]);
            assert_eq!(byte, b);
            assert!(ring.cq_is_empty());
        }
        // A full queue refuses.
        for i in 0..4 {
            // SAFETY: a no-op points at nothing.
            assert!(unsafe { ring.push(&Sqe::nop().user_data(i)) });
        }
        // SAFETY: as above.
        assert!(!unsafe { ring.push(&Sqe::nop()) });
        assert!(ring.supports(&[op::NOP, op::READ]));
        assert!(!ring.supports(&[255]));
        // SAFETY: both descriptors are open and closed once.
        unsafe {
            libc::close(r);
            libc::close(w);
        }
    }
}
