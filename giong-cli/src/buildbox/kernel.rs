//! The kernel's part of the build sandbox (Linux): a Landlock ruleset, two
//! seccomp programs, and a loop that starts a program under both and answers
//! the calls the inner program hands back.
//!
//! Landlock and seccomp decide what is refused. For most calls the
//! notifications are there to say who asked for what: one that the
//! supervisor lets go on is still checked by Landlock, so a program that
//! swaps the path between the look and the kernel's own read loses a line of
//! the report and gains nothing. What Landlock has no right for, a file's
//! mode, owner, times and attributes ([`super::calls`]), the supervisor
//! decides, and does itself: on the file that it looked at, held open,
//! whatever the path of the program leads to by then.
//!
//! One of the modules of giong-cli that use `unsafe`; `[lints.rust]
//! unsafe_code = "deny"` keeps it to them.
#![allow(unsafe_code)]

use std::collections::HashMap;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::calls::{self, Decision, Machine, Naming, Row, What};

/// Whether this process has a job in the sandbox (shim.rs).
#[cfg(giong_asan)]
pub static HAS_A_JOB: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `scripts/check.sh asan`: LeakSanitizer asks this at the end of a process.
/// It would look for leaks from a second process that traces the first one,
/// which the sandbox refuses, and end it with an error.
#[cfg(giong_asan)]
#[no_mangle]
extern "C" fn __lsan_is_turned_off() -> i32 {
    HAS_A_JOB.load(std::sync::atomic::Ordering::Relaxed).into()
}

// ---------------------------------------------------------------- Landlock

const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

const FS_EXECUTE: u64 = 1;
const FS_WRITE_FILE: u64 = 1 << 1;
const FS_READ_FILE: u64 = 1 << 2;
const FS_READ_DIR: u64 = 1 << 3;
const FS_REMOVE_DIR: u64 = 1 << 4;
const FS_REMOVE_FILE: u64 = 1 << 5;
const FS_MAKE_DIR: u64 = 1 << 7;
const FS_MAKE_REG: u64 = 1 << 8;
const FS_MAKE_FIFO: u64 = 1 << 10;
const FS_MAKE_SYM: u64 = 1 << 12;
const FS_REFER: u64 = 1 << 13;
const FS_TRUNCATE: u64 = 1 << 14;
const FS_IOCTL_DEV: u64 = 1 << 15;
const FS_RESOLVE_UNIX: u64 = 1 << 16;
/// The rights a rule on a file (not a directory) may name.
const FS_FILE_ONLY: u64 =
    FS_EXECUTE | FS_WRITE_FILE | FS_READ_FILE | FS_TRUNCATE | FS_IOCTL_DEV | FS_RESOLVE_UNIX;
/// Binding and connecting TCP sockets (ABI 4).
const NET_TCP: u64 = 0b11;
/// Abstract Unix sockets and signals of processes outside (ABI 6).
const SCOPE_ALL: u64 = 0b11;

/// What a rule allows beneath a path (or on a file).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Access {
    /// The names in a directory, nothing about the files.
    List,
    /// Reading.
    Read,
    /// Reading and running programs.
    Run,
    /// Reading and every change, but not running what is written.
    Write,
    /// A device or a lock file: reading and writing, nothing made or removed.
    ReadWrite,
}

impl Access {
    pub fn reads(self) -> bool {
        self != Access::List
    }

    pub fn writes(self) -> bool {
        matches!(self, Access::Write | Access::ReadWrite)
    }

    /// Whether files are the program's own there, to set modes and times of.
    pub fn owns(self) -> bool {
        self == Access::Write
    }

    fn rights(self) -> u64 {
        let read = FS_READ_FILE | FS_READ_DIR;
        match self {
            Access::List => FS_READ_DIR,
            Access::Read => read,
            Access::Run => read | FS_EXECUTE,
            Access::ReadWrite => read | FS_WRITE_FILE | FS_TRUNCATE,
            Access::Write => {
                read | FS_WRITE_FILE
                    | FS_TRUNCATE
                    | FS_REMOVE_DIR
                    | FS_REMOVE_FILE
                    | FS_MAKE_DIR
                    | FS_MAKE_REG
                    | FS_MAKE_FIFO
                    | FS_MAKE_SYM
                    | FS_REFER
            }
        }
    }
}

/// `struct landlock_ruleset_attr`, up to `scoped` (ABI 6).
#[repr(C)]
struct RulesetAttr {
    fs: u64,
    net: u64,
    scoped: u64,
}

/// `struct landlock_path_beneath_attr` (packed in the kernel's header).
#[repr(C, packed)]
struct PathBeneath {
    allowed: u64,
    parent: i32,
}

/// The Landlock ABI of this kernel, or why there is none.
pub fn landlock_abi() -> Result<u32, String> {
    // SAFETY: a version query (flag 1) reads no memory.
    let r = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            std::ptr::null::<u8>(),
            0usize,
            1u32,
        )
    };
    if r > 0 {
        return Ok(r as u32);
    }
    let e = io::Error::last_os_error().raw_os_error();
    Err(no_landlock(e.unwrap_or(0)))
}

/// Whether a Landlock of version `abi` can hold a build. The first one refuses
/// every rename and link from one directory to another, and says that they are
/// on two file systems: so rustc writes no library, and giong moves none.
fn usable(abi: u32) -> Result<(), String> {
    if abi >= 2 {
        return Ok(());
    }
    Err(
        "the kernel's Landlock is its first version, which lets no program move a file to \
         another directory, as rustc does (Linux 5.19 has the next one)"
            .into(),
    )
}

/// What it means that asking for Landlock's version failed with `e`.
fn no_landlock(e: i32) -> String {
    match e {
        libc::ENOSYS => "the kernel is built without Landlock (Linux 5.19 has what it needs), \
                         or a container hides it"
            .into(),
        libc::EOPNOTSUPP => "Landlock is turned off at boot (it is not in the lsm= list)".into(),
        libc::EPERM | libc::EACCES => {
            format!(
                "Landlock's calls are refused here ({}): {PROFILE}",
                error(e)
            )
        }
        e => format!("the kernel refused a Landlock query ({})", error(e)),
    }
}

/// Who refuses a call that the kernel has.
const PROFILE: &str = "the seccomp profile of a container does that, and can allow them";

/// Whether this machine has what the sandbox needs, or why not.
pub fn available() -> Result<(), String> {
    if Machine::here().is_none() {
        return Err("the sandbox knows the system calls of x86-64 and arm64 only".into());
    }
    usable(landlock_abi()?)?;
    // Of no use to anybody, and as good as the real ones for this.
    let none = ruleset(&[]).map_err(|e| format!("no Landlock ruleset can be made: {e}"))?;
    match sandbox_error(&none).map_err(|e| e.to_string())? {
        0 => Ok(()),
        e => Err(no_sandbox(e)),
    }
}

/// Why the two layers cannot be put on a process here, with the listener for
/// the system calls of the inner one, or 0: tried in a child, since they
/// stay on the process that takes them.
fn sandbox_error(set: &OwnedFd) -> io::Result<i32> {
    let all = [op(RET, RET_ALLOW)];
    // SAFETY: the child makes five system calls, on memory that is there
    // already, and ends: nothing that another thread could hold is touched.
    let pid = check(unsafe { libc::fork() })?;
    if pid == 0 {
        let r = no_new_privs()
            .and_then(|()| restrict_self(set))
            .and_then(|()| restrict_self(set))
            .and_then(|()| install(&all, LISTENER));
        let e = r
            .err()
            .map_or(0, |e| e.raw_os_error().unwrap_or(libc::EPERM));
        // By the call itself: giong may have other threads, and `_exit` of a
        // build with ThreadSanitizer reports that this copy never joined them.
        // SAFETY: ends this process without running the parent's exit code.
        unsafe {
            libc::syscall(libc::SYS_exit_group, e);
            libc::_exit(e)
        };
    }
    Ok(match wait(pid)? {
        Exit::Code(e) => e,
        // A profile that ends a process for the call.
        Exit::Signal(_) => libc::EPERM,
    })
}

/// Waits for the child `pid`, and says how it ended.
fn wait(pid: i32) -> io::Result<Exit> {
    let mut status = 0;
    loop {
        // SAFETY: `status` is a valid place for the child's status.
        match check(unsafe { libc::waitpid(pid, &mut status, 0) }) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
            Ok(_) if libc::WIFSIGNALED(status) => return Ok(Exit::Signal(libc::WTERMSIG(status))),
            Ok(_) => return Ok(Exit::Code(libc::WEXITSTATUS(status))),
        }
    }
}

/// What it means that a process could not be given the layers.
fn no_sandbox(e: i32) -> String {
    match e {
        // LANDLOCK_MAX_NUM_LAYERS is 16.
        libc::E2BIG => "giong runs inside so many sandboxes already that Landlock, which takes \
                        16 of them, has no place for the two of a build"
            .into(),
        libc::EPERM | libc::EACCES | libc::ENOSYS => {
            format!("seccomp's calls are refused here ({}): {PROFILE}", error(e))
        }
        e => taken(error(e)).to_string(),
    }
}

/// What it means that a filter with a listener was turned down: there is one
/// place for a listener in a tree of processes, and without it nobody judges
/// what Landlock does not.
fn taken(e: io::Error) -> io::Error {
    if e.raw_os_error() != Some(libc::EBUSY) {
        return e;
    }
    io::Error::other(
        "something around giong, a container that answers system calls itself, has the one place \
         from which they can be judged (seccomp's user notification)",
    )
}

fn handled_fs(abi: u32) -> u64 {
    // Those of the second version, up to FS_REFER.
    let mut r = (FS_REFER << 1) - 1;
    for (since, right) in [(3, FS_TRUNCATE), (5, FS_IOCTL_DEV), (9, FS_RESOLVE_UNIX)] {
        if abi >= since {
            r |= right;
        }
    }
    r
}

/// A ruleset that allows `rules` and nothing else: no other file, no TCP, no
/// signal to a process outside. A path that does not exist is left out.
pub fn ruleset(rules: &[(PathBuf, Access)]) -> io::Result<OwnedFd> {
    let abi = landlock_abi().map_err(io::Error::other)?;
    let attr = RulesetAttr {
        fs: handled_fs(abi),
        net: if abi >= 4 { NET_TCP } else { 0 },
        scoped: if abi >= 6 { SCOPE_ALL } else { 0 },
    };
    // SAFETY: `attr` is a ruleset attribute of the size passed.
    let fd = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            &attr as *const RulesetAttr,
            size_of::<RulesetAttr>(),
            0u32,
        )
    };
    let set = owned(fd as i32)?;
    for (path, access) in rules {
        match add_rule(&set, path, access.rights() & attr.fs) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => {}
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("a rule for {}: {e}", path.display()),
                ))
            }
            Ok(()) => {}
        }
    }
    Ok(set)
}

fn add_rule(set: &OwnedFd, path: &Path, rights: u64) -> io::Result<()> {
    let c = cstring(path.as_os_str())?;
    // SAFETY: `c` is NUL-terminated and alive for the call.
    let dir = owned(unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) })?;
    let is_dir = File::from(dir.try_clone()?).metadata()?.is_dir();
    let attr = PathBeneath {
        allowed: if is_dir {
            rights
        } else {
            rights & FS_FILE_ONLY
        },
        parent: dir.as_raw_fd(),
    };
    // SAFETY: `attr` is a path rule (type 1), alive for the call.
    let r = unsafe {
        libc::syscall(
            SYS_LANDLOCK_ADD_RULE,
            set.as_raw_fd(),
            1u32,
            &attr as *const PathBeneath,
            0u32,
        )
    };
    check(r as i32).map(|_| ())
}

fn restrict_self(set: &OwnedFd) -> io::Result<()> {
    // SAFETY: a descriptor and no flags; reads no memory.
    let r = unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, set.as_raw_fd(), 0u32) };
    check(r as i32).map(|_| ())
}

// ----------------------------------------------------------------- seccomp

const RET_ALLOW: u32 = 0x7fff_0000;
const RET_ERRNO: u32 = 0x0005_0000;
/// Without a tracer (and `ptrace` is refused below) the call fails with
/// `ENOSYS`. Weaker than `RET_NOTIFY`, so the inner program's answer for the
/// same call wins and can be reported; `RET_ERRNO` would hide it.
const RET_TRACE: u32 = 0x7ff0_0000;
const RET_NOTIFY: u32 = 0x7fc0_0000;

const LD: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
const AND: u16 = 0x54; // BPF_ALU | BPF_AND | BPF_K
const JEQ: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
const JGE: u16 = 0x35; // BPF_JMP | BPF_JGE | BPF_K
const JSET: u16 = 0x45; // BPF_JMP | BPF_JSET | BPF_K
const RET: u16 = 0x06; // BPF_RET | BPF_K

type Insn = libc::sock_filter;

fn op(code: u16, k: u32) -> Insn {
    jump(code, k, 0, 0)
}

fn jump(code: u16, k: u32, jt: u8, jf: u8) -> Insn {
    Insn { code, jt, jf, k }
}

/// The low half of argument `i` in `struct seccomp_data` (both machines are
/// little-endian).
const fn arg(i: u32) -> u32 {
    16 + 8 * i
}

/// The namespaces `clone` can make.
const CLONE_NEW: u32 = 0x7e02_0080;

/// Which program: around cargo, or around one thing cargo runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Layer {
    /// Around cargo and all it starts. It has no supervisor, so what only one
    /// can judge goes through: cargo sets modes and times itself.
    Outer,
    /// Around one program, its questions answered by the supervisor.
    Inner,
}

/// The filter: every call of the machine gets what [`calls`] says, and a
/// number that is not there the answer of a kernel without it.
fn program(layer: Layer, machine: Machine) -> Vec<Insn> {
    let rows = machine.calls();
    let deny = RET_ERRNO | libc::EPERM as u32;
    let absent = RET_ERRNO | libc::ENOSYS as u32;
    let asked = match layer {
        Layer::Outer => RET_TRACE,
        Layer::Inner => RET_NOTIFY,
    };
    let looked_at = match layer {
        Layer::Outer => RET_ALLOW,
        Layer::Inner => RET_NOTIFY,
    };
    let mut p = vec![
        op(LD, 4), // arch
        // A 32-bit program: its numbers mean something else.
        jump(JEQ, machine.audit(), 1, 0),
        op(RET, asked),
        op(LD, 0), // nr
    ];
    if machine == Machine::X86_64 {
        // x32 numbers.
        p.push(jump(JGE, 0x4000_0000, 0, 1));
        p.push(op(RET, deny));
    }
    // Conditions: a block after its number, ending in a return each way. The
    // blocks come first, so that the number is still loaded for what follows.
    let mut block = |name: &str, body: &[Insn]| {
        let row = rows.iter().find(|r| r.name == name);
        let row = row.expect("a call that is on the lists of this machine");
        p.push(jump(JEQ, row.number, 0, body.len() as u8));
        p.extend_from_slice(body);
    };
    block(
        "clone",
        &[
            op(LD, arg(0)),
            jump(JSET, CLONE_NEW, 0, 1),
            op(RET, deny),
            op(RET, looked_at),
        ],
    );
    // What is asked of the device or the file system behind a descriptor. A
    // wrapper, which is in the outer layer, answers its listener by ioctls,
    // and sets the marks of a file for the program.
    let mut ioctl = vec![op(LD, arg(1))];
    let mine = LISTENING.map(|r| r as u32);
    let mine = mine.iter().chain(calls::SET_FLAGS);
    let mine = mine.filter(|_| layer == Layer::Outer);
    let requests: Vec<u32> = calls::REQUESTS.iter().chain(mine).copied().collect();
    for (i, r) in requests.iter().enumerate() {
        ioctl.push(jump(JEQ, *r, (requests.len() - i) as u8, 0));
    }
    ioctl.push(op(RET, asked));
    ioctl.push(op(RET, RET_ALLOW));
    block("ioctl", &ioctl);
    // A program that cannot be looked into (which is what a user without
    // rights gets of one that is not "dumpable") has no paths to judge.
    block(
        "prctl",
        &[
            op(LD, arg(0)),
            jump(JEQ, libc::PR_SET_DUMPABLE as u32, 0, 3),
            op(LD, arg(1)),
            jump(JEQ, 1, 1, 0),
            op(RET, deny),
            op(RET, RET_ALLOW),
        ],
    );
    // A Unix stream socket may exist: connecting it is what is refused. One
    // that sends datagrams may not, nor one of any other family: sendto and
    // sendmsg name a peer without a connect. That goes for a pair too, whose
    // ends have a peer and may still name another one. The two kinds are
    // listed that may be, not those that may not: the kernel takes SOCK_RAW
    // of this family as another name for datagrams.
    for name in ["socket", "socketpair"] {
        block(
            name,
            &[
                op(LD, arg(0)),
                jump(JEQ, libc::AF_UNIX as u32, 0, 4),
                op(LD, arg(1)),
                op(AND, 0xf),
                jump(JEQ, libc::SOCK_STREAM as u32, 2, 0),
                jump(JEQ, libc::SOCK_SEQPACKET as u32, 1, 0),
                op(RET, asked),
                op(RET, RET_ALLOW),
            ],
        );
    }
    // For the program itself (0) without a question, for another one with.
    for name in PROCESS {
        block(
            name,
            &[
                op(LD, arg(0)),
                jump(JEQ, 0, 0, 1),
                op(RET, RET_ALLOW),
                op(RET, asked),
            ],
        );
    }
    for (name, one) in PROCESS_OR_GROUP {
        block(
            name,
            &[
                op(LD, arg(0)),
                jump(JEQ, one, 0, 3),
                op(LD, arg(1)),
                jump(JEQ, 0, 0, 1),
                op(RET, RET_ALLOW),
                op(RET, asked),
            ],
        );
    }
    // The rest by number alone. Neighbours with one answer are one step.
    let mut steps: Vec<(u32, u32)> = Vec::new();
    let last = rows.last().map_or(0, |r| r.number);
    for nr in 0..=last + 1 {
        let row = rows.binary_search_by_key(&nr, |r| r.number);
        let action = match row.map(|i| rows[i]) {
            Err(_) => asked,
            Ok(row) => match row.decision {
                Decision::Pass => RET_ALLOW,
                Decision::Never => deny,
                Decision::Absent => absent,
                Decision::Judged => looked_at,
                Decision::ByCode => match row.name {
                    "open" | "openat" | "openat2" | "creat" | "execve" | "execveat" => looked_at,
                    name if BIRTHS.contains(&name) => looked_at,
                    name if !calls::names(name).is_empty() => looked_at,
                    "process_vm_readv" | "process_vm_writev" => match layer {
                        Layer::Outer => RET_ALLOW,
                        Layer::Inner => deny,
                    },
                    // connect, bind, memfd_create: a file in memory has no
                    // path, so Landlock lets it be run. (The others have a
                    // block above.)
                    _ => asked,
                },
            },
        };
        if steps.last().map(|s| s.1) != Some(action) {
            steps.push((nr, action));
        }
    }
    for (i, (_, action)) in steps.iter().enumerate() {
        if let Some((next, _)) = steps.get(i + 1) {
            p.push(jump(JGE, *next, 1, 0));
        }
        p.push(op(RET, *action));
    }
    p
}

