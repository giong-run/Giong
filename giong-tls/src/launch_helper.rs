//! The launch helper of giong-gateway: the small process that starts and
//! stops the engines of a sealed gateway (its `Builder::seal`), which cannot
//! run a program itself. It lives here, beside the key process
//! (`key_process.rs`) it is made like, so that giong-gateway itself has no
//! unsafe code; giong-gateway reaches it through [`crate::sibling`].
//!
//! # How it is made
//!
//! As giong-tls's key process is: the running program again
//! (`/proc/self/exe`), started when the gateway is built (before the seal)
//! with the environment variable `GIONG_GATEWAY_LAUNCH_HELPER` and one end
//! of a Unix socket pair as its standard input. A function of this crate in
//! `.init_array` runs before `main` in every program that links giong-tls;
//! it sees the variable and the socket, serves as the helper,
//! and exits without returning to the program's `main`. Without both it
//! returns at once. It serves only a caller with the program's own rights,
//! as the key process does (`key_process.rs`, `callers_own`): a program
//! started with more rights than its caller (set-user-ID, set-group-ID,
//! file capabilities) exits there, so that it never runs a command its
//! caller names with rights the caller does not have.
//!
//! The gateway first sends the engines of its configuration, each with its
//! command, arguments and environment, port and model filled in. From then
//! on the helper takes only "start engine i", "stop engine i" (`SIGTERM`)
//! and "kill engine i" (`SIGKILL`), and says when one runs (its process id),
//! could not start, or exited (its wait status). A compromised gateway can
//! start, stop and kill its own engines, as before the seal, and nothing
//! else: no other program, no other argument.
//!
//! When the gateway's end closes (the gateway dropped, or its process gone
//! for any reason), the helper stops every engine it runs (`SIGTERM`, then
//! `SIGKILL` after 10 seconds) and exits.
//!
//! Frames on the socket are a 4-byte length (little endian) and the bytes.
//! The engines' list: their number, then each as its program, its number
//! of arguments and the arguments, its number of variables and each name
//! and value, then the address it listens on (a byte: 0 for none, 4 or 6
//! and that many address bytes, then the port); every number 4 bytes and
//! every string its length (4 bytes) and its bytes. A command: one byte (`S`, `T` or `K`) and the engine's
//! index. The helper answers the list with `ready`, and then a command
//! with `R` index pid, `F` index why (one byte: 0, 1 for a command not
//! found, 2 for a port in use) message, or `X` index status.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Poll, Waker};
use std::time::{Duration, Instant};

use giong::grant::{check, Effect};

pub(crate) const ENV: &str = "GIONG_GATEWAY_LAUNCH_HELPER";

/// How long the helper waits for its engines to exit after `SIGTERM`, when
/// the gateway is gone.
const GRACE: Duration = Duration::from_secs(10);
/// How long the gateway waits for the helper to say it serves.
const STARTS_WITHIN: Duration = Duration::from_secs(10);
/// What the helper says once it has read its engines.
const READY: &[u8] = b"ready";
/// How long the gateway waits for the helper's answer to a start.
const ANSWER_WITHIN: Duration = Duration::from_secs(30);
/// How long a start waits for an engine that was sent `SIGKILL` to be gone.
const KILLED_WITHIN: Duration = Duration::from_secs(5);

/// An engine the helper may start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    /// Its command.
    pub program: String,
    /// The command's arguments.
    pub args: Vec<String>,
    /// Variables added to the helper's environment for it.
    pub env: Vec<(String, String)>,
    /// The address the engine will listen on. The helper starts the engine
    /// only while nothing listens there: another program on it would
    /// answer in the engine's place. (The gateway looks too, but a sandbox
    /// whose rules name the ports it may bind refuses its look.)
    pub listens_on: Option<std::net::SocketAddr>,
}

impl Spec {
    /// The command that starts it, in the helper: whose environment and
    /// directory are this process's when the helper was started.
    fn command(&self) -> std::process::Command {
        let mut command = std::process::Command::new(&self.program);
        command
            .args(&self.args)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .env_remove(ENV)
            .stdin(std::process::Stdio::null());
        command
    }
}

/// Why an engine could not start, in an `F` answer.
const FAILED: u8 = 0;
const NOT_FOUND: u8 = 1;
const PORT_IN_USE: u8 = 2;

/// The gateway's side of a helper.
pub struct Helper {
    out: Mutex<UnixStream>,
    state: Arc<Mutex<Vec<Engine>>>,
}

/// What a start is answered once the helper is gone.
const GONE: &str = "the launch helper exited";

