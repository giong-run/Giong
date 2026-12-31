//! The tools, and the state they read.
//!
//! Counters come from [`Handle::pulse`], which never disturbs a worker.
//! Details come from [`observe::snapshot`] and [`observe::take_profile`],
//! which run on the worker they describe; a worker that does not answer in
//! time is reported as such, with what its pulse says.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use giong::observe::{self, Location, PollProfile, Snapshot, WorkerState};
use giong::{ChosenBy, DriverChoice, Handle, JoinError};
use giong_json::{json, Map, Value};

use crate::limits;
use crate::proc;
use crate::schema;
use crate::watch::{Blocked, Watch};

pub(crate) struct State {
    pub(crate) target: Handle,
    snapshot_timeout: Duration,
    watch: RefCell<Watch>,
    /// A `profile` call is running.
    profiling: Cell<bool>,
    /// A `slow_requests` call is running.
    pub(crate) tracing: Cell<bool>,
}

impl State {
    pub(crate) fn new(target: Handle, snapshot_timeout: Duration) -> Self {
        Self {
            target,
            snapshot_timeout,
            watch: RefCell::new(Watch::default()),
            profiling: Cell::new(false),
            tracing: Cell::new(false),
        }
    }

    pub(crate) fn sample_now(&self) {
        let pulses = (0..self.target.workers())
            .map(|w| self.target.pulse(w))
            .collect();
        self.watch.borrow_mut().sample(pulses, Instant::now());
    }
}

/// A tool's entry in `tools/list`. `reads_only` is false for a tool that
/// changes what the service does while it runs, so that clients can ask
/// before calling it.
fn tool(
    name: &str,
    title: &str,
    description: &str,
    properties: Value,
    output: Value,
    reads_only: bool,
) -> Value {
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "additionalProperties": false,
        },
        "outputSchema": output,
        "annotations": {
            "readOnlyHint": reads_only,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false,
        },
    })
}

pub(crate) fn list() -> Value {
    #[allow(unused_mut)]
    let mut tools = vec![
        tool(
            "overview",
            "Overview",
            "Start here. The process (memory, threads, open descriptors, uptime), the limits a \
             container puts on it (CPUs, CPU quota, memory, pids.max, open files), the runtime \
             (workers and where their number came from, shutdown), each worker's state, I/O \
             driver, live tasks and load over the last second, the hangs the runtime's hang \
             guard reported, the tasks its wait guard found stuck waiting for a lock and why, \
             its memory limit and stage, and warnings, such as a worker \
             blocked inside one task.",
            json!({}),
            schema::overview(),
            true,
        ),
        tool(
            "workers",
            "Workers",
            "Each worker in detail: counters since start, rates and busy share over the last \
             second, timers, I/O operations in flight, receive buffers, and, for a blocked \
             worker, how long and in which task.",
            json!({}),
            schema::workers(),
            true,
        ),
        tool(
            "tasks",
            "Live tasks",
            "Live tasks grouped by the source line that spawned them, across workers, most \
             first. A count that keeps growing at one line between calls is a task leak.",
            json!({
                "worker": { "type": "integer", "minimum": 0, "description": "Only this worker." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 20,
                           "description": "How many spawn locations to list." },
            }),
            schema::tasks(),
            true,
        ),
        tool(
            "sources",
            "Sources",
            "What the service's registered sources report, such as giong-postgres, \
             giong-mysql and giong-redis connection pools: open, idle and busy connections, \
             waiters; and giong-gateway's models and engines. Summed over workers, and per \
             worker.",
            json!({}),
            schema::sources(),
            true,
        ),
        tool(
            "profile",
            "Profile",
            "Times every task poll on every worker for a while (default 1 s), then lists the \
             spawn locations the workers spent their time in, with poll counts, total, mean \
             and longest poll. While it runs, every worker reads the clock twice per poll, a \
             small cost the service pays. Refused while the service itself has profiling on.",
            json!({
                "duration_ms": { "type": "integer", "minimum": 100, "maximum": 10000,
                                 "default": 1000, "description": "How long to measure." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 20,
                           "description": "How many spawn locations to list." },
            }),
            schema::profile(),
            false,
        ),
        tool(
            "slow_requests",
            "Why requests are slow",
            "Ask this when requests are slow or a route's p99 is high. Traces every request for \
             a while (default 5 s), then answers per route: requests, p50, p90, p99 and max, \
             where the time of the slowest requests went (receiving the request, the handler's \
             own code, waiting for a pool connection, database commands, other services, \
             writing the answer, and time their worker spent in other tasks' long polls), a \
             verdict with its cause, evidence, confidence and a suggested fix, and the slowest \
             requests in full. Routes are named by giong-web. While it runs, every request and \
             task poll reads the clock a few times, a small cost the service pays. Refused \
             while the service itself has request tracing on.",
            json!({
                "duration_ms": { "type": "integer", "minimum": 100, "maximum": 30000,
                                 "default": 5000, "description": "How long to trace." },
                "route": { "type": "string", "description":
                           "Only routes whose name contains this, such as \"/checkout\"." },
                "quantile": { "type": "number", "minimum": 0.5, "maximum": 0.9999,
                              "default": 0.99, "description":
                              "Which slow requests to explain: 0.99 for the slowest 1%." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 10,
                           "description": "How many routes to list, the costliest tails first." },
            }),
            schema::slow_requests(),
            false,
        ),
    ];
    #[cfg(feature = "unstable-grants")]
    tools.push(tool(
        "grants",
        "Capability grants",
        "Ask this when an effect failed with GIONG-E0053 or GIONG-E0054. The capability \
             grants alive in the process (giong::grant), each with its label, its rules, the \
             secrets it lets work use (their names, never their values), and how many effects \
             it allowed, refused and let through in audit mode, then the latest decisions the \
             grants journaled, refusals first, newest first: what was asked (connect, resolve, \
             open, run, reveal secret), its target, the grant that decided and the rule that would \
             have allowed it (null where there is none). A refusal names what the work tried that \
             no rule covers: the work may have been led to try it, so a rule is for whoever wrote \
             the grant to add. Reads only: grants are never made or widened here.",
        json!({
            "limit": { "type": "integer", "minimum": 1, "maximum": 1024, "default": 50,
                       "description": "How many decisions to list." },
        }),
        schema::grants(),
        true,
    ));
    #[cfg(feature = "web")]
    tools.push(tool(
        "routes",
        "Routes",
        "The HTTP routes the service serves: every giong-web app alive on each worker, \
             with method, pattern, path parameters, whether the body is streamed, the number \
             of middleware and the line that added the route. Workers that serve the same \
             routes are grouped. HEAD is answered by a path's GET route and OPTIONS by the \
             router, unless routes for them are listed.",
        json!({}),
        schema::routes(),
        true,
    ));
    Value::Array(tools)
}