/// Calls whose first argument is the process they change.
const PROCESS: [&str; 5] = [
    "prlimit64",
    "sched_setparam",
    "sched_setscheduler",
    "sched_setattr",
    "sched_setaffinity",
];

/// Calls whose second argument is, when the first has this value; otherwise
/// it is a group of processes or a user.
const PROCESS_OR_GROUP: [(&str, u32); 2] = [("setpriority", 0), ("ioprio_set", 1)];

/// Calls that make a process or a thread. The supervisor lets each of them go
/// on as long as the program runs, and answers none after that: so what it left
/// makes no more of itself while it is stopped ([`stop_leftovers`]). Their
/// flags are looked at by the filter.
const BIRTHS: [&str; 3] = ["clone", "fork", "vfork"];

/// `SECCOMP_FILTER_FLAG_NEW_LISTENER`.
const NEW_LISTENER: libc::c_ulong = 1 << 3;
/// That, and `SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV` (Linux 5.19): a signal
/// with a handler does not interrupt a call that the supervisor is at work on.
/// The kernel would start it again, and what the supervisor has done already
/// would be done twice, or it would fail with an `EINTR` that it never has.
const LISTENER: libc::c_ulong = NEW_LISTENER | 1 << 5;

fn install(program: &[Insn], flags: libc::c_ulong) -> io::Result<i32> {
    let prog = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_ptr() as *mut Insn,
    };
    // SAFETY: SECCOMP_SET_MODE_FILTER (1) with a program alive for the call;
    // the kernel copies it.
    let r = unsafe { libc::syscall(libc::SYS_seccomp, 1u32, flags, &prog) };
    check(r as i32)
}

fn machine() -> io::Result<Machine> {
    Machine::here().ok_or_else(|| io::ErrorKind::Unsupported.into())
}

fn no_new_privs() -> io::Result<()> {
    // SAFETY: plain prctl with integer arguments.
    check(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) }).map(|_| ())
}

/// Puts the outer layer on this process, which has one thread: what it runs
/// next inherits it.
pub fn enter_outer(rules: &[(PathBuf, Access)]) -> io::Result<()> {
    let set = ruleset(rules)?;
    no_new_privs()?;
    restrict_self(&set)?;
    install(&program(Layer::Outer, machine()?), 0).map(|_| ())
}

// ------------------------------------------------------------------ keeper

/// How many seconds the keeper waits for one more process of a build to end
/// once all were killed: only one that waits for a disk or a server's files
/// takes any time. giong waits for the keeper, which does not wait for ever.
const TO_END: u32 = 5;

/// Has nothing that this process starts get a file, a pipe or a socket that
/// whoever started giong had open and passed on, a CI runner say: seccomp and
/// Landlock are about opening and connecting, and one that is open and
/// connected needs neither. What stays are the standard streams and, for a
/// jobserver, those of `jobs` that are a pipe and none of `strange`
/// ([`strange_pipes`]): a build script has a say in the variables that name
/// them.
pub fn pass_on_only(jobs: &[RawFd], strange: &[String]) -> io::Result<()> {
    for fd in open_descriptors()? {
        let stays = jobs.contains(&fd) && pipe_at(fd).is_some_and(|p| !strange.contains(&p));
        // SAFETY: integer arguments.
        unsafe { libc::fcntl(fd, libc::F_SETFD, if stays { 0 } else { libc::FD_CLOEXEC }) };
    }
    Ok(())
}

/// Has standard input, of this process and what it starts, be empty.
pub fn nothing_to_read() -> io::Result<()> {
    let nothing = File::open("/dev/null")?;
    // SAFETY: integer arguments; `nothing` is open.
    check(unsafe { libc::dup2(nothing.as_raw_fd(), 0) }).map(drop)
}

/// The pipes that this process got from the one that started it, each by a
/// name that no other has while it is open, but for those of `jobs`.
pub fn strange_pipes(jobs: &[RawFd]) -> io::Result<Vec<String>> {
    let others = open_descriptors()?.into_iter().filter(|fd| {
        // SAFETY: integer arguments. What giong opens itself has the mark.
        let marks = unsafe { libc::fcntl(*fd, libc::F_GETFD) };
        marks & libc::FD_CLOEXEC == 0 && !jobs.contains(fd)
    });
    Ok(others.filter_map(pipe_at).collect())
}

/// This process's descriptors but for the standard streams.
fn open_descriptors() -> io::Result<Vec<RawFd>> {
    let listed = fs::read_dir("/proc/self/fd")?;
    let fds = listed.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok());
    // The list has one of its own while it is read. It is closed by the end.
    Ok(fds.filter(|fd| *fd > 2).collect())
}

fn pipe_at(fd: RawFd) -> Option<String> {
    // SAFETY: fstat fills in the struct, which is plain integers.
    let st = unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        (libc::fstat(fd, &mut st) == 0).then_some(st)
    }?;
    (st.st_mode & libc::S_IFMT == libc::S_IFIFO).then(|| format!("{}:{}", st.st_dev, st.st_ino))
}

/// Makes two of this process, which has one thread. The new one goes on, to
/// be cargo (`None`). This one stays outside the layers and sees that nothing
/// of the build outlives cargo, or `runner`, the giong that started this and
/// waits for the result: it gives how cargo ended once all of it is gone.
///
/// A build script can leave its process group and its session, so a signal to
/// the group does not end all it started; the launcher around the script ends
/// the rest, unless the same signal ended the launcher. Whatever loses its
/// parents comes to this process. It stops all of it when `runner` ended, in
/// whatever way, or asks for that (`SIGTERM`). It blocks the other signals, and
/// from inside the sandbox none gets here at all (from Linux 6.12 on).
pub fn keep(runner: i32) -> io::Result<Option<Exit>> {
    // SAFETY: plain prctl with integer arguments.
    check(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) })?;
    let gone = || io::Error::other("the giong that started this build ended");
    // SAFETY: system calls with integer arguments; the first returns a
    // descriptor.
    let (runs, parent) = unsafe {
        let fd = libc::syscall(libc::SYS_pidfd_open, runner, 0);
        (owned(fd as i32), libc::getppid())
    };
    // Asked after the descriptor is there: it is that process's.
    if parent != runner {
        return Err(gone());
    }
    let runs = runs?;
    let me = std::process::id() as i32;
    // SAFETY: the sets are this frame's, and the calls fill them in.
    let (asks, before) = unsafe {
        let mut most: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut most);
        libc::sigdelset(&mut most, libc::SIGALRM);
        let mut before: libc::sigset_t = std::mem::zeroed();
        check(libc::sigprocmask(libc::SIG_SETMASK, &most, &mut before))?;
        let mut term: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut term);
        libc::sigaddset(&mut term, libc::SIGTERM);
        (owned(libc::signalfd(-1, &term, libc::SFD_CLOEXEC))?, before)
    };
    // SAFETY: this process has one thread, so the child may use any function.
    let pid = check(unsafe { libc::fork() })?;
    if pid == 0 {
        // SAFETY: integer arguments, and the set from above.
        unsafe {
            check(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL))?;
            if libc::getppid() != me {
                return Err(gone());
            }
            check(libc::sigprocmask(
                libc::SIG_SETMASK,
                &before,
                std::ptr::null_mut(),
            ))?;
        }
        return Ok(None);
    }
    // Out of giong's group, which may be killed as a whole. And out of its
    // session: when a process ends whose parent is in another group of the same
    // session, the kernel takes that parent for the shell that looks after the
    // group. If nobody else does, as in a CI job or a service, and any process
    // of the group is stopped just then, all of the group get SIGHUP, giong and
    // whoever started it too. No change (EPERM) where giong made a group for
    // this build, to kill it if this process hangs: cargo is in that one too.
    // SAFETY: no arguments.
    unsafe { libc::setsid() };
    // SAFETY: a system call with integer arguments that returns a descriptor.
    let cargo = owned(unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32);
    let ended = cargo.is_ok_and(|cargo| {
        let mut fds = [&cargo, &runs, &asks].map(|fd| libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        // Nothing interrupts it: every signal is blocked.
        // SAFETY: `fds` is an array of that many entries.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
        r > 0 && fds[0].revents != 0
    });
    let exit = if ended { wait(pid).ok() } else { None };
    // SAFETY: an integer and a constant.
    unsafe { libc::signal(libc::SIGALRM, libc::SIG_DFL) };
    stop_leftovers(TO_END);
    Ok(Some(exit.unwrap_or(Exit::Signal(libc::SIGTERM))))
}

// -------------------------------------------------------------- supervisor

/// A call of the supervised program that seccomp handed over, with all that
/// had to be read of the program for it: while the call is judged, the task
/// that made it may be killed, and its number be another's.
#[derive(Debug, PartialEq, Eq)]
pub enum Call {
    Open {
        way: Way,
        /// The path as the program gave it.
        asked: PathBuf,
        flags: i32,
    },
    Exec {
        way: Way,
    },
    /// Making, removing or changing names in directories.
    Names {
        names: Vec<(Naming, Way)>,
    },
    /// Something that Landlock does not judge, done to `file` or asked of it.
    File {
        what: What,
        file: Found,
    },
    /// Changing the limits of a process (`limits`), or its priority and the
    /// like; `None` for a group of them, or all of a user's.
    Process {
        id: Option<u32>,
        limits: bool,
    },
    /// An ioctl that is not on the list.
    Request {
        request: u32,
        file: Found,
    },
    Socket {
        family: i32,
        kind: i32,
    },
    /// Two sockets joined to each other, of a kind that can also send to a
    /// third one.
    Pair {
        family: i32,
    },
    Connect {
        address: Address,
    },
    Bind {
        address: Address,
    },
    /// Making a file that is in no directory.
    MemoryFile,
    /// A number this giong has no name for.
    Unknown {
        number: i32,
    },
    /// One of a program for another machine: a 32-bit one.
    Foreign,
}

/// The file a call is about, found the way the kernel finds it for the
/// program that made the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    At(PathBuf),
    /// Nothing is there, though it could be: its directory is.
    New(PathBuf),
    /// A pipe, a socket: in no directory, and nobody else's.
    Nameless,
    /// There is no such file for the program; the kernel's error.
    Failed(i32),
    /// giong may not look, or cannot tell.
    Hidden,
}

/// Where a socket was to go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Address {
    Ip(std::net::SocketAddr),
    Unix(PathBuf),
    /// An abstract Unix socket's name.
    Abstract(String),
    Other(i32),
    /// giong could not read it (a kernel that lets no program look into
    /// another, a pointer that leads nowhere).
    Unreadable,
}

/// What becomes of a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// The kernel goes on with it, under Landlock; for [`Call::File`] this
    /// process does it.
    Continue,
    Refuse(i32),
    /// The program gets a Unix socket that leads nowhere in place of the one
    /// it asked for, so that its `connect` says where it wanted to go.
    DeadSocket,
}

/// Who answers, and who reads the program's output.
pub trait Supervisor {
    fn call(&mut self, task: u32, call: Call) -> Answer;
    /// A line of standard output or error, with its line end; what comes
    /// back is passed on.
    fn line(&mut self, stream: Stream, line: Vec<u8>) -> Vec<u8>;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stream {
    Out,
    Err,
}

/// A program to run in the inner layer.
pub struct Program<'a> {
    pub path: &'a OsStr,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub rules: &'a [(PathBuf, Access)],
    /// The streams [`Supervisor::line`] sees; the others are inherited.
    pub relay: &'a [Stream],
}

/// How it ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

/// Runs `p` in the inner layer until it and everything it started ended.
/// The calling process must have one thread. On an error it did not run, or
/// was stopped: nothing runs without the sandbox, or without its answers.
pub fn supervise(p: &Program<'_>, who: &mut dyn Supervisor) -> io::Result<Exit> {
    let set = ruleset(p.rules)?;
    let path = cstring(p.path)?;
    let args: Vec<CString> = p
        .args
        .iter()
        .map(|a| cstring(a))
        .collect::<Result<_, _>>()?;
    let env: Vec<CString> = p
        .env
        .iter()
        .map(|(k, v)| {
            let mut kv = k.as_bytes().to_vec();
            kv.push(b'=');
            kv.extend_from_slice(v.as_bytes());
            CString::new(kv).map_err(io::Error::other)
        })
        .collect::<Result<_, _>>()?;
    let pointers = |v: &[CString]| -> Vec<*const libc::c_char> {
        v.iter()
            .map(|c| c.as_ptr())
            .chain([std::ptr::null()])
            .collect()
    };
    let (argv, envp) = (pointers(&args), pointers(&env));
    let machine = machine()?;
    let inner = program(Layer::Inner, machine);

    // What the program leaves running comes to this process, which stops it.
    // SAFETY: plain prctl with integer arguments.
    check(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) })?;
    let (ours, theirs) = socketpair()?;
    let mut pipes = Vec::new();
    for stream in p.relay {
        let (r, w) = pipe()?;
        pipes.push((*stream, r, w));
    }
    let me = std::process::id() as i32;
    // SAFETY: this process has one thread, so the child may use any
    // function; it ends in execvpe or _exit.
    let pid = check(unsafe { libc::fork() })?;
    if pid == 0 {
        let start = || -> io::Result<()> {
            // SAFETY: integer arguments; dup2 on descriptors that are open.
            unsafe {
                check(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL))?;
                if libc::getppid() != me {
                    return Err(io::Error::other("giong ended"));
                }
                // Rust ignores it, and an ignored signal stays ignored.
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                for (stream, _, w) in &pipes {
                    let to = if *stream == Stream::Out { 1 } else { 2 };
                    check(libc::dup2(w.as_raw_fd(), to))?;
                }
            }
            // The program's own /proc/self (std reads its stack's bounds
            // and its control group there).
            let _ = add_rule(&set, Path::new("/proc/self"), Access::Read.rights());
            no_new_privs()?;
            restrict_self(&set)?;
            let fd = install(&inner, LISTENER)?;
            send_fd(&theirs, &owned(fd)?)
        };
        if let Err(e) = start() {
            let mut out = [1u8; 5];
            out[1..].copy_from_slice(&e.raw_os_error().unwrap_or(0).to_ne_bytes());
            let _ = File::from(theirs).write_all(&out);
            // SAFETY: ends this process without running the parent's exit code.
            unsafe { libc::_exit(127) };
        }
        // SAFETY: NUL-terminated strings in NULL-terminated arrays, alive
        // until the program replaces this one.
        unsafe { libc::execvpe(path.as_ptr(), argv.as_ptr(), envp.as_ptr()) };
        let e = io::Error::last_os_error();
        eprintln!("giong: {} cannot be run: {e}", p.path.to_string_lossy());
        // SAFETY: as above.
        unsafe { libc::_exit(126) };
    }
    // A file made longer than the user's limit (`ulimit -f`) ends the one
    // that does it, and that is this process, for the program.
    // SAFETY: an integer and a constant.
    unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) };
    drop(theirs);
    let mut streams: Vec<(Stream, Option<File>, Vec<u8>)> = Vec::new();
    for (stream, r, w) in pipes {
        drop(w);
        streams.push((stream, Some(File::from(r)), Vec::new()));
    }
    let stop = || {
        // SAFETY: a wait without a status to fill in, and a signal to the
        // child only while it runs: its number is then nobody else's.
        unsafe {
            if libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) == 0 {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, std::ptr::null_mut(), 0);
            }
        }
        stop_leftovers(0);
    };
    let listener = receive_fd(&ours).map_err(|e| {
        stop();
        taken(e)
    })?;
    drop(ours);
    let ended = run_loop(pid, &listener, &machine.calls(), streams, who);
    if ended.is_err() {
        stop();
    }
    ended
}

fn run_loop(
    pid: i32,
    listener: &OwnedFd,
    rows: &[Row],
    mut streams: Vec<(Stream, Option<File>, Vec<u8>)>,
    who: &mut dyn Supervisor,
) -> io::Result<Exit> {
    // SYNC_WAKE_UP (Linux 6.6): the answer runs on the asker's core. Older
    // kernels say no.
    // SAFETY: an ioctl that takes an integer.
    unsafe { libc::ioctl(listener.as_raw_fd(), NOTIF_SET_FLAGS as _, 1u64) };
    // SAFETY: a system call with integer arguments that returns a descriptor.
    let child = owned(unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32)?;
    let mut fds: Vec<libc::pollfd> = Vec::new();
    let poll = |fd: RawFd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    fds.push(poll(child.as_raw_fd()));
    fds.push(poll(listener.as_raw_fd()));
    fds.extend(
        streams
            .iter()
            .map(|(_, f, _)| poll(f.as_ref().map_or(-1, |f| f.as_raw_fd()))),
    );
    let mut exit = None;
    loop {
        // SAFETY: `fds` is an array of that many entries.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
        if let Err(e) = check(r) {
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if fds[1].revents & libc::POLLIN != 0 {
            answer(listener, rows, who);
        } else if fds[1].revents != 0 {
            fds[1].fd = -1; // no process is left under the filter
        }
        for i in 0..streams.len() {
            if fds[2 + i].revents != 0 && !pump(&mut streams[i], who) {
                fds[2 + i].fd = -1;
            }
        }
        if fds[0].revents != 0 {
            exit = Some(wait(pid)?);
            fds[0].fd = -1;
            stop_leftovers(0);
        }
        // With the program and all it started gone, what is left in the
        // pipes is all there will be.
        if let Some(exit) = exit {
            if fds[2..].iter().all(|f| f.fd < 0) {
                return Ok(exit);
            }
        }
    }
}

/// Stops every process that is left under this one: nothing of a build script
/// outlives it. This ends: nobody answers them any more, so none of them can
/// make another one ([`BIRTHS`]), however fast it starts them. When none of
/// them ends for `most` seconds, this process does (0: it waits).
fn stop_leftovers(most: u32) {
    let mut round = 0;
    loop {
        // SAFETY: a wait without a status to fill in.
        match unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } {
            0 => {}
            r if r > 0 => continue,
            _ => return, // no child is left
        }
        // The first time there may still be a wrapper that lets a program
        // start others, or a cargo that starts one more wrapper, and each time
        // some may be new since this looked. After that there is nobody left
        // to start any.
        round += 1;
        if round <= 3 {
            kill_all_below(std::process::id() as i32);
        }
        let me = std::process::id();
        let pids: Vec<i32> = match std::fs::read_to_string(format!("/proc/self/task/{me}/children"))
        {
            Ok(children) => children
                .split_whitespace()
                .filter_map(|p| p.parse().ok())
                .collect(),
            // A kernel without this file.
            Err(_) => std::fs::read_dir("/proc")
                .into_iter()
                .flatten()
                .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
                .filter(|p| parent_of(*p) == Some(me))
                .map(|p| p as i32)
                .collect(),
        };
        if pids.is_empty() {
            return; // no /proc: the sandbox still holds them
        }
        for p in &pids {
            // SAFETY: signals a child of this process, whose number is its own
            // until this process has waited for it.
            unsafe { libc::kill(*p, libc::SIGKILL) };
        }
        for p in pids {
            // SAFETY: an integer, and a wait without a status to fill in.
            unsafe {
                libc::alarm(most);
                libc::waitpid(p, std::ptr::null_mut(), 0);
            }
        }
    }
}

