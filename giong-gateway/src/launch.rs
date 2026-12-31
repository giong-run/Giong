//! Engines the gateway starts itself ([`Launch`]): started when a request
//! for their model comes and they are not running, waited for until their
//! health URL answers, stopped after [`Launch::idle_ttl`] without requests,
//! started again with a growing pause after they exit or fail to start, and
//! killed when the gateway's runtime ends. Members of one
//! [`Launch::exclusive_group`] never run at once: starting one stops the
//! others first, once their requests have ended.
//!
//! The process is a child of the worker that started it, which watches it;
//! the state the other workers read is behind a mutex, and a
//! `giong::sync::watch` channel tells requests when a start ends. In a
//! sealed gateway ([`Builder::seal`](crate::Builder::seal)) the process is
//! a child of the launch helper instead (giong-tls's `launch_helper.rs`), which the worker
//! asks to start and stop it.

use std::future::{poll_fn, Future};
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::task::Poll;
use std::time::{Duration, Instant};

use giong::companion::MadeUnder;
use giong::sync::{watch, Notify};

use crate::error::{Error, ErrorKind};
use crate::health::{Check, Probe};
use crate::pool::Pool;

/// How a [`Backend`](crate::Backend) is started by the gateway: a command
/// and its arguments, in which `{port}` and `{model}` are replaced by the
/// backend's port and the model's name (its
/// [`engine_model`](crate::Backend::engine_model), else its own).
///
/// With `{port}` in the backend's URL too (`http://127.0.0.1:{port}`), the
/// gateway picks a free port on loopback when it is built.
///
/// ```
/// use std::time::Duration;
/// use giong_gateway::{Backend, Engine, Launch, Model};
///
/// let model = Model::new("qwen3-8b").backend(
///     Backend::url("http://127.0.0.1:{port}")
///         .engine(Engine::LlamaCpp)
///         .slots(4)
///         .launch(
///             Launch::command("llama-server")
///                 .args(["-m", "/models/qwen3-8b.gguf", "--port", "{port}", "--parallel", "4"])
///                 .idle_ttl(Duration::from_secs(600)),
///         ),
/// );
/// ```
#[derive(Debug, Clone)]
pub struct Launch {
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) start_timeout: Duration,
    pub(crate) idle_ttl: Option<Duration>,
    pub(crate) group: Option<String>,
}

/// The default [`Launch::start_timeout`]: loading a large model from disk
/// takes a minute or more.
pub(crate) const START_TIMEOUT: Duration = Duration::from_secs(300);
/// The longest start timeout and idle time accepted: a day.
const MAX_TIME: Duration = Duration::from_secs(24 * 3600);
/// How long a stopped engine has after `SIGTERM` before it is killed
/// (on Linux; elsewhere it is killed at once).
const STOP_GRACE: Duration = Duration::from_secs(10);
/// How often a starting engine's health URL is asked: the first request
/// waits for the start, so its end is noticed within 50 ms. A probe of an
/// engine that does not listen yet, or answers 503 while it loads, costs
/// the engine next to nothing.
const START_POLL: Duration = Duration::from_millis(50);
/// How long a start waits for its port, which a program listens on, and how
/// often it looks. An engine that has just exited may be that program still:
/// the kernel takes an io_uring down after the process that had it is gone,
/// and the listener with it (7 to 14 ms later on an idle machine). So a request
/// that came while an engine stopped was refused.
const PORT_LET_GO: Duration = Duration::from_secs(1);
const PORT_POLL: Duration = Duration::from_millis(5);
/// The pause before an engine that failed to start, or exited, is started
/// again: 1 second, doubling up to 30.
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const MAX_PAUSE: Duration = Duration::from_secs(30);

impl Launch {
    /// Runs `program` (a path, or a name looked up in `PATH`).
    pub fn command(program: &str) -> Launch {
        Launch {
            program: program.to_owned(),
            args: Vec::new(),
            env: Vec::new(),
            start_timeout: START_TIMEOUT,
            idle_ttl: None,
            group: None,
        }
    }

    /// Adds arguments; `{port}` and `{model}` in them are replaced.
    pub fn args<I, S: AsRef<str>>(mut self, args: I) -> Launch
    where
        I: IntoIterator<Item = S>,
    {
        self.args
            .extend(args.into_iter().map(|a| a.as_ref().to_owned()));
        self
    }

