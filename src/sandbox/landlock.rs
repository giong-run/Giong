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
const RULE_NET_PORT: u32 = 2;
const RESTRICT_SELF_TSYNC: u32 = 1 << 3;
const RESTRICT_SELF_NO_NEW_PRIVS: u32 = 1 << 4;

#[cfg(feature = "unstable-grants")]
const FS_EXECUTE: u64 = 1 << 0;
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

/// `struct landlock_net_port_attr` (packed in the kernel's header).
#[repr(C, packed)]
struct NetPort {
    allowed_access: u64,
    port: u64,
}

/// The effect manifest's rules for one ruleset: rights beneath each of its
/// directories, and the TCP ports binding and connecting may use (`None`:
/// that right is not handled).
#[derive(Default)]
pub(crate) struct Manifest<'a> {
    pub(crate) dirs: Vec<(&'a OwnedFd, u64)>,
    pub(crate) bind: Option<&'a [u16]>,
    pub(crate) connect: Option<&'a [u16]>,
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

/// The manifest's part of the ruleset of `plan` on ABI `abi`: each
/// directory gets what its rule allows (reading, or every right but
/// executing), when the ruleset handles files at all; the ports, when the
/// sandbox allows sockets and the ABI has TCP rights. Widens `plan`'s
/// handled network rights to the ports it lists.
#[cfg(feature = "unstable-grants")]
pub(crate) fn manifest<'a>(
    abi: u32,
    plan: &mut Plan,
    network: Network,
    rules: &'a crate::grant::KernelRules,
) -> Manifest<'a> {
    let mut m = Manifest::default();
    if plan.handled_fs != 0 {
        for (fd, access, _) in &rules.dirs {
            let rights = match access {
                crate::grant::Access::ReadOnly => FS_READ_FILE | FS_READ_DIR,
                _ => fs_rights(abi) & !FS_EXECUTE,
            } & plan.handled_fs;
            if rights & !plan.root != 0 {
                m.dirs.push((&**fd, rights));
            }
        }
    }
    if network == Network::Connect && abi >= 4 {
        if let Some(p) = &rules.bind_ports {
            plan.handled_net |= NET_BIND_TCP;
            m.bind = Some(p);
        }
        if let Some(p) = &rules.connect_ports {
            plan.handled_net |= NET_CONNECT_TCP;
            m.connect = Some(p);
        }
    }
    m
}

/// How applying went.
pub(crate) enum Outcome {
    /// Applied to every thread; whether file rules are part of it.
    Applied {
        abi: u32,
        files: bool,
        net: bool,
        /// How many of the manifest's directories and ports are rules.
        manifest: usize,
    },
    /// Nothing to restrict for this sandbox.
    NotNeeded,
    /// The kernel cannot: why.
    Unavailable(String),
}

/// Builds the ruleset for `files` and `network` and applies it to every
/// thread of the process.
pub(crate) fn apply(
    files: FileAccess,
    network: Network,
    #[cfg(feature = "unstable-grants")] rules: Option<&crate::grant::KernelRules>,
) -> Outcome {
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
    #[allow(unused_mut)]
    let mut plan = plan(abi, files, network);
    #[allow(unused_mut)]
    let mut extra = Manifest::default();
    #[cfg(feature = "unstable-grants")]
    if let Some(rules) = rules {
        extra = manifest(abi, &mut plan, network, rules);
    }
    if plan.handled_fs == 0 && plan.handled_net == 0 {
        return Outcome::NotNeeded;
    }
    if abi < TSYNC_ABI {
        return Outcome::Unavailable(format!(
            "Landlock ABI {abi} cannot restrict every thread of a running process at once \
             (LANDLOCK_RESTRICT_SELF_TSYNC, ABI {TSYNC_ABI})"
        ));
    }
    match build_and_restrict(abi, &plan, &extra) {
        Ok(()) => Outcome::Applied {
            abi,
            files: plan.handled_fs != 0,
            net: plan.handled_net != 0,
            manifest: extra.dirs.len()
                + extra.bind.map_or(0, <[u16]>::len)
                + extra.connect.map_or(0, <[u16]>::len),
        },
        Err(e) => Outcome::Unavailable(format!("applying the ruleset failed: {e}")),
    }
}