/// What the helper last said about an engine.
#[derive(Default)]
struct Engine {
    /// The answer to the last start: the run it began (its number among
    /// `runs`), or why it could not start ([`FAILED`], [`NOT_FOUND`] or
    /// [`PORT_IN_USE`], and the text).
    started: Option<Result<u64, (u8, String)>>,
    /// The runs the helper has begun: its `R` answers read, those to
    /// starts given up too.
    runs: u64,
    /// The run that exited last, and its wait status. The helper says a
    /// run's exit before it answers the next start, so an exit read is
    /// that of the run begun last, whatever start is out.
    exited: Option<(u64, i32)>,
    /// Starts asked for and not answered yet. The helper answers them in
    /// order, so while more than one is out, the answers and exits read
    /// belong to starts that were given up, not to the last one.
    orders: u32,
    /// The tasks to wake when the helper says something about it.
    waiting: Vec<Waker>,
    /// The helper is gone: it starts nothing more.
    gone: bool,
}

impl Engine {
    /// Has the task of `cx` woken at the helper's next word about it.
    fn wake_me(&mut self, cx: &std::task::Context<'_>) {
        if !self
            .waiting
            .iter()
            .any(|w| giong::companion::wakes_same(w, cx.waker()))
        {
            self.waiting.push(giong::companion::kept_waker(cx.waker()));
        }
    }

    /// The wait status of run `run`, once it has exited.
    fn exit_of(&self, run: u64) -> Option<i32> {
        match self.exited {
            Some((of, status)) if of == run => Some(status),
            // A later run exited, so this one had; its own status is no
            // longer kept.
            Some((of, _)) if of > run => Some(libc::SIGKILL),
            // The helper is gone, and its engines with it.
            _ if self.gone => Some(libc::SIGKILL),
            _ => None,
        }
    }
}

impl Helper {
    /// Starts the helper for `engines`, which it starts by their index.
    pub fn start(engines: &[Spec]) -> io::Result<Arc<Helper>> {
        // The helper starts them, and looks at their ports, outside the
        // capability grants in force here: so what it is to do for work under
        // a grant is what the grant lets that work do. An engine with
        // variables of its own is for a gateway that is built outside.
        if giong::companion::active() {
            for spec in engines {
                check(Effect::run(&spec.command()))?;
                if let Some(at) = spec.listens_on {
                    check(Effect::listen(at))?;
                }
            }
        }
        // The helper is this program with `HOOK` run before `main`: keep it
        // linked in wherever the helper can be started.
        std::hint::black_box(&HOOK);
        let (ours, theirs) = UnixStream::pair()?;
        let child = std::process::Command::new("/proc/self/exe")
            .env(ENV, "1")
            .stdin(std::process::Stdio::from(std::os::fd::OwnedFd::from(
                theirs,
            )))
            .spawn()
            .map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!(
                        "the launch helper could not be started from /proc/self/exe ({e}): the \
                         process must be allowed to run its own program before the seal"
                    ),
                )
            })?;
        let mut hello = Vec::new();
        put_u32(&mut hello, engines.len() as u32);
        for spec in engines {
            put_spec(&mut hello, spec);
        }
        let mut out = ours.try_clone()?;
        let mut answers = ours;
        // The helper says once that it serves: one that does not (a
        // program started with more rights than its caller, see `hook`)
        // has said why on standard error and is gone.
        answers.set_read_timeout(Some(STARTS_WITHIN))?;
        let ready = write_frame(&mut out, &hello).and_then(|()| read_frame(&mut answers));
        if !ready.is_ok_and(|frame| frame == READY) {
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other(
                "the launch helper did not start to serve; what it said is on standard error \
                 (a program started with more rights than its caller, such as one with file \
                 capabilities, serves as no helper)",
            ));
        }
        answers.set_read_timeout(None)?;
        let ours = answers;
        let state = Arc::new(Mutex::new(
            (0..engines.len()).map(|_| Engine::default()).collect(),
        ));
        let seen = state.clone();
        std::thread::Builder::new()
            .name("giong-gateway-launch".into())
            .spawn(move || read_answers(ours, child, seen))?;
        Ok(Arc::new(Helper {
            out: Mutex::new(out),
            state,
        }))
    }

    fn send(&self, op: u8, index: usize) -> io::Result<()> {
        let mut frame = vec![op];
        put_u32(&mut frame, index as u32);
        write_frame(&mut lock(&self.out), &frame)
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // The helper sees the end, stops the engines and exits; the
        // reading thread then reaps it.
        let _ = lock(&self.out).shutdown(std::net::Shutdown::Write);
    }
}