    /// Sets an environment variable for the engine, on top of the
    /// gateway's own; `{port}` and `{model}` in the value are replaced.
    pub fn env(mut self, key: &str, value: &str) -> Launch {
        self.env.push((key.to_owned(), value.to_owned()));
        self
    }

    /// How long the engine may take to answer its health URL after it is
    /// started (default 5 minutes): longer, and it is killed and the start
    /// fails with `GIONG-E4413`. Requests for its model wait this long for
    /// it, rather than the queue's `max_wait`, while it starts.
    pub fn start_timeout(mut self, d: Duration) -> Launch {
        self.start_timeout = d;
        self
    }

    /// Stops the engine after it has had no request for this long (by
    /// default it runs until the gateway ends); the next request starts it
    /// again.
    pub fn idle_ttl(mut self, d: Duration) -> Launch {
        self.idle_ttl = Some(d);
        self
    }

    /// Puts the engine in a group of which only one member runs at a time,
    /// for models that do not fit in memory together: starting it stops the
    /// group's others first, once their requests have ended.
    pub fn exclusive_group(mut self, name: &str) -> Launch {
        self.group = Some(name.to_owned());
        self
    }

    /// Why the launch cannot be used, for [`Builder::build`](crate::Builder::build).
    pub(crate) fn check(&self) -> Result<(), String> {
        if self.program.is_empty() {
            return Err("has an empty command".into());
        }
        if self.start_timeout.is_zero() || self.start_timeout > MAX_TIME {
            return Err("has a start timeout that is not between 1 ms and a day".into());
        }
        if self
            .idle_ttl
            .is_some_and(|t| t < Duration::from_secs(1) || t > MAX_TIME)
        {
            return Err("has an idle time that is not between 1 second and a day".into());
        }
        if self.group.as_deref() == Some("") {
            return Err("has an empty exclusive group name".into());
        }
        Ok(())
    }
}

/// Replaces `{port}` and `{model}` in `s`.
pub(crate) fn fill(s: &str, port: &str, model: &str) -> String {
    s.replace("{port}", port).replace("{model}", model)
}

/// A free TCP port on loopback, for `{port}`, kept for the engine's
/// every start. It is one of [`ports_beside`] the ephemeral range, which the
/// kernel hands out for `bind(0)` and for outgoing connections, so it
/// stays free between starts unless a program asks for it by number; each
/// start checks that ([`Launcher`]). A port given out before by this
/// process is not given again.
pub(crate) fn free_port() -> Result<u16, Error> {
    static GIVEN: Mutex<Vec<u16>> = Mutex::new(Vec::new());
    let ports = ports_beside(ephemeral());
    let many = u32::from(ports.end() - ports.start()) + 1;
    let mut given = lock(&GIVEN);
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos())
        ^ std::process::id().wrapping_mul(2_654_435_761)
        | 1;
    for _ in 0..1000 {
        // xorshift: any spread will do.
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let port = ports.start() + (seed % many) as u16;
        if !given.contains(&port) && bind_exactly("127.0.0.1", port).is_ok() {
            given.push(port);
            return Ok(port);
        }
    }
    Err(Error::new(
        ErrorKind::Config,
        format!(
            "no free port on 127.0.0.1 between {} and {} for an engine's {{port}}",
            ports.start(),
            ports.end()
        ),
    ))
}

/// Ports from 20000 to 32767 that are not in the `ephemeral` range: those below
/// it, else those above it. Where neither are a thousand, as with the
/// `1024 65535` of many busy servers, all of them: such a port can be in use
/// when its engine starts, but a few would not do for the engines.
fn ports_beside(ephemeral: RangeInclusive<u16>) -> RangeInclusive<u16> {
    const ALL: RangeInclusive<u16> = 20_000..=32_767;
    let below = *ALL.start()..=ephemeral.start().saturating_sub(1).min(*ALL.end());
    let above = ephemeral.end().saturating_add(1).max(*ALL.start())..=*ALL.end();
    let enough = |ports: &RangeInclusive<u16>| ports.len() >= 1000;
    [below, above].into_iter().find(enough).unwrap_or(ALL)
}