/// `None` for an unknown tool; `Err` for a call the tool refuses, with a
/// message for the agent.
pub(crate) async fn call(state: &State, name: &str, args: &Map) -> Option<Result<Value, String>> {
    Some(match name {
        "overview" => no_args(args).map(|()| overview(state)),
        "workers" => match no_args(args) {
            Ok(()) => Ok(workers(state).await),
            Err(e) => Err(e),
        },
        "tasks" => tasks(state, args).await,
        "sources" => match no_args(args) {
            Ok(()) => Ok(sources(state).await),
            Err(e) => Err(e),
        },
        "profile" => profile(state, args).await,
        "slow_requests" => crate::slow::slow_requests(state, args).await,
        #[cfg(feature = "unstable-grants")]
        "grants" => grants(args),
        #[cfg(feature = "web")]
        "routes" => match no_args(args) {
            Ok(()) => Ok(routes(state).await),
            Err(e) => Err(e),
        },
        _ => return None,
    })
}

fn no_args(args: &Map) -> Result<(), String> {
    check_args(args, &[])
}

pub(crate) fn check_args(args: &Map, allowed: &[&str]) -> Result<(), String> {
    match args.keys().find(|k| !allowed.contains(&k.as_str())) {
        None => Ok(()),
        Some(k) if allowed.is_empty() => {
            Err(format!("unknown argument {k:?}: this tool takes none"))
        }
        Some(k) => Err(format!(
            "unknown argument {k:?}: this tool takes {}",
            allowed.join(", ")
        )),
    }
}

pub(crate) fn int_arg(
    args: &Map,
    name: &str,
    default: Option<u64>,
    min: u64,
    max: u64,
) -> Result<Option<u64>, String> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(default),
        // JSON Schema counts 2.0 as an integer, and some clients send one.
        Some(v) => match v.as_u64().or_else(|| {
            v.as_f64()
                .filter(|f| f.fract() == 0.0 && *f >= 0.0)
                .map(|f| f as u64)
        }) {
            Some(n) if (min..=max).contains(&n) => Ok(Some(n)),
            _ => Err(format!(
                "{name} must be a whole number from {min} to {max}, not {v}"
            )),
        },
    }
}

pub(crate) fn location(l: Location) -> String {
    format!("{}:{}:{}", l.file(), l.line(), l.column())
}

fn worker_state(s: WorkerState) -> &'static str {
    match s {
        WorkerState::Running => "running",
        WorkerState::Parked => "parked",
        WorkerState::Stopped => "stopped",
        _ => "unknown",
    }
}

pub(crate) fn round(x: f64, places: i32) -> f64 {
    let k = 10f64.powi(places);
    (x * k).round() / k
}

pub(crate) fn ms(d: Duration) -> f64 {
    round(d.as_secs_f64() * 1e3, 3)
}

