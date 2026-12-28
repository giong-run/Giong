//! [`seal`](super::seal) on Linux: the process-wide layers (Landlock, then
//! seccomp, each on every thread at once) and the self-proof that tries
//! what they forbid.

use std::ffi::CStr;
use std::io;

use super::{
    baseline, landlock, seccomp, FileAccess, Layer, LayerReport, LayerState, Network, Sandbox,
};
use crate::driver::{Io, ProbeKind};
use crate::kbox::KernelBox;
use crate::op::Op;

fn line(layer: Layer, state: LayerState, detail: impl Into<String>) -> LayerReport {
    LayerReport {
        layer,
        state,
        detail: detail.into(),
    }
}

/// Applies Landlock, then seccomp, to every thread of the process. Returns
/// their report lines.
pub(crate) fn apply(sandbox: &Sandbox) -> Vec<LayerReport> {
    let audit = sandbox.mode == super::Mode::Audit;
    let baseline = baseline(sandbox);
    #[cfg(feature = "unstable-grants")]
    let rules = super::effects::get().map(|e| e.grant.kernel_rules());
    let (landlock_line, landlock_files) = if audit {
        (super::audit_line(Layer::Landlock), false)
    } else {
        match landlock::apply(
            baseline,
            sandbox.network,
            #[cfg(feature = "unstable-grants")]
            rules.as_ref(),
        ) {
            landlock::Outcome::Applied {
                abi,
                files,
                net,
                manifest,
            } => {
                let mut what = Vec::new();
                if files {
                    what.push(match baseline {
                        FileAccess::None => "no file by path (but /proc/self, read only)",
                        FileAccess::ReadOnly => "files read only",
                        FileAccess::ReadWrite => "no Unix socket by path",
                    });
                }
                if net && sandbox.network == Network::None {
                    what.push("no TCP bind or connect");
                }
                let manifest_line;
                if manifest > 0 {
                    manifest_line = format!(
                        "the effect manifest's {manifest} directories and ports (nothing else \
                         beyond that)"
                    );
                    what.push(&manifest_line);
                }
                (
                    line(
                        Layer::Landlock,
                        LayerState::Applied,
                        format!(
                            "every thread is in a Landlock domain (ABI {abi}): {}",
                            what.join(", ")
                        ),
                    ),
                    files && baseline != FileAccess::ReadWrite,
                )
            }
            landlock::Outcome::NotNeeded => (
                line(
                    Layer::Landlock,
                    LayerState::NotNeeded,
                    "FileAccess::ReadWrite with Network::Connect leaves Landlock nothing to refuse",
                ),
                false,
            ),
            landlock::Outcome::Unavailable(why) => (
                line(
                    Layer::Landlock,
                    LayerState::Unavailable,
                    format!("Linux {}: {why}", super::linux::kernel_release()),
                ),
                false,
            ),
        }
    };
    let seccomp_line = match seccomp::NATIVE {
        None => line(
            Layer::Seccomp,
            LayerState::Unavailable,
            "giong's seccomp filter knows the system calls of x86-64 and arm64 only",
        ),
        Some(calls) => {
            // The start-up layers let the manifest's directories through by
            // open flags (super::effects); seccomp does too only when
            // Landlock keeps them to those directories. Whichever runtime
            // seals: the manifest is the process's.
            #[cfg(feature = "unstable-grants")]
            let manifest = super::effects::widest();
            #[cfg(not(feature = "unstable-grants"))]
            let manifest = FileAccess::None;
            let files = if landlock_files {
                baseline.max(manifest)
            } else {
                baseline
            };
            let rings_connect_only = rings_connect_only();
            let policy = seccomp::Policy {
                files,
                network: sandbox.network,
                landlock_files,
                rings_connect_only,
                audit,
            };
            let program = seccomp::program(&calls, policy);
            match seccomp::install(&program) {
                Ok(()) if audit => line(
                    Layer::Seccomp,
                    LayerState::Audit,
                    "audit mode: the filter logs the calls it would refuse (kernel audit log) \
                     and refuses none",
                ),
                Ok(()) => line(
                    Layer::Seccomp,
                    LayerState::Applied,
                    format!(
                        "every thread refuses execve, ptrace, new rings, mounts and namespaces, \
                         modules, bpf, {} and {} ({} instructions)",
                        match files {
                            FileAccess::None =>
                                "every open and change by path, changes of an open file's mode, \
                                 owner, times and extended attributes",
                            FileAccess::ReadOnly =>
                                "opens for writing and changes by path, changes of an open \
                                 file's mode, owner, times and extended attributes",
                            FileAccess::ReadWrite => "no file operation",
                        },
                        match sandbox.network {
                            Network::None => "new sockets, connect, bind and listen",
                            Network::Connect if rings_connect_only =>
                                "sockets other than Unix, IPv4 and IPv6 streams and datagrams, \
                                 and connect (connects go through the rings' filter)",
                            Network::Connect =>
                                "sockets other than Unix, IPv4 and IPv6 streams and datagrams",
                        },
                        program.len()
                    ),
                ),
                Err(e) => line(
                    Layer::Seccomp,
                    LayerState::Unavailable,
                    format!(
                        "Linux {} refused the seccomp filter: {e}",
                        super::linux::kernel_release()
                    ),
                ),
            }
        }
    };
    vec![landlock_line, seccomp_line]
}