/// The kernel's ephemeral range: Linux's own setting, else from 49152 (macOS,
/// Windows).
fn ephemeral() -> RangeInclusive<u16> {
    let set = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range").ok();
    let range = set.and_then(|r| {
        let mut ends = r.split_whitespace().map(|end| end.parse().ok());
        Some(ends.next()??..=ends.next()??)
    });
    range.unwrap_or(49_152..=u16::MAX)
}

/// Whether something already listens on the loopback `host:port` of a
/// launched engine's URL, before the engine is started: then the health
/// URL would be answered, and prompts read, by that program.
fn port_taken(url: &str) -> Option<u16> {
    let (host, port) = loopback_of(url)?;
    match bind_exactly(host, port) {
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => Some(port),
        _ => None,
    }
}

/// Whether the capability grants in force let whoever asks connect to the engine
/// at `url`, by its name. The refusal if they do not.
pub(crate) fn check_url(url: &str) -> std::io::Result<()> {
    match host_and_port(url) {
        Some((host, port)) => giong::companion::check_name(host, port),
        None => Ok(()),
    }
}

/// The same, where another engine may do as well: nothing is written down.
pub(crate) fn may_ask(url: &str) -> bool {
    host_and_port(url).map_or(true, |(host, port)| {
        giong::companion::may_resolve(host, port)
    })
}

/// The host and port of an engine's URL.
fn host_and_port(url: &str) -> Option<(&str, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split('/').next()?;
    match authority.rsplit_once(':') {
        // The colons of `[::1]` are no port's.
        Some((host, port)) if !port.ends_with(']') => Some((host, port.parse().ok()?)),
        _ if scheme == "https" => Some((authority, 443)),
        _ => Some((authority, 80)),
    }
}

/// The loopback host and port of a launched engine's URL, if it is on
/// this machine.
fn loopback_of(url: &str) -> Option<(&'static str, u16)> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split('/').next()?;
    let (host, port) = authority.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    let host = match host {
        "127.0.0.1" | "localhost" => "127.0.0.1",
        "[::1]" => "::1",
        _ => return None,
    };
    Some((host, port))
}

/// Held while a port is probed and while an engine's process is started,
/// so that the two never overlap in this process. A child holds a copy of
/// every descriptor of its parent from its fork to its exec, a probe's
/// listener among them: the probed port then stays taken after the probe
/// has let it go, for as long as the child takes to reach its exec, and
/// the next look at it (a start's check, the engine's own bind) finds
/// another program on it.
static FORKS: Mutex<()> = Mutex::new(());

/// Holds [`FORKS`]: for a start of a process that this module does not
/// make itself (the launch helper's).
#[cfg(target_os = "linux")]
pub(crate) fn forks() -> MutexGuard<'static, ()> {
    lock(&FORKS)
}

/// Listens on `host:port` and lets it go, to learn whether the port is
/// free. Linux 6.0.16 to 6.0.19 answer `bind` on a busy TCP address with
/// success and leave the socket unbound, and `listen` then picks another
/// port; so the port listened on is compared with the one asked for, and
/// a different one counts as in use.
fn bind_exactly(host: &str, port: u16) -> std::io::Result<()> {
    let _forks = lock(&FORKS);
    let listener = std::net::TcpListener::bind((host, port))?;
    if listener.local_addr()?.port() == port {
        Ok(())
    } else {
        Err(std::io::ErrorKind::AddrInUse.into())
    }
}

/// Where a launched engine is.
#[derive(Debug, Clone)]
pub(crate) enum Phase {
    /// Not running; after a failed start or an exit, not started again
    /// before `retry_at`, and `error` says why.
    Stopped {
        retry_at: Option<Instant>,
        error: Option<Error>,
    },
    Starting,
    Running,
    /// Asked to stop: no new requests, the process ends.
    Stopping,
}