/// Ends a child of this process and what it started.
///
/// The child is not stopped first, so that it starts nothing more: it is in
/// this process's group, which can get SIGHUP as a whole while one of its
/// processes is stopped ([`keep`], `leash::kill_tree`). Nor does it get a group
/// of its own, to be killed at once: git could not ask at the terminal for a
/// password from there, and Ctrl-C would not reach it. What it starts between
/// the second look and its end, a moment later, ends by itself.
pub fn end_tree(child: u32) {
    let child = child as i32;
    for _ in 0..2 {
        kill_all_below(child);
    }
    // SAFETY: signals a child that this process has not waited for.
    unsafe { libc::kill(child, libc::SIGKILL) };
}

/// Kills every process below `root`, the lowest first. Of those below this
/// process one that ends gives its children to it, so to kill its own children
/// again and again comes to all of them too, but from the top: a script can make
/// a chain of thousands, each slow to end, and the lower ones would run on for a
/// minute.
///
/// By the time that a number is used it can be another process's, so each is
/// known by the time of its start as well.
fn kill_all_below(root: i32) {
    let mut children: HashMap<i32, Vec<(i32, u64)>> = HashMap::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let pid = e.file_name().to_str().and_then(|p| p.parse().ok());
        if let Some((pid, (parent, start))) = pid.and_then(|p| Some((p, born(p)?))) {
            children.entry(parent).or_default().push((pid, start));
        }
    }
    let mut found = vec![(root, 0)];
    let mut i = 0;
    while let Some(&(parent, before)) = found.get(i) {
        // One that is older than its parent had another one of that number.
        let of = children.remove(&parent).into_iter().flatten();
        found.extend(of.filter(|(_, start)| *start >= before));
        i += 1;
    }
    for &(pid, start) in found[1..].iter().rev() {
        // SAFETY: a system call with integer arguments that returns a
        // descriptor.
        let fd = owned(unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32);
        let Ok(fd) = fd else { continue };
        if born(pid).is_some_and(|(_, now)| now == start) {
            let none = std::ptr::null_mut::<libc::siginfo_t>();
            // SAFETY: a descriptor that is open, integers, and no information
            // to go with the signal.
            unsafe {
                let call = libc::SYS_pidfd_send_signal;
                libc::syscall(call, fd.as_raw_fd(), libc::SIGKILL, none, 0);
            }
        }
    }
}

/// The parent of a process, and when it started, in ticks of the machine.
fn born(pid: i32) -> Option<(i32, u64)> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    // After its name, which it can choose: the state, the parent, and the
    // start as the 22nd of all.
    let name = stat.iter().rposition(|b| *b == b')')?;
    let mut rest = std::str::from_utf8(&stat[name + 1..]).ok()?.split(' ');
    Some((rest.nth(2)?.parse().ok()?, rest.nth(17)?.parse().ok()?))
}

/// Reads what is there and passes on whole lines; `false` at the end.
fn pump(s: &mut (Stream, Option<File>, Vec<u8>), who: &mut dyn Supervisor) -> bool {
    let (stream, file, held) = s;
    let Some(f) = file else { return false };
    let mut buf = [0u8; 16 * 1024];
    let n = match f.read(&mut buf) {
        Ok(n) => n,
        Err(e) if e.kind() == io::ErrorKind::Interrupted => return true,
        Err(_) => 0,
    };
    // What was held already has no line end in it: a long line is read once,
    // and not once more with each piece of it.
    let mut new = held.len();
    held.extend_from_slice(&buf[..n]);
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = held[new..].iter().position(|b| *b == b'\n') {
        new += i + 1;
        out.extend(who.line(*stream, held[from..new].to_vec()));
        from = new;
    }
    held.drain(..from);
    if n == 0 {
        if !held.is_empty() {
            out.extend(who.line(*stream, std::mem::take(held)));
        }
        *file = None;
    }
    if !out.is_empty() {
        let _ = match stream {
            Stream::Out => {
                let mut o = io::stdout().lock();
                o.write_all(&out).and_then(|()| o.flush())
            }
            Stream::Err => io::stderr().lock().write_all(&out),
        };
    }
    n != 0
}

/// `struct seccomp_notif`.
#[repr(C)]
#[derive(Default)]
struct Notif {
    id: u64,
    pid: u32,
    flags: u32,
    nr: i32,
    arch: u32,
    ip: u64,
    args: [u64; 6],
}

/// `struct seccomp_notif_resp`.
#[repr(C)]
struct Response {
    id: u64,
    val: i64,
    error: i32,
    flags: u32,
}

/// `struct seccomp_notif_addfd`.
#[repr(C)]
struct AddFd {
    id: u64,
    flags: u32,
    srcfd: u32,
    newfd: u32,
    newfd_flags: u32,
}

const NOTIF_RECV: u64 = 0xc050_2100;
const NOTIF_SEND: u64 = 0xc018_2101;
const NOTIF_ADDFD: u64 = 0x4018_2103;
const NOTIF_SET_FLAGS: u64 = 0x4008_2104;
const NOTIF_ID_VALID: u64 = 0x4008_2102;
/// What a wrapper asks of its listener.
const LISTENING: [u64; 5] = [
    NOTIF_RECV,
    NOTIF_SEND,
    NOTIF_ADDFD,
    NOTIF_SET_FLAGS,
    NOTIF_ID_VALID,
];

fn answer(l: &OwnedFd, rows: &[Row], who: &mut dyn Supervisor) {
    let mut n = Notif::default();
    // SAFETY: a zeroed notification of the size the request encodes.
    if unsafe { libc::ioctl(l.as_raw_fd(), NOTIF_RECV as _, &mut n) } != 0 {
        return; // the task was killed meanwhile
    }
    // A task that is killed leaves its number to another. As long as it waits
    // for this answer it is alive, so what was read of it before this says
    // so was its own. What was not there to be read of one that is gone is
    // nobody's fault either.
    let waits = || {
        // SAFETY: a request that reads the eight bytes of the id.
        check(unsafe { libc::ioctl(l.as_raw_fd(), NOTIF_ID_VALID as _, &n.id) }).map(|_| ())
    };
    answer_to(l, &n, rows, who, &waits);
}

fn answer_to(
    l: &OwnedFd,
    n: &Notif,
    rows: &[Row],
    who: &mut dyn Supervisor,
    waits: &dyn Fn() -> io::Result<()>,
) {
    let own = machine().is_ok_and(|m| m.audit() == n.arch);
    let name = if own { name_of(rows, n.nr) } else { "" };
    if BIRTHS.contains(&name) {
        return respond(l, n.id, 0, 0, 1);
    }
    if let Some((what, file, held)) = judged(name, n) {
        if waits().is_err() {
            return;
        }
        let done = match (who.call(n.pid, Call::File { what, file }), held) {
            (Answer::Continue, Some(f)) => perform(name, n.pid, &n.args, &f, waits),
            (Answer::Refuse(e), _) => Err(error(e)),
            // A pipe by a path (`/dev/stdout`): nothing is held.
            _ => Err(error(libc::EPERM)),
        };
        let (val, error) = match done {
            Ok(val) => (val, 0),
            Err(e) => (0, -e.raw_os_error().unwrap_or(libc::EPERM)),
        };
        return respond(l, n.id, val, error, 0);
    }
    let socket = ["socket", "socketpair", "connect", "bind"].contains(&name);
    let call = decode(name, n);
    if waits().is_err() {
        return;
    }
    let answer = match call {
        Some(call) => who.call(n.pid, call),
        // What cannot be read (a bad pointer) fails in the kernel by itself;
        // a socket's call must not go on.
        None if socket => Answer::Refuse(libc::EACCES),
        None => Answer::Continue,
    };
    let (error, flags) = match answer {
        Answer::Continue if !socket => (0, 1),
        Answer::DeadSocket => {
            if dead_socket(l, n).is_ok() {
                return;
            }
            (-libc::EACCES, 0)
        }
        Answer::Refuse(e) => (-e, 0),
        Answer::Continue => (-libc::EACCES, 0),
    };
    respond(l, n.id, 0, error, flags);
}

fn respond(l: &OwnedFd, id: u64, val: i64, error: i32, flags: u32) {
    let r = Response {
        id,
        val,
        error,
        flags,
    };
    // SAFETY: a response of the size the request encodes.
    unsafe { libc::ioctl(l.as_raw_fd(), NOTIF_SEND as _, &r) };
}

/// What a call does to a file, if that is not Landlock's to judge; which
/// file it is, and that file held, if there is one.
fn judged(name: &str, n: &Notif) -> Option<(What, Found, Option<OwnedFd>)> {
    let (what, place) = if name == "ioctl" && calls::SET_FLAGS.contains(&(n.args[1] as u32)) {
        (What::Flags, calls::At::Open(0))
    } else {
        calls::about(name)?
    };
    Some(match hold(n.pid, &n.args, place, what == What::Times) {
        Ok((file, f)) => (what, file, Some(f)),
        Err(file) => (what, file, None),
    })
}

/// The name of a call by its number; empty for one that is on no list.
fn name_of(rows: &[Row], nr: i32) -> &'static str {
    let found = rows.binary_search_by_key(&i64::from(nr), |r| r.number.into());
    found.map_or("", |i| rows[i].name)
}

fn dead_socket(l: &OwnedFd, n: &Notif) -> io::Result<()> {
    // SAFETY: integer arguments; the descriptor is owned below.
    let s =
        owned(unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) })?;
    let add = AddFd {
        id: n.id,
        flags: 1 << 1, // SECCOMP_ADDFD_FLAG_SEND: the descriptor is the answer
        srcfd: s.as_raw_fd() as u32,
        newfd: 0,
        newfd_flags: (n.args[1] as i32 & libc::SOCK_CLOEXEC) as u32,
    };
    // SAFETY: a request of the size it encodes, alive for the call.
    check(unsafe { libc::ioctl(l.as_raw_fd(), NOTIF_ADDFD as _, &add) }).map(|_| ())
}

/// What the call `name` asks for. `None` where there is nothing to judge. The
/// kernel ends such a call by itself: the pointer leads nowhere, or the path is
/// empty or too long. Or it opens a name and not the contents (`O_PATH`). (Or
/// giong may not look into the program: then Landlock judges it, and nobody
/// says what was refused.)
fn decode(name: &str, n: &Notif) -> Option<Call> {
    let a = &n.args;
    let string = |at: u64| read_string(n.pid, at).ok();
    // `flags` are those that may say that no path means `dir` itself, or that a
    // link stands for the file that it leads to if it is not `last`.
    let from = |dir: u64, path: u64, flags: u64, last: bool| {
        let path = string(path)?;
        let some = !path.as_os_str().is_empty() || flags & libc::AT_EMPTY_PATH as u64 != 0;
        let last = last || flags & libc::AT_SYMLINK_FOLLOW as u64 != 0;
        some.then(|| walk(n.pid, dir as i32, &path, last))
    };
    let open = |dir: u64, path: u64, flags: i32, resolve: u64| {
        let asked = string(path).filter(|p| !p.as_os_str().is_empty())?;
        if flags & libc::O_PATH != 0 {
            return None;
        }
        let new = libc::O_CREAT | libc::O_EXCL;
        let last = flags & libc::O_NOFOLLOW == 0 && flags & new != new;
        let way = match resolve {
            0 => walk(n.pid, dir as i32, &asked, last),
            _ => walk_as_told(n.pid, dir as i32, &asked, last, resolve)?,
        };
        Some(Call::Open { way, asked, flags })
    };
    const CWD: u64 = libc::AT_FDCWD as u64;
    Some(match name {
        "open" => open(CWD, a[0], a[1] as i32, 0)?,
        "creat" => open(CWD, a[0], libc::O_WRONLY | libc::O_CREAT, 0)?,
        "openat" => open(a[0], a[1], a[2] as i32, 0)?,
        "openat2" => {
            // `struct open_how`: flags, a mode, and RESOLVE_*.
            let how = read_memory(n.pid, a[2], 24).ok()?;
            let word = |i: usize| Some(u64::from_ne_bytes(how.get(i..i + 8)?.try_into().ok()?));
            open(a[0], a[1], word(0)? as i32, word(16)?)?
        }
        "execve" => Call::Exec {
            way: from(CWD, a[0], 0, true)?,
        },
        "execveat" => Call::Exec {
            way: from(a[0], a[1], a[4], true)?,
        },
        "socket" => Call::Socket {
            family: a[0] as i32,
            kind: a[1] as i32 & 0xf,
        },
        "socketpair" => Call::Pair {
            family: a[0] as i32,
        },
        "connect" => Call::Connect {
            address: address_at(n),
        },
        "bind" => Call::Bind {
            address: address_at(n),
        },
        "memfd_create" => Call::MemoryFile,
        "ioctl" => Call::Request {
            request: a[1] as u32,
            file: descriptor(n.pid, a[0] as i32),
        },
        _ if !calls::names(name).is_empty() => {
            let named = |(naming, dir, path): &(Naming, Option<usize>, usize)| {
                let dir = dir.map_or(CWD, |d| a[d]);
                let flags = if name == "linkat" { a[4] } else { 0 };
                let way = match naming {
                    Naming::Link => from(dir, a[*path], flags, false)?,
                    _ => {
                        let path = string(a[*path]).filter(|p| !p.as_os_str().is_empty())?;
                        walk_to_name(n.pid, dir as i32, &path)
                    }
                };
                Some((*naming, way))
            };
            Call::Names {
                names: calls::names(name)
                    .iter()
                    .map(named)
                    .collect::<Option<_>>()?,
            }
        }
        _ if PROCESS.contains(&name) => Call::Process {
            id: Some(a[0] as u32),
            limits: name == "prlimit64",
        },
        _ => match PROCESS_OR_GROUP.iter().find(|(p, _)| *p == name) {
            Some((_, one)) => Call::Process {
                id: (a[0] as u32 == *one).then_some(a[1] as u32),
                limits: false,
            },
            None if machine().is_ok_and(|m| m.audit() == n.arch) => Call::Unknown { number: n.nr },
            None => Call::Foreign,
        },
    })
}

fn address_at(n: &Notif) -> Address {
    read_memory(n.pid, n.args[1], (n.args[2] as usize).min(128))
        .map_or(Address::Unreadable, |raw| address(&raw))
}

/// Holds the file that the arguments `a` of a call of `tid` name by `place`,
/// and says where it is, or why there is none. A call that sets times takes no
/// path for the descriptor itself (`null`).
///
/// What is held stays the same file; whether it may be changed is judged by
/// the name that the kernel has for it from now on, not by the way to it,
/// which the program can change at any time.
fn hold(tid: u32, a: &[u64; 6], place: calls::At, null: bool) -> Result<(Found, OwnedFd), Found> {
    let (dir, path, flags) = match place {
        calls::At::Open(fd) => return hold_descriptor(tid, a[fd] as i32),
        calls::At::Path(p) => (libc::AT_FDCWD, p, 0),
        calls::At::Link(p) => (libc::AT_FDCWD, p, libc::AT_SYMLINK_NOFOLLOW),
        calls::At::In(d, p, f) => (a[d] as i32, p, f.map_or(0, |f| a[f] as i32)),
    };
    if flags & !(libc::AT_SYMLINK_NOFOLLOW | libc::AT_EMPTY_PATH) != 0 {
        return Err(Found::Failed(libc::EINVAL));
    }
    let empty = flags & libc::AT_EMPTY_PATH != 0;
    if a[path] == 0 && null && dir != libc::AT_FDCWD {
        return hold_descriptor(tid, dir);
    }
    let path = match (read_string(tid, a[path]), a[path] == 0 && empty) {
        // Newer kernels take no path for an empty one, older ones look for
        // it at the address 0, where root can put one: not told apart here.
        (Ok(_), true) => return Err(Found::Hidden),
        (Err(e), true) if e.raw_os_error() == Some(libc::EFAULT) => {
            return hold_descriptor(tid, dir);
        }
        (Ok(p), false) => p,
        (Err(e), _) => return Err(failed(&e)),
    };
    if path.as_os_str().is_empty() {
        return if empty {
            hold_descriptor(tid, dir)
        } else {
            Err(Found::Failed(libc::ENOENT))
        };
    }
    let start = begin(tid, dir, &path)?;
    match follow(tid, start, &path, flags & libc::AT_SYMLINK_NOFOLLOW == 0) {
        Ok((at @ Found::At(_), Some(file))) => Ok((at, file.into())),
        Ok((other, _)) => Err(other),
        Err(end) => Err(Found::Failed(end.errno)),
    }
}

/// The file behind a descriptor of the task `tid` (`AT_FDCWD`: its working
/// directory), also one that was removed and has no path any more.
fn hold_descriptor(tid: u32, fd: i32) -> Result<(Found, OwnedFd), Found> {
    let file = behind(tid, fd)?;
    Ok((place(&file), file.into()))
}

