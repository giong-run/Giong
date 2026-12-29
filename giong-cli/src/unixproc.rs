//! Signals to a process or its group, the user this one runs as, the terminal a
//! person types at and, on macOS, when a process started, asked of the system
//! itself (Unix).
//!
//! Also passes the signal that ends `giong dev` on to its service, starts a
//! program apart from the terminal ([`in_own_session`]), and takes the lock by
//! which SQLite keeps programs apart ([`lock_sqlite`]).
//!
//! The standard library has none of them. A `kill` or a `ps` started for each
//! question costs some milliseconds, and `giong dev` asks them at every
//! restart; `giong dev wait` asks when the runner started, to tell it from
//! another process with the same pid, many times a second.
//!
//! `[lints.rust]` in Cargo.toml lists the modules that may use `unsafe`.
#![allow(unsafe_code)]

use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Once;

/// Asks process `pid` to end (`SIGTERM`). False when it does not run or is
/// another user's.
pub(crate) fn terminate(pid: u32) -> bool {
    signal(pid, false, libc::SIGTERM)
}

/// Ends process `pid` at once (`SIGKILL`). False when it does not run or is
/// another user's.
pub(crate) fn kill(pid: u32) -> bool {
    signal(pid, false, libc::SIGKILL)
}

/// Ends every process of the group `group` at once (`SIGKILL`). False when
/// it has none.
pub(crate) fn kill_group(group: u32) -> bool {
    signal(group, true, libc::SIGKILL)
}

/// Stops process `pid` (`SIGSTOP`) until [`go_on`], or until [`kill`] ends it.
#[cfg(target_os = "linux")]
pub(crate) fn stop(pid: u32) -> bool {
    signal(pid, false, libc::SIGSTOP)
}

/// Has process `pid` go on after [`stop`].
#[cfg(target_os = "linux")]
pub(crate) fn go_on(pid: u32) -> bool {
    signal(pid, false, libc::SIGCONT)
}

/// Whether `pid`, a child of this process, is stopped because its group, which
/// is not the terminal's, has read there or set how it works (`SIGTTIN`,
/// `SIGTTOU`).
pub(crate) fn stopped_by_the_terminal(pid: u32) -> bool {
    // SAFETY: all-zero is a valid `siginfo_t`.
    let mut told: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // Not asked whether it ended: that is for whoever holds the `Child`.
    let about = libc::WSTOPPED | libc::WNOHANG | libc::WNOWAIT;
    // SAFETY: it writes to a `siginfo_t` of this frame. What it writes about a
    // child has the status, and it leaves the zeros when there is nothing.
    let signal = unsafe {
        match libc::waitid(libc::P_PID, pid, &mut told, about) {
            0 => told.si_status(),
            _ => 0,
        }
    };
    signal == libc::SIGTTIN || signal == libc::SIGTTOU
}

/// Whether process `pid` is there, if only as one that ended and that its
/// parent has not looked at.
#[cfg(not(target_os = "linux"))]
pub(crate) fn is_there(pid: u32) -> bool {
    signal(pid, false, 0) || is_anothers(pid)
}

/// Has the program that `cmd` starts lead a session of its own, and with it a
/// group of its own. It has no terminal then, nor has what it starts: a
/// program that would ask a person for something there (git, ssh) finds none,
/// and says so.
pub(crate) fn in_own_session(cmd: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::unix::process::CommandExt;
    let lead = || {
        // SAFETY: setsid(2) takes nothing.
        match unsafe { libc::setsid() } {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        }
    };
    // SAFETY: between the fork and the exec it makes one system call and reads
    // `errno`: no lock is taken and nothing allocated.
    unsafe { cmd.pre_exec(lead) }
}

/// Has the program that `cmd` starts, and what that starts, hold `SIGTERM`
/// off for good.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn hold_sigterm_off(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    let hold = || {
        // SAFETY: the set is one of this frame, and all-zero is a valid one.
        unsafe {
            let mut held: libc::sigset_t = std::mem::zeroed();
            libc::sigaddset(&mut held, libc::SIGTERM);
            libc::sigprocmask(libc::SIG_BLOCK, &held, std::ptr::null_mut());
        }
        Ok(())
    };
    // SAFETY: between the fork and the exec it makes one system call: no lock
    // is taken and nothing allocated.
    unsafe { cmd.pre_exec(hold) };
}