/// One launched backend, shared by every worker.
pub(crate) struct Launcher {
    launch: Launch,
    /// The backend's URL, with its port.
    url: String,
    /// `launch`'s arguments and environment, filled in.
    args: Vec<String>,
    env: Vec<(String, String)>,
    pool: Arc<Pool>,
    backend: usize,
    check: Check,
    state: Mutex<State>,
    phase: watch::Sender<Phase>,
    /// Wakes the watching task to stop the engine.
    stop: Notify,
    /// When the model last had a request, in milliseconds since `born`.
    last_used: AtomicU64,
    born: Instant,
    /// The other members of its exclusive group, and the group's turn:
    /// one member at a time stops the others and starts. Weak: members
    /// that held each other would never be freed, and one whose engine
    /// runs is kept by its `run` task.
    group: Mutex<(Vec<Weak<Launcher>>, Option<Turn>)>,
    /// The capability grants the gateway was made under, for the engine's
    /// life: not those of the request that starts it.
    grants: MadeUnder,
    /// In a sealed gateway: the launch helper that starts it, and its
    /// index there.
    #[cfg(target_os = "linux")]
    helper: OnceLock<(Arc<giong_tls::sibling::LaunchHelper>, usize)>,
}

/// The turn of an exclusive group.
type Turn = Arc<giong::sync::Mutex<()>>;

struct State {
    /// Failed starts and exits since it last ran well, for the pause.
    failures: u32,
}