/// That file, without asking where it is.
fn behind(tid: u32, fd: i32) -> Result<File, Found> {
    match open_name(&name_of_descriptor(tid, fd), 0) {
        Ok(file) => Ok(file.into()),
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Err(Found::Failed(libc::EBADF)),
        Err(e) => Err(failed(&e)),
    }
}

/// The directory that `path` starts from, which the task `tid` gave with the
/// descriptor `dir`.
fn begin(tid: u32, dir: i32, path: &Path) -> Result<File, Found> {
    if !path.is_absolute() {
        return behind(tid, dir);
    }
    root().map_err(|e| failed(&e))
}

fn root() -> io::Result<File> {
    open_name(Path::new("/"), 0).map(File::from)
}

/// Opens `path` as a name only (`O_PATH`): neither read nor written, and no
/// side effect of opening it, whatever it is.
fn open_name(path: &Path, flags: i32) -> io::Result<OwnedFd> {
    let c = cstring(path.as_os_str())?;
    // SAFETY: `c` is NUL-terminated and alive for the call.
    owned(unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC | flags) })
}

/// The same for `name` in the directory `dir`.
fn open_in(dir: &File, name: &OsStr, flags: i32) -> io::Result<File> {
    let c = cstring(name)?;
    let flags = libc::O_PATH | libc::O_CLOEXEC | flags;
    // SAFETY: as above.
    owned(unsafe { libc::openat(dir.as_raw_fd(), c.as_ptr(), flags) }).map(File::from)
}

/// The same for a path from `dir` with no link on its way, or an error.
fn open_straight(dir: &File, path: &OsStr, flags: i32) -> io::Result<File> {
    open_as_told(dir, path, flags, libc::RESOLVE_NO_SYMLINKS)
}

/// The same for a path from `dir`, followed as `resolve` (`RESOLVE_*`) says.
fn open_as_told(dir: &File, path: &OsStr, flags: i32, resolve: u64) -> io::Result<File> {
    let c = cstring(path)?;
    // SAFETY: all zeroes is a valid open_how.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | libc::O_CLOEXEC | flags) as u64;
    how.resolve = resolve;
    let size = size_of::<libc::open_how>();
    // SAFETY: `c` is NUL-terminated and `how` has the size that is said; both
    // are alive for the call.
    let fd = unsafe { libc::syscall(libc::SYS_openat2, dir.as_raw_fd(), c.as_ptr(), &how, size) };
    owned(fd as i32).map(File::from)
}

/// The text of the link that is held.
fn text_of(link: &File) -> io::Result<PathBuf> {
    let mut to = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: an empty path means the descriptor; `to` has the room that is
    // said.
    let n = check(unsafe {
        let at = to.as_mut_ptr().cast();
        libc::readlinkat(link.as_raw_fd(), c"".as_ptr(), at, to.len()) as i32
    })?;
    to.truncate(n as usize);
    Ok(PathBuf::from(OsString::from_vec(to)))
}

/// Removes `dir`, which a build program filled, with all in it: also where
/// that took the right to write from its own directories, as Go does with the
/// modules that it keeps. No link in it is followed.
pub fn remove_tree(dir: &Path) -> io::Result<()> {
    fn open_up(dir: &Path) -> io::Result<()> {
        let held = open_name(dir, libc::O_DIRECTORY | libc::O_NOFOLLOW)?;
        let name = PathBuf::from(format!("/proc/self/fd/{}", held.as_raw_fd()));
        std::fs::set_permissions(&name, Permissions::from_mode(0o700))?;
        for e in std::fs::read_dir(&name)? {
            let e = e?;
            if e.file_type()?.is_dir() {
                open_up(&e.path())?;
            }
        }
        Ok(())
    }
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            open_up(dir)?;
            std::fs::remove_dir_all(dir)
        }
        r => r,
    }
}

/// Does what the call `name` of the task `tid` asked for with `a`, to the
/// file that is held. Everything is done by the kernel's name for the
/// descriptor, `/proc/self/fd/N`, which leads to that very file. Nothing is
/// done for a task that `waits` no more.
fn perform(
    name: &str,
    tid: u32,
    a: &[u64; 6],
    file: &OwnedFd,
    waits: &dyn Fn() -> io::Result<()>,
) -> io::Result<i64> {
    waits()?;
    let whole = |at: u64, len: usize| -> io::Result<Vec<u8>> {
        let got = read_memory(tid, at, len)?;
        waits()?;
        if got.len() < len {
            return Err(error(libc::EFAULT));
        }
        Ok(got)
    };
    let word = |b: &[u8], i: usize| {
        let eight = b[8 * i..8 * i + 8].try_into().expect("eight bytes");
        i64::from_ne_bytes(eight)
    };
    let attribute = |at: u64| -> io::Result<CString> {
        let name = read_string(tid, at)?;
        waits()?;
        cstring(name.as_os_str())
    };
    // `struct xattr_args`: where the value is, its size and flags.
    let sized = |at: u64, len: u64| -> io::Result<(u64, usize, i32)> {
        if len != 16 {
            return Err(error(libc::EINVAL));
        }
        let b = whole(at, 16)?;
        let rest = word(&b, 1) as u64;
        Ok((
            word(&b, 0) as u64,
            rest as u32 as usize,
            (rest >> 32) as i32,
        ))
    };
    let path = CString::new(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    let p = path.as_ptr();
    let r = match name {
        "chmod" | "fchmod" | "fchmodat" | "fchmodat2" => {
            let mode = if name.contains("at") { a[2] } else { a[1] };
            // SAFETY: `p` is NUL-terminated and alive for the call, here and
            // in the calls below.
            unsafe { libc::chmod(p, mode as libc::mode_t) }.into()
        }
        "chown" | "lchown" | "fchown" | "fchownat" => {
            let i = if name == "fchownat" { 2 } else { 1 };
            // SAFETY: as above.
            unsafe { libc::chown(p, a[i] as u32, a[i + 1] as u32) }.into()
        }
        "utime" | "utimes" | "futimesat" | "utimensat" => {
            let at = if name.ends_with("at") { a[2] } else { a[1] };
            // `struct utimbuf` has seconds, two `struct timeval` also
            // microseconds, two `struct timespec` nanoseconds.
            let times = match (at, name) {
                (0, _) => None,
                (_, "utime") => {
                    let b = whole(at, 16)?;
                    Some([word(&b, 0), 0, word(&b, 1), 0])
                }
                (_, "utimensat") => {
                    let b = whole(at, 32)?;
                    Some([0, 1, 2, 3].map(|i| word(&b, i)))
                }
                _ => {
                    let b = whole(at, 32)?;
                    let t = [0, 1, 2, 3].map(|i| word(&b, i));
                    if [t[1], t[3]].iter().any(|us| !(0..1_000_000).contains(us)) {
                        return Err(error(libc::EINVAL));
                    }
                    Some([t[0], t[1] * 1000, t[2], t[3] * 1000])
                }
            };
            let times = times.map(|t| {
                [(t[0], t[1]), (t[2], t[3])].map(|(s, ns)| libc::timespec {
                    tv_sec: s as _,
                    tv_nsec: ns as _,
                })
            });
            let t = times.as_ref().map_or(std::ptr::null(), |t| t.as_ptr());
            // SAFETY: `t` is null or two times, alive for the call.
            unsafe { libc::utimensat(libc::AT_FDCWD, p, t, 0) }.into()
        }
        "setxattr" | "lsetxattr" | "fsetxattr" | "setxattrat" => {
            let (key, (at, len, flags)) = if name == "setxattrat" {
                (attribute(a[3])?, sized(a[4], a[5])?)
            } else {
                (attribute(a[1])?, (a[2], a[3] as usize, a[4] as i32))
            };
            if len > ATTRIBUTE_MOST {
                return Err(error(libc::E2BIG));
            }
            let value = whole(at, len)?;
            // SAFETY: `key` is NUL-terminated, `value` has that length.
            unsafe { libc::setxattr(p, key.as_ptr(), value.as_ptr().cast(), len, flags) }.into()
        }
        "removexattr" | "lremovexattr" | "fremovexattr" | "removexattrat" => {
            let key = attribute(if name == "removexattrat" { a[3] } else { a[1] })?;
            // SAFETY: `key` is NUL-terminated and alive for the call.
            unsafe { libc::removexattr(p, key.as_ptr()) }.into()
        }
        "getxattr" | "lgetxattr" | "getxattrat" | "listxattr" | "llistxattr" | "listxattrat" => {
            let (key, (at, len, flags)) = match name {
                "getxattrat" => (Some(attribute(a[3])?), sized(a[4], a[5])?),
                "listxattrat" => (None, (a[3], a[4] as usize, 0)),
                "listxattr" | "llistxattr" => (None, (a[1], a[2] as usize, 0)),
                _ => (Some(attribute(a[1])?), (a[2], a[3] as usize, 0)),
            };
            if flags != 0 {
                return Err(error(libc::EINVAL));
            }
            let mut to = vec![0u8; len.min(ATTRIBUTE_MOST)];
            // SAFETY: `to` has room for as many bytes as are said to fit; the
            // names are NUL-terminated.
            let n = unsafe {
                match &key {
                    Some(k) => libc::getxattr(p, k.as_ptr(), to.as_mut_ptr().cast(), to.len()),
                    None => libc::listxattr(p, to.as_mut_ptr().cast(), to.len()),
                }
            };
            if n > 0 && len > 0 {
                waits()?;
                write_memory(tid, at, &to[..n as usize])?;
            }
            n as i64
        }
        "truncate" => {
            // SAFETY: as above.
            unsafe { libc::truncate(p, a[1] as _) }.into()
        }
        "file_setattr" => {
            let len = a[3] as usize;
            if !(24..=4096).contains(&len) {
                return Err(error(libc::EINVAL));
            }
            let attr = whole(a[2], len)?;
            // SAFETY: `attr` has the length that is said.
            unsafe { libc::syscall(FILE_SETATTR, libc::AT_FDCWD, p, attr.as_ptr(), len, 0) as i64 }
        }
        "ioctl" => {
            // FS_IOC_SETFLAGS takes an int, whatever its number says.
            let xattr = a[1] as u32 == calls::SET_FLAGS[1];
            let value = whole(a[2], if xattr { 28 } else { 4 })?;
            let mut arg = [0u64; 4];
            for (i, b) in value.iter().enumerate() {
                arg[i / 8] |= u64::from(*b) << (8 * (i % 8));
            }
            // An ioctl needs the file open, not only its name.
            // SAFETY: as above.
            let open = owned(unsafe {
                libc::open(p, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC)
            })?;
            // SAFETY: `arg` holds what the request reads, with room to spare.
            unsafe { libc::ioctl(open.as_raw_fd(), a[1] as _, arg.as_ptr()) }.into()
        }
        _ => return Err(error(libc::EPERM)),
    };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

/// `XATTR_SIZE_MAX`, and as much for a list of names.
const ATTRIBUTE_MOST: usize = 1 << 16;
/// Linux 6.17, on every machine.
const FILE_SETATTR: libc::c_long = 469;

/// What the descriptor `fd` of the task `tid` is open on (`AT_FDCWD`: its
/// working directory).
fn descriptor(tid: u32, fd: i32) -> Found {
    match std::fs::read_link(name_of_descriptor(tid, fd)) {
        Ok(name) => named(name),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Found::Failed(libc::EBADF),
        Err(e) => failed(&e),
    }
}

fn name_of_descriptor(tid: u32, fd: i32) -> PathBuf {
    if fd == libc::AT_FDCWD {
        format!("/proc/{tid}/cwd").into()
    } else {
        format!("/proc/{tid}/fd/{fd}").into()
    }
}

/// What the kernel's own name for an open file says. A file that was removed
/// has " (deleted)" behind the name it had.
fn named(name: PathBuf) -> Found {
    let text = name.as_os_str().as_bytes();
    let nameless = ["pipe:[", "socket:[", "anon_inode:"];
    if name.is_absolute() {
        Found::At(name)
    } else if nameless.iter().any(|n| text.starts_with(n.as_bytes())) {
        Found::Nameless
    } else {
        Found::Hidden
    }
}

/// Not allowed to look is not the same as not there.
fn failed(e: &io::Error) -> Found {
    match e.raw_os_error() {
        Some(libc::EFAULT) => Found::Failed(libc::EFAULT),
        Some(libc::ENAMETOOLONG) => Found::Failed(libc::ENAMETOOLONG),
        _ => Found::Hidden,
    }
}

/// Where a held file is, by the kernel's name for it. It has none for one that
/// is deeper than `PATH_MAX`, and a program can go there step by step: then a
/// directory is the next one above it that has a name, and `...` for the rest.
fn place(file: &File) -> Found {
    let mut above: Option<File> = None;
    loop {
        let at = above.as_ref().unwrap_or(file);
        match descriptor(std::process::id(), at.as_raw_fd()) {
            Found::Failed(libc::ENAMETOOLONG) => match open_in(at, "..".as_ref(), 0) {
                Ok(up) => above = Some(up),
                Err(_) => return Found::Hidden,
            },
            Found::Failed(_) => return Found::Hidden,
            Found::At(p) if above.is_some() => return Found::At(p.join("...")),
            found => return found,
        }
    }
}

/// Where a path leads the task that gave it.
pub type Way = Result<Found, End>;

/// The kernel ends a call by itself, before any sandbox is asked: there is no
/// way to its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct End {
    pub errno: i32,
    /// Where the file would be: as far as the way goes, and by the text of the
    /// path from there.
    pub path: PathBuf,
}

/// Where `path` leads the task `tid`, which gave it with the descriptor `dir`.
/// `last`: whether a link that the path ends in is followed.
pub fn walk(tid: u32, dir: i32, path: &Path, last: bool) -> Way {
    match begin(tid, dir, path) {
        Ok(start) => follow(tid, start, path, last).map(|(found, _)| found),
        Err(Found::Failed(errno)) => {
            let path = path.to_path_buf();
            Err(End { errno, path })
        }
        Err(found) => Ok(found),
    }
}

/// Where the name `path` is, which a call makes, removes or gives to a file.
/// The kernel does not follow a link that such a path ends in, also not with a
/// slash behind it, and ends the call where that is on no directory, or where
/// `.` or `..` is the name.
fn walk_to_name(tid: u32, dir: i32, path: &Path) -> Way {
    let end = |errno| {
        let path = path.to_path_buf();
        Err(End { errno, path })
    };
    let text = path.as_os_str().as_bytes();
    let slashes = text.iter().rev().take_while(|b| **b == b'/').count();
    let bare = &text[..text.len() - slashes];
    if [&b""[..], b".", b".."].contains(&bare.rsplit(|b| *b == b'/').next().unwrap_or_default()) {
        return end(libc::EINVAL);
    }
    let start = match begin(tid, dir, path) {
        Ok(start) => start,
        Err(Found::Failed(errno)) => return end(errno),
        Err(found) => return Ok(found),
    };
    let (found, file) = follow(tid, start, Path::new(OsStr::from_bytes(bare)), false)?;
    let is_dir = |f: File| f.metadata().is_ok_and(|m| m.is_dir());
    if slashes > 0 && matches!(found, Found::At(_)) && !file.is_some_and(is_dir) {
        return end(libc::ENOTDIR);
    }
    Ok(found)
}

/// The same as [`walk`] for a path that the kernel follows as `resolve` says
/// (`openat2`). `None`: it does not follow it to the end, for a link or for a way out of
/// `dir`, so nobody refused anything.
fn walk_as_told(tid: u32, dir: i32, path: &Path, last: bool, resolve: u64) -> Option<Way> {
    let Ok(start) = behind(tid, dir) else {
        // An absolute path needs no `dir`.
        return Some(walk(tid, dir, path, last));
    };
    let flags = if last { 0 } else { libc::O_NOFOLLOW };
    let told = open_as_told(&start, path.as_os_str(), flags, resolve);
    // The names in /proc that are this process's own here, and not the task's,
    // make no difference to these two: a way through them ends in either.
    let inside = libc::RESOLVE_BENEATH | libc::RESOLVE_IN_ROOT;
    match told.as_ref().map_err(io::Error::raw_os_error) {
        Err(Some(libc::ELOOP)) => None,
        Err(Some(libc::EXDEV)) if resolve & inside != 0 => None,
        // `/` is `dir` in such a path.
        Err(_) if resolve & libc::RESOLVE_IN_ROOT != 0 => None,
        Ok(file) if resolve & libc::RESOLVE_IN_ROOT != 0 => Some(Ok(place(file))),
        _ => Some(walk(tid, dir, path, last)),
    }
}

/// Follows `path` from the directory `start` the way the kernel does it for
/// the task `tid`, and holds what it finds: link by link, since a link may lead
/// to `/proc/self`, and that is the program and not this process, or to an open
/// file, which is not a path to look up. From one directory that is held to the
/// next and not by a text that grows: the way there may be longer than a path
/// can be, or start in a directory that was removed.
fn follow(tid: u32, start: File, path: &Path, last: bool) -> Result<(Found, Option<File>), End> {
    let names = |p: &OsStr| -> Vec<OsString> {
        let parts = p.as_bytes().split(|b| *b == b'/');
        let parts = parts.filter(|n| !n.is_empty() && *n != b".");
        parts.rev().map(|n| OsStr::from_bytes(n).into()).collect()
    };
    // With a slash behind it, a name is a directory's: also that of a link, which
    // is then followed. A plain file will not do.
    let is_dirs = |p: &OsStr| p.as_bytes().ends_with(b"/") || p.as_bytes().ends_with(b"/.");
    const HIDDEN: Result<(Found, Option<File>), End> = Ok((Found::Hidden, None));
    let mut dirs = is_dirs(path.as_os_str());
    let last = last || dirs;
    let mut at = start;
    let mut left = names(path.as_os_str());
    // What an error says that came up at `name` in `at`, with `left` to go.
    let ends = |at: &File, name: &OsStr, left: &[OsString], errno: Option<i32>| {
        let own = [
            libc::ENOENT,
            libc::ENOTDIR,
            libc::ELOOP,
            libc::ENAMETOOLONG,
            libc::EACCES,
        ];
        // Any other is this process's trouble, and not the program's.
        let Some(errno) = errno.filter(|e| own.contains(e)) else {
            return HIDDEN;
        };
        let to = match place(at) {
            Found::At(mut to) => {
                to.push(name);
                to.extend(left.iter().rev());
                to
            }
            _ => path.to_path_buf(),
        };
        let path = super::policy::plain(&to);
        Err(End { errno, path })
    };
    let mut links = 0;
    let mut straight = true;
    loop {
        // Most paths have no link on their way: the kernel goes it at once.
        if std::mem::replace(&mut straight, false) && !left.is_empty() {
            let mut rest: Vec<&OsStr> = left.iter().map(|n| &**n).collect();
            rest.reverse();
            let flags = if last { 0 } else { libc::O_NOFOLLOW };
            let flags = flags | if dirs { libc::O_DIRECTORY } else { 0 };
            match open_straight(&at, &rest.join("/".as_ref()), flags) {
                Ok(file) => match place(&file) {
                    Found::Hidden => {}
                    found => return Ok((found, Some(file))),
                },
                // No link either (that is another error), so nothing. Half of
                // what a compiler opens is not there, and most of that in a
                // directory that is.
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) && rest.len() > 1 => {
                    let name = rest.pop().unwrap_or_default();
                    if let Ok(dir) = open_straight(&at, &rest.join("/".as_ref()), 0) {
                        if let Found::At(p) = place(&dir) {
                            return Ok((Found::New(p.join(name)), Some(dir)));
                        }
                    }
                }
                Err(_) => {}
            }
        }
        let Some(name) = left.pop() else {
            return Ok((place(&at), Some(at)));
        };
        let next = match open_in(&at, &name, libc::O_NOFOLLOW) {
            Ok(next) => next,
            Err(e) => {
                let is_new = e.raw_os_error() == Some(libc::ENOENT) && left.is_empty();
                return match place(&at) {
                    Found::At(p) if is_new => Ok((Found::New(p.join(name)), Some(at))),
                    _ => ends(&at, &name, &left, e.raw_os_error()),
                };
            }
        };
        let Ok(is) = next.metadata() else {
            return HIDDEN;
        };
        if !is.is_symlink() || (left.is_empty() && !last) {
            if !left.is_empty() || is.is_dir() {
                at = next;
                continue;
            }
            if dirs {
                return ends(&at, &name, &left, Some(libc::ENOTDIR));
            }
            // A file has no way up from it: its directory does.
            let found = match (place(&next), place(&at)) {
                (Found::Hidden, Found::At(p)) => Found::At(p.join(name)),
                (found, _) => found,
            };
            return Ok((found, Some(next)));
        }
        // The kernel stops after as many.
        links += 1;
        if links > 40 {
            return ends(&at, &name, &left, Some(libc::ELOOP));
        }
        straight = true;
        let (proc, top) = process_files(&at);
        if top && (name == "self" || name == "thread-self") {
            let Some(leader) = tgid(tid) else {
                return HIDDEN;
            };
            if name == "thread-self" {
                left.extend([tid.to_string().into(), "task".into()]);
            }
            left.push(leader.to_string().into());
            continue;
        }
        if proc && !top {
            // The kernel goes to the file itself, whatever the link's text is.
            let flags = if dirs { libc::O_DIRECTORY } else { 0 };
            match open_in(&at, &name, if left.is_empty() { flags } else { 0 }) {
                Ok(file) if left.is_empty() => return Ok((place(&file), Some(file))),
                Ok(file) => at = file,
                Err(e) => return ends(&at, &name, &left, e.raw_os_error()),
            }
            continue;
        }
        let Ok(to) = text_of(&next) else {
            return HIDDEN;
        };
        if to.is_absolute() {
            let Ok(root) = root() else { return HIDDEN };
            at = root;
        }
        dirs |= left.is_empty() && is_dirs(to.as_os_str());
        left.extend(names(to.as_os_str()));
    }
}