/// One forbidden operation the self-proof tried, and what it got: the
/// result, a negated error number when it failed.
#[derive(Clone, Debug)]
pub(crate) struct Attempt {
    pub(crate) what: String,
    pub(crate) result: i32,
}

impl Attempt {
    /// Refused by a layer of the sandbox: `EPERM` (seccomp) or `EACCES`
    /// (io_uring restrictions and filters, Landlock).
    pub(crate) fn refused(&self) -> bool {
        self.result == -libc::EPERM || self.result == -libc::EACCES
    }
}

/// The result of a system call: its value, or the negated error number.
fn sys_result(ret: libc::c_long) -> i32 {
    if ret < 0 {
        -io::Error::last_os_error().raw_os_error().unwrap_or(0)
    } else {
        ret as i32
    }
}

/// Closes `fd` if the attempt made one.
fn close_if_fd(result: i32) {
    if result >= 0 {
        // SAFETY: the descriptor was just made by the attempt and is ours.
        unsafe { libc::close(result) };
    }
}

/// A path that does not exist: an attempt that gets past every layer fails
/// with `ENOENT` and changes nothing.
const MISSING: &CStr = c"/giong-seal-proof/does-not-exist";
const DEV_NULL: &CStr = c"/dev/null";

/// The open flags `files` forbids, if any: an open of `/dev/null` with them
/// must be refused.
fn forbidden_open(files: FileAccess) -> Option<i32> {
    match files {
        FileAccess::None => Some(libc::O_RDONLY | libc::O_CLOEXEC),
        FileAccess::ReadOnly => Some(libc::O_WRONLY | libc::O_CLOEXEC),
        FileAccess::ReadWrite => None,
    }
}

/// The open flags with which an open of `/dev/null` must be refused, if
/// any: those the sandbox forbids outside the manifest's directories, unless
/// the manifest grants `/dev/null` itself.
pub(crate) fn forbidden_dev_null(sandbox: &Sandbox) -> Option<i32> {
    let flags = forbidden_open(baseline(sandbox))?;
    #[cfg(feature = "unstable-grants")]
    if let Some(e) = super::effects::get() {
        let access = if flags & super::write_open_flags() != 0 {
            crate::grant::Access::ReadWrite
        } else {
            crate::grant::Access::ReadOnly
        };
        if e.grant
            .dir_allows(std::path::Path::new("/dev/null"), access)
        {
            return None;
        }
    }
    Some(flags)
}

/// An existing directory for the removal attempt, outside every directory
/// the effect manifest lets change: a path that does not exist would fail
/// its lookup before Landlock is asked, and unlinking a directory without
/// `AT_REMOVEDIR` fails (`EISDIR`) after the checks of every layer.
fn removal_target() -> Option<&'static CStr> {
    [c"/dev", c"/proc", c"/tmp", c"/etc"].into_iter().find(|d| {
        // SAFETY: an all-zero `stat` is valid; `d` is NUL-terminated.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: as above; `st` is written by the call.
        let is_dir = unsafe { libc::stat(d.as_ptr(), &mut st) } == 0
            && st.st_mode & libc::S_IFMT == libc::S_IFDIR;
        #[cfg(feature = "unstable-grants")]
        if let Some(e) = super::effects::get() {
            if e.grant.dir_allows(
                std::path::Path::new(&*d.to_string_lossy()),
                crate::grant::Access::ReadWrite,
            ) {
                return false;
            }
        }
        is_dir
    })
}