/// The slot of a build in [`WITH_US`]. The ones before it are the service's.
pub(crate) const A_BUILD: usize = 2;

/// The processes that get the `SIGTERM` that ends this one; 0: none.
static WITH_US: [AtomicI32; A_BUILD + 1] = [const { AtomicI32::new(0) }; A_BUILD + 1];

/// Passes a `SIGTERM` that ends this process on to `pid`, which takes `slot`
/// of [`WITH_US`]; `None` when it ended. Only Linux can tell a process that
/// its parent died, and only one that asks for it.
pub(crate) fn ends_with_us(slot: usize, pid: Option<u32>) {
    static HANDLER: Once = Once::new();
    let pid = pid.and_then(|p| libc::pid_t::try_from(p).ok());
    WITH_US[slot].store(pid.filter(|p| *p > 1).unwrap_or(0), Ordering::SeqCst);
    HANDLER.call_once(|| {
        // SAFETY: all-zero is a valid `sigaction`: no flags, an empty mask.
        let mut new: libc::sigaction = unsafe { std::mem::zeroed() };
        new.sa_sigaction = pass_on as extern "C" fn(libc::c_int) as libc::sighandler_t;
        // Back to the default as the handler starts: its `raise` then ends
        // this process as the signal would have.
        new.sa_flags = libc::SA_RESETHAND;
        // SAFETY: as above.
        let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: both point to a `sigaction` of this frame, and the handler
        // calls only functions that a signal handler may.
        unsafe {
            if libc::sigaction(libc::SIGTERM, &new, &mut old) == 0
                && old.sa_sigaction == libc::SIG_IGN
            {
                // Whoever started this process wants it to live on.
                libc::sigaction(libc::SIGTERM, &old, std::ptr::null_mut());
            }
        }
    });
}

/// The process that has `slot` of [`WITH_US`]; 0: none.
#[cfg(test)]
pub(crate) fn told_with_us(slot: usize) -> i32 {
    WITH_US[slot].load(Ordering::SeqCst)
}

extern "C" fn pass_on(signal: libc::c_int) {
    for slot in &WITH_US {
        let pid = slot.load(Ordering::SeqCst);
        if pid > 1 {
            // SAFETY: kill(2) takes two numbers, and may be called here.
            unsafe { libc::kill(pid, signal) };
            // One that is stopped, as while its family is looked at, has the
            // signal only when it goes on.
            // SAFETY: as above.
            unsafe { libc::kill(pid, libc::SIGCONT) };
        }
    }
    // SAFETY: raise(3) takes a number, and may be called here.
    unsafe { libc::raise(signal) };
}

/// Takes the lock under which SQLite changes a database (`EXCLUSIVE`) on
/// `db`, an open database file. False while another process reads or writes it,
/// or has it open in WAL mode. Held until this process closes the file, by this
/// descriptor or by any other one: open it nowhere else meanwhile.
pub(crate) fn lock_sqlite(db: &std::fs::File) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    // SAFETY: all-zero is a valid `flock`.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    // PENDING_BYTE, RESERVED_BYTE and the 510 shared ones after them (os.h of
    // SQLite). All at once: one of them alone would tell a reader that a
    // journal left by a crash is a writer's at work.
    lock.l_start = 0x4000_0000;
    lock.l_len = 512;
    // SAFETY: `db` is open for the borrow, and the call only reads `lock`.
    if unsafe { libc::fcntl(db.as_raw_fd(), libc::F_SETLK, &lock) } != -1 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::EACCES | libc::EAGAIN) => Ok(false),
        _ => Err(e),
    }
}

fn signal(id: u32, group: bool, signal: libc::c_int) -> bool {
    // 0 and 1 (as a group, -1) would name this group, every process, or init.
    let Some(id) = libc::pid_t::try_from(id).ok().filter(|id| *id > 1) else {
        return false;
    };
    // SAFETY: kill(2) takes two numbers.
    unsafe { libc::kill(if group { -id } else { id }, signal) == 0 }
}