fn us(d: Duration) -> f64 {
    round(d.as_secs_f64() * 1e6, 1)
}

/// `true` for a task this server spawned on a worker to ask it something.
pub(crate) fn ours(l: Location) -> bool {
    l.file() == file!()
}

fn blocked_json(b: Option<Blocked>, now: Instant) -> Value {
    match b {
        None => Value::Null,
        Some(b) => json!({
            "for_ms": now.duration_since(b.since).as_millis() as u64,
            "in_task": b.task.map(location),
        }),
    }
}

/// `true` for the task giong-http spawns for each connection, which runs
/// the connection's request handlers.
pub(crate) fn http_connection(l: Location) -> bool {
    in_giong_http_server(l.file())
}

fn in_giong_http_server(file: &str) -> bool {
    let file = file.replace('\\', "/");
    file.ends_with("/src/server.rs")
        && file
            .rsplit('/')
            .nth(2)
            .is_some_and(|dir| dir == "giong-http" || dir.starts_with("giong-http-"))
}

fn blocked_warning(w: usize, b: Blocked, now: Instant) -> String {
    let secs = now.duration_since(b.since).as_secs_f64();
    match b.task {
        Some(task) if http_connection(task) => format!(
            "worker {w} has been inside one poll of a giong-http connection's task (spawned at \
             {}) for {secs:.1} s: a request handler on that connection blocks the thread (a \
             blocking call, a long computation or a loop without .await), and every other \
             task on worker {w} waits. giong cannot name the handler: look for blocking calls \
             in the handlers, and in the code they call",
            location(task)
        ),
        Some(task) => format!(
            "worker {w} has been inside one poll of the task spawned at {} for {secs:.1} s: \
             that task blocks the thread (a blocking call, a long computation or a loop \
             without .await), and every other task on worker {w} waits",
            location(task)
        ),
        None => format!(
            "worker {w} has been awake without making progress for {secs:.1} s, outside any \
             task (in a destructor, a timer or the I/O driver)"
        ),
    }
}

/// Runs `f` on worker `w` and waits up to the snapshot timeout.
async fn ask<T, F, Fut>(target: &Handle, w: usize, timeout: Duration, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = T> + 'static,
{
    let mut handle = target.spawn_on(w, f);
    match giong::time::timeout(timeout, &mut handle).await {
        Ok(Ok(value)) => Ok(value),
        // The worker is fine: what panicked is the code that answered on
        // it, such as a registered source.
        Ok(Err(JoinError::Panic(payload))) => {
            let what = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("a panic with no message");
            Err(format!(
                "worker {w} panicked while describing itself, most likely in a registered \
                 source's name() or stats(): {what}"
            ))
        }
        Ok(Err(_)) => Err(format!("worker {w} has stopped")),
        Err(_) => {
            handle.abort();
            Err(format!(
                "worker {w} did not answer within {} ms",
                timeout.as_millis()
            ))
        }
    }
}

/// Asks every worker at once.
pub(crate) async fn ask_all<T, F, Fut>(state: &State, f: F) -> Vec<Result<T, String>>
where
    T: Send + 'static,
    F: Fn() -> Fut + Clone + Send + 'static,
    Fut: Future<Output = T> + 'static,
{
    let handles: Vec<_> = (0..state.target.workers())
        .map(|w| {
            let target = state.target.clone();
            let timeout = state.snapshot_timeout;
            let f = f.clone();
            giong::spawn(async move { ask(&target, w, timeout, f).await })
        })
        .collect();
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        out.push(
            h.await
                .unwrap_or_else(|e| Err(format!("giong-mcp failed: {e}"))),
        );
    }
    out
}

pub(crate) async fn snapshots(state: &State) -> Vec<Result<Snapshot, String>> {
    ask_all(state, || async { observe::snapshot() })
        .await
        .into_iter()
        .map(|r| {
            r.map(|mut s| {
                let mut removed = 0;
                s.tasks_by_location.retain(|&(l, n)| {
                    if ours(l) {
                        removed += n;
                    }
                    !ours(l)
                });
                s.tasks = s.tasks.saturating_sub(removed);
                s
            })
        })
        .collect()
}

/// Keeps the files the overview is made of open: `giong::sandbox::seal` calls
/// this, after which the process can open none.
#[cfg(target_os = "linux")]
pub(crate) fn keep_files() {
    use giong::observe::{keep_file, read_file};
    // And what `limits` reads, `/proc/self/stat` being kept by giong.
    keep_file("/proc/uptime".as_ref());
    limits::limits(&|file| {
        keep_file(file);
        read_file(file)
    });
}