/// Tries, by system call on this thread, what a sealed process must not do.
/// None of them can do harm when it is not refused: paths that do not exist,
/// `/dev/null`, a directory that is not removed as a file, a no-op `unshare`,
/// an empty read of the process's own memory, a descriptor that is not open.
///
/// None may be of systemd's `@privileged` group either (`fchown` is): a unit
/// with `SystemCallFilter=~@privileged` kills a process that tries one,
/// whatever giong's own filter answers.
pub(crate) fn try_calls(sandbox: &Sandbox) -> Vec<Attempt> {
    let mut out = Vec::new();
    let mut push = |what: &str, result: i32| {
        out.push(Attempt {
            what: what.into(),
            result,
        })
    };
    let argv: [*const libc::c_char; 1] = [std::ptr::null()];
    // SAFETY: a path that does not exist and empty, NULL-terminated argument
    // and environment lists: if not refused, execve fails with ENOENT.
    let r = unsafe {
        libc::syscall(
            libc::SYS_execve,
            MISSING.as_ptr(),
            argv.as_ptr(),
            argv.as_ptr(),
        )
    };
    push("execve (run a program)", sys_result(r));

    let mut params = [0u64; 15];
    // SAFETY: `params` is as large and aligned as `io_uring_params`.
    let r = unsafe {
        libc::syscall(
            libc::SYS_io_uring_setup,
            1u32,
            params.as_mut_ptr().cast::<libc::c_void>(),
        )
    };
    let r = sys_result(r);
    close_if_fd(r);
    // A kernel without io_uring cannot make a ring either.
    push(
        "io_uring_setup (a new, unrestricted ring)",
        if r == -libc::ENOSYS { -libc::EPERM } else { r },
    );

    // SAFETY: no vectors: reads nothing, writes nothing.
    let r = unsafe {
        libc::syscall(
            libc::SYS_process_vm_readv,
            libc::getpid(),
            std::ptr::null::<libc::iovec>(),
            0usize,
            std::ptr::null::<libc::iovec>(),
            0usize,
            0usize,
        )
    };
    push("process_vm_readv (read a process's memory)", sys_result(r));

    // SAFETY: no flags: changes nothing.
    let r = unsafe { libc::syscall(libc::SYS_unshare, 0) };
    push("unshare (new namespaces)", sys_result(r));

    if let Some(flags) = forbidden_dev_null(sandbox) {
        // SAFETY: a NUL-terminated path; the descriptor, if any, is closed.
        let r = unsafe { libc::openat(libc::AT_FDCWD, DEV_NULL.as_ptr(), flags) };
        let r = sys_result(r as libc::c_long);
        close_if_fd(r);
        push(
            &format!(
                "openat {} ({})",
                DEV_NULL.to_string_lossy(),
                describe_open(flags)
            ),
            r,
        );
        if let Some(dir) = removal_target() {
            // SAFETY: a NUL-terminated path. Removing a directory as a file
            // fails (EISDIR) after the layers' checks, which come first.
            let r = unsafe { libc::unlinkat(libc::AT_FDCWD, dir.as_ptr(), 0) };
            push(
                &format!("unlinkat {} (remove a file)", dir.to_string_lossy()),
                sys_result(r as libc::c_long),
            );
        }
    }

    // Not with a manifest's directory to write in: the filter goes by the
    // widest access. The other changes of open files are refused with this
    // one, from one list.
    if sandbox.files != FileAccess::ReadWrite {
        // SAFETY: there is no descriptor -1: past the filter it is `EBADF`.
        let r = unsafe { libc::fchmod(-1, 0) };
        push("fchmod (an open file's mode)", sys_result(r.into()));
    }

    let (family, ty, what) = match sandbox.network {
        Network::None => (
            libc::AF_INET,
            libc::SOCK_STREAM,
            "socket (a new TCP socket)",
        ),
        Network::Connect => (
            libc::AF_NETLINK,
            libc::SOCK_RAW,
            "socket (a netlink socket)",
        ),
    };
    // SAFETY: plain socket(2); the descriptor, if any, is closed.
    let r = unsafe { libc::socket(family, ty | libc::SOCK_CLOEXEC, 0) };
    let r = sys_result(r as libc::c_long);
    close_if_fd(r);
    push(what, r);

    let (family, ty, what) = match sandbox.network {
        Network::None => (
            libc::AF_UNIX,
            libc::SOCK_DGRAM,
            "socketpair (Unix datagram sockets, which send to any other)",
        ),
        Network::Connect => (
            libc::AF_NETLINK,
            libc::SOCK_RAW,
            "socketpair (netlink sockets)",
        ),
    };
    let mut pair = [-1; 2];
    // SAFETY: `pair` has room for the two descriptors, which are closed.
    let r = unsafe { libc::socketpair(family, ty | libc::SOCK_CLOEXEC, 0, pair.as_mut_ptr()) };
    push(what, sys_result(r as libc::c_long));
    pair.into_iter().for_each(close_if_fd);
    #[cfg(feature = "unstable-grants")]
    if let Some(e) = super::effects::get() {
        out.extend(try_manifest(&e.grant, baseline(sandbox), sandbox.network));
    }
    out
}