impl Launcher {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        launch: Launch,
        url: String,
        port: &str,
        model: &str,
        pool: Arc<Pool>,
        backend: usize,
        check: Check,
    ) -> Launcher {
        let args = launch.args.iter().map(|a| fill(a, port, model)).collect();
        let env = launch
            .env
            .iter()
            .map(|(k, v)| (k.clone(), fill(v, port, model)))
            .collect();
        // Not running yet: requests wait for it, and start it.
        pool.hold(backend);
        Launcher {
            launch,
            url,
            args,
            env,
            pool,
            backend,
            check,
            state: Mutex::new(State { failures: 0 }),
            phase: watch::channel(Phase::Stopped {
                retry_at: None,
                error: None,
            })
            .0,
            stop: Notify::new(),
            last_used: AtomicU64::new(0),
            born: Instant::now(),
            group: Mutex::new((Vec::new(), None)),
            grants: MadeUnder::new(),
            #[cfg(target_os = "linux")]
            helper: OnceLock::new(),
        }
    }

    /// What the launch helper needs to start it: its command, arguments
    /// and environment, filled in, and the loopback address it will listen
    /// on (the helper looks whether another program has it, as `port_taken`
    /// does here, which a sandbox's port rules can refuse).
    #[cfg(target_os = "linux")]
    pub(crate) fn spec(&self) -> giong_tls::sibling::LaunchSpec {
        giong_tls::sibling::LaunchSpec {
            program: self.launch.program.clone(),
            args: self.args.clone(),
            env: self.env.clone(),
            listens_on: loopback_of(&self.url)
                .and_then(|(host, port)| Some((host.parse::<std::net::IpAddr>().ok()?, port)))
                .map(Into::into),
        }
    }

    /// Has `helper` start it, as its engine `index`, from now on.
    #[cfg(target_os = "linux")]
    pub(crate) fn set_helper(&self, helper: Arc<giong_tls::sibling::LaunchHelper>, index: usize) {
        let _ = self.helper.set((helper, index));
    }

    pub(crate) fn group_name(&self) -> Option<&str> {
        self.launch.group.as_deref()
    }

    pub(crate) fn set_group(&self, others: &[Arc<Launcher>], turn: Turn) {
        let others = others.iter().map(Arc::downgrade).collect();
        *lock(&self.group) = (others, Some(turn));
    }

    pub(crate) fn backend(&self) -> usize {
        self.backend
    }

    pub(crate) fn phase(&self) -> Phase {
        (*self.phase.borrow()).clone()
    }

    /// Whether the engine runs now, for giong-mcp.
    pub(crate) fn running(&self) -> bool {
        matches!(*self.phase.borrow(), Phase::Running)
    }

    /// Notes a request for its model, for the idle time.
    pub(crate) fn touch(&self) {
        let ms = self.born.elapsed().as_millis() as u64;
        self.last_used.store(ms, Ordering::Relaxed);
    }

    fn idle_for(&self) -> Duration {
        let last = Duration::from_millis(self.last_used.load(Ordering::Relaxed));
        self.born.elapsed().saturating_sub(last)
    }

    /// Whether the gateway's own capability grants, which are in force, let it
    /// start the engine and ask for its health.
    fn check_start(&self) -> std::io::Result<()> {
        check_url(&self.url)?;
        // Of the programs that a launch helper starts it was asked when that
        // was made.
        #[cfg(target_os = "linux")]
        if self.helper.get().is_some() {
            return Ok(());
        }
        let mut cmd = std::process::Command::new(&self.launch.program);
        cmd.args(&self.args)
            .envs(self.env.iter().map(|(k, v)| (k, v)));
        giong::grant::check(giong::grant::Effect::run(&cmd))
    }

    /// Starts the engine if it is stopped and its pause is over, on this
    /// worker. Whether it is starting or running after the call.
    pub(crate) fn ensure_started(self: &Arc<Self>) -> bool {
        let start = {
            // One worker moves it from stopped to starting.
            let _st = lock(&self.state);
            let ready = match &*self.phase.borrow() {
                Phase::Stopped { retry_at, .. } => !retry_at.is_some_and(|t| Instant::now() < t),
                _ => false,
            };
            if ready {
                self.phase.send(Phase::Starting);
            }
            ready
        };
        if start {
            let life = self.clone().run();
            let start = || giong::budget::outside(|| giong::spawn(life));
            drop(self.grants.call(start));
        }
        matches!(*self.phase.borrow(), Phase::Starting | Phase::Running)
    }

    /// Waits, at most its start timeout, until a start in progress ends:
    /// `Ok` once it runs, or the error that ended the start.
    pub(crate) async fn started(&self) -> Result<(), Error> {
        let mut rx = self.phase.subscribe();
        let wait = async {
            loop {
                let phase = (*rx.borrow_and_update()).clone();
                match phase {
                    Phase::Running => return Ok(()),
                    Phase::Stopped { error: Some(e), .. } => return Err(e),
                    Phase::Stopped { error: None, .. } | Phase::Stopping => {
                        return Err(self.error(
                            ErrorKind::EngineLaunchFailed,
                            "was stopped while a request waited for it".into(),
                        ))
                    }
                    Phase::Starting => {}
                }
                if rx.changed().await.is_err() {
                    return Ok(());
                }
            }
        };
        match giong::time::timeout(self.launch.start_timeout, wait).await {
            Ok(r) => r,
            Err(_) => Err(self.not_ready()),
        }
    }

    fn error(&self, kind: ErrorKind, what: String) -> Error {
        Error::new(
            kind,
            format!("engine {} (\"{}\") {what}", self.url, self.launch.program),
        )
    }

    fn not_ready(&self) -> Error {
        self.error(
            ErrorKind::EngineNotReady,
            format!(
                "did not answer its health URL within its start timeout of {:?}",
                self.launch.start_timeout
            ),
        )
    }

    /// Waits while it is stopping.
    pub(crate) async fn after_stop(&self) {
        let mut rx = self.phase.subscribe();
        while matches!(&*rx.borrow_and_update(), Phase::Stopping) {
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// Asks it to stop if it runs, and waits until it has. One that is
    /// stopped, or starting (waiting for the group's turn, which the caller
    /// holds), returns at once.
    async fn stop_and_wait(&self) {
        let mut rx = self.phase.subscribe();
        loop {
            match &*rx.borrow_and_update() {
                Phase::Stopped { .. } | Phase::Starting => return,
                Phase::Running => self.stop.notify_one(),
                Phase::Stopping => {}
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// The engine's life: stops the rest of its group, starts it, waits
    /// for its health URL, then watches it until it exits, is idle, or is
    /// asked to stop.
    async fn run(self: Arc<Self>) {
        let what = "could not be started";
        let not_started = |kind, e: std::io::Error| {
            let engine = format!("engine {} (\"{}\") {what}", self.url, self.launch.program);
            self.failed(Error::because(kind, engine, e));
        };
        // Before the others of its group are stopped for nothing. And where the
        // gateway's own capability grants keep it from the engine's health URL,
        // a start would only end after its whole timeout.
        if let Err(e) = self.check_start() {
            return not_started(ErrorKind::EngineLaunchFailed, e);
        }
        let (others, turn) = lock(&self.group).clone();
        let _turn = match &turn {
            Some(t) => Some(t.lock().await),
            None => None,
        };
        for o in others.iter().filter_map(Weak::upgrade) {
            o.stop_and_wait().await;
        }
        let give_up = Instant::now() + PORT_LET_GO;
        let mut child = loop {
            let e = match self.spawn().await {
                Ok(child) => break child,
                Err(e) => e,
            };
            let kind = match e.kind() {
                std::io::ErrorKind::AddrInUse if Instant::now() < give_up => {
                    giong::time::sleep(PORT_POLL).await;
                    continue;
                }
                std::io::ErrorKind::AddrInUse => {
                    return self.failed(self.error(
                        ErrorKind::EngineLaunchFailed,
                        format!("{what}: {e}, and would answer in its place"),
                    ));
                }
                std::io::ErrorKind::NotFound => ErrorKind::EngineNotFound,
                _ => ErrorKind::EngineLaunchFailed,
            };
            return not_started(kind, e);
        };
        // Its health URL, until it answers, it exits, or time is up.
        let deadline = Instant::now() + self.launch.start_timeout;
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                return self.failed(self.error(
                    ErrorKind::EngineLaunchFailed,
                    format!("exited while starting ({status}); its output above says why"),
                ));
            }
            if self.check.probe().await == Probe::Ready {
                // The answer came from the engine only if it still runs:
                // one that could not take its port exits.
                if let Ok(Some(status)) = child.try_wait() {
                    return self.failed(self.error(
                        ErrorKind::EngineLaunchFailed,
                        format!(
                            "exited while starting ({status}), and something else answered \
                             its health URL; its output above says why"
                        ),
                    ));
                }
                break;
            }
            if Instant::now() >= deadline {
                child.stop().await;
                return self.failed(self.not_ready());
            }
            // A stop asked meanwhile ends the start.
            let stopped = std::pin::pin!(self.stop.notified());
            if giong::time::timeout(START_POLL, stopped).await.is_ok() {
                child.stop().await;
                return self.stopped(None);
            }
        }
        lock(&self.state).failures = 0;
        self.touch();
        self.phase.send(Phase::Running);
        self.pool.release(self.backend);
        // Running: the next member may take its turn (and stop this one).
        drop(_turn);
        // Running: until it exits, is idle, or is asked to stop.
        let tick = self.launch.idle_ttl.map_or(Duration::from_secs(1), |t| {
            (t / 4).min(Duration::from_secs(1))
        });
        loop {
            let mut stop = std::pin::pin!(self.stop.notified());
            let mut exited = std::pin::pin!(child.wait());
            // Its exit status, or `None` when asked to stop.
            let either = poll_fn(|cx| {
                if let Poll::Ready(status) = exited.as_mut().poll(cx) {
                    return Poll::Ready(Some(status));
                }
                if stop.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(None);
                }
                Poll::Pending
            });
            match giong::time::timeout(tick, either).await {
                Ok(Some(status)) => {
                    // Its requests in flight fail on their own; new ones
                    // wait, and start it again after the pause.
                    self.pool.hold(self.backend);
                    let what = match status {
                        Ok(s) => format!("exited ({s}); its output above says why"),
                        Err(e) => format!("could not be waited for: {e}"),
                    };
                    return self.failed(self.error(ErrorKind::EngineLaunchFailed, what));
                }
                Ok(None) => break,
                Err(_) => {
                    let idle = self.launch.idle_ttl.is_some_and(|t| {
                        self.idle_for() >= t && self.pool.in_flight_of(self.backend) == 0
                    });
                    if idle {
                        break;
                    }
                }
            }
        }
        // Stopping: no new requests; those in flight end first.
        self.phase.send(Phase::Stopping);
        self.pool.hold(self.backend);
        let drained = Instant::now() + STOP_GRACE;
        while self.pool.in_flight_of(self.backend) > 0 && Instant::now() < drained {
            giong::time::sleep(Duration::from_millis(50)).await;
        }
        child.stop().await;
        self.stopped(None);
    }

    /// Starts its process. `AddrInUse` when a program listens on its port:
    /// the gateway looks, and so does the launch helper where there is one.
    async fn spawn(&self) -> std::io::Result<Proc> {
        if let Some(port) = port_taken(&self.url) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!("another program listens on its port {port}"),
            ));
        }
        #[cfg(target_os = "linux")]
        if let Some((helper, i)) = self.helper.get() {
            let child = giong_tls::sibling::LaunchedChild::spawn(helper.clone(), *i);
            return child.await.map(Proc::Remote);
        }
        EngineChild::spawn(&self.launch.program, &self.args, &self.env).map(Proc::Own)
    }

    /// The start failed, or the engine exited: it is started again by a
    /// request after a pause, 1 second doubling up to 30.
    fn failed(&self, error: Error) {
        let failures = {
            let mut st = lock(&self.state);
            st.failures = st.failures.saturating_add(1);
            st.failures
        };
        let pause = FIRST_PAUSE
            .saturating_mul(1 << (failures - 1).min(5))
            .min(MAX_PAUSE);
        self.pool.hold(self.backend);
        self.phase.send(Phase::Stopped {
            retry_at: Some(Instant::now() + pause),
            error: Some(error),
        });
    }

    fn stopped(&self, error: Option<Error>) {
        self.pool.hold(self.backend);
        self.phase.send(Phase::Stopped {
            retry_at: None,
            error,
        });
    }
}

