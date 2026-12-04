//! The Landlock layer of [`seal`](super::seal): access rights by path and by
//! port that the kernel checks wherever an operation runs, in a system call,
//! inline in io_uring or on io_uring's kernel workers (io_uring runs each
//! operation with the credentials of the task that submitted it, which carry
//! the Landlock domain).
//!
//! Applied to every thread of the process at once with
//! `LANDLOCK_RESTRICT_SELF_TSYNC`, which needs Landlock ABI 8: without it
//! a domain covers only the calling thread, and giong's workers would stay
//! outside it.
//!
//! - Files, unless the sandbox allows [`FileAccess::ReadWrite`]: every
//!   right the kernel knows is handled; [`FileAccess::ReadOnly`] gets one
//!   rule, reading files and directories beneath `/`; both keep reading
//!   beneath `/proc/self` (the runtime's own figures).
//! - Connecting to Unix sockets by path (`RESOLVE_UNIX`, ABI 9) follows the
//!   sandbox's [`Network`](super::Network).
//! - [`Network::None`](super::Network::None): binding and connecting TCP
//!   sockets (ABI 4). UDP is left to seccomp: Landlock's UDP rights (ABI 10)
//!   also refuse replies a server sends to each client's address.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::{FileAccess, Network};

const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: u32 = 1;
const RESTRICT_SELF_TSYNC: u32 = 1 << 3;
const RESTRICT_SELF_NO_NEW_PRIVS: u32 = 1 << 4;

const FS_READ_FILE: u64 = 1 << 2;
const FS_READ_DIR: u64 = 1 << 3;
const FS_REFER: u64 = 1 << 13;
const FS_TRUNCATE: u64 = 1 << 14;
const FS_IOCTL_DEV: u64 = 1 << 15;
const FS_RESOLVE_UNIX: u64 = 1 << 16;
const NET_BIND_TCP: u64 = 1 << 0;
const NET_CONNECT_TCP: u64 = 1 << 1;

/// The first ABI with `LANDLOCK_RESTRICT_SELF_TSYNC`.
pub(crate) const TSYNC_ABI: u32 = 8;

/// `struct landlock_ruleset_attr`, up to `scoped` (ABI 6); the kernel takes
/// a shorter struct than it knows.
#[repr(C)]
#[derive(Default)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

/// `struct landlock_path_beneath_attr` (packed in the kernel's header).
#[repr(C, packed)]
struct PathBeneath {
    allowed_access: u64,
    parent_fd: i32,
}

/// The Landlock ABI of the running kernel, or the error that says there is
/// none (`ENOSYS`: not built; `EOPNOTSUPP`: built but turned off at boot).
pub(crate) fn abi() -> Result<u32, i32> {
    // SAFETY: a version query reads no memory.
    let r = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            std::ptr::null::<u8>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    };
    if r < 0 {
        Err(io::Error::last_os_error().raw_os_error().unwrap_or(0))
    } else {
        Ok(r as u32)
    }
}

/// The file rights ABI `abi` knows.
fn fs_rights(abi: u32) -> u64 {
    // ABI 1: bits 0-12.
    let mut r = (1u64 << 13) - 1;
    if abi >= 2 {
        r |= FS_REFER;
    }
    if abi >= 3 {
        r |= FS_TRUNCATE;
    }
    if abi >= 5 {
        r |= FS_IOCTL_DEV;
    }
    if abi >= 9 {
        r |= FS_RESOLVE_UNIX;
    }
    r
}

/// What the ruleset handles and allows, for `files` and `network` on ABI
/// `abi`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    pub(crate) handled_fs: u64,
    pub(crate) handled_net: u64,
    /// Rights allowed beneath `/`.
    pub(crate) root: u64,
    /// Rights allowed beneath `/proc/self`.
    pub(crate) proc_self: u64,
}

pub(crate) fn plan(abi: u32, files: FileAccess, network: Network) -> Plan {
    let all = fs_rights(abi);
    let resolve_unix = all & FS_RESOLVE_UNIX;
    let (handled_fs, mut root) = match files {
        // Executing is refused by seccomp; paths are left alone, except
        // Unix sockets by path when the network says so.
        FileAccess::ReadWrite if network == Network::None => (resolve_unix, 0),
        FileAccess::ReadWrite => (0, 0),
        FileAccess::ReadOnly => (all, FS_READ_FILE | FS_READ_DIR),
        FileAccess::None => (all, 0),
    };
    if network == Network::Connect {
        root |= resolve_unix;
    }
    root &= handled_fs;
    let proc_self = if files == FileAccess::ReadWrite {
        0
    } else {
        FS_READ_FILE | FS_READ_DIR
    };
    let handled_net = if network == Network::None && abi >= 4 {
        NET_BIND_TCP | NET_CONNECT_TCP
    } else {
        0
    };
    Plan {
        handled_fs,
        handled_net,
        root,
        proc_self,
    }
}