/// The gateway's thread that reads the helper's answers, until it exits.
fn read_answers(
    mut from: UnixStream,
    mut child: std::process::Child,
    state: Arc<Mutex<Vec<Engine>>>,
) {
    while let Ok(frame) = read_frame(&mut from) {
        let mut r = Reader(&frame);
        let (Some(op), Some(i)) = (r.u8(), r.u32()) else {
            break;
        };
        let mut st = lock(&state);
        let Some(e) = st.get_mut(i as usize) else {
            break;
        };
        match op {
            b'R' | b'F' => {
                if op == b'R' {
                    e.runs += 1;
                }
                e.orders = e.orders.saturating_sub(1);
                if e.orders > 0 {
                    // The answer to a start that was given up (and whose
                    // engine was killed): the last start's is to come.
                    continue;
                }
                if op == b'R' {
                    let run = e.runs;
                    e.started = r.u32().map(|_pid| Ok(run));
                } else {
                    let why = r.u8().unwrap_or(FAILED);
                    e.started = Some(Err((why, r.str().unwrap_or_default())));
                }
            }
            // The exit of the run begun last: of an engine that runs while
            // another start for it is out too, whose `wait` this ends.
            b'X' => {
                let run = e.runs;
                e.exited = r.u32().map(|s| (run, s as i32));
            }
            _ => break,
        }
        let waiting = std::mem::take(&mut e.waiting);
        drop(st);
        waiting.into_iter().for_each(Waker::wake);
    }
    let _ = child.wait();
    // Gone: every engine counts as exited (`Engine::exit_of`), so nothing
    // waits for it.
    let mut waiting = Vec::new();
    for e in lock(&state).iter_mut() {
        e.orders = 0;
        e.gone = true;
        if e.started.is_none() {
            e.started = Some(Err((FAILED, GONE.into())));
        }
        waiting.append(&mut e.waiting);
    }
    waiting.into_iter().for_each(Waker::wake);
}

/// A start asked of the helper, until its answer is taken. Given up before
/// that (the task dropped, the helper silent), it has the engine killed:
/// the helper takes its orders in turn, so an engine this start still
/// brings up is killed right after, and no later start finds it running
/// with nothing to stop it.
struct Order<'a> {
    helper: &'a Helper,
    index: usize,
    answered: bool,
}

impl Drop for Order<'_> {
    fn drop(&mut self) {
        if self.answered {
            return;
        }
        // A start already refused brought nothing up (and "it is already
        // running" speaks of an engine that is someone else's to stop).
        let refused = matches!(lock(&self.helper.state)[self.index].started, Some(Err(_)));
        if !refused {
            let _ = self.helper.send(b'K', self.index);
        }
    }
}

/// An engine started by the helper.
pub struct RemoteChild {
    helper: Arc<Helper>,
    index: usize,
    /// Which of the engine's runs it is (`Engine::runs` at its start).
    run: u64,
    exited: bool,
}

impl RemoteChild {
    /// Asks the helper to start engine `index`, and waits for its answer.
    ///
    /// Cancel safe: dropped before the answer, it has the helper kill the
    /// engine this start brings up, as it does when the helper stays
    /// silent for 30 seconds.
    ///
    /// # Errors
    ///
    /// `NotFound` when the engine's command is not on the helper's `PATH`,
    /// `AddrInUse` when another program listens on the engine's address
    /// ([`Spec::listens_on`]), `TimedOut` when the helper did not answer,
    /// the start's own error otherwise.
    pub async fn spawn(helper: Arc<Helper>, index: usize) -> io::Result<RemoteChild> {
        {
            let mut st = lock(&helper.state);
            let e = st
                .get_mut(index)
                .ok_or_else(|| io::Error::other("no such engine"))?;
            if e.gone {
                return Err(io::Error::other(GONE));
            }
            e.started = None;
            e.orders += 1;
        }
        let mut order = Order {
            helper: &helper,
            index,
            answered: false,
        };
        if let Err(e) = helper.send(b'S', index) {
            // Not sent: there is no answer to wait for, nothing to kill.
            let mut st = lock(&helper.state);
            st[index].orders = st[index].orders.saturating_sub(1);
            order.answered = true;
            return Err(e);
        }
        let answer = std::future::poll_fn(|cx| {
            let mut st = lock(&helper.state);
            let e = &mut st[index];
            match e.started.take() {
                Some(answer) => Poll::Ready(answer),
                None => {
                    e.wake_me(cx);
                    Poll::Pending
                }
            }
        });
        let answer = giong::time::timeout(ANSWER_WITHIN, answer)
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the launch helper did not answer within 30 seconds",
                )
            })?;
        order.answered = true;
        match answer {
            Ok(run) => Ok(RemoteChild {
                helper: helper.clone(),
                index,
                run,
                exited: false,
            }),
            Err((NOT_FOUND, why)) => Err(io::Error::new(io::ErrorKind::NotFound, why)),
            Err((PORT_IN_USE, why)) => Err(io::Error::new(io::ErrorKind::AddrInUse, why)),
            Err((_, why)) => Err(io::Error::other(why)),
        }
    }

    /// Its wait status, once it has exited.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = lock(&self.helper.state)[self.index].exit_of(self.run);
        if status.is_some() {
            self.exited = true;
        }
        Ok(status.map(ExitStatus::from_raw))
    }

    /// Its wait status, when it has exited: the task sleeps until the
    /// helper says so.
    ///
    /// Cancel safe: it only looks.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = std::future::poll_fn(|cx| {
            let mut st = lock(&self.helper.state);
            let e = &mut st[self.index];
            match e.exit_of(self.run) {
                Some(status) => Poll::Ready(status),
                None => {
                    e.wake_me(cx);
                    Poll::Pending
                }
            }
        })
        .await;
        self.exited = true;
        Ok(ExitStatus::from_raw(status))
    }

    /// `SIGTERM`, then `SIGKILL` if it has not exited within `grace`.
    ///
    /// Cancel safe: dropped, the engine has been told to end, and one
    /// that has not is killed when this value is dropped.
    pub async fn stop(&mut self, grace: Duration) {
        if self.exited {
            return;
        }
        let _ = self.helper.send(b'T', self.index);
        if giong::time::timeout(grace, self.wait()).await.is_err() {
            let _ = self.helper.send(b'K', self.index);
            let _ = giong::time::timeout(grace, self.wait()).await;
        }
    }
}