/// Whether the directory `dir` is of a file system like `/proc`, and whether
/// it is the top of one.
fn process_files(dir: &File) -> (bool, bool) {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: all zeroes is a valid statfs, which the kernel fills in.
    let proc = unsafe {
        let mut s: libc::statfs = std::mem::zeroed();
        libc::fstatfs(dir.as_raw_fd(), &mut s) == 0 && s.f_type as i64 == 0x9fa0
    };
    let root = proc && dir.metadata().is_ok_and(|m| m.ino() == 1);
    (proc, root)
}

fn status_field(pid: u32, field: &str) -> Option<u32> {
    // Its name is in there, which can be any bytes.
    let status = std::fs::read(format!("/proc/{pid}/status")).ok()?;
    String::from_utf8_lossy(&status)
        .lines()
        .find_map(|l| l.strip_prefix(field))
        .and_then(|v| v.trim().parse().ok())
}

/// The process of a thread.
pub fn tgid(tid: u32) -> Option<u32> {
    status_field(tid, "Tgid:")
}

pub fn parent_of(pid: u32) -> Option<u32> {
    status_field(pid, "PPid:")
}

fn read_string(pid: u32, at: u64) -> io::Result<PathBuf> {
    let mut out = Vec::new();
    let mut at = at;
    while out.len() < libc::PATH_MAX as usize {
        // Up to the end of the page: the next one may not be there.
        let n = 4096 - (at as usize % 4096);
        let chunk = read_memory(pid, at, n)?;
        let end = chunk.iter().position(|b| *b == 0);
        out.extend_from_slice(&chunk[..end.unwrap_or(chunk.len())]);
        // With the zero, as the kernel counts.
        if end.is_some() && out.len() < libc::PATH_MAX as usize {
            return Ok(PathBuf::from(OsString::from_vec(out)));
        }
        at += chunk.len() as u64;
    }
    Err(error(libc::ENAMETOOLONG))
}

/// Up to `len` bytes of the task's memory at `at` (all of them, or up to
/// where its memory ends).
fn read_memory(pid: u32, at: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    let local = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: len,
    };
    let remote = libc::iovec {
        iov_base: at as usize as *mut libc::c_void,
        iov_len: len,
    };
    // SAFETY: `local` describes `buf`; the kernel checks the remote side.
    let n = unsafe { libc::process_vm_readv(pid as i32, &local, 1, &remote, 1, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n == 0 && len > 0 {
        return Err(error(libc::EFAULT));
    }
    buf.truncate(n as usize);
    Ok(buf)
}

/// Writes `bytes` into the task's memory at `at`: what a call gives back.
fn write_memory(pid: u32, at: u64, bytes: &[u8]) -> io::Result<()> {
    let local = libc::iovec {
        iov_base: bytes.as_ptr() as *mut libc::c_void,
        iov_len: bytes.len(),
    };
    let remote = libc::iovec {
        iov_base: at as usize as *mut libc::c_void,
        iov_len: bytes.len(),
    };
    // SAFETY: `local` describes `bytes`, which is only read; the kernel
    // checks the remote side.
    let n = unsafe { libc::process_vm_writev(pid as i32, &local, 1, &remote, 1, 0) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n as usize != bytes.len() {
        return Err(error(libc::EFAULT));
    }
    Ok(())
}

fn address(raw: &[u8]) -> Address {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    if raw.len() < 2 {
        return Address::Other(0);
    }
    let family = i32::from(u16::from_ne_bytes([raw[0], raw[1]]));
    let port = |r: &[u8]| u16::from_be_bytes([r[2], r[3]]);
    match family {
        libc::AF_INET if raw.len() >= 8 => {
            let ip = Ipv4Addr::new(raw[4], raw[5], raw[6], raw[7]);
            Address::Ip(SocketAddr::from((ip, port(raw))))
        }
        libc::AF_INET6 if raw.len() >= 24 => {
            let mut b = [0u8; 16];
            b.copy_from_slice(&raw[8..24]);
            Address::Ip(SocketAddr::from((Ipv6Addr::from(b), port(raw))))
        }
        libc::AF_UNIX if raw.len() > 3 && raw[2] == 0 => {
            Address::Abstract(String::from_utf8_lossy(&raw[3..]).into_owned())
        }
        libc::AF_UNIX => {
            let name: Vec<u8> = raw[2..].iter().copied().take_while(|b| *b != 0).collect();
            Address::Unix(PathBuf::from(OsString::from_vec(name)))
        }
        f => Address::Other(f),
    }
}

/// The shared libraries whose code is on the stack of the task `tid`,
/// innermost first, each once: a word on the stack that points into a
/// library's code is taken for a return address, so an old value can add a
/// name. The task must be waiting in a call.
pub fn libraries_on_stack(tid: u32) -> Vec<PathBuf> {
    // The paths in it can be any bytes.
    let read = |f: &str| {
        let text = std::fs::read(format!("/proc/{tid}/{f}")).unwrap_or_default();
        String::from_utf8_lossy(&text).into_owned()
    };
    // "nr a0 a1 a2 a3 a4 a5 sp pc"
    let call = read("syscall");
    let Some(sp) = call
        .split_whitespace()
        .rev()
        .nth(1)
        .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
    else {
        return Vec::new();
    };
    let mut code: Vec<(u64, u64, PathBuf)> = Vec::new();
    let mut end = sp;
    for l in read("maps").lines() {
        let mut w = l.splitn(6, ' ');
        let (Some(range), Some(perms)) = (w.next(), w.next()) else {
            continue;
        };
        let path = w.nth(3).unwrap_or("").trim_start();
        let hex = |s: &str| u64::from_str_radix(s, 16).unwrap_or(0);
        let Some((from, to)) = range.split_once('-').map(|(a, b)| (hex(a), hex(b))) else {
            continue;
        };
        if (from..to).contains(&sp) {
            end = to;
        }
        if perms.contains('x') && path.ends_with(".so") {
            code.push((from, to, PathBuf::from(path)));
        }
    }
    let mut out: Vec<PathBuf> = Vec::new();
    let len = (end - sp).min(1 << 20) as usize;
    for w in read_memory(tid, sp, len)
        .unwrap_or_default()
        .chunks_exact(8)
    {
        let v = u64::from_ne_bytes(w.try_into().expect("eight bytes"));
        if let Some((_, _, p)) = code.iter().find(|(a, b, _)| (*a..*b).contains(&v)) {
            if !out.contains(p) {
                out.push(p.clone());
            }
        }
    }
    out
}

// ------------------------------------------------------------ small things

fn error(errno: i32) -> io::Error {
    io::Error::from_raw_os_error(errno)
}

fn check(r: i32) -> io::Result<i32> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

fn owned(fd: i32) -> io::Result<OwnedFd> {
    let fd = check(fd)?;
    // SAFETY: the kernel just returned this descriptor, and nothing else
    // has it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn cstring(s: &OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes()).map_err(io::Error::other)
}

fn pair(r: i32, fds: [i32; 2]) -> io::Result<(OwnedFd, OwnedFd)> {
    check(r)?;
    Ok((owned(fds[0])?, owned(fds[1])?))
}

fn socketpair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    // SAFETY: `fds` has room for the two descriptors.
    let r = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    pair(r, fds)
}

fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    // SAFETY: `fds` has room for the two descriptors.
    let r = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    pair(r, fds)
}

/// Room for one descriptor in a control message, aligned as it must be.
#[repr(align(8))]
struct Control([u8; 64]);

/// Sends a zero byte, and `fd` with it.
fn send_fd(to: &OwnedFd, fd: &OwnedFd) -> io::Result<()> {
    let mut byte = 0u8;
    let mut iov = libc::iovec {
        iov_base: (&mut byte as *mut u8).cast(),
        iov_len: 1,
    };
    let mut control = Control([0; 64]);
    // SAFETY: all zeroes is a valid empty msghdr.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.0.as_mut_ptr().cast();
    // SAFETY: the control buffer has room for a header and one descriptor,
    // and is aligned for the header.
    unsafe {
        msg.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
        libc::CMSG_DATA(c)
            .cast::<RawFd>()
            .write_unaligned(fd.as_raw_fd());
    }
    // SAFETY: `msg` points at buffers alive for the call.
    check(unsafe { libc::sendmsg(to.as_raw_fd(), &msg, 0) } as i32).map(|_| ())
}

/// The other side: the listener, or why the sandbox could not be entered.
fn receive_fd(from: &OwnedFd) -> io::Result<OwnedFd> {
    let mut data = [0u8; 5];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr().cast(),
        iov_len: data.len(),
    };
    let mut control = Control([0; 64]);
    // SAFETY: all zeroes is a valid empty msghdr.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.0.as_mut_ptr().cast();
    msg.msg_controllen = control.0.len() as _;
    // SAFETY: `msg` points at buffers alive for the call.
    let n =
        check(unsafe { libc::recvmsg(from.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) } as i32)?;
    match (n, data[0]) {
        (0, _) => Err(io::Error::other("the program ended before it started")),
        (_, 0) => {
            // SAFETY: the kernel filled in the control buffer; a header, if
            // there is one, lies inside it. What SCM_RIGHTS brings is the one
            // descriptor of `send_fd`, new in this process: nothing else has it.
            unsafe {
                let c = libc::CMSG_FIRSTHDR(&msg);
                if c.is_null() || (*c).cmsg_type != libc::SCM_RIGHTS {
                    return Err(io::Error::other("the listener did not arrive"));
                }
                let fd = libc::CMSG_DATA(c).cast::<RawFd>().read_unaligned();
                Ok(OwnedFd::from_raw_fd(fd))
            }
        }
        _ => {
            let e = i32::from_ne_bytes([data[1], data[2], data[3], data[4]]);
            Err(error(e))
        }
    }
}