fn overview(state: &State) -> Value {
    state.sample_now();
    let now = Instant::now();
    let target = &state.target;
    let watch = state.watch.borrow();
    let mut workers = Vec::new();
    let mut warnings = Vec::new();
    // Workers that fell back to epoll, with the reason the first one gave.
    let mut on_epoll = 0;
    let mut epoll_reason = None;
    for w in 0..target.workers() {
        let p = target.pulse(w);
        let choice = target.driver_choice(w);
        if let Some(c) = &choice {
            if let (ChosenBy::Automatic, Some(e)) = (c.chosen_by, &c.io_uring_error) {
                on_epoll += 1;
                epoll_reason.get_or_insert_with(|| e.clone());
            }
        }
        let blocked = watch.blocked(w, now);
        let rates = watch.rates(w);
        if let Some(b) = blocked {
            warnings.push(blocked_warning(w, b, now));
        }
        workers.push(json!({
            "worker": w,
            "state": worker_state(p.state),
            "driver": p.driver.map(|d| d.name()),
            "driver_choice": choice.as_ref().map(driver_choice_json),
            "tasks": p.tasks,
            "runnable": p.runnable,
            "busy": rates.map(|r| round(r.busy, 2)),
            "polls_per_s": rates.map(|r| r.polls_per_s.round()),
            "blocked": blocked_json(blocked, now),
        }));
    }
    if let Some(reason) = epoll_reason {
        warnings.push(format!(
            "{on_epoll} of {} workers run on the epoll driver, because io_uring cannot be used \
             here: {reason}",
            target.workers()
        ));
    }
    let refused = Cell::new(false);
    let read = |file: &Path| {
        let text = observe::read_file(file);
        if matches!(&text, Err(e) if e.kind() == io::ErrorKind::PermissionDenied) && file.exists() {
            refused.set(true);
        }
        text
    };
    let process = proc::process(&read);
    if let (Some(open), Some(limit)) = (process["open_fds"].as_u64(), process["fd_limit"].as_u64())
    {
        if limit > 0 && open * 10 >= limit * 8 {
            warnings.push(format!(
                "{open} of the process's {limit} file descriptors are open: new connections \
                 will soon fail with \"too many open files\""
            ));
        }
    }
    let limits = limits::limits(&read);
    if refused.get() && giong::sandbox::cannot_open_files() {
        warnings.push(
            "some of the process's figures and limits are missing: after giong::sandbox::seal \
             giong-mcp reads only the files it opened before. Start giong-mcp before the seal. If \
             it was, the process had no file descriptors left then, or it is in another cgroup \
             now"
            .into(),
        );
    }
    if let (Some(max), Some(current)) = (limits.pids_max, limits.pids_current) {
        if current * 10 >= max * 8 {
            warnings.push(format!(
                "{current} of the {max} processes and threads the cgroup allows (pids.max) are \
                 in use: past it, new threads fail (GIONG-E0020), blocking file work on epoll \
                 included"
            ));
        }
    }
    let hangs = target.hangs();
    if !hangs.is_empty() {
        let last = &hangs[hangs.len() - 1];
        warnings.push(format!(
            "the hang guard reported {} stall(s) of a worker (GIONG-E0027); the last: worker {} \
             blocked for {} ms in {}{}: see hangs",
            hangs.len(),
            last.worker,
            last.blocked.as_millis(),
            last.task
                .map_or("no task (the worker's own code)".to_string(), location),
            if last.ended { "" } else { ", still blocked" },
        ));
    }
    let stuck = target.stuck_waits();
    if let Some(last) = stuck.last() {
        warnings.push(format!(
            "the wait guard reported {} stuck wait(s) in giong::sync (GIONG-E0029); the last: \
             {} on worker {} waited {} ms in {} ({}){}: see stuck_waits",
            stuck.len(),
            last.task.map_or("a task".to_string(), location),
            last.worker,
            last.waited.as_millis(),
            wait_kind(last.on),
            wait_cause(last.cause),
            if last.ended { "" } else { ", still waiting" },
        ));
    }
    let memory = target.memory();
    if memory.stage > giong::observe::MemoryStage::Normal {
        if let Some(limit) = memory.limit {
            warnings.push(format!(
                "the process uses {} of its {limit}-byte memory limit (pressure {:.1}%): the \
                 runtime is at stage {}{}",
                memory.used,
                memory.pressure_percent,
                memory.stage.as_str(),
                match memory.stage {
                    giong::observe::MemoryStage::Refuse => {
                        ", refusing new connections and requests (GIONG-E0082)"
                    }
                    giong::observe::MemoryStage::Cut => {
                        ", closing the connections holding the most request bytes (GIONG-E0083)"
                    }
                    giong::observe::MemoryStage::Pause => {
                        ", pausing connections that hold part of a request"
                    }
                    _ => ", giving back the memory its workers keep",
                },
            ));
        }
    }
    json!({
        "giong_mcp": env!("CARGO_PKG_VERSION"),
        "process": process,
        "limits": limits::json(&limits),
        "runtime": {
            "workers": target.workers(),
            "workers_from": target.workers_from(),
            "shutting_down": target.is_shutdown(),
            "profiling": target.is_profiling(),
        },
        "workers": workers,
        "hangs": hangs.iter().map(hang_json).collect::<Vec<_>>(),
        "stuck_waits": stuck.iter().map(stuck_wait_json).collect::<Vec<_>>(),
        "memory": {
            "limit_bytes": memory.limit,
            "used_bytes": memory.limit.map(|_| memory.used),
            "pressure_percent": round(f64::from(memory.pressure_percent), 1),
            "stage": memory.stage.as_str(),
        },
        "warnings": warnings,
    })
}