impl Drop for RemoteChild {
    fn drop(&mut self) {
        let run = self.run;
        if !self.exited && lock(&self.helper.state)[self.index].exit_of(run).is_none() {
            let _ = self.helper.send(b'K', self.index);
        }
    }
}

// The helper itself, before `main`.

#[used]
#[link_section = ".init_array"]
static HOOK: extern "C" fn() = hook;

extern "C" fn hook() {
    if std::env::var_os(ENV).is_none() || !is_unix_stream(0) {
        return;
    }
    // Whoever started this program chose that variable and that socket.
    // Not `main` either: a gateway that starts a helper would start one
    // more, and that one the next.
    let peer = match crate::key_process::callers_own(0) {
        Ok(peer) => peer,
        Err(why) => {
            let _ = writeln!(std::io::stderr(), "giong-gateway's launch helper: {why}");
            // SAFETY: ends the process without running the program's
            // `main` or its exit handlers.
            unsafe { libc::_exit(1) }
        }
    };
    // SAFETY: getppid only reads this process's identity.
    if peer.pid != unsafe { libc::getppid() } {
        return;
    }
    // Before `main`, std has not ignored SIGPIPE: a write to a gateway that
    // is gone must fail, not kill the helper before it stops the engines.
    // SAFETY: setting a signal's disposition to "ignore".
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    close_inherited();
    // SAFETY: descriptor 0 is the socket the gateway gave; owned from now.
    let socket = unsafe { <UnixStream as std::os::fd::FromRawFd>::from_raw_fd(0) };
    serve(socket);
    // SAFETY: ends the process without running the program's `main` or
    // its exit handlers.
    unsafe { libc::_exit(0) };
}

/// `true` if `fd` is a Unix stream socket: the kind of pair the gateway
/// makes for its helper. A socket of another kind (a network connection
/// handed over as standard input, say) never makes a program a helper,
/// whatever its environment says; nor does a Unix socket whose other end
/// this process's parent did not make, as the same user and group (see
/// `hook`).
fn is_unix_stream(fd: libc::c_int) -> bool {
    let int_option = |name: libc::c_int| {
        let mut value: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: getsockopt into an int of the length given.
        let r = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                name,
                std::ptr::addr_of_mut!(value).cast(),
                &mut len,
            )
        };
        (r == 0).then_some(value)
    };
    int_option(libc::SO_DOMAIN) == Some(libc::AF_UNIX)
        && int_option(libc::SO_TYPE) == Some(libc::SOCK_STREAM)
}

/// `true` if `fd` is the socket of a helper's gateway: a Unix stream
/// socket whose other end this process's parent made, as this process's
/// user and group.
#[cfg(test)]
fn is_parents_socket(fd: libc::c_int) -> bool {
    is_unix_stream(fd)
        && crate::key_process::callers_own(fd)
            // SAFETY: getppid only reads this process's identity.
            .is_ok_and(|peer| peer.pid == unsafe { libc::getppid() })
}

/// Closes every descriptor but standard input, output and error: the
/// engines inherit nothing the gateway had open without close-on-exec (a
/// listening socket from systemd, say).
fn close_inherited() {
    // SAFETY: closes descriptors this process does not use; the helper has
    // not opened any, and the program's `main`, whose descriptors these
    // might have been, never runs.
    unsafe {
        if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) != 0 {
            // Before Linux 5.9.
            for fd in 3..libc::sysconf(libc::_SC_OPEN_MAX).clamp(3, 65_536) as libc::c_int {
                libc::close(fd);
            }
        }
    }
}

/// An engine the helper runs.
#[derive(Clone, Copy)]
struct Run {
    pid: u32,
    /// It was sent `SIGKILL`: it is gone once the kernel is done with it.
    killed: bool,
}

/// The helper's engines: each one that runs.
type Running = Arc<Mutex<Vec<Option<Run>>>>;