fn build_and_restrict(abi: u32, plan: &Plan, extra: &Manifest<'_>) -> io::Result<()> {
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
    for (dir, rights) in &extra.dirs {
        add_rule_beneath(&ruleset, dir, *rights)?;
    }
    for (ports, right) in [(extra.bind, NET_BIND_TCP), (extra.connect, NET_CONNECT_TCP)] {
        for &port in ports.unwrap_or_default() {
            add_port(&ruleset, port, right)?;
        }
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
    add_rule_beneath(ruleset, &dir, access)
}

/// Allows `access` beneath the open directory `dir`.
fn add_rule_beneath(ruleset: &OwnedFd, dir: &OwnedFd, access: u64) -> io::Result<()> {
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

/// Allows `access` (binding or connecting TCP) on `port`.
fn add_port(ruleset: &OwnedFd, port: u16, access: u64) -> io::Result<()> {
    let attr = NetPort {
        allowed_access: access,
        port: u64::from(port),
    };
    // SAFETY: `attr` is a valid rule of the type passed, alive for the call.
    let r = unsafe {
        libc::syscall(
            SYS_LANDLOCK_ADD_RULE,
            ruleset.as_raw_fd(),
            RULE_NET_PORT,
            &attr as *const NetPort,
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
        assert_eq!(std::mem::size_of::<NetPort>(), 16);
    }

    #[cfg(feature = "unstable-grants")]
    #[test]
    fn a_manifest_adds_its_directories_and_listed_ports() {
        use crate::grant::{Access, Grant};
        let tmp = std::env::temp_dir().canonicalize().unwrap();
        let base = tmp.join(format!("giong-landlock-plan-{}", std::process::id()));
        let (ro, rw) = (base.join("ro"), base.join("rw"));
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::create_dir_all(&rw).unwrap();
        let grant = Grant::builder("t")
            .files(&ro, Access::ReadOnly)
            .files(&rw, Access::ReadWrite)
            .listen("0.0.0.0:8080")
            .connect("db.internal:5432")
            .connect("10.0.0.7:443")
            .build()
            .unwrap();
        let rules = grant.kernel_rules();

        // Nothing outside: both directories are rules; every right but
        // executing beneath the read-write one.
        let mut p = plan(8, FileAccess::None, Network::Connect);
        let m = manifest(8, &mut p, Network::Connect, &rules);
        let rights: Vec<u64> = m.dirs.iter().map(|d| d.1).collect();
        assert_eq!(
            rights,
            [FS_READ_FILE | FS_READ_DIR, fs_rights(8) & !FS_EXECUTE]
        );
        assert_eq!(m.bind, Some(&[8080][..]));
        assert_eq!(m.connect, Some(&[443, 5432][..]));
        assert_eq!(p.handled_net, NET_BIND_TCP | NET_CONNECT_TCP);

        // Reading everywhere: the read-only directory adds nothing.
        let mut p = plan(8, FileAccess::ReadOnly, Network::Connect);
        assert_eq!(manifest(8, &mut p, Network::Connect, &rules).dirs.len(), 1);

        // Every file operation: Landlock handles no file right to grant.
        let mut p = plan(8, FileAccess::ReadWrite, Network::Connect);
        assert!(manifest(8, &mut p, Network::Connect, &rules)
            .dirs
            .is_empty());

        // No new socket at all: the ports stay refused whole.
        let mut p = plan(8, FileAccess::None, Network::None);
        let m = manifest(8, &mut p, Network::None, &rules);
        assert_eq!((m.bind, m.connect), (None, None));

        // A rule with any port leaves that direction to giong's check.
        let any = Grant::builder("t")
            .connect("api.example.com:*")
            .build()
            .unwrap();
        let rules = any.kernel_rules();
        let mut p = plan(8, FileAccess::None, Network::Connect);
        let m = manifest(8, &mut p, Network::Connect, &rules);
        assert_eq!(m.connect, None);
        assert_eq!(m.bind, Some(&[][..]));
        assert_eq!(p.handled_net, NET_BIND_TCP);
        let _ = std::fs::remove_dir_all(&base);
    }
}