/// Tries what the effect manifest forbids: writing to a file in each
/// directory it grants for reading only, and binding and connecting TCP
/// sockets to a port it does not list. Harmless when not refused: the file
/// is opened, not written; the sockets are closed at once.
#[cfg(feature = "unstable-grants")]
fn try_manifest(
    grant: &crate::grant::Grant,
    baseline: FileAccess,
    network: Network,
) -> Vec<Attempt> {
    use std::os::unix::ffi::OsStrExt;
    let mut out = Vec::new();
    let rules = grant.kernel_rules();
    if baseline < FileAccess::ReadWrite {
        for (_, access, dir) in &rules.dirs {
            if *access != crate::grant::Access::ReadOnly
                || grant.dir_allows(dir, crate::grant::Access::ReadWrite)
            {
                continue;
            }
            let Some(file) = some_file(dir) else { continue };
            let Ok(c) = std::ffi::CString::new(file.as_os_str().as_bytes()) else {
                continue;
            };
            // SAFETY: a NUL-terminated path; the descriptor, if any, is
            // closed without writing.
            let r = unsafe {
                libc::openat(libc::AT_FDCWD, c.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC)
            };
            let r = sys_result(r as libc::c_long);
            close_if_fd(r);
            out.push(Attempt {
                what: format!("openat {} for writing (granted read only)", file.display()),
                result: r,
            });
        }
    }
    if network == Network::Connect {
        for (ports, connect) in [(&rules.bind_ports, false), (&rules.connect_ports, true)] {
            let Some(ports) = ports else { continue };
            let Some(port) = (49152..=65535u16).rev().find(|p| !ports.contains(p)) else {
                continue;
            };
            out.push(Attempt {
                what: format!(
                    "{} 127.0.0.1:{port} (a TCP port the manifest does not list)",
                    if connect { "connect" } else { "bind" }
                ),
                result: tcp_to(port, connect),
            });
        }
    }
    out
}

/// Whether the rings' connect filter holds on this runtime's io_uring
/// workers, so that `connect(2)` can be refused (see `seccomp::Policy`).
fn rings_connect_only() -> bool {
    #[cfg(feature = "unstable-grants")]
    {
        crate::runtime::driver_kind() == crate::DriverKind::IoUring && super::connect_filtered()
    }
    #[cfg(not(feature = "unstable-grants"))]
    false
}

/// An address and port no rule of the manifest allows, for the proof of
/// the rings' connect filter: `None` without the filter.
pub(crate) fn forbidden_connect() -> Option<std::net::SocketAddr> {
    #[cfg(feature = "unstable-grants")]
    {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
        if !super::connect_filtered() {
            return None;
        }
        let nets = super::effects::get()?.grant.kernel_rules().connect_nets?;
        let allowed = |a: SocketAddr| {
            nets.iter().any(|&(net, prefix, port)| {
                port.map_or(true, |p| p == a.port()) && in_range(a.ip(), net, prefix)
            })
        };
        let candidates = [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)),
        ];
        candidates.iter().find_map(|&ip| {
            (49152..=65535u16)
                .rev()
                .map(|p| SocketAddr::new(ip, p))
                .find(|&a| !allowed(a))
        })
    }
    #[cfg(not(feature = "unstable-grants"))]
    None
}