/// The engine's process: the gateway's own child, or the launch helper's.
enum Proc {
    Own(EngineChild),
    #[cfg(target_os = "linux")]
    Remote(giong_tls::sibling::LaunchedChild),
}

impl Proc {
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self {
            Proc::Own(c) => c.try_wait(),
            #[cfg(target_os = "linux")]
            Proc::Remote(c) => c.try_wait(),
        }
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self {
            Proc::Own(c) => c.wait().await,
            #[cfg(target_os = "linux")]
            Proc::Remote(c) => c.wait().await,
        }
    }

    async fn stop(&mut self) {
        match self {
            Proc::Own(c) => c.stop().await,
            #[cfg(target_os = "linux")]
            Proc::Remote(c) => c.stop(STOP_GRACE).await,
        }
    }
}

/// The engine's process. On Linux a `giong::process::Child`, waited for
/// by the driver and stopped with `SIGTERM` first; elsewhere a
/// `std::process::Child`, whose exit is looked for every 100 ms and which
/// is killed at once. Either is killed when dropped.
struct EngineChild {
    #[cfg(target_os = "linux")]
    child: giong::process::Child,
    #[cfg(not(target_os = "linux"))]
    child: std::process::Child,
}

impl EngineChild {
    #[cfg(target_os = "linux")]
    fn spawn(program: &str, args: &[String], env: &[(String, String)]) -> std::io::Result<Self> {
        let mut cmd = giong::process::Command::new(program);
        cmd.args(args)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(giong::process::Stdio::null())
            .kill_on_drop(true);
        // `spawn` returns once the child has run its exec.
        let _forks = lock(&FORKS);
        Ok(EngineChild {
            child: cmd.spawn()?,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn spawn(program: &str, args: &[String], env: &[(String, String)]) -> std::io::Result<Self> {
        let mut cmd = std::process::Command::new(program);
        cmd.args(args)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::null());
        // As `giong::process::Command` does by itself.
        giong::grant::check(giong::grant::Effect::run(&cmd))?;
        // `spawn` returns once the child has run its exec.
        let _forks = lock(&FORKS);
        let child = cmd.spawn()?;
        Ok(EngineChild { child })
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    #[cfg(target_os = "linux")]
    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }

    #[cfg(not(target_os = "linux"))]
    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            giong::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// `SIGTERM`, then `SIGKILL` if it has not exited within [`STOP_GRACE`].
    #[cfg(target_os = "linux")]
    async fn stop(&mut self) {
        let _ = self.child.signal(giong::signal::SignalKind::TERMINATE);
        if giong::time::timeout(STOP_GRACE, self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill();
            let _ = self.child.wait().await;
        }
    }

    #[cfg(not(target_os = "linux"))]
    async fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.wait().await;
    }
}

#[cfg(not(target_os = "linux"))]
impl Drop for EngineChild {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            // Reaped if it is already gone; never blocks the worker.
            let _ = self.child.try_wait();
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_filled() {
        assert_eq!(
            fill("--port {port} -a {model} {port}", "8081", "qwen3"),
            "--port 8081 -a qwen3 8081"
        );
    }