/// Whether `pid` runs as a user whose processes this one may not signal.
pub(crate) fn is_anothers(pid: u32) -> bool {
    let refused = || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    let Some(pid) = libc::pid_t::try_from(pid).ok().filter(|id| *id > 1) else {
        return false;
    };
    // SAFETY: kill(2) takes two numbers, and signal 0 sends nothing.
    unsafe { libc::kill(pid, 0) == -1 && refused() }
}

/// The user this process acts as.
pub(crate) fn user() -> u32 {
    // SAFETY: geteuid(2) takes nothing and cannot fail.
    unsafe { libc::geteuid() }
}

/// Whether standard input is the terminal this process belongs to, and the
/// terminal takes what a person types for this process's group: not for a
/// shell that started it with `&`, or that got the terminal back after
/// Ctrl-Z and `bg`. None when standard input is no such terminal.
pub(crate) fn in_foreground() -> Option<bool> {
    has_terminal(libc::STDIN_FILENO)
}

/// [`in_foreground`] for the terminal on standard error, where the progress
/// of a build is drawn.
pub(crate) fn draws_in_foreground() -> Option<bool> {
    has_terminal(libc::STDERR_FILENO)
}

fn has_terminal(fd: libc::c_int) -> Option<bool> {
    // SAFETY: tcgetpgrp takes a descriptor and getpgrp nothing.
    let (group, own) = unsafe { (libc::tcgetpgrp(fd), libc::getpgrp()) };
    (group != -1).then_some(group == own)
}

/// Whether the terminal on standard input gives whole lines, as a shell
/// leaves it. A program that wants each key as it is typed (`less`, in
/// `giong dev | less`) turns that off, and what is typed is then its own.
pub(crate) fn gives_lines() -> bool {
    // SAFETY: an all-zero `termios`, which holds only numbers, is valid, and
    // tcgetattr writes one of them.
    unsafe {
        let mut settings: libc::termios = std::mem::zeroed();
        libc::tcgetattr(libc::STDIN_FILENO, &mut settings) == 0
            && settings.c_lflag & libc::ICANON != 0
    }
}

/// Waits until something typed can be read from standard input, `limit` at
/// most. (`select`, since `poll` does not know terminals on every macOS.)
pub(crate) fn typed_within(limit: std::time::Duration) -> bool {
    // (The names of the two types are deprecated on musl.)
    let mut limit = libc::timeval {
        tv_sec: limit.as_secs() as _,
        tv_usec: limit.subsec_micros() as _,
    };
    // SAFETY: an `fd_set` holds only bits, of which all zero are valid, and
    // descriptor 0 is one of those it has room for; select reads and writes
    // the two values it is given, which outlive the call.
    unsafe {
        let mut wanted: libc::fd_set = std::mem::zeroed();
        libc::FD_SET(libc::STDIN_FILENO, &mut wanted);
        let none = std::ptr::null_mut();
        libc::select(libc::STDIN_FILENO + 1, &mut wanted, none, none, &mut limit) > 0
    }
}

/// Reads what was typed, one line at a time as a terminal gives it. In the
/// background the system would stop the whole process for it (`SIGTTIN`):
/// this fails instead, also when the group lost the terminal just now.
pub(crate) fn read_typed(buf: &mut [u8]) -> std::io::Result<usize> {
    // SAFETY: both sets are plain bits, made by sigemptyset or filled by the
    // system before they are read. The mask is this thread's own, and is put
    // back before anything else runs on it. read writes at most `buf.len()`
    // bytes into `buf`.
    let (n, error) = unsafe {
        let mut stop: libc::sigset_t = std::mem::zeroed();
        let mut before: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut stop);
        libc::sigaddset(&mut stop, libc::SIGTTIN);
        libc::pthread_sigmask(libc::SIG_BLOCK, &stop, &mut before);
        let n = libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len());
        let error = std::io::Error::last_os_error();
        libc::pthread_sigmask(libc::SIG_SETMASK, &before, std::ptr::null_mut());
        (n, error)
    };
    usize::try_from(n).map_err(|_| error)
}