/// A hang the runtime's hang guard reported (`Builder::hang_guard`).
fn hang_json(h: &giong::observe::Hang) -> Value {
    json!({
        "worker": h.worker,
        "task": h.task.map(location),
        "began_unix_ms": h
            .began
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64),
        "blocked_ms": h.blocked.as_millis() as u64,
        "ended": h.ended,
        "cpu_ms": h.cpu.map(|c| c.as_millis() as u64),
        "syscall": h.syscall,
    })
}

/// A wait the runtime's wait guard reported (`Builder::wait_guard`), in the
/// words of its line on stderr.
fn stuck_wait_json(w: &giong::observe::StuckWait) -> Value {
    json!({
        "cause": wait_cause(w.cause),
        "on": wait_kind(w.on),
        "value": w.value,
        "worker": w.worker,
        "task": w.task.map(location),
        "began_unix_ms": w
            .began
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64),
        "waited_ms": w.waited.as_millis() as u64,
        "ended": w.ended,
        "waiters": w.waiters,
        "holder": w.holder.as_ref().map(|h| json!({
            "worker": h.worker,
            "task": h.task.map(location),
            "same_task": h.same_task,
        })),
    })
}

fn wait_cause(cause: giong::observe::WaitCause) -> &'static str {
    use giong::observe::WaitCause;
    match cause {
        WaitCause::NotPolled => "not-polled",
        WaitCause::OwnTask => "own-task",
        WaitCause::Circle => "circle",
        WaitCause::Held => "held",
        WaitCause::Busy => "busy",
        _ => "other",
    }
}

fn wait_kind(kind: giong::observe::WaitKind) -> &'static str {
    use giong::observe::WaitKind;
    match kind {
        WaitKind::Mutex => "Mutex::lock",
        WaitKind::RwLockRead => "RwLock::read",
        WaitKind::RwLockWrite => "RwLock::write",
        WaitKind::Semaphore => "Semaphore::acquire",
        WaitKind::Send => "mpsc::Sender::send",
        _ => "other",
    }
}

/// How a worker got its driver: who chose it, why not io_uring, and the
/// kernel bugs giong works around.
fn driver_choice_json(c: &DriverChoice) -> Value {
    json!({
        "chosen_by": match c.chosen_by {
            ChosenBy::Builder => "builder",
            ChosenBy::Environment => "GIONG_DRIVER",
            _ => "automatic",
        },
        "io_uring_error": c.io_uring_error,
        "io_uring_error_code": c.io_uring_error_code.map(|code| code.to_string()),
        "kernel_workarounds": c
            .kernel_workarounds
            .iter()
            .map(|w| json!({ "name": w.name(), "description": w.description() }))
            .collect::<Vec<_>>(),
    })
}

async fn workers(state: &State) -> Value {
    let snaps = snapshots(state).await;
    state.sample_now();
    let now = Instant::now();
    let watch = state.watch.borrow();
    let list: Vec<Value> = snaps
        .into_iter()
        .enumerate()
        .map(|(w, snap)| {
            let p = state.target.pulse(w);
            let rates = watch.rates(w);
            let mut v = json!({
                "worker": w,
                "state": worker_state(p.state),
                "driver": p.driver.map(|d| d.name()),
                "counters": {
                    "ticks": p.ticks,
                    "polls": p.polls,
                    "parks": p.parks,
                    "idle_s": round(p.idle.as_secs_f64(), 3),
                    "spawned": p.spawned,
                },
                "last_second": rates.map(|r| json!({
                    "window_ms": r.window.as_millis() as u64,
                    "polls_per_s": r.polls_per_s.round(),
                    "ticks_per_s": r.ticks_per_s.round(),
                    "spawned_per_s": r.spawned_per_s.round(),
                    "busy": round(r.busy, 3),
                })),
                "blocked": blocked_json(watch.blocked(w, now), now),
            });
            let o = v.as_object_mut().expect("object");
            match snap {
                Ok(s) => {
                    o.insert("tasks", json!(s.tasks));
                    o.insert("runnable", json!(s.runnable));
                    o.insert("timers", json!(s.timers));
                    o.insert("io_in_flight", json!(s.io_in_flight));
                    o.insert(
                        "recv_buffers",
                        json!({ "total": s.recv_buffers, "free": s.recv_buffers_free }),
                    );
                    o.insert("draining", json!(s.draining));
                }
                Err(e) => {
                    o.insert("tasks", json!(p.tasks));
                    o.insert("runnable", json!(p.runnable));
                    o.insert("snapshot_error", json!(e));
                }
            }
            v
        })
        .collect();
    json!({ "workers": list })
}