/// How applying went.
pub(crate) enum Outcome {
    /// Applied to every thread; whether file rules are part of it.
    Applied { abi: u32, files: bool, net: bool },
    /// Nothing to restrict for this sandbox.
    NotNeeded,
    /// The kernel cannot: why.
    Unavailable(String),
}

/// Builds the ruleset for `files` and `network` and applies it to every
/// thread of the process.
pub(crate) fn apply(files: FileAccess, network: Network) -> Outcome {
    let abi = match abi() {
        Ok(abi) => abi,
        Err(libc::ENOSYS) => {
            return Outcome::Unavailable("the kernel is built without Landlock".into())
        }
        Err(libc::EOPNOTSUPP) => {
            return Outcome::Unavailable(
                "Landlock is built but turned off (it is not in the lsm= list at boot)".into(),
            )
        }
        Err(e) => return Outcome::Unavailable(format!("the kernel said error {e}")),
    };
    let plan = plan(abi, files, network);
    if plan.handled_fs == 0 && plan.handled_net == 0 {
        return Outcome::NotNeeded;
    }
    if abi < TSYNC_ABI {
        return Outcome::Unavailable(format!(
            "Landlock ABI {abi} cannot restrict every thread of a running process at once \
             (LANDLOCK_RESTRICT_SELF_TSYNC, ABI {TSYNC_ABI})"
        ));
    }
    match build_and_restrict(abi, &plan) {
        Ok(()) => Outcome::Applied {
            abi,
            files: plan.handled_fs != 0,
            net: plan.handled_net != 0,
        },
        Err(e) => Outcome::Unavailable(format!("applying the ruleset failed: {e}")),
    }
}

fn build_and_restrict(abi: u32, plan: &Plan) -> io::Result<()> {
    let attr = RulesetAttr {
        handled_access_fs: plan.handled_fs,
        handled_access_net: plan.handled_net,
        scoped: 0,
    };
    // SAFETY: `attr` is a valid ruleset attribute of the size passed.
    let fd = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            &attr as *const RulesetAttr,
            std::mem::size_of::<RulesetAttr>(),
            0u32,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new and ours.
    let ruleset = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    if plan.root != 0 {
        add_beneath(&ruleset, c"/", plan.root)?;
    }
    if plan.proc_self != 0 && plan.handled_fs != 0 {
        // A process without /proc mounted simply goes without.
        let _ = add_beneath(&ruleset, c"/proc/self", plan.proc_self);
    }
    let mut flags = RESTRICT_SELF_TSYNC;
    if abi >= 11 {
        flags |= RESTRICT_SELF_NO_NEW_PRIVS;
    } else {
        // SAFETY: plain prctl with integer arguments.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    // SAFETY: the ruleset descriptor is open; the call reads nothing else.
    let r = unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset.as_raw_fd(), flags) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn add_beneath(ruleset: &OwnedFd, path: &CStr, access: u64) -> io::Result<()> {
    // SAFETY: `path` is NUL-terminated; the descriptor returned is owned
    // below.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the descriptor is new and ours.
    let dir = unsafe { OwnedFd::from_raw_fd(fd) };
    let attr = PathBeneath {
        allowed_access: access,
        parent_fd: dir.as_raw_fd(),
    };
    // SAFETY: `attr` is a valid rule of the type passed, alive for the call.
    let r = unsafe {
        libc::syscall(
            SYS_LANDLOCK_ADD_RULE,
            ruleset.as_raw_fd(),
            RULE_PATH_BENEATH,
            &attr as *const PathBeneath,
            0u32,
        )
    };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_follow_the_sandbox_and_the_abi() {
        let p = plan(8, FileAccess::None, Network::Connect);
        assert_eq!(p.handled_fs, fs_rights(8));
        assert_eq!(p.root, 0);
        assert_eq!(p.proc_self, FS_READ_FILE | FS_READ_DIR);
        assert_eq!(p.handled_net, 0);

        let p = plan(9, FileAccess::ReadOnly, Network::Connect);
        assert_eq!(p.root, FS_READ_FILE | FS_READ_DIR | FS_RESOLVE_UNIX);

        let p = plan(9, FileAccess::ReadOnly, Network::None);
        assert_eq!(p.root, FS_READ_FILE | FS_READ_DIR);
        assert_eq!(p.handled_net, NET_BIND_TCP | NET_CONNECT_TCP);

        let p = plan(8, FileAccess::ReadWrite, Network::Connect);
        assert_eq!((p.handled_fs, p.handled_net), (0, 0));

        let p = plan(9, FileAccess::ReadWrite, Network::None);
        assert_eq!(p.handled_fs, FS_RESOLVE_UNIX);
        assert_eq!(p.root, 0);

        // ABI 3 has no network rights.
        assert_eq!(plan(3, FileAccess::None, Network::None).handled_net, 0);
        assert_eq!(fs_rights(1), (1 << 13) - 1);
    }

    #[test]
    fn the_rule_struct_is_packed_like_the_kernels() {
        assert_eq!(std::mem::size_of::<PathBeneath>(), 12);
        assert_eq!(std::mem::size_of::<RulesetAttr>(), 24);
    }
}