/// How many columns the terminal on standard error has.
pub(crate) fn terminal_columns() -> Option<usize> {
    // SAFETY: an all-zero `winsize`, which holds only numbers, is valid, and
    // TIOCGWINSZ writes one of them.
    let (ok, size) = unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        let ok = libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut size) == 0;
        (ok, size)
    };
    (ok && size.ws_col > 0).then_some(usize::from(size.ws_col))
}

/// What macOS tells of a process of this user (or, to root, of anyone).
#[cfg(target_os = "macos")]
pub(crate) struct Info {
    /// When it started, in microseconds since 1970.
    pub(crate) started: String,
    pub(crate) parent: u64,
}

/// Process `pid` as macOS tells it, or `None` when it does not run (a zombie
/// does not) or is another user's.
#[cfg(target_os = "macos")]
pub(crate) fn info(pid: u64) -> Option<Info> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let size = std::mem::size_of::<libc::proc_bsdinfo>();
    // SAFETY: an all-zero `proc_bsdinfo`, which holds only numbers, is valid.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    // SAFETY: the buffer is one `proc_bsdinfo` of the size given.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size as libc::c_int,
        )
    };
    // SZOMB of sys/proc.h.
    const ZOMBIE: u32 = 5;
    if usize::try_from(n) != Ok(size) || info.pbi_status == ZOMBIE {
        return None;
    }
    Some(Info {
        started: format!("{}{:06}", info.pbi_start_tvsec, info.pbi_start_tvusec),
        parent: u64::from(info.pbi_ppid),
    })
}

/// The file that process `pid` runs.
#[cfg(target_os = "macos")]
pub(crate) fn program(pid: u64) -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is as long as said, the length the call asks for.
    let n = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    path.truncate(usize::try_from(n).ok().filter(|n| *n > 0)?);
    Some(std::ffi::OsString::from_vec(path).into())
}

/// The CPU time that this thread has used: a pause of the thread is not in it.
#[cfg(test)]
pub(crate) fn cpu_time() -> std::time::Duration {
    let mut used = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: writes the timespec it is given.
    let done = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut used) };
    assert_eq!(done, 0);
    std::time::Duration::new(used.tv_sec as u64, used.tv_nsec as u32)
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Stdio};

    use super::*;

    #[test]
    fn a_signal_ends_a_process_or_its_whole_group() {
        let mut one = Command::new("sleep").arg("600").spawn().unwrap();
        assert!(terminate(one.id()));
        assert_eq!(one.wait().unwrap().signal(), Some(libc::SIGTERM));

        // The shell's child holds the pipe: it ends only when both did.
        let mut group = Command::new("sh")
            .args(["-c", "sleep 600 & wait"])
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(kill_group(group.id()));
        assert_eq!(group.wait().unwrap().signal(), Some(libc::SIGKILL));
        let mut out = String::new();
        std::io::Read::read_to_string(group.stdout.as_mut().unwrap(), &mut out).unwrap();
        assert_eq!(out, "");
    }

    #[test]
    fn never_every_process_nor_this_group() {
        for id in [0, 1, u32::MAX] {
            assert!(!terminate(id), "{id}");
            assert!(!kill_group(id), "{id}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_process_is_told_by_its_start_its_parent_and_its_program() {
        let mut child = Command::new("sleep").arg("600").spawn().unwrap();
        let pid = u64::from(child.id());
        let first = info(pid).expect("it runs");
        assert_eq!(info(pid).unwrap().started, first.started);
        assert_eq!(first.parent, u64::from(std::process::id()));
        assert!(program(pid).unwrap().ends_with("sleep"));
        let _ = child.kill();
        // Killed and not yet reaped: a zombie. Then gone.
        let since = std::time::Instant::now();
        while info(pid).is_some() {
            assert!(since.elapsed() < std::time::Duration::from_secs(30));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        child.wait().unwrap();
        assert!(info(pid).is_none());
        assert!(program(pid).is_none());
    }
}