async fn tasks(state: &State, args: &Map) -> Result<Value, String> {
    check_args(args, &["worker", "limit"])?;
    let n = state.target.workers() as u64;
    let only = int_arg(args, "worker", None, 0, n.saturating_sub(1))?;
    let limit = int_arg(args, "limit", Some(20), 1, 500)?.unwrap_or(20) as usize;
    let snaps = snapshots(state).await;
    let mut by_location: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut workers = Vec::new();
    let mut total = 0;
    for (w, snap) in snaps.iter().enumerate() {
        if only.is_some_and(|o| o != w as u64) {
            continue;
        }
        match snap {
            Ok(s) => {
                total += s.tasks;
                workers.push(json!({ "worker": w, "tasks": s.tasks }));
                for &(l, count) in &s.tasks_by_location {
                    by_location
                        .entry(location(l))
                        .or_insert_with(|| vec![0; snaps.len()])[w] += count;
                }
            }
            Err(e) => workers.push(json!({ "worker": w, "error": e })),
        }
    }
    let mut rows: Vec<(String, Vec<usize>)> = by_location.into_iter().collect();
    rows.sort_by(|a, b| {
        let (sa, sb) = (a.1.iter().sum::<usize>(), b.1.iter().sum::<usize>());
        sb.cmp(&sa).then_with(|| a.0.cmp(&b.0))
    });
    let locations = rows.len();
    let rows: Vec<Value> = rows
        .into_iter()
        .take(limit)
        .map(|(l, per)| {
            let count: usize = per.iter().sum();
            match only {
                Some(_) => json!({ "location": l, "tasks": count }),
                None => json!({ "location": l, "tasks": count, "per_worker": per }),
            }
        })
        .collect();
    Ok(json!({
        "total_tasks": total,
        "locations": locations,
        "by_location": rows,
        "workers": workers,
    }))
}

