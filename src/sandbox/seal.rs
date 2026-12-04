//! [`seal`](super::seal) on Linux: the process-wide layers (Landlock, then
//! seccomp, each on every thread at once) and the self-proof that tries
//! what they forbid.

use std::ffi::CStr;
use std::io;

use super::{landlock, seccomp, FileAccess, Layer, LayerReport, LayerState, Network, Sandbox};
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
    let (landlock_line, landlock_files) = if audit {
        (super::audit_line(Layer::Landlock), false)
    } else {
        match landlock::apply(sandbox.files, sandbox.network) {
            landlock::Outcome::Applied { abi, files, net } => {
                let mut what = Vec::new();
                if files {
                    what.push(match sandbox.files {
                        FileAccess::None => "no file by path (but /proc/self, read only)",
                        FileAccess::ReadOnly => "files read only",
                        FileAccess::ReadWrite => "no Unix socket by path",
                    });
                }
                if net {
                    what.push("no TCP bind or connect");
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
                    files && sandbox.files != FileAccess::ReadWrite,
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
            let policy = seccomp::Policy {
                files: sandbox.files,
                network: sandbox.network,
                landlock_files,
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
                        match sandbox.files {
                            FileAccess::None => "every open and change by path",
                            FileAccess::ReadOnly => "opens for writing and changes by path",
                            FileAccess::ReadWrite => "no file operation",
                        },
                        match sandbox.network {
                            Network::None => "new sockets, connect, bind and listen",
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

/// Tries, by system call on this thread, what a sealed process must not do.
/// None of them can do harm when it is not refused: paths that do not exist,
/// `/dev/null`, a no-op `unshare`, an empty read of the process's own memory.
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

    if let Some(flags) = forbidden_open(sandbox.files) {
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
        // SAFETY: a NUL-terminated path that does not exist.
        let r = unsafe { libc::unlinkat(libc::AT_FDCWD, MISSING.as_ptr(), 0) };
        push("unlinkat (remove a file)", sys_result(r as libc::c_long));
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
    out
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
pub(crate) async fn try_ring(files: FileAccess) -> Vec<Attempt> {
    if crate::runtime::driver_kind() != crate::DriverKind::IoUring {
        return Vec::new();
    }
    let worker = crate::runtime::worker_id();
    let mut out = Vec::new();
    for in_worker in [false, true] {
        let place = if in_worker {
            "on io_uring's kernel workers"
        } else {
            "inline"
        };
        let mut tries = vec![(ProbeKind::Socket, 0, "a new socket".to_string())];
        if let Some(flags) = forbidden_open(files) {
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