/// Ends this process the way the program ended, so cargo reports it as is.
pub fn end_like(exit: Exit) -> i32 {
    match exit {
        Exit::Code(c) => c,
        Exit::Signal(s) => {
            // SAFETY: restores the default action, lets the signal through
            // (one that keeps a build blocks them all) and signals this
            // process. The set is this frame's.
            unsafe {
                libc::signal(s, libc::SIG_DFL);
                let mut this: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut this);
                libc::sigaddset(&mut this, s);
                libc::sigprocmask(libc::SIG_UNBLOCK, &this, std::ptr::null_mut());
                libc::raise(s);
            }
            128 + s
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program can call itself anything, and is found all the same.
    #[test]
    fn a_process_is_known_whatever_its_name_is() {
        let named = || {
            // SAFETY: a name that ends in a zero, alive for the call, for
            // this thread; and a call without arguments.
            let tid = unsafe {
                libc::prctl(libc::PR_SET_NAME, c"\xff) S 1 (\n".as_ptr());
                libc::gettid()
            };
            (tgid(tid as u32), parent_of(tid as u32), born(tid))
        };
        let (process, parent, (above, start)) = match std::thread::spawn(named).join().unwrap() {
            (process, parent, Some(born)) => (process, parent, born),
            unknown => panic!("{unknown:?}"),
        };
        let me = std::process::id();
        assert_eq!(process, Some(me));
        assert_eq!(parent, Some(std::os::unix::process::parent_id()));
        assert_eq!(parent, Some(above as u32));
        assert!(start >= born(me as i32).unwrap().1);
    }

    /// What `p` answers for the call `nr` with `args`.
    fn answer_of(p: &[Insn], arch: u32, nr: u32, args: [u64; 6]) -> u32 {
        let mut data = [0u8; 64];
        data[0..4].copy_from_slice(&nr.to_ne_bytes());
        data[4..8].copy_from_slice(&arch.to_ne_bytes());
        for (i, a) in args.iter().enumerate() {
            data[16 + 8 * i..24 + 8 * i].copy_from_slice(&a.to_ne_bytes());
        }
        let (mut acc, mut pc) = (0u32, 0usize);
        loop {
            let i = p[pc];
            pc += 1;
            let mut go = |yes: bool| pc += if yes { i.jt } else { i.jf } as usize;
            match i.code {
                LD => {
                    let k = i.k as usize;
                    acc = u32::from_ne_bytes(data[k..k + 4].try_into().unwrap());
                }
                AND => acc &= i.k,
                JEQ => go(acc == i.k),
                JGE => go(acc >= i.k),
                JSET => go(acc & i.k != 0),
                RET => return i.k,
                c => panic!("unexpected instruction {c:#x}"),
            }
        }
    }

    const DENIED: u32 = RET_ERRNO | libc::EPERM as u32;

    const ALL: [(Layer, Machine, u32); 4] = [
        (Layer::Outer, Machine::X86_64, RET_TRACE),
        (Layer::Outer, Machine::Arm64, RET_TRACE),
        (Layer::Inner, Machine::X86_64, RET_NOTIFY),
        (Layer::Inner, Machine::Arm64, RET_NOTIFY),
    ];

    /// What the filter of `layer` answers on `machine` for a call by name.
    fn asks(layer: Layer, machine: Machine) -> impl Fn(&str, &[i32]) -> u32 {
        let (p, rows) = (program(layer, machine), machine.calls());
        move |name, args| {
            let mut six = [0u64; 6];
            for (to, from) in six.iter_mut().zip(args) {
                *to = *from as u32 as u64;
            }
            let row = rows.iter().find(|r| r.name == name).expect(name);
            answer_of(&p, machine.audit(), row.number, six)
        }
    }

    /// What people see instead of an error's number.
    #[test]
    fn why_there_is_no_sandbox_is_said_in_words() {
        for e in [libc::EPERM, libc::EACCES] {
            let said = no_landlock(e);
            assert!(said.contains("seccomp profile of a container"), "{said}");
        }
        assert!(no_landlock(libc::ENOSYS).contains("or a container hides it"));
        assert!(no_landlock(libc::EOPNOTSUPP).contains("lsm= list"));
        assert!(no_sandbox(libc::EPERM).contains("seccomp profile of a container"));
        assert!(no_sandbox(libc::EBUSY).contains("answers system calls itself"));
        assert!(no_sandbox(libc::E2BIG).contains("so many sandboxes"));
    }

    /// The first Landlock refuses what every compiler run does.
    #[test]
    fn a_landlock_that_lets_no_file_move_will_not_do() {
        assert!(usable(1).unwrap_err().contains("Linux 5.19"));
        for abi in [2, 3, 7, 100] {
            assert_eq!(usable(abi), Ok(()));
            assert_eq!(handled_fs(abi) & FS_REFER, FS_REFER);
        }
    }

    #[test]
    fn every_way_to_a_socket_is_closed_in_each_layer() {
        for (layer, machine, refused) in ALL {
            let a = asks(layer, machine);
            use libc::*;
            for (family, kind, want) in [
                (AF_INET, SOCK_STREAM, refused),
                (AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, refused),
                (AF_INET6, SOCK_STREAM | SOCK_NONBLOCK, refused),
                (AF_INET, SOCK_RAW, refused),
                (AF_NETLINK, SOCK_RAW, refused),
                (AF_PACKET, SOCK_RAW, refused),
                (AF_VSOCK, SOCK_STREAM, refused),
                (AF_TIPC, SOCK_SEQPACKET, refused),
                (AF_TIPC, SOCK_DGRAM, refused),
                (AF_UNIX, SOCK_DGRAM, refused),
                // To this family another name for SOCK_DGRAM.
                (AF_UNIX, SOCK_RAW, refused),
                (AF_UNIX, SOCK_RAW | SOCK_CLOEXEC | SOCK_NONBLOCK, refused),
                (AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, RET_ALLOW),
                (AF_UNIX, SOCK_SEQPACKET, RET_ALLOW),
                (AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, RET_ALLOW),
            ] {
                for call in ["socket", "socketpair"] {
                    let got = a(call, &[family, kind]);
                    assert_eq!(got, want, "{layer:?} {call}({family}, {kind})");
                }
            }
            assert_eq!(a("connect", &[]), refused);
            assert_eq!(a("bind", &[]), refused);
            assert_eq!(a("memfd_create", &[]), refused);
            assert_eq!(a("io_uring_setup", &[]), DENIED);
            assert_eq!(a("clone", &[SIGCHLD | CLONE_NEWUSER]), DENIED);
            // What it leaves can make no more once nobody answers.
            let born = match layer {
                Layer::Outer => RET_ALLOW,
                Layer::Inner => RET_NOTIFY,
            };
            assert_eq!(a("clone", &[SIGCHLD | CLONE_VM | CLONE_VFORK]), born);
            // 32-bit calls, whose numbers mean something else.
            let p = program(layer, machine);
            assert_eq!(answer_of(&p, 0x4000_0003, 5, [0; 6]), refused);
            if machine == Machine::X86_64 {
                assert_eq!([a("fork", &[]), a("vfork", &[])], [born; 2]);
                let x32 = answer_of(&p, machine.audit(), 0x4000_0000 + 41, [0; 6]);
                assert_eq!(x32, DENIED);
            }
        }
    }

    /// The filter is the lists: each call that they name gets their answer,
    /// and a number that they do not name is not let through.
    #[test]
    fn every_call_gets_what_the_lists_say() {
        let absent = RET_ERRNO | libc::ENOSYS as u32;
        for (layer, machine, asked) in ALL {
            let looked_at = match layer {
                Layer::Outer => RET_ALLOW,
                Layer::Inner => RET_NOTIFY,
            };
            let (p, rows) = (program(layer, machine), machine.calls());
            let answer = |nr: u32| answer_of(&p, machine.audit(), nr, [0; 6]);
            for nr in 0..1000 {
                let got = answer(nr);
                let Ok(i) = rows.binary_search_by_key(&nr, |r| r.number) else {
                    assert_eq!(got, asked, "{layer:?} {machine:?} {nr}");
                    continue;
                };
                let want = match rows[i].decision {
                    Decision::Pass => RET_ALLOW,
                    Decision::Never => DENIED,
                    Decision::Absent => absent,
                    Decision::Judged => looked_at,
                    Decision::ByCode => continue,
                };
                assert_eq!(got, want, "{layer:?} {machine:?} {}", rows[i].name);
            }
            // What a tracer leaves of a call that it skipped is -1.
            assert_ne!(answer(u32::MAX), RET_ALLOW);
            assert_ne!(answer(0x3fff_ffff), RET_ALLOW);
            let a = asks(layer, machine);
            assert_eq!(a("openat", &[]), looked_at);
            assert_eq!(a("execve", &[]), looked_at);
            assert_eq!(a("mkdirat", &[]), looked_at);
            assert_eq!(a("renameat2", &[]), looked_at);
            let peek = if layer == Layer::Outer {
                RET_ALLOW
            } else {
                DENIED
            };
            assert_eq!(a("process_vm_readv", &[]), peek);
            assert_eq!(a("process_vm_writev", &[]), peek);
        }
    }

    /// The calls that are judged by a number in their arguments.
    #[test]
    fn the_arguments_that_matter_are_looked_at() {
        for (layer, machine, asked) in ALL {
            let a = asks(layer, machine);
            let ioctl = |request: u32| a("ioctl", &[0, request as i32]);
            for r in calls::REQUESTS {
                assert_eq!(ioctl(*r), RET_ALLOW, "{r:#x}");
            }
            for r in calls::TYPING {
                assert_eq!(ioctl(*r), asked, "{r:#x}");
            }
            // SIOCGIFHWADDR and SIOCSIFFLAGS, which any socket takes,
            // FS_IOC_ENABLE_VERITY, BTRFS_IOC_SNAP_CREATE_V2.
            for r in [0x8927, 0x8914, 0x4080_6685, 0x5000_9417] {
                assert_eq!(ioctl(r), asked, "{r:#x}");
            }
            // The answers to a listener, from a wrapper, and what it does
            // for the program.
            let wrappers = match layer {
                Layer::Outer => RET_ALLOW,
                Layer::Inner => asked,
            };
            for r in LISTENING.map(|r| r as u32).iter().chain(calls::SET_FLAGS) {
                assert_eq!(ioctl(*r), wrappers, "{r:#x}");
            }

            assert_eq!(a("prctl", &[libc::PR_SET_DUMPABLE, 0]), DENIED);
            assert_eq!(a("prctl", &[libc::PR_SET_DUMPABLE, 1]), RET_ALLOW);
            assert_eq!(a("prctl", &[libc::PR_SET_NAME, 0]), RET_ALLOW);

            for name in PROCESS {
                assert_eq!(a(name, &[0, 7]), RET_ALLOW, "{name}");
                assert_eq!(a(name, &[77, 7]), asked, "{name}");
            }
            for (name, one) in PROCESS_OR_GROUP {
                let one = one as i32;
                assert_eq!(a(name, &[one, 0]), RET_ALLOW, "{name}");
                assert_eq!(a(name, &[one, 77]), asked, "{name}");
                // A group, a user: 0 is the program's own, with cargo in it.
                assert_eq!(a(name, &[one + 1, 0]), asked, "{name}");
                assert_eq!(a(name, &[one + 2, 0]), asked, "{name}");
            }
        }
    }

    /// The inner answer must win where both layers name a call, or refusals
    /// would go unreported: the kernel takes the smallest action.
    #[test]
    fn the_supervisor_is_asked_before_the_outer_layer_refuses() {
        let key = |a: u32| (a & 0xffff_0000) as i32;
        assert!(key(RET_NOTIFY) < key(RET_TRACE));
        assert!(key(RET_ERRNO) < key(RET_NOTIFY));
        assert!(key(RET_TRACE) < key(RET_ALLOW));
    }

    #[test]
    fn structures_have_the_kernels_sizes() {
        assert_eq!(size_of::<RulesetAttr>(), 24);
        assert_eq!(size_of::<PathBeneath>(), 12);
        assert_eq!(size_of::<Notif>(), 80);
        assert_eq!(size_of::<Response>(), 24);
        assert_eq!(size_of::<AddFd>(), 24);
    }

    /// A program whose memory giong may not read (Yama, a pointer that leads
    /// nowhere) is refused a connection all the same, and it is said.
    #[test]
    fn a_connection_to_an_unreadable_address_is_still_told() {
        let n = asked([3, 8, 16, 0, 0, 0]);
        let address = Address::Unreadable;
        assert_eq!(
            decode("connect", &n),
            Some(Call::Connect {
                address: address.clone()
            })
        );
        assert_eq!(decode("bind", &n), Some(Call::Bind { address }));
        assert_eq!(decode("openat", &n), None);
    }

    /// A call of this process with `args`.
    fn asked(args: [u64; 6]) -> Notif {
        Notif {
            pid: std::process::id(),
            arch: Machine::here().unwrap().audit(),
            args,
            ..Notif::default()
        }
    }

    #[test]
    fn a_call_about_names_is_told_with_each_of_them() {
        let (one, two) = (c"/giong-one", c"giong-two");
        let (one, two) = (one.as_ptr() as u64, two.as_ptr() as u64);
        let here = libc::AT_FDCWD as u64;
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let one_is = Found::New("/giong-one".into());
        let two_is = Found::New(cwd.join("giong-two"));
        use Naming::*;
        for (name, args, want) in [
            ("mkdir", vec![one], vec![(Directory, &one_is)]),
            ("mkdirat", vec![here, two], vec![(Directory, &two_is)]),
            ("mknodat", vec![here, two], vec![(Make, &two_is)]),
            ("symlink", vec![one, two], vec![(Make, &two_is)]),
            ("symlinkat", vec![one, here, two], vec![(Make, &two_is)]),
            ("rmdir", vec![one], vec![(Remove, &one_is)]),
            ("unlinkat", vec![here, two], vec![(Remove, &two_is)]),
            (
                "rename",
                vec![one, two],
                vec![(Rename, &one_is), (Put, &two_is)],
            ),
            (
                "renameat2",
                vec![here, two, here, one],
                vec![(Rename, &two_is), (Put, &one_is)],
            ),
            (
                "linkat",
                vec![here, one, here, two],
                vec![(Link, &one_is), (Make, &two_is)],
            ),
        ] {
            let mut all = [0; 6];
            all[..args.len()].copy_from_slice(&args);
            let names = want.into_iter().map(|(n, p)| (n, Ok(p.clone())));
            let names = names.collect();
            assert_eq!(
                decode(name, &asked(all)),
                Some(Call::Names { names }),
                "{name}"
            );
        }

        // What a link leads to gets the second name, or what a descriptor is
        // open on; without the flag for that there is no file without a name.
        let nothing = c"".as_ptr() as u64;
        let link = |from: u64, path: u64, flags: i32| {
            decode("linkat", &asked([from, path, here, two, flags as u64, 0]))
        };
        let told = |from: Found| {
            let names = vec![(Link, Ok(from)), (Make, Ok(two_is.clone()))];
            Some(Call::Names { names })
        };
        let (through, open) = (libc::AT_SYMLINK_FOLLOW, libc::AT_EMPTY_PATH);
        let a_link = c"/proc/self/cwd".as_ptr() as u64;
        let itself = format!("/proc/{}/cwd", std::process::id());
        assert_eq!(link(here, a_link, 0), told(Found::At(itself.into())));
        assert_eq!(link(here, a_link, through), told(Found::At(cwd.clone())));
        let held = File::open(&cwd).unwrap();
        let fd = held.as_raw_fd() as u64;
        assert_eq!(link(fd, nothing, open), told(Found::At(cwd.clone())));
        assert_eq!(link(fd, nothing, through), None);
        assert_eq!(decode("unlink", &asked([nothing, 0, 0, 0, 0, 0])), None);
        let run = |flags| decode("execveat", &asked([fd, nothing, 0, 0, flags as u64, 0]));
        let way = Ok(Found::At(cwd.clone()));
        assert_eq!(run(open), Some(Call::Exec { way }));
        assert_eq!(run(0), None);
        // The kernel takes no path that is longer than this, and a pointer
        // that leads nowhere in no call.
        let long = |n: usize| CString::new(vec![b'/'; n]).unwrap();
        let (fits, over) = (long(4095), long(4096));
        let mkdir = |p: u64| decode("mkdir", &asked([p, 0, 0, 0, 0, 0]));
        assert!(mkdir(fits.as_ptr() as u64).is_some());
        assert_eq!(mkdir(over.as_ptr() as u64), None);
        assert_eq!(mkdir(8), None);
    }

    /// A directory of the test's own, by its real path.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("giong-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("out")).unwrap();
            std::fs::create_dir_all(dir.join("home")).unwrap();
            std::fs::write(dir.join("out/mine"), "").unwrap();
            std::fs::write(dir.join("home/key"), "").unwrap();
            Scratch(std::fs::canonicalize(dir).unwrap())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Each judged call, by each of the ways to name a file that it has, on
    /// both machines: found where the kernel would find it, whatever the
    /// call is there for.
    #[test]
    fn every_judged_call_is_told_with_its_file() {
        let t = Scratch::new("judged");
        let key = t.0.join("home/key");
        let link = t.0.join("out/link");
        std::os::unix::fs::symlink(&key, &link).unwrap();
        let open = File::open(&key).unwrap();
        let dir = File::open(t.0.join("out")).unwrap();
        let text = |p: &str| CString::new(p).unwrap();
        let (absolute, relative) = (cstring(link.as_os_str()).unwrap(), text("link"));
        let empty = text("");
        let nofollow = libc::AT_SYMLINK_NOFOLLOW as u64;
        let of_descriptor = libc::AT_EMPTY_PATH as u64;
        for machine in [Machine::X86_64, Machine::Arm64] {
            for row in machine.calls() {
                let Some((what, place)) = calls::about(row.name) else {
                    continue;
                };
                let check = |fill: &dyn Fn(&mut [u64; 6]), file: Found| {
                    let mut args = [0; 6];
                    fill(&mut args);
                    let (did, found, _) = judged(row.name, &asked(args)).unwrap();
                    assert_eq!((did, found), (what, file), "{}", row.name);
                };
                let fd = |f: &File| f.as_raw_fd() as u64;
                match place {
                    calls::At::Open(i) => {
                        check(&|a| a[i] = fd(&open), Found::At(key.clone()));
                        check(&|a| a[i] = 9999, Found::Failed(libc::EBADF));
                    }
                    calls::At::Path(i) => {
                        check(&|a| a[i] = absolute.as_ptr() as u64, Found::At(key.clone()));
                        check(&|a| a[i] = 8, Found::Failed(libc::EFAULT));
                    }
                    calls::At::Link(i) => {
                        check(
                            &|a| a[i] = absolute.as_ptr() as u64,
                            Found::At(link.clone()),
                        );
                    }
                    calls::At::In(d, i, flags) => {
                        let at = |a: &mut [u64; 6], f: &File, p: &CString| {
                            a[d] = fd(f);
                            a[i] = p.as_ptr() as u64;
                        };
                        check(&|a| at(a, &dir, &relative), Found::At(key.clone()));
                        check(&|a| at(a, &dir, &absolute), Found::At(key.clone()));
                        check(&|a| at(a, &open, &empty), Found::Failed(libc::ENOENT));
                        // No path at all: the descriptor, for times only.
                        let none = if what == What::Times {
                            Found::At(key.clone())
                        } else {
                            Found::Failed(libc::EFAULT)
                        };
                        check(&|a| a[d] = fd(&open), none);
                        // Which there is not for the working directory.
                        check(
                            &|a| a[d] = libc::AT_FDCWD as u64,
                            Found::Failed(libc::EFAULT),
                        );
                        let Some(f) = flags else { continue };
                        check(
                            &|a| {
                                at(a, &dir, &relative);
                                a[f] = nofollow;
                            },
                            Found::At(link.clone()),
                        );
                        check(
                            &|a| {
                                at(a, &open, &empty);
                                a[f] = of_descriptor;
                            },
                            Found::At(key.clone()),
                        );
                        check(
                            &|a| {
                                a[d] = fd(&open);
                                a[f] = of_descriptor;
                            },
                            Found::At(key.clone()),
                        );
                    }
                }
            }
        }
        // chattr's requests are told as what they do.
        for r in calls::SET_FLAGS {
            let n = asked([open.as_raw_fd() as u64, u64::from(*r), 0, 0, 0, 0]);
            let (what, file, _) = judged("ioctl", &n).unwrap();
            assert_eq!((what, file), (What::Flags, Found::At(key.clone())));
        }
        let n = asked([open.as_raw_fd() as u64, 0x4080_6685, 0, 0, 0, 0]);
        assert!(judged("ioctl", &n).is_none());
    }

    /// A program that this process cannot wait for did not end well: nobody
    /// knows how it ended.
    #[test]
    fn a_program_whose_end_is_not_known_is_an_error() {
        // The child of a child, which never waits for it: it has ended and is
        // still there. It ends once its parent is `sleep`, as the shell might
        // wait for it.
        let script = "exec 3<&0; cat <&3 >/dev/null & echo $!; exec sleep 60 >&-";
        let mut parent = std::process::Command::new("sh")
            .args(["-c", script])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = String::new();
        let mut out = parent.stdout.take().unwrap();
        io::Read::read_to_string(&mut out, &mut said).unwrap();
        drop(parent.stdin.take());
        struct Nobody;
        impl Supervisor for Nobody {
            fn call(&mut self, _: u32, _: Call) -> Answer {
                unreachable!()
            }
            fn line(&mut self, _: Stream, line: Vec<u8>) -> Vec<u8> {
                line
            }
        }
        let (silent, _held) = pipe().unwrap();
        let pid = said.trim().parse().unwrap();
        let ended = run_loop(pid, &silent, &[], Vec::new(), &mut Nobody);
        parent.kill().unwrap();
        parent.wait().unwrap();
        assert_eq!(ended.unwrap_err().raw_os_error(), Some(libc::ECHILD));
    }

    /// A task that ends while its call is judged has been read by then: what it
    /// asked for is told as it was, and not as something that giong cannot find.
    #[test]
    fn a_call_is_read_before_its_task_can_be_another() {
        struct Told(Vec<Call>);
        impl Supervisor for Told {
            fn call(&mut self, _: u32, call: Call) -> Answer {
                self.0.push(call);
                Answer::Continue
            }
            fn line(&mut self, _: Stream, line: Vec<u8>) -> Vec<u8> {
                line
            }
        }
        let t = Scratch::new("ends");
        let rows = machine().unwrap().calls();
        let nobody = File::open("/dev/null").unwrap().into();
        for (name, path, to) in [
            ("openat", c"./mine", Found::At(t.0.join("out/mine"))),
            ("mkdirat", c"new", Found::New(t.0.join("out/new"))),
            ("execveat", c"mine", Found::At(t.0.join("out/mine"))),
        ] {
            let (tell, told) = std::sync::mpsc::channel();
            let (end, ends) = std::sync::mpsc::channel::<()>();
            let task = std::thread::spawn(move || {
                // SAFETY: gettid takes nothing and cannot fail.
                tell.send(unsafe { libc::syscall(libc::SYS_gettid) })
                    .unwrap();
                let _ = ends.recv();
            });
            let out = File::open(t.0.join("out")).unwrap();
            let mut n = asked([out.as_raw_fd() as u64, path.as_ptr() as u64, 0, 0, 0, 0]);
            n.pid = told.recv().unwrap() as u32;
            n.nr = rows.iter().find(|r| r.name == name).unwrap().number as i32;
            let last = std::cell::Cell::new(Some((task, end)));
            // It waits, and ends right after that was found out.
            let waits = || {
                let (task, end) = last.take().unwrap();
                drop(end);
                task.join().unwrap();
                Ok(())
            };
            let mut who = Told(Vec::new());
            answer_to(&nobody, &n, &rows, &mut who, &waits);
            let way = match who.0.pop() {
                Some(Call::Open { way, .. } | Call::Exec { way }) => way,
                Some(Call::Names { mut names }) => names.pop().unwrap().1,
                call => panic!("{name}: {call:?}"),
            };
            assert_eq!(way, Ok(to), "{name}");
        }
    }

    /// Nothing is judged, or done, for a task that waits for its answer no
    /// more: its number may be another's by now.
    #[test]
    fn a_task_that_waits_no_more_is_not_answered() {
        /// Sends the task that asks a signal, which ends its wait if it can, and
        /// lets its call go on.
        struct Interrupts(std::sync::mpsc::Receiver<i32>, usize, bool);
        impl Supervisor for Interrupts {
            fn call(&mut self, task: u32, _: Call) -> Answer {
                self.1 += 1;
                let me = std::process::id();
                // SAFETY: a signal with a handler to a thread of this process.
                let sent = unsafe { libc::syscall(libc::SYS_tgkill, me, task, libc::SIGURG) };
                assert_eq!(sent, 0);
                if self.2 {
                    assert_eq!(self.0.recv(), Ok(libc::EINTR));
                } else {
                    // Nothing is to happen: time enough for it to go wrong.
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Answer::Continue
            }
            fn line(&mut self, _: Stream, line: Vec<u8>) -> Vec<u8> {
                line
            }
        }
        extern "C" fn nothing(_: libc::c_int) {}
        // SAFETY: a handler that does nothing, without SA_RESTART, for a
        // signal that nothing else here takes.
        unsafe {
            let mut on: libc::sigaction = std::mem::zeroed();
            on.sa_sigaction = nothing as extern "C" fn(libc::c_int) as usize;
            assert_eq!(libc::sigaction(libc::SIGURG, &on, std::ptr::null_mut()), 0);
        }
        let t = Scratch::new("waits");
        let file = t.0.join("out/mine");
        let mode = || file.metadata().unwrap().permissions().mode() & 0o777;
        std::fs::set_permissions(&file, PermissionsExt::from_mode(0o600)).unwrap();
        let here = machine().unwrap();
        // Calls chmod in a thread of its own, answers that, and gives what was
        // asked and answered.
        let asks = |mode: u32, flags: libc::c_ulong| {
            let path = cstring(file.as_os_str()).unwrap();
            let (listener, listeners) = std::sync::mpsc::channel();
            let (end, ends) = std::sync::mpsc::channel();
            // The filter is that thread's alone.
            let asks = std::thread::spawn(move || {
                no_new_privs().unwrap();
                let l = install(&program(Layer::Inner, here), flags);
                if l.as_ref()
                    .is_err_and(|e| e.raw_os_error() == Some(libc::EBUSY))
                {
                    eprintln!("SKIP: {}", taken(l.unwrap_err()));
                    return;
                }
                listener.send(owned(l.unwrap()).unwrap()).unwrap();
                // SAFETY: `path` is NUL-terminated and alive for the call.
                let r = unsafe { libc::chmod(path.as_ptr(), mode) };
                let e = io::Error::last_os_error().raw_os_error().unwrap_or(0);
                end.send(if r == 0 { 0 } else { e }).unwrap();
            });
            let l = listeners.recv().ok()?;
            let mut who = Interrupts(ends, 0, flags == NEW_LISTENER);
            answer(&l, &here.calls(), &mut who);
            asks.join().unwrap();
            Some((l, who))
        };
        // The way a build is run, a signal does not come between: the call is
        // done, once.
        let Some((_, who)) = asks(0o644, LISTENER) else {
            return;
        };
        assert_eq!((who.1, who.0.recv(), mode()), (1, Ok(0), 0o644));
        std::fs::set_permissions(&file, PermissionsExt::from_mode(0o600)).unwrap();
        // One that is killed is as this one.
        let Some((l, mut who)) = asks(0o640, NEW_LISTENER) else {
            return;
        };
        assert_eq!((who.1, mode()), (1, 0o600));

        // One that ended before the first look at what it asked for.
        let path = cstring(file.as_os_str()).unwrap();
        for name in ["chmod", "fchmodat", "openat"] {
            let Some(row) = here.calls().into_iter().find(|r| r.name == name) else {
                continue; // arm64 has no chmod
            };
            let at = path.as_ptr() as u64;
            let mut n = asked(if name == "chmod" {
                [at, 0o640, 0, 0, 0, 0]
            } else {
                [0, at, 0o640, 0, 0, 0]
            });
            n.nr = row.number as i32;
            let ended = || Err(error(libc::ENOENT));
            answer_to(&l, &n, &here.calls(), &mut who, &ended);
        }
        assert_eq!((who.1, mode()), (1, 0o600));
    }

    /// Every judged call, made by the kernel on one file and by [`perform`]
    /// on another: the answers and what became of the files are the same.
    /// Those of the other machine are at least known here.
    #[test]
    fn what_is_judged_is_done_as_the_kernel_does_it() {
        use std::os::unix::fs::MetadataExt;
        let t = Scratch::new("perform");
        let here = Machine::here().unwrap();
        let (a, b) = (t.0.join("out/mine"), t.0.join("home/key"));
        for f in [&a, &b] {
            std::fs::write(f, "text").unwrap();
        }
        // The two files: the one the kernel is given, the one held here.
        let paths = [&a, &b].map(|p| cstring(p.as_os_str()).unwrap());
        let open = [&a, &b].map(|p| File::options().read(true).write(true).open(p).unwrap());
        // Two files are not changed at the same moment: one time for both.
        let long_ago = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        let one_time = || {
            let times = std::fs::FileTimes::new().set_modified(long_ago);
            for f in &open {
                f.set_times(times.set_accessed(long_ago)).unwrap();
            }
        };
        one_time();
        // Where calls put their answers, once for each file.
        let mut room = [[0u8; 256], [0u8; 256]];
        let to = [room[0].as_mut_ptr() as u64, room[1].as_mut_ptr() as u64];
        let at = |x: &[i64]| x.as_ptr() as u64;
        let name = |x: &std::ffi::CStr| x.as_ptr() as u64;
        let (own, none, long) = (
            c"user.own",
            c"user.none",
            CString::new([b'x'; 300]).unwrap(),
        );
        let then = [946_684_800i64, 7000, 981_173_106, 9000];
        let wrong = [1i64, -1, 1, 2_000_000_000];
        let omit = [5i64, libc::UTIME_OMIT, 6, 0];
        let value = b"value".as_ptr() as u64;
        // `struct xattr_args`, for a value to set and room to read one into.
        let set = [value as i64, 5];
        let create = [value as i64, 5 | 1 << 32];
        let get = to.map(|r| [r as i64, 256]);
        let (marks, xflags) = ([0x40i64], [0x80i64, 0, 0, 0]);
        // The arguments after those that name the file; `R`: where the
        // answer goes; `G`: the structure that says so.
        const R: u64 = u64::MAX - 100;
        const G: u64 = u64::MAX - 101;
        let tests: &[(&[&str], &[&[u64]])] = &[
            (
                &["chmod", "fchmod", "fchmodat", "fchmodat2"],
                &[&[0o604], &[0o4755], &[0o17_7777], &[0o644]],
            ),
            (
                &["chown", "fchown", "lchown", "fchownat"],
                &[
                    &[u64::MAX, u64::MAX],
                    &[a.metadata().unwrap().uid().into(), u64::MAX],
                ],
            ),
            (&["utime"], &[&[at(&then)], &[0], &[8]]),
            (
                &["utimes", "futimesat", "utimensat"],
                &[&[at(&then)], &[at(&wrong)], &[at(&omit)], &[0], &[8]],
            ),
            (
                &["setxattr", "lsetxattr", "fsetxattr"],
                &[
                    &[name(own), value, 5, 0],
                    &[name(own), value, 3, libc::XATTR_CREATE as u64],
                    &[name(none), value, 5, libc::XATTR_REPLACE as u64],
                    &[name(own), value, 1 << 20, 0],
                    &[name(&long), value, 5, 0],
                    &[name(own), 8, 5, 0],
                    &[8, value, 5, 0],
                ],
            ),
            (
                &["setxattrat"],
                &[
                    &[name(own), at(&set), 16],
                    &[name(own), at(&create), 16],
                    &[name(own), at(&set), 8],
                    &[name(own), 8, 16],
                ],
            ),
            (
                &["getxattr", "lgetxattr"],
                &[
                    &[name(own), R, 256],
                    &[name(own), 0, 0],
                    &[name(own), R, 2],
                    &[name(own), 8, 256],
                    &[name(none), R, 256],
                ],
            ),
            (
                &["getxattrat"],
                &[&[name(own), G, 16], &[name(own), at(&create), 16]],
            ),
            (
                &["listxattr", "llistxattr", "listxattrat"],
                &[&[R, 256], &[0, 0], &[R, 2], &[R, 1 << 20]],
            ),
            (
                &[
                    "removexattr",
                    "lremovexattr",
                    "fremovexattr",
                    "removexattrat",
                ],
                &[&[name(none)], &[name(own)], &[name(own)]],
            ),
            (&["truncate"], &[&[2], &[u64::MAX], &[10]]),
            (
                &["file_setattr"],
                &[&[at(&xflags), 24], &[at(&xflags), 8], &[8, 24]],
            ),
            (
                &["ioctl"],
                &[
                    &[calls::SET_FLAGS[0].into(), at(&marks)],
                    &[calls::SET_FLAGS[1].into(), at(&xflags)],
                    &[calls::SET_FLAGS[0].into(), 8],
                ],
            ),
        ];
        let mut done = vec!["ioctl"];
        for (names, cases) in tests {
            for name in *names {
                done.push(name);
                let place = calls::about(name).map_or(calls::At::Open(0), |(_, at)| at);
                // Read what the one before set, and leave it to the next.
                if name.starts_with("remove") {
                    for f in &paths {
                        // SAFETY: NUL-terminated strings and a value of the
                        // length that is said.
                        unsafe {
                            libc::setxattr(f.as_ptr(), own.as_ptr(), b"1".as_ptr().cast(), 1, 0)
                        };
                    }
                }
                for case in *cases {
                    let args = [0, 1].map(|i| {
                        let mut six = [0u64; 6];
                        let mut rest = case.iter();
                        let taken = match place {
                            calls::At::Open(f) => {
                                six[f] = open[i].as_raw_fd() as u64;
                                vec![f]
                            }
                            calls::At::Path(p) | calls::At::Link(p) => {
                                six[p] = paths[i].as_ptr() as u64;
                                vec![p]
                            }
                            calls::At::In(d, p, f) => {
                                six[d] = libc::AT_FDCWD as u64;
                                six[p] = paths[i].as_ptr() as u64;
                                [d, p].into_iter().chain(f).collect()
                            }
                        };
                        for k in (0..6).filter(|k| !taken.contains(k)) {
                            six[k] = match rest.next() {
                                Some(&R) => to[i],
                                Some(&G) => at(&get[i]),
                                Some(v) => *v,
                                None => 0,
                            };
                        }
                        six
                    });
                    let x = args[1];
                    let (_, file, held) = judged(name, &asked(x)).unwrap();
                    assert_eq!(file, Found::At(b.clone()), "{name}");
                    let ours = perform(name, std::process::id(), &x, &held.unwrap(), &|| Ok(()));
                    let ours = ours.map_err(|e| e.raw_os_error().unwrap());
                    let rows = here.calls();
                    let Some(row) = rows.iter().find(|r| r.name == *name) else {
                        continue;
                    };
                    let k = args[0];
                    // SAFETY: the arguments are of this test, and lead to
                    // memory that is there for the call or to none.
                    let r = unsafe {
                        libc::syscall(row.number as _, k[0], k[1], k[2], k[3], k[4], k[5])
                    };
                    let kernels = match io::Error::last_os_error().raw_os_error() {
                        _ if r >= 0 => Ok(r as i64),
                        // Newer than this kernel.
                        Some(libc::ENOSYS) => continue,
                        e => Err(e.unwrap()),
                    };
                    assert_eq!(ours, kernels, "{name} {case:x?}");
                    let is = [&a, &b].map(|p| {
                        let m = p.metadata().unwrap();
                        let times = [m.mtime(), m.mtime_nsec(), m.atime(), m.atime_nsec()];
                        (m.mode(), m.uid(), m.gid(), m.len(), times)
                    });
                    // Without a time, and with a new length, it is now.
                    if *name == "truncate" || *case == [0] {
                        assert_eq!((is[0].0, is[0].3), (is[1].0, is[1].3), "{name}");
                        let apart = is[0].4[0].abs_diff(is[1].4[0]);
                        assert!(apart < 60, "{name}: {is:?}");
                        one_time();
                    } else {
                        assert_eq!(is[0], is[1], "{name} {case:x?}");
                    }
                }
            }
        }
        assert_eq!(room[0], room[1]);
        for machine in [Machine::X86_64, Machine::Arm64] {
            for r in machine.calls() {
                let tested = done.contains(&r.name);
                assert_eq!(
                    tested,
                    calls::about(r.name).is_some() || r.name == "ioctl",
                    "{}",
                    r.name
                );
            }
        }
    }

    #[test]
    fn a_process_and_an_unknown_number_are_told() {
        let one = asked([77, 7, 0, 0, 0, 0]);
        let told = |id, limits| Some(Call::Process { id, limits });
        for name in PROCESS {
            let want = told(Some(77), name == "prlimit64");
            assert_eq!(decode(name, &one), want, "{name}");
        }
        for (name, which) in PROCESS_OR_GROUP {
            let of = |kind: u32| decode(name, &asked([u64::from(kind), 77, 0, 0, 0, 0]));
            assert_eq!(of(which), told(Some(77), false), "{name}");
            assert_eq!(of(which + 1), told(None, false), "{name}");
        }
        for machine in [Machine::X86_64, Machine::Arm64] {
            let rows = machine.calls();
            assert_eq!(name_of(&rows, 452), "fchmodat2");
            for nr in [470, 9999, -1] {
                assert_eq!(name_of(&rows, nr), "", "{nr}");
            }
        }
        let n = Notif {
            nr: 470,
            ..asked([0; 6])
        };
        assert_eq!(decode("", &n), Some(Call::Unknown { number: 470 }));
        let n = Notif {
            nr: 5,
            arch: 0x4000_0003,
            ..asked([0; 6])
        };
        assert_eq!(decode("", &n), Some(Call::Foreign));
    }

    /// A link leads the program that made the call, not the one that looks:
    /// `/proc/self` in it, and the names of open files.
    #[test]
    fn a_path_is_followed_as_the_task_would() {
        let t = Scratch::new("walk");
        let at = |p: &str| t.0.join(p);
        // Its descriptor 0 is the key, and this process has another one.
        let mut task = std::process::Command::new("sleep")
            .arg("60")
            .current_dir(at("home"))
            .stdin(File::open(at("home/key")).unwrap())
            .spawn()
            .unwrap();
        for (link, to) in [
            ("own", "mine"),
            ("away", "../home/key"),
            ("dir", "../home"),
            ("zero", "/proc/self/fd/0"),
            ("same", "zero"),
            ("thread", "/proc/thread-self/fd/0"),
            ("table", "/dev/fd"),
            ("cwd", "/proc/self/cwd"),
            ("root", "/proc/self/root"),
            ("round", "round"),
        ] {
            std::os::unix::fs::symlink(to, at("out").join(link)).unwrap();
        }
        let id = task.id();
        let walked = |p: &str, last: bool| {
            let from = if p.starts_with('/') {
                "/".into()
            } else {
                at("out")
            };
            match follow(id, File::open(from).unwrap(), Path::new(p), last) {
                Ok((found, _)) => found,
                Err(end) => Found::Failed(end.errno),
            }
        };
        let found = |p: &str| walked(p, true);
        let tests = [
            (found("mine"), Found::At(at("out/mine"))),
            (found("own"), Found::At(at("out/mine"))),
            (found("./dir/../out/own"), Found::At(at("out/mine"))),
            (found("away"), Found::At(at("home/key"))),
            (found("dir/key"), Found::At(at("home/key"))),
            (found("zero"), Found::At(at("home/key"))),
            (found("same"), Found::At(at("home/key"))),
            (found("thread"), Found::At(at("home/key"))),
            (found("table/0"), Found::At(at("home/key"))),
            (found("/dev/stdin"), Found::At(at("home/key"))),
            (found("/proc/self/fd/0"), Found::At(at("home/key"))),
            (found("/proc/../proc/self/fd/0"), Found::At(at("home/key"))),
            (found("cwd/key"), Found::At(at("home/key"))),
            (found("cwd/new"), Found::New(at("home/new"))),
            (found("root/etc"), Found::At("/etc".into())),
            (found("new"), Found::New(at("out/new"))),
            (found("new/file"), Found::Failed(libc::ENOENT)),
            (found("mine/file"), Found::Failed(libc::ENOTDIR)),
            (found("zero/file"), Found::Failed(libc::ENOTDIR)),
            (found("mine/"), Found::Failed(libc::ENOTDIR)),
            (found("zero/."), Found::Failed(libc::ENOTDIR)),
            (found("new/"), Found::New(at("out/new"))),
            (found("round"), Found::Failed(libc::ELOOP)),
            // The link itself, but for one with a slash behind it.
            (walked("away", false), Found::At(at("out/away"))),
            (walked("zero", false), Found::At(at("out/zero"))),
            (walked("dir/key", false), Found::At(at("home/key"))),
            (walked("dir/", false), Found::At(at("home"))),
            (walked("dir/.", false), Found::At(at("home"))),
        ];
        task.kill().unwrap();
        task.wait().unwrap();
        for (i, (got, want)) in tests.into_iter().enumerate() {
            assert_eq!(got, want, "{i}");
        }
    }

    /// `/proc/self` is the first thread's, also for a thread with a table of
    /// descriptors of its own; `/proc/thread-self` is that thread's.
    #[test]
    fn a_threads_own_names_are_told_from_its_process() {
        // SAFETY: gettid takes nothing and cannot fail.
        let of = || unsafe { libc::syscall(libc::SYS_gettid) } as u32;
        let tid = std::thread::spawn(move || {
            let tid = of();
            let me = std::process::id();
            assert_ne!(tid, me);
            let found = |p: &str| walk(tid, libc::AT_FDCWD, Path::new(p), true).unwrap();
            let is = |p: String| Found::At(p.into());
            assert_eq!(found("/proc/self"), is(format!("/proc/{me}")));
            assert_eq!(found("/proc/self/fd"), is(format!("/proc/{me}/fd")));
            assert_eq!(found("/dev/fd"), is(format!("/proc/{me}/fd")));
            let own = format!("/proc/{me}/task/{tid}");
            assert_eq!(found("/proc/thread-self"), is(own.clone()));
            assert_eq!(found("/proc/thread-self/fd"), is(own + "/fd"));
            assert_eq!(found("/proc/selfish"), Found::New("/proc/selfish".into()));
        });
        tid.join().unwrap();
    }

    /// A pipe is nobody else's; a file that was removed still says where it
    /// was; a name that says nothing is not taken for harmless.
    #[test]
    fn an_open_file_is_known_by_the_kernels_name() {
        let t = Scratch::new("named");
        let (r, _w) = pipe().unwrap();
        let me = std::process::id();
        assert_eq!(descriptor(me, r.as_raw_fd()), Found::Nameless);
        let gone = File::open(t.0.join("home/key")).unwrap();
        std::fs::remove_file(t.0.join("home/key")).unwrap();
        let name = t.0.join("home/key (deleted)");
        assert_eq!(descriptor(me, gone.as_raw_fd()), Found::At(name));
        assert_eq!(named("(unreachable)/x".into()), Found::Hidden);
        assert_eq!(named("mnt:[4026531840]".into()), Found::Hidden);
    }

    /// A relative path starts where the task is, or at the directory it has
    /// open, and not where the supervisor is.
    #[test]
    fn a_relative_path_is_the_tasks_own() {
        let t = Scratch::new("relative");
        let at = |p: &str| t.0.join(p);
        // Its descriptor 0 is a directory.
        let mut task = std::process::Command::new("sleep")
            .arg("60")
            .current_dir(at("home"))
            .stdin(File::open(at("out")).unwrap())
            .spawn()
            .unwrap();
        let cwd = libc::AT_FDCWD;
        let found: Vec<_> = [
            (cwd, "key"),
            (cwd, "../out/mine"),
            (0, "mine"),
            (0, "/etc/passwd"),
            (99, "a"),
        ]
        .into_iter()
        .map(|(fd, p)| walk(task.id(), fd, Path::new(p), true).map_err(|end| end.errno))
        .collect();
        task.kill().unwrap();
        task.wait().unwrap();
        let want = [
            Ok(Found::At(at("home/key"))),
            Ok(Found::At(at("out/mine"))),
            Ok(Found::At(at("out/mine"))),
            Ok(Found::At("/etc/passwd".into())),
            Err(libc::EBADF),
        ];
        assert_eq!(found, want);
        // AT_FDCWD is an `int` in a 64-bit register.
        let mine = c"/etc/passwd".as_ptr() as u64;
        let here = [u64::from(cwd as u32), mine, 0, 0, 0, 0];
        let way = Ok(Found::At("/etc/passwd".into()));
        let (asked_for, flags) = ("/etc/passwd".into(), 0);
        let told = Call::Open {
            way,
            asked: asked_for,
            flags,
        };
        assert_eq!(decode("openat", &asked(here)), Some(told));
        let name = [here[0], mine, libc::O_PATH as u64, 0, 0, 0];
        assert_eq!(decode("openat", &asked(name)), None);
    }

    /// `openat2` can ask the kernel to end where a link or `..` would lead out:
    /// then nothing was refused, wherever the path would have led without that.
    #[test]
    fn a_way_that_the_kernel_was_told_not_to_go_is_not_told() {
        let t = Scratch::new("told");
        let at = |p: &str| t.0.join(p);
        for (link, to) in [
            ("key", "../home/key"),
            ("own", "/mine"),
            ("away", "/home/key"),
        ] {
            std::os::unix::fs::symlink(to, at("out").join(link)).unwrap();
        }
        let out = File::open(at("out")).unwrap();
        let told = |path: &std::ffi::CStr, resolve: u64| {
            let how = [0u64, 0, resolve];
            let args = [out.as_raw_fd() as u64, path.as_ptr() as u64];
            let n = asked([args[0], args[1], how.as_ptr() as u64, 24, 0, 0]);
            match decode("openat2", &n)? {
                Call::Open { way, .. } => Some(way.unwrap()),
                call => panic!("{call:?}"),
            }
        };
        use libc::{RESOLVE_BENEATH, RESOLVE_IN_ROOT, RESOLVE_NO_SYMLINKS};
        let (mine, key) = (Found::At(at("out/mine")), Found::At(at("home/key")));
        assert_eq!(told(c"key", 0), Some(key.clone()));
        for resolve in [RESOLVE_NO_SYMLINKS, RESOLVE_BENEATH, RESOLVE_IN_ROOT] {
            assert_eq!(told(c"key", resolve), None, "{resolve}");
            assert_eq!(told(c"mine", resolve), Some(mine.clone()), "{resolve}");
        }
        assert_eq!(told(c"../home/key", RESOLVE_NO_SYMLINKS), Some(key));
        assert_eq!(told(c"/etc/passwd", RESOLVE_BENEATH), None);
        // `/` is the directory: nobody asked for the system's file.
        assert_eq!(told(c"/etc/passwd", RESOLVE_IN_ROOT), None);
        assert_eq!(told(c"away", RESOLVE_IN_ROOT), None);
        assert_eq!(told(c"own", RESOLVE_IN_ROOT), Some(mine));
    }

    /// The walk of this process's own paths, against the kernel's: many paths
    /// made up of links, `..`, names in `/proc` and things that are not there.
    #[test]
    fn a_path_leads_where_the_kernel_goes() {
        let t = Scratch::new("against");
        let top = &t.0;
        std::fs::create_dir_all(top.join("a/b/c")).unwrap();
        for f in ["f", "a/f", "a/b/f", "a/b/c/f"] {
            std::fs::write(top.join(f), "").unwrap();
        }
        let b = top.join("a/b");
        for (link, to) in [
            ("l1", "a"),
            ("l2", "a/"),
            ("l3", b.to_str().unwrap()),
            ("l4", "nothing/x"),
            ("l5", "l5"),
            ("l6", "/dev/fd"),
            ("l7", "f"),
            ("l8", "f/"),
            ("l9", "/proc/thread-self/root"),
            ("l10", "new"),
            ("l11", "/proc/self/exe"),
            ("a/l1", "b/../b/c"),
            ("a/l2", "/proc/self/cwd"),
            ("a/b/l1", "../../l1/b"),
            ("a/b/c/l1", "../../../l3/l1"),
        ] {
            std::os::unix::fs::symlink(to, top.join(link)).unwrap();
        }
        // Of this test: a directory, a file, a pipe. (Those of the other tests
        // come and go.)
        let (dir, file) = (File::open(&b).unwrap(), File::open(top.join("f")).unwrap());
        let (pipe, _w) = pipe().unwrap();
        let fds = [dir.as_raw_fd(), file.as_raw_fd(), pipe.as_raw_fd()].map(|f| f.to_string());
        let links = (1..12).map(|i| format!("l{i}"));
        let plain = [
            "a",
            "b",
            "c",
            "f",
            "..",
            "..",
            ".",
            "",
            "none",
            "proc",
            "self",
            "cwd",
            "root",
            "fd",
            "thread-self",
            "task",
        ];
        let names: Vec<String> = links.chain(plain.map(String::from)).chain(fds).collect();
        let here = format!("{}/", top.display());
        let starts = [
            "",
            "/",
            "/proc/self/",
            "/proc/thread-self/",
            "/proc/self/fd/",
            "/dev/fd/",
            "/proc/self/root/",
            &*here,
            "//",
        ];
        // SAFETY: gettid takes nothing and cannot fail.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) } as u32;
        let start = File::open(top).unwrap();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut any = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let mut seen = [0; 3];
        for _ in 0..20_000 {
            let mut p = starts[any(starts.len())].to_string();
            for i in 0..=any(6) {
                p.push_str(if i > 0 { "/" } else { "" });
                p.push_str(&names[any(names.len())]);
            }
            p.push_str(if any(8) == 0 { "/" } else { "" });
            if p.is_empty() {
                continue;
            }
            let last = any(2) == 0;
            let flags = if last { 0 } else { libc::O_NOFOLLOW };
            let kernels = open_in(&start, p.as_ref(), flags).map(|f| place(&f));
            let kernels = kernels.map_err(|e| e.raw_os_error().unwrap());
            let ours = walk(tid, start.as_raw_fd(), Path::new(&p), last);
            let same = match (&kernels, &ours) {
                (Ok(k), Ok(w)) => (k == w).then_some(0),
                (Err(libc::ENOENT), Ok(Found::New(_))) => Some(1),
                (Err(e), Err(end)) => (*e == end.errno).then_some(2),
                _ => None,
            };
            let Some(kind) = same else {
                panic!("{p}, a last link followed: {last}: {kernels:?}, and not {ours:?}")
            };
            seen[kind] += 1;
        }
        assert!(seen.iter().all(|n| *n > 500), "{seen:?}");
    }

    /// A call that makes or removes a name is about that, and not about where a
    /// link of that name leads: also with a slash behind it, where the kernel
    /// ends the call.
    #[test]
    fn a_name_is_not_where_its_link_leads() {
        let t = Scratch::new("names");
        let out = t.0.join("out");
        std::fs::create_dir(out.join("d")).unwrap();
        for (link, to) in [
            ("to-d", "d"),
            ("to-key", "../home/key"),
            ("to-none", "none"),
        ] {
            std::os::unix::fs::symlink(to, out.join(link)).unwrap();
        }
        let start = File::open(&out).unwrap();
        let at = |p: &str| Ok(Found::At(out.join(p)));
        for (path, want) in [
            ("d", at("d")),
            ("d/", at("d")),
            ("to-d", at("to-d")),
            ("to-key", at("to-key")),
            ("to-d/..//mine", at("mine")),
            ("new//", Ok(Found::New(out.join("new")))),
            ("to-d/", Err(libc::ENOTDIR)),
            ("to-key/", Err(libc::ENOTDIR)),
            ("to-none/", Err(libc::ENOTDIR)),
            ("mine/", Err(libc::ENOTDIR)),
            ("d/.", Err(libc::EINVAL)),
            ("d/..", Err(libc::EINVAL)),
            ("/", Err(libc::EINVAL)),
        ] {
            let c = CString::new(path).unwrap();
            let asks = asked([start.as_raw_fd() as u64, c.as_ptr() as u64, 0, 0, 0, 0]);
            let Some(Call::Names { mut names }) = decode("unlinkat", &asks) else {
                panic!("{path}");
            };
            let way = names.remove(0).1.map_err(|end| end.errno);
            assert_eq!(way, want, "{path}");
            // Where the way ends, so does the kernel.
            if want.is_err() {
                let c = cstring(out.join(".").join(path).as_os_str()).unwrap();
                let c = if path == "/" {
                    cstring(path.as_ref()).unwrap()
                } else {
                    c
                };
                // SAFETY: `c` is NUL-terminated and alive for the calls.
                let done = unsafe { [libc::mkdir(c.as_ptr(), 0o700), libc::unlink(c.as_ptr())] };
                assert_eq!(done, [-1, -1], "{path}");
            }
        }
    }

    #[test]
    fn as_many_links_are_followed_as_the_kernel_follows() {
        let t = Scratch::new("links");
        let link = |n: usize| t.0.join(format!("l{n}"));
        std::fs::write(link(0), "").unwrap();
        for n in 1..=41 {
            std::os::unix::fs::symlink(link(n - 1), link(n)).unwrap();
        }
        let ours = |n| walk(std::process::id(), libc::AT_FDCWD, &link(n), true);
        assert!(File::open(link(40)).is_ok());
        assert_eq!(ours(40), Ok(Found::At(link(0))));
        let e = File::open(link(41)).unwrap_err().raw_os_error();
        assert_eq!(e, Some(libc::ELOOP));
        assert_eq!(ours(41).unwrap_err().errno, libc::ELOOP);
    }

    /// The way to a file may be longer than the kernel's names can be, or start
    /// in a directory that is gone: it is found all the same, and where nothing
    /// is it is said how far it went.
    #[test]
    fn a_path_is_followed_from_where_no_name_reaches() {
        let t = Scratch::new("deep");
        let key = t.0.join("home/key");
        // Too deep for a name, one step at a time: each from the one before.
        let name = "d".repeat(250);
        let mut deep = File::open(t.0.join("out")).unwrap();
        for _ in 0..18 {
            let c = CString::new(&*name).unwrap();
            // SAFETY: `c` is NUL-terminated and alive for the call.
            check(unsafe { libc::mkdirat(deep.as_raw_fd(), c.as_ptr(), 0o700) }).unwrap();
            deep = open_in(&deep, name.as_ref(), 0).unwrap();
        }
        let is_deep = |p: &Path| {
            p.starts_with(t.0.join("out").join(&name)) && p.as_os_str().len() < 4096 + 20
        };
        let me = std::process::id();
        let from = |dir: &File, p: &str, last| walk(me, dir.as_raw_fd(), Path::new(p), last);
        let up = "../".repeat(19);
        for p in [
            format!("{up}home/key"),
            format!("./{up}out/../home/key"),
            format!("{up}out/link"),
        ] {
            let _ = std::os::unix::fs::symlink(&key, t.0.join("out/link"));
            assert_eq!(from(&deep, &p, true), Ok(Found::At(key.clone())), "{p}");
        }
        let new = Found::New(t.0.join("home/new"));
        assert_eq!(from(&deep, &format!("{up}home/new"), false), Ok(new));
        let end = from(&deep, &format!("{up}home/none/x"), true).unwrap_err();
        assert_eq!(end.errno, libc::ENOENT);
        assert_eq!(end.path, t.0.join("home/none/x"));
        // What is down there is said to be below what has a name.
        let Ok(Found::New(p)) = from(&deep, "new", true) else {
            panic!()
        };
        assert!(is_deep(&p) && p.ends_with(".../new"), "{p:?}");
        let c = c"mine";
        let flags = libc::O_CREAT | libc::O_CLOEXEC;
        // SAFETY: as above.
        let mine =
            owned(unsafe { libc::openat(deep.as_raw_fd(), c.as_ptr(), flags, 0o600) }).unwrap();
        let Ok(Found::At(p)) = from(&deep, "mine", true) else {
            panic!()
        };
        assert!(is_deep(&p) && p.ends_with(".../mine"), "{p:?}");
        // Of the open file alone nobody knows.
        assert_eq!(from(&File::from(mine), "", true), Ok(Found::Hidden));

        // A text of some thousand characters is one thing, and with the
        // directory that it starts from it is more than the kernel takes.
        let long = format!("{}key", "./".repeat(2000));
        let home = File::open(t.0.join("home")).unwrap();
        assert_eq!(from(&home, &long, true), Ok(Found::At(key.clone())));

        std::fs::create_dir(t.0.join("out/gone")).unwrap();
        let gone = File::open(t.0.join("out/gone")).unwrap();
        std::fs::remove_dir(t.0.join("out/gone")).unwrap();
        assert_eq!(from(&gone, "../../home/key", true), Ok(Found::At(key)));
        let end = from(&gone, "../none/x", true).unwrap_err();
        assert_eq!(end.path, t.0.join("out/none/x"));

        // The judged calls hold such a file, and know where it is.
        let path = CString::new(format!("{up}home/key")).unwrap();
        let args = [deep.as_raw_fd() as u64, path.as_ptr() as u64, 0, 0, 0, 0];
        let (what, file, held) = judged("fchmodat", &asked(args)).unwrap();
        assert_eq!(what, What::Mode);
        assert_eq!(file, Found::At(t.0.join("home/key")));
        assert!(held.is_some());
        remove_tree(&t.0.join("out")).unwrap();
    }

    /// The kernel does not ask root for the right, so as root this only shows
    /// that a link is not followed.
    #[test]
    fn a_tree_that_nobody_may_write_is_removed_all_the_same() {
        let dir = std::env::temp_dir().join(format!("giong-remove-{}", std::process::id()));
        let tree = dir.join("tree");
        std::fs::create_dir_all(tree.join("mod/deep/er")).unwrap();
        std::fs::create_dir_all(dir.join("kept")).unwrap();
        std::fs::write(tree.join("mod/deep/file"), "x").unwrap();
        std::fs::write(dir.join("kept/file"), "x").unwrap();
        std::os::unix::fs::symlink(dir.join("kept"), tree.join("mod/deep/link")).unwrap();
        for (d, mode) in [
            ("kept", 0o500),
            ("tree/mod/deep/er", 0),
            ("tree/mod/deep", 0o500),
        ] {
            std::fs::set_permissions(dir.join(d), Permissions::from_mode(mode)).unwrap();
        }
        remove_tree(&tree).unwrap();
        assert!(!tree.exists());
        assert!(dir.join("kept/file").exists());
        let mode = std::fs::metadata(dir.join("kept")).unwrap().permissions();
        assert_eq!(
            mode.mode() & 0o777,
            0o500,
            "of a directory that a link names"
        );
        assert!(remove_tree(&tree).is_err_and(|e| e.kind() == io::ErrorKind::NotFound));
        remove_tree(&dir).unwrap();
    }

    #[test]
    fn addresses_are_read() {
        let mut v4 = vec![2, 0, 0x1f, 0x90, 203, 0, 113, 7];
        v4.resize(16, 0);
        assert_eq!(
            address(&v4),
            Address::Ip("203.0.113.7:8080".parse().unwrap())
        );
        let mut v6 = vec![10, 0, 0, 80, 0, 0, 0, 0];
        v6.extend([0u8; 15]);
        v6.push(1);
        v6.extend([0u8; 4]);
        assert_eq!(address(&v6), Address::Ip("[::1]:80".parse().unwrap()));
        assert_eq!(
            address(b"\x01\x00/run/x\0\0"),
            Address::Unix("/run/x".into())
        );
        assert_eq!(address(b"\x01\x00\0name"), Address::Abstract("name".into()));
        assert_eq!(address(b"\x10\x00zz"), Address::Other(16));
        assert_eq!(address(b""), Address::Other(0));
    }
}