/// What one source reported on one worker.
type Stats = Vec<(&'static str, u64)>;

async fn sources(state: &State) -> Value {
    let snaps = snapshots(state).await;
    let mut groups: BTreeMap<(String, String), Vec<(usize, Stats)>> = BTreeMap::new();
    let mut unanswered = Vec::new();
    for (w, snap) in snaps.into_iter().enumerate() {
        match snap {
            Ok(s) => {
                for src in s.sources {
                    groups
                        .entry((src.kind.to_owned(), src.name))
                        .or_default()
                        .push((w, src.stats));
                }
            }
            Err(e) => unanswered.push(json!({ "worker": w, "error": e })),
        }
    }
    let list: Vec<Value> = groups
        .into_iter()
        .map(|((kind, name), per)| {
            let mut sum: Vec<(&'static str, u64)> = Vec::new();
            for (_, stats) in &per {
                for &(k, v) in stats {
                    match sum.iter_mut().find(|(key, _)| *key == k) {
                        Some((_, total)) => *total = total.saturating_add(v),
                        None => sum.push((k, v)),
                    }
                }
            }
            let object = |stats: &[(&'static str, u64)]| {
                Value::Object(
                    stats
                        .iter()
                        .map(|&(k, v)| (k.to_owned(), json!(v)))
                        .collect(),
                )
            };
            json!({
                "kind": kind,
                "name": name,
                "total": object(&sum),
                "per_worker": per.iter().map(|(w, stats)| {
                    let mut o = object(stats);
                    o.as_object_mut().expect("object").insert("worker", json!(w));
                    o
                }).collect::<Vec<_>>(),
            })
        })
        .collect();
    let mut out = json!({ "sources": list, "unanswered": unanswered });
    if list_is_empty(&out) {
        out.as_object_mut().expect("object").insert(
            "note",
            json!(
                "nothing is registered: giong-postgres, giong-mysql and giong-redis pools \
                   register themselves; other code can with giong::observe::register"
            ),
        );
    }
    out
}

/// Every giong-web app alive on each worker; workers serving the same
/// routes are grouped.
/// The grants alive in the process and the latest decisions they journaled.
/// Grants and their journal are process-wide, so no worker is asked.
#[cfg(feature = "unstable-grants")]
fn grants(args: &Map) -> Result<Value, String> {
    use giong::grant::{self, Verdict};
    check_args(args, &["limit"])?;
    let limit = int_arg(args, "limit", Some(50), 1, 1024)?.unwrap_or(50) as usize;
    let grants: Vec<Value> = grant::live()
        .iter()
        .map(|g| {
            let stats = g.stats();
            json!({
                "label": g.label(),
                "audit": g.is_audit(),
                // The lines of the text form, and what that never has.
                "rules": g.rules().lines().collect::<Vec<_>>(),
                "secrets": g.secrets(),
                "allowed": stats.allowed,
                "refused": stats.refused,
                "audited": stats.audited,
            })
        })
        .collect();
    let mut decisions = grant::recent_decisions();
    // Refusals first, then what audit mode let through; newest first in each.
    decisions.reverse();
    decisions.sort_by_key(|d| match d.verdict {
        Verdict::Refused => 0,
        Verdict::Audited => 1,
        _ => 2,
    });
    let decisions: Vec<Value> = decisions
        .iter()
        .take(limit)
        .map(|d| {
            let unix_ms =
                d.at.duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |t| t.as_millis() as u64);
            json!({
                "unix_ms": unix_ms,
                "grant": d.grant,
                "effect": d.effect,
                "target": d.target,
                "verdict": match d.verdict {
                    Verdict::Refused => "refused",
                    Verdict::Audited => "audited",
                    _ => "allowed",
                },
                "rule": d.rule,
            })
        })
        .collect();
    let mut out = json!({ "grants": grants, "decisions": decisions });
    if out["grants"].as_array().is_some_and(Vec::is_empty) {
        out.as_object_mut().expect("object").insert(
            "note",
            json!(
                "no capability grant is alive: the service runs no work under \
                 Grant::scope, or its grants have finished"
            ),
        );
    }
    Ok(out)
}

#[cfg(feature = "web")]
async fn routes(state: &State) -> Value {
    // giong-web registers its route lists with giong; without giong-web in
    // the process the lists are empty.
    let lists = ask_all(state, || async { giong::observe::route_lists() }).await;
    // Keyed by the app's JSON, in the order first seen.
    let mut apps: Vec<(String, Vec<usize>)> = Vec::new();
    let mut unanswered = Vec::new();
    for (w, answer) in lists.into_iter().enumerate() {
        match answer {
            Ok(list) => {
                for json in list {
                    match apps.iter_mut().find(|(j, _)| *j == json) {
                        Some((_, workers)) => workers.push(w),
                        None => apps.push((json, vec![w])),
                    }
                }
            }
            Err(e) => unanswered.push(json!({ "worker": w, "error": e })),
        }
    }
    let apps: Vec<Value> = apps
        .into_iter()
        .map(|(j, workers)| {
            let parsed: Value = giong_json::parse(&j).unwrap_or_else(
                |e| json!({ "routes": [], "error": format!("unreadable route list: {e}") }),
            );
            json!({ "workers": workers, "routes": parsed["routes"].clone() })
        })
        .collect();
    let mut out = json!({ "apps": apps, "unanswered": unanswered });
    if out["apps"].as_array().is_some_and(Vec::is_empty) {
        out.as_object_mut().expect("object").insert(
            "note",
            json!(
                "no giong-web app is alive on any worker: the service builds none, builds it \
                 after this call, or serves HTTP without giong-web"
            ),
        );
    }
    out
}

fn list_is_empty(out: &Value) -> bool {
    out["sources"].as_array().is_some_and(Vec::is_empty)
}

/// Turns profiling off again however the call ends, including when the
/// client goes away mid-way.
struct ProfileGuard<'a>(&'a State);

impl Drop for ProfileGuard<'_> {
    fn drop(&mut self) {
        self.0.target.set_profiling(false);
        self.0.profiling.set(false);
    }
}

/// Refuses to switch `what` on where work under a capability grant started
/// this server: it would change nothing, and what others have switched on
/// gives that work nothing.
pub(crate) fn may_switch_on(what: &str) -> Result<(), String> {
    match observe::by_granted_work() {
        true => Err(format!(
            "{what} cannot be switched on: work under a capability grant started this server, \
             and what is gathered about the whole service is not for that work to see. Start \
             giong-mcp outside every grant"
        )),
        false => Ok(()),
    }
}