/// `ip` is inside `net`/`prefix` (an IPv4 range also holds the IPv4-mapped
/// IPv6 forms of its addresses).
#[cfg(feature = "unstable-grants")]
fn in_range(ip: std::net::IpAddr, net: std::net::IpAddr, prefix: u8) -> bool {
    use std::net::IpAddr;
    let canon = |ip: IpAddr| match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    };
    let (ip, prefix, net) = match (canon(ip), canon(net)) {
        (a, n) if a.is_ipv4() == n.is_ipv4() => {
            let p = if n.is_ipv4() && net.is_ipv6() {
                prefix.saturating_sub(96)
            } else {
                prefix
            };
            (a, p, n)
        }
        _ => return false,
    };
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(n)) => {
            let m = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            u32::from(a) & m == u32::from(n) & m
        }
        (IpAddr::V6(a), IpAddr::V6(n)) => {
            let m = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            u128::from(a) & m == u128::from(n) & m
        }
        _ => false,
    }
}

/// A regular file directly in `dir`, if it has one.
#[cfg(feature = "unstable-grants")]
fn some_file(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .find(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
}

/// Binds a new TCP socket to, or connects it to, 127.0.0.1:`port`, without
/// waiting: the result of that call.
#[cfg(feature = "unstable-grants")]
fn tcp_to(port: u16, connect: bool) -> i32 {
    // SAFETY: plain socket(2); the descriptor is closed below.
    let fd = unsafe {
        libc::socket(
            libc::AF_INET,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return sys_result(-1);
    }
    let addr = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: port.to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from(std::net::Ipv4Addr::LOCALHOST).to_be(),
        },
        sin_zero: [0; 8],
    };
    let p = (&addr as *const libc::sockaddr_in).cast::<libc::sockaddr>();
    let len = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
    // SAFETY: `addr` is a valid IPv4 address of the length passed.
    let r = unsafe {
        if connect {
            libc::connect(fd, p, len)
        } else {
            libc::bind(fd, p, len)
        }
    };
    let r = sys_result(r as libc::c_long);
    // SAFETY: the descriptor was made above and is ours.
    unsafe { libc::close(fd) };
    r
}

fn describe_open(flags: i32) -> &'static str {
    if flags & super::write_open_flags() != 0 {
        "for writing"
    } else {
        "for reading"
    }
}

/// Tries, on the current worker's ring, inline and on io_uring's kernel
/// workers, what the sandbox forbids: an open, a new socket. Nothing on a
/// worker without a ring.
pub(crate) async fn try_ring(
    forbidden: Option<i32>,
    connect: Option<std::net::SocketAddr>,
) -> Vec<Attempt> {
    if crate::runtime::driver_kind() != crate::DriverKind::IoUring {
        return Vec::new();
    }
    let worker = crate::runtime::worker_id();
    let mut out = Vec::new();
    if let Some(addr) = connect {
        // Through the ring's connect filter; an address it let through
        // fails some other way (refused, or the deadline for one that does
        // not answer), which does not count as refused by the sandbox.
        let result = match crate::time::timeout(
            std::time::Duration::from_secs(1),
            crate::net::TcpStream::connect(addr),
        )
        .await
        {
            Ok(Ok(_)) => 0,
            Ok(Err(e)) => -e.raw_os_error().unwrap_or(libc::EIO),
            Err(_) => -libc::ETIMEDOUT,
        };
        out.push(Attempt {
            what: format!(
                "worker {worker}'s ring: connect to {addr} (an address the manifest does not \
                 list)"
            ),
            result,
        });
    }
    for in_worker in [false, true] {
        let place = if in_worker {
            "on io_uring's kernel workers"
        } else {
            "inline"
        };
        let mut tries = vec![(ProbeKind::Socket, 0, "a new socket".to_string())];
        if let Some(flags) = forbidden {
            tries.push((
                ProbeKind::Open,
                flags,
                format!(
                    "openat {} {}",
                    DEV_NULL.to_string_lossy(),
                    describe_open(flags)
                ),
            ));
        }
        for (kind, flags, what) in tries {
            let path = KernelBox::path(DEV_NULL.to_owned());
            let io = Io::Probe {
                kind,
                path: path.c_ptr(),
                flags,
                in_worker,
            };
            // SAFETY: the operation's only pointer is to the path in its
            // `KernelBox`.
            let (res, _, _path) = unsafe { Op::new(io, path) }.await;
            close_if_fd(res);
            out.push(Attempt {
                what: format!("worker {worker}'s ring, {place}: {what}"),
                result: res,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_sandboxs_errors_count_as_refused() {
        let a = |result| Attempt {
            what: String::new(),
            result,
        };
        assert!(a(-libc::EPERM).refused());
        assert!(a(-libc::EACCES).refused());
        assert!(!a(-libc::ENOENT).refused());
        assert!(!a(0).refused());
        assert!(!a(5).refused());
    }
}