    #[test]
    fn bad_launches_are_named() {
        assert!(Launch::command("x").check().is_ok());
        assert!(Launch::command("").check().is_err());
        assert!(Launch::command("x")
            .start_timeout(Duration::ZERO)
            .check()
            .is_err());
        assert!(Launch::command("x")
            .idle_ttl(Duration::from_millis(10))
            .check()
            .is_err());
        assert!(Launch::command("x").exclusive_group("").check().is_err());
    }

    /// A port that was probed is free when the probe returns, also while
    /// another thread of the process starts engines: no child is forked
    /// while a probe's listener is open, so none keeps it past the probe.
    /// The engine is this test binary, asked to list a test it does not
    /// have.
    #[cfg(unix)]
    #[test]
    fn a_probed_port_is_free_again_while_engines_start() {
        use std::sync::atomic::AtomicBool;
        const STARTS: u32 = 20;
        let port = free_port().unwrap();
        let program = std::env::current_exe().unwrap();
        let program = program.to_str().unwrap();
        let args = ["--list", "--format", "terse", "no test has this name"].map(String::from);
        let done = AtomicBool::new(false);
        let (probes, busy) = std::thread::scope(|s| {
            s.spawn(|| {
                giong::block_on(async {
                    for _ in 0..STARTS {
                        let mut engine = EngineChild::spawn(program, &args, &[]).unwrap();
                        assert!(engine.wait().await.unwrap().success());
                    }
                });
                done.store(true, Ordering::Relaxed);
            });
            let (mut probes, mut busy) = (0u32, 0u32);
            while !done.load(Ordering::Relaxed) {
                probes += 1;
                busy += u32::from(bind_exactly("127.0.0.1", port).is_err());
                // On one processor the other thread would wait for the
                // lock behind every probe of this time slice.
                std::thread::yield_now();
            }
            (probes, busy)
        });
        assert_eq!(
            busy, 0,
            "of {probes} probes of port {port} beside {STARTS} starts"
        );
    }