async fn profile(state: &State, args: &Map) -> Result<Value, String> {
    check_args(args, &["duration_ms", "limit"])?;
    let duration_ms = int_arg(args, "duration_ms", Some(1000), 100, 10_000)?.unwrap_or(1000);
    let limit = int_arg(args, "limit", Some(20), 1, 500)?.unwrap_or(20) as usize;
    may_switch_on("profiling")?;
    if state.profiling.get() {
        return Err("a profile is already being taken; ask again when it is done".into());
    }
    if state.target.is_profiling() {
        return Err("profiling is already on, turned on by the service itself; \
                    giong-mcp leaves it alone"
            .into());
    }
    state.profiling.set(true);
    let guard = ProfileGuard(state);
    let window = Duration::from_millis(duration_ms);
    // Throw away whatever an earlier profile left behind.
    let _ = ask_all(state, || async { observe::take_profile() }).await;
    let before: Vec<_> = (0..state.target.workers())
        .map(|w| state.target.pulse(w))
        .collect();
    let start = Instant::now();
    state.target.set_profiling(true);
    giong::time::sleep(window).await;
    state.target.set_profiling(false);
    let elapsed = start.elapsed();
    let after: Vec<_> = (0..state.target.workers())
        .map(|w| state.target.pulse(w))
        .collect();
    let profiles = ask_all(state, || async { observe::take_profile() }).await;
    drop(guard);

    let secs = elapsed.as_secs_f64();
    let mut totals: BTreeMap<String, (u64, Duration, Duration)> = BTreeMap::new();
    let mut workers = Vec::new();
    for (w, result) in profiles.into_iter().enumerate() {
        let idle = after[w].idle.saturating_sub(before[w].idle);
        let busy = round((1.0 - idle.as_secs_f64() / secs).clamp(0.0, 1.0), 3);
        let list: Vec<PollProfile> = match result {
            Ok(list) => list.into_iter().filter(|p| !ours(p.location)).collect(),
            Err(e) => {
                workers.push(json!({
                    "worker": w,
                    "busy": busy,
                    "error": e,
                    "blocked_in": after[w].polling.map(location),
                }));
                continue;
            }
        };
        let in_tasks: Duration = list.iter().map(|p| p.total).sum();
        let polls: u64 = list.iter().map(|p| p.polls).sum();
        for p in &list {
            let e =
                totals
                    .entry(location(p.location))
                    .or_insert((0, Duration::ZERO, Duration::ZERO));
            e.0 += p.polls;
            e.1 += p.total;
            e.2 = e.2.max(p.max);
        }
        let top: Vec<Value> = list
            .iter()
            .take(limit)
            .map(|p| {
                json!({
                    "location": location(p.location),
                    "polls": p.polls,
                    "total_ms": ms(p.total),
                    "share": round(p.total.as_secs_f64() / secs, 3),
                    "mean_us": us(p.total / u32::try_from(p.polls.max(1)).unwrap_or(u32::MAX)),
                    "max_us": us(p.max),
                })
            })
            .collect();
        workers.push(json!({
            "worker": w,
            "busy": busy,
            "polls": polls,
            "in_tasks_ms": ms(in_tasks),
            "top": top,
        }));
    }
    let n = state.target.workers().max(1) as f64;
    let mut total: Vec<(String, (u64, Duration, Duration))> = totals.into_iter().collect();
    total.sort_by_key(|(_, (_, sum, _))| std::cmp::Reverse(*sum));
    let total: Vec<Value> = total
        .into_iter()
        .take(limit)
        .map(|(l, (polls, sum, max))| {
            json!({
                "location": l,
                "polls": polls,
                "total_ms": ms(sum),
                "share_of_all_workers": round(sum.as_secs_f64() / (secs * n), 3),
                "max_us": us(max),
            })
        })
        .collect();
    Ok(json!({
        "duration_ms": ms(elapsed),
        "total": total,
        "workers": workers,
        "note": "share: the part of the window a worker spent polling tasks spawned at that \
                 location. A location in giong-http's src/server.rs is the task of a \
                 connection: the time of the request handlers it runs, and of giong-http \
                 around them. busy: the part it was awake; the rest of the awake time went to \
                 the kernel (I/O) and to the runtime itself.",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn giong_http_connection_tasks_are_recognised() {
        for file in [
            "/root/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/giong-http-0.8.0/src/server.rs",
            "giong-http/src/server.rs",
            "/work/giong/giong-http/src/server.rs",
            "C:\\Users\\k\\.cargo\\registry\\src\\x\\giong-http-0.8.0\\src\\server.rs",
        ] {
            assert!(in_giong_http_server(file), "{file}");
        }
        for file in [
            "src/server.rs",
            "my-app/src/server.rs",
            "giong-http/src/client/pool.rs",
            "giong-web/src/server.rs",
        ] {
            assert!(!in_giong_http_server(file), "{file}");
        }
    }

    #[test]
    fn a_profile_dropped_mid_window_turns_profiling_off() {
        let rt = giong::Builder::new().workers(1).build().unwrap();
        let target = rt.handle();
        let service =
            std::thread::spawn(move || rt.run(|_| async { giong::shutdown_signal().await }));
        let state = State::new(target.clone(), Duration::from_millis(500));
        giong::block_on(async {
            let args = json!({ "duration_ms": 5000 }).as_object().unwrap().clone();
            {
                let mut call = std::pin::pin!(profile(&state, &args));
                let waited = giong::time::timeout(Duration::from_millis(200), call.as_mut()).await;
                assert!(waited.is_err());
                assert!(target.is_profiling(), "on during the window");
                assert!(state.profiling.get());
            }
            // The client went away: the call is dropped half-way.
            assert!(!target.is_profiling());
            assert!(!state.profiling.get());
        });
        target.shutdown();
        service.join().unwrap().unwrap();
    }
}