fn serve(mut socket: UnixStream) {
    let Ok(hello) = read_frame(&mut socket) else {
        return;
    };
    let Some(specs) = parse_specs(&hello) else {
        return;
    };
    let running: Running = Arc::new(Mutex::new(vec![None; specs.len()]));
    let Ok(out) = socket.try_clone() else {
        return;
    };
    let out = Arc::new(Mutex::new(out));
    if write_frame(&mut lock(&out), READY).is_err() {
        return;
    }
    while let Ok(frame) = read_frame(&mut socket) {
        let mut r = Reader(&frame);
        let (Some(op), Some(i)) = (r.u8(), r.u32()) else {
            break;
        };
        let i = i as usize;
        let Some(spec) = specs.get(i) else {
            break;
        };
        match op {
            b'S' => {
                // An engine that was sent `SIGKILL` is on its way out, and
                // the start waits for it: a start given up has its engine
                // killed, and the next start may be right behind it.
                let wait_until = Instant::now() + KILLED_WITHIN;
                let runs = loop {
                    match lock(&running)[i] {
                        None => break false,
                        Some(run) if run.killed && Instant::now() < wait_until => {}
                        Some(_) => break true,
                    }
                    std::thread::sleep(Duration::from_millis(1));
                };
                if runs {
                    answer_failed(&out, i, FAILED, "it is already running");
                    continue;
                }
                if let Some(at) = spec.listens_on.filter(|at| in_use(*at)) {
                    let why = format!("another program listens on its port {}", at.port());
                    answer_failed(&out, i, PORT_IN_USE, &why);
                    continue;
                }
                match spec.command().spawn() {
                    Ok(child) => {
                        let pid = child.id();
                        lock(&running)[i] = Some(Run { pid, killed: false });
                        let mut frame = vec![b'R'];
                        put_u32(&mut frame, i as u32);
                        put_u32(&mut frame, pid);
                        let _ = write_frame(&mut lock(&out), &frame);
                        let (running, out) = (running.clone(), out.clone());
                        let _ = std::thread::Builder::new()
                            .name("giong-gateway-engine".into())
                            .spawn(move || watch(child, i, running, out));
                    }
                    Err(e) => {
                        let why = if e.kind() == io::ErrorKind::NotFound {
                            NOT_FOUND
                        } else {
                            FAILED
                        };
                        answer_failed(&out, i, why, &e.to_string());
                    }
                }
            }
            b'T' | b'K' => {
                let sig = if op == b'T' {
                    libc::SIGTERM
                } else {
                    libc::SIGKILL
                };
                if let Some(run) = &mut lock(&running)[i] {
                    run.killed |= op == b'K';
                    // SAFETY: a signal to a child of this process that has
                    // not been reaped (see `watch`), so the pid is still its.
                    unsafe { libc::kill(run.pid as libc::pid_t, sig) };
                }
            }
            _ => break,
        }
    }
    // The gateway is gone: stop every engine, then kill what is left.
    let signal_all = |sig| {
        for run in lock(&running).iter().flatten() {
            // SAFETY: as above.
            unsafe { libc::kill(run.pid as libc::pid_t, sig) };
        }
    };
    signal_all(libc::SIGTERM);
    let deadline = Instant::now() + GRACE;
    while lock(&running).iter().any(Option::is_some) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    signal_all(libc::SIGKILL);
    while lock(&running).iter().any(Option::is_some) {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Waits for engine `i` to exit, then says so. It waits without reaping
/// first (`WNOWAIT`), takes the engine off the list, and only then reaps:
/// a signal sent meanwhile can never reach another process that took the
/// pid.
fn watch(mut child: std::process::Child, i: usize, running: Running, out: Arc<Mutex<UnixStream>>) {
    loop {
        // SAFETY: waitid into a zeroed siginfo_t, for our own child.
        let r = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if r == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            break;
        }
    }
    // The list stays locked until the exit is said: a start of the same
    // engine waits for it, so the gateway never reads this exit after the
    // next start's answer.
    let mut list = lock(&running);
    list[i] = None;
    let status = child.wait().map_or(libc::SIGKILL, |s| s.into_raw());
    let mut frame = vec![b'X'];
    put_u32(&mut frame, i as u32);
    put_u32(&mut frame, status as u32);
    let _ = write_frame(&mut lock(&out), &frame);
    drop(list);
}

fn answer_failed(out: &Mutex<UnixStream>, i: usize, why: u8, text: &str) {
    let mut frame = vec![b'F'];
    put_u32(&mut frame, i as u32);
    frame.push(why);
    put_str(&mut frame, text);
    let _ = write_frame(&mut lock(out), &frame);
}

/// Whether something listens on `at` already: listens there and lets it
/// go. Linux 6.0.16 to 6.0.19 answer `bind` on a busy TCP address with
/// success and leave the socket unbound, and `listen` then picks another
/// port; so the port listened on is compared with the one asked for.
fn in_use(at: std::net::SocketAddr) -> bool {
    match std::net::TcpListener::bind(at) {
        Ok(l) => l.local_addr().map_or(true, |got| got.port() != at.port()),
        Err(e) => e.kind() == io::ErrorKind::AddrInUse,
    }
}

fn put_spec(to: &mut Vec<u8>, spec: &Spec) {
    put_str(to, &spec.program);
    put_u32(to, spec.args.len() as u32);
    for a in &spec.args {
        put_str(to, a);
    }
    put_u32(to, spec.env.len() as u32);
    for (k, v) in &spec.env {
        put_str(to, k);
        put_str(to, v);
    }
    match spec.listens_on {
        None => to.push(0),
        Some(at) => {
            match at.ip() {
                std::net::IpAddr::V4(ip) => {
                    to.push(4);
                    to.extend_from_slice(&ip.octets());
                }
                std::net::IpAddr::V6(ip) => {
                    to.push(6);
                    to.extend_from_slice(&ip.octets());
                }
            }
            put_u32(to, u32::from(at.port()));
        }
    }
}

fn parse_specs(bytes: &[u8]) -> Option<Vec<Spec>> {
    let mut r = Reader(bytes);
    let n = r.u32()?;
    let mut specs = Vec::new();
    for _ in 0..n {
        let program = r.str()?;
        let args = (0..r.u32()?).map(|_| r.str()).collect::<Option<Vec<_>>>()?;
        let env = (0..r.u32()?)
            .map(|_| Some((r.str()?, r.str()?)))
            .collect::<Option<Vec<_>>>()?;
        let ip: Option<std::net::IpAddr> = match r.u8()? {
            0 => None,
            4 => Some(std::net::Ipv4Addr::from(r.u32()?.to_le_bytes()).into()),
            6 => {
                let mut octets = [0; 16];
                for four in octets.chunks_exact_mut(4) {
                    four.copy_from_slice(&r.u32()?.to_le_bytes());
                }
                Some(std::net::Ipv6Addr::from(octets).into())
            }
            _ => return None,
        };
        let listens_on = match ip {
            Some(ip) => Some((ip, u16::try_from(r.u32()?).ok()?).into()),
            None => None,
        };
        specs.push(Spec {
            program,
            args,
            env,
            listens_on,
        });
    }
    r.0.is_empty().then_some(specs)
}

/// The largest frame either side accepts.
const MAX_FRAME: usize = 1 << 20;

fn write_frame(to: &mut UnixStream, bytes: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(4 + bytes.len());
    frame.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    frame.extend_from_slice(bytes);
    to.write_all(&frame)
}

fn read_frame(from: &mut UnixStream) -> io::Result<Vec<u8>> {
    let mut len = [0; 4];
    from.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too long"));
    }
    let mut bytes = vec![0; len];
    from.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn put_u32(to: &mut Vec<u8>, n: u32) {
    to.extend_from_slice(&n.to_le_bytes());
}

fn put_str(to: &mut Vec<u8>, s: &str) {
    put_u32(to, s.len() as u32);
    to.extend_from_slice(s.as_bytes());
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn u8(&mut self) -> Option<u8> {
        let (&b, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(b)
    }

    fn u32(&mut self) -> Option<u32> {
        let (n, rest) = self.0.split_first_chunk::<4>()?;
        self.0 = rest;
        Some(u32::from_le_bytes(*n))
    }

    fn str(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        if n > self.0.len() {
            return None;
        }
        let (s, rest) = self.0.split_at(n);
        self.0 = rest;
        String::from_utf8(s.to_vec()).ok()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    #[test]
    fn the_engines_list_reads_back() {
        let specs = vec![
            Spec {
                program: "llama-server".into(),
                args: vec!["-m".into(), "/m/q.gguf".into()],
                env: vec![("LLAMA_ARG_CTX_SIZE".into(), "8192".into())],
                listens_on: Some("127.0.0.1:20001".parse().unwrap()),
            },
            Spec {
                program: "ollama".into(),
                args: vec![],
                env: vec![],
                listens_on: Some("[::1]:11434".parse().unwrap()),
            },
            Spec {
                program: "mlx_lm.server".into(),
                args: vec![],
                env: vec![],
                listens_on: None,
            },
        ];
        let mut hello = Vec::new();
        put_u32(&mut hello, specs.len() as u32);
        specs.iter().for_each(|s| put_spec(&mut hello, s));
        assert_eq!(parse_specs(&hello).unwrap(), specs);
        // Cut anywhere, or with more after it: refused, never a panic.
        for n in 0..hello.len() {
            assert!(parse_specs(&hello[..n]).is_none(), "{n}");
        }
        hello.push(0);
        assert!(parse_specs(&hello).is_none());
    }

    #[test]
    fn a_port_something_listens_on_is_in_use() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = taken.local_addr().unwrap();
        assert!(in_use(at));
        drop(taken);
        // A test beside this one may be between its `fork` and its `exec`
        // right now, and the copy of this process it made holds the
        // listener until the `exec` closes it: the port is free once every
        // such copy has gone on, not at the `drop`.
        let waited = Instant::now();
        while in_use(at) {
            assert!(
                waited.elapsed() < Duration::from_secs(10),
                "{at} is still in use 10 s after its listener was closed"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn only_the_parent_s_unix_socket_makes_a_helper() {
        use std::os::fd::AsRawFd;
        // A pair this process made: its maker is not this process's parent.
        let (a, _b) = UnixStream::pair().unwrap();
        assert!(!is_parents_socket(a.as_raw_fd()));
        // A network socket, a file, a closed descriptor.
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(!is_parents_socket(tcp.as_raw_fd()));
        let file = std::fs::File::open("/proc/self/exe").unwrap();
        assert!(!is_parents_socket(file.as_raw_fd()));
        assert!(!is_parents_socket(-1));
    }

    const ENGINE: &str = "GIONG_TLS_TEST_ENGINE";

    /// Not a test of its own: the engine of the test below, which waits to
    /// be stopped (no program of the system is needed).
    #[test]
    fn engine_process() {
        if std::env::var_os(ENGINE).is_some() {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    /// The helper is this test binary again, as it is the gateway's
    /// program in a gateway; so are its engines.
    #[test]
    fn the_helper_starts_and_stops_its_engines_and_no_other() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let this = std::env::current_exe().unwrap();
        let engine = |program: &str, listens_on| Spec {
            program: program.into(),
            args: ["--exact", "launch_helper::tests::engine_process"]
                .map(String::from)
                .to_vec(),
            env: vec![(ENGINE.into(), "1".into())],
            listens_on,
        };
        let this = this.to_str().unwrap();
        let helper = Helper::start(&[
            engine(this, None),
            engine(this, Some(taken.local_addr().unwrap())),
            engine("/nonexistent/giong-engine", None),
        ])
        .unwrap();
        giong::block_on(async {
            let grace = Duration::from_secs(5);
            // Twice: an engine that exited starts again.
            for _ in 0..2 {
                let mut child = RemoteChild::spawn(helper.clone(), 0).await.unwrap();
                assert!(child.try_wait().unwrap().is_none());
                let again = RemoteChild::spawn(helper.clone(), 0).await;
                // The second start is refused, and its answer is not the
                // running engine's.
                let again = again.err().unwrap().to_string();
                assert!(again.contains("already running"), "{again}");
                child.stop(grace).await;
                let status = child.try_wait().unwrap().unwrap();
                assert_eq!(status.signal(), Some(libc::SIGTERM), "{status}");
            }
            // A start given up (dropped once it is asked for) has its
            // engine killed, and the start right behind it waits for that
            // engine to be gone: it is not told "already running". (The
            // helper may answer before the first look at a start: that
            // start was not given up, and its engine is stopped as any.)
            let (mut given_up, mut rounds) = (0, 0);
            while given_up < 20 {
                rounds += 1;
                assert!(rounds < 2_000, "{given_up} starts given up in {rounds}");
                let mut start = Box::pin(RemoteChild::spawn(helper.clone(), 0));
                let first = std::future::poll_fn(|cx| Poll::Ready(start.as_mut().poll(cx))).await;
                drop(start);
                match first {
                    Poll::Ready(started) => {
                        started.unwrap().stop(grace).await;
                        continue;
                    }
                    Poll::Pending => given_up += 1,
                }
                let mut child = match RemoteChild::spawn(helper.clone(), 0).await {
                    Ok(child) => child,
                    Err(e) => panic!("round {rounds}: {e}"),
                };
                assert!(child.try_wait().unwrap().is_none());
                child.stop(grace).await;
                let status = child.try_wait().unwrap().unwrap();
                assert_eq!(status.signal(), Some(libc::SIGTERM), "{status}");
            }
            let e = RemoteChild::spawn(helper.clone(), 1).await.err().unwrap();
            assert_eq!(e.kind(), io::ErrorKind::AddrInUse, "{e}");
            let port = taken.local_addr().unwrap().port();
            assert!(e.to_string().contains(&port.to_string()), "{e}");
            let e = RemoteChild::spawn(helper.clone(), 2).await.err().unwrap();
            assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
            let e = RemoteChild::spawn(helper.clone(), 3).await.err().unwrap();
            assert!(e.to_string().contains("no such engine"), "{e}");
        });
    }

    /// The helper runs what it is given outside the grant of the work that
    /// starts it, and looks at its port there.
    #[cfg(feature = "unstable-grants")]
    #[test]
    fn a_program_or_a_port_the_grant_does_not_allow_gets_no_helper() {
        use giong::error::{code, Code};
        use giong::grant::Grant;
        // A free port, of which the grant has one and not the next.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap()
            .port();
        let engine = |program: &str, env: Option<(&str, &str)>, port: Option<u16>| Spec {
            program: program.into(),
            args: Vec::new(),
            env: env
                .map(|(name, value)| (name.into(), value.into()))
                .into_iter()
                .collect(),
            listens_on: port.map(|port| ([127, 0, 0, 1], port).into()),
        };
        let own = std::env::current_exe().unwrap();
        let program = own.to_str().unwrap();
        let grant = Grant::builder("one engine")
            .run(program)
            .listen(&format!("127.0.0.1:{port}"))
            .build()
            .unwrap();
        let path = std::env::var("PATH").unwrap();
        let elsewhere = format!("/tmp/planted:{path}");
        let allowed = [
            engine(program, None, Some(port)),
            engine(program, Some(("PATH", &path)), None),
        ];
        let refused = [
            engine("/bin/sh", None, None),
            // A name, which the helper would look up in its `PATH`.
            engine("sh", None, None),
            // The allowed program with an environment of its own.
            engine(program, Some(("PATH", &elsewhere)), None),
            engine(program, Some(("ENGINE_HOME", "/srv")), None),
            engine(program, None, Some(port ^ 1)),
        ];
        let work = async {
            Helper::start(&allowed)?;
            for spec in refused {
                let started = Helper::start(&[allowed[0].clone(), spec.clone()]).err();
                let e = started.unwrap_or_else(|| panic!("a helper for {spec:?}"));
                assert_eq!(code(&e), Some(Code::GrantDenied), "{spec:?}: {e}");
            }
            Ok::<_, io::Error>(())
        };
        giong::block_on(grant.scope(|| work)).unwrap();
    }

    /// The test in the helper's place, on the other end of the pair.
    #[test]
    fn a_start_given_up_kills_what_it_starts_and_its_answers_are_not_the_next_starts() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let state = Arc::new(Mutex::new(vec![Engine::default()]));
        // A process for the reading thread to reap at its end: this
        // binary, running no test.
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "launch_helper::tests::no_such_test"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let out = ours.try_clone().unwrap();
        let seen = state.clone();
        let reading = std::thread::spawn(move || read_answers(ours, child, seen));
        let helper = Arc::new(Helper {
            out: Mutex::new(out),
            state,
        });
        let frame = |op: u8, more: &[u32]| {
            let mut frame = vec![op];
            put_u32(&mut frame, 0);
            more.iter().for_each(|n| put_u32(&mut frame, *n));
            frame
        };
        giong::block_on(async {
            use giong::time::timeout;
            let moment = Duration::from_millis(50);

            // A start the helper does not answer, given up: the engine it
            // may still bring up is killed.
            let start = RemoteChild::spawn(helper.clone(), 0);
            assert!(timeout(moment, start).await.is_err());
            assert_eq!(read_frame(&mut theirs).unwrap(), frame(b'S', &[]));
            assert_eq!(read_frame(&mut theirs).unwrap(), frame(b'K', &[]));

            // The next start. What the helper says first is about the
            // start given up: it ran, it was killed.
            let mut next = std::pin::pin!(RemoteChild::spawn(helper.clone(), 0));
            assert!(timeout(moment, next.as_mut()).await.is_err());
            assert_eq!(read_frame(&mut theirs).unwrap(), frame(b'S', &[]));
            write_frame(&mut theirs, &frame(b'R', &[111])).unwrap();
            write_frame(&mut theirs, &frame(b'X', &[libc::SIGKILL as u32])).unwrap();
            assert!(timeout(moment, next.as_mut()).await.is_err());
            write_frame(&mut theirs, &frame(b'R', &[222])).unwrap();
            let mut engine = timeout(Duration::from_secs(10), next.as_mut())
                .await
                .unwrap()
                .unwrap();
            assert!(engine.try_wait().unwrap().is_none());

            // Its exit wakes the task that waits for it.
            let mut wait = std::pin::pin!(engine.wait());
            assert!(timeout(moment, wait.as_mut()).await.is_err());
            write_frame(&mut theirs, &frame(b'X', &[libc::SIGTERM as u32])).unwrap();
            let status = timeout(Duration::from_secs(10), wait.as_mut())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(status.signal(), Some(libc::SIGTERM));

            // An engine that exits while another start for it is out: the
            // exit is its own, and the task that waits for it wakes.
            let start = RemoteChild::spawn(helper.clone(), 0);
            let mut start = std::pin::pin!(start);
            assert!(timeout(moment, start.as_mut()).await.is_err());
            assert_eq!(read_frame(&mut theirs).unwrap(), frame(b'S', &[]));
            write_frame(&mut theirs, &frame(b'R', &[333])).unwrap();
            let mut first = timeout(Duration::from_secs(10), start.as_mut())
                .await
                .unwrap()
                .unwrap();
            let mut wait = std::pin::pin!(first.wait());
            assert!(timeout(moment, wait.as_mut()).await.is_err());
            let mut second = std::pin::pin!(RemoteChild::spawn(helper.clone(), 0));
            assert!(timeout(moment, second.as_mut()).await.is_err());
            assert_eq!(read_frame(&mut theirs).unwrap(), frame(b'S', &[]));
            write_frame(&mut theirs, &frame(b'X', &[libc::SIGTERM as u32])).unwrap();
            let status = timeout(Duration::from_secs(10), wait.as_mut())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(status.signal(), Some(libc::SIGTERM));
            // The start that was out began the next run, which that exit
            // is not the end of.
            write_frame(&mut theirs, &frame(b'R', &[444])).unwrap();
            let mut second = timeout(Duration::from_secs(10), second.as_mut())
                .await
                .unwrap()
                .unwrap();
            assert!(second.try_wait().unwrap().is_none());
            write_frame(&mut theirs, &frame(b'X', &[libc::SIGKILL as u32])).unwrap();
            let status = timeout(Duration::from_secs(10), second.wait())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(status.signal(), Some(libc::SIGKILL));
        });
        drop(theirs);
        reading.join().unwrap();
    }
}