    /// The members of an exclusive group know each other, and a gateway
    /// that is dropped still frees every one of them.
    #[test]
    fn a_dropped_gateway_frees_the_engines_of_an_exclusive_group() {
        use crate::{Backend, Engine, Gateway, Model};
        let backend = || {
            Backend::url("http://127.0.0.1:{port}")
                .engine(Engine::LlamaCpp)
                .launch(Launch::command("engine").exclusive_group("gpu"))
        };
        let gateway = Gateway::builder()
            .model(Model::new("a").backend(backend()))
            .model(Model::new("b").backend(backend()))
            .build()
            .unwrap();
        let launchers: Vec<Weak<Launcher>> = gateway
            .inner
            .models
            .iter()
            .flat_map(|m| m.launchers.iter().map(Arc::downgrade))
            .collect();
        assert_eq!(launchers.len(), 2);
        for l in &launchers {
            assert_eq!(lock(&l.upgrade().unwrap().group).0.len(), 1);
        }
        drop(gateway);
        assert!(launchers.iter().all(|l| l.upgrade().is_none()));
    }

    #[test]
    fn a_free_port_is_found() {
        assert_ne!(free_port().unwrap(), 0);
    }

    /// Also where the ephemeral range begins low: with one that began below
    /// 20001 a single engine had a port.
    #[test]
    fn there_are_ports_for_many_engines_beside_every_ephemeral_range() {
        for (ephemeral, ports) in [
            (32_768..=60_999, 20_000..=32_767),
            (49_152..=65_535, 20_000..=32_767),
            (30_000..=60_999, 20_000..=29_999),
            (21_000..=65_535, 20_000..=20_999),
            (10_000..=25_000, 25_001..=32_767),
            (1024..=4999, 20_000..=32_767),
            // As busy servers have it, and gVisor.
            (1024..=65_535, 20_000..=32_767),
            (16_000..=65_535, 20_000..=32_767),
            (20_001..=65_535, 20_000..=32_767),
            (0..=0, 20_000..=32_767),
        ] {
            assert_eq!(ports_beside(ephemeral.clone()), ports, "{ephemeral:?}");
        }
    }
}
