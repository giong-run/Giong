//! The words of `giong dev` that control a runner instead of being one:
//! `--background`, `status`, `wait`, `restart`, `logs` and `stop`, and the
//! list of running `giong dev` processes behind `--all`.
//!
//! One project has one runner, in the foreground or in the background, and
//! these find it through `.giong/dev.json`, or through the list when that was
//! deleted ([`ask_for_state`]). A runner is asked to stop with a
//! file, `.giong/stop`, which it looks for on each poll; it then stops its
//! service gracefully and removes its state. Only a runner that does not
//! react gets a signal. `stop` then stops what giong started for the project
//! besides (`.giong/processes.json`: a database container, its data kept),
//! which the next `giong dev` starts again.
//!
//! `--all` reads `~/.giong/run/<pid>.json` (or `$GIONG_HOME/run`): each runner
//! writes its file when it starts and removes it when it stops; a file whose
//! process is gone is removed by the next reader.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::time::{Duration, Instant};

use giong_json::{json, Value};

use super::dev::{
    anothers_runner, is_process, is_runner, is_service, listen_by_flag, own_start, parent,
    pick_binary, runs_here, unix_ms,
};
use super::echo::Echo;
use crate::args::Args;
use crate::buildbox::Switch;
use crate::code::Code;
use crate::procs;
use crate::project::Project;
use crate::report::{Failure, Finding, Report, Severity};
use crate::service::{served_above, DevState, Endpoint, Service};
use crate::state;

/// Set in the environment of a runner that `--background` started.
pub const BACKGROUND_VAR: &str = "GIONG_DEV_BACKGROUND";

/// How long `--background` waits for the first build to serve.
const START_WAIT: Duration = Duration::from_secs(600);

/// How long `stop` waits for a runner to stop by itself (it gives its
/// service `--grace`, 30 s by default, to finish its requests).
const STOP_WAIT: Duration = Duration::from_secs(35);

/// The folder of running `giong dev` processes, one file each.
pub fn registry_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("GIONG_HOME").filter(|h| !h.is_empty()) {
        return Some(PathBuf::from(home).join("run"));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".giong").join("run"))
}

/// How long a command waits for a runner to write its state again. It looks for
/// the request many times a second, but not while it copies dependencies from
/// the build store, for one.
const STATE_WAIT: Duration = Duration::from_secs(5);

/// Adds this process, serving `root`, to the list.
pub fn register(root: &Path) {
    let Some(dir) = registry_dir() else { return };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    // None of these runs any more, or this start would have been refused. Where
    // nothing tells when a process started (Windows), a giong that gets the pid
    // of one would count as the runner.
    for (file, _) in entries_of(root) {
        let _ = fs::remove_file(file);
    }
    let doc = json!({"pid": std::process::id(), "pid_started": own_start(),
                     "root": root.display().to_string(), "started_at": unix_ms()});
    let _ = fs::write(
        dir.join(format!("{}.json", std::process::id())),
        format!("{doc}\n"),
    );
}

/// Removes this process from the list.
pub fn unregister() {
    if let Some(dir) = registry_dir() {
        let _ = fs::remove_file(dir.join(format!("{}.json", std::process::id())));
    }
}

/// The files of the list, each with what is in it.
fn entries() -> Vec<(PathBuf, Value)> {
    let files = registry_dir().and_then(|dir| fs::read_dir(dir).ok());
    let entry = |path: PathBuf| {
        let doc = giong_json::parse(&fs::read_to_string(&path).ok()?).ok()?;
        (doc["pid"].is_u64() && doc["root"].is_string()).then_some((path, doc))
    };
    let files = files.into_iter().flatten().flatten();
    files.filter_map(|file| entry(file.path())).collect()
}

/// Whether the process of `entry` is still the runner that added it to the
/// list (pids are reused).
fn still_runs(entry: &Value) -> bool {
    let pid = entry["pid"].as_u64();
    let mut when = entry["pid_started"].clone();
    if when.is_null() {
        // A giong before 1.6.38 says in dev.json alone when it started.
        let root = Path::new(entry["root"].as_str().unwrap_or(""));
        let state = written_state(root).unwrap_or(Value::Null);
        if state["pid"].as_u64() == pid {
            when = state["pid_started"].clone();
        }
    }
    // A runner asking (to name who holds a port) finds itself, which
    // `is_runner` never matches: nothing signals itself.
    if pid == Some(u64::from(std::process::id())) {
        return when.is_string() && when.as_str() == own_start().as_deref();
    }
    is_runner(pid, &when)
}

/// When each runner of the list that still runs was started, its project and
/// its pid, oldest first; files of processes that are gone are removed.
fn running() -> Vec<(u64, PathBuf, u64)> {
    let mut found = Vec::new();
    for (path, entry) in entries() {
        if !still_runs(&entry) {
            let _ = fs::remove_file(&path);
            continue;
        }
        found.push((
            entry["started_at"].as_u64().unwrap_or(0),
            PathBuf::from(entry["root"].as_str().unwrap_or("")),
            entry["pid"].as_u64().unwrap_or(0),
        ));
    }
    crate::order::sort(&mut found);
    found
}

/// The projects a live `giong dev` serves, oldest first.
pub fn registered() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = running().into_iter().map(|(_, root, _)| root).collect();
    roots.dedup();
    roots
}

/// The part of the list for `root`, by whatever name.
fn entries_of(root: &Path) -> Vec<(PathBuf, Value)> {
    let Ok(root) = fs::canonicalize(root) else {
        return Vec::new();
    };
    let mut entries = entries();
    entries.retain(|(_, entry)| {
        let served = entry["root"].as_str().map(fs::canonicalize);
        matches!(served, Some(Ok(served)) if served == root)
    });
    entries
}

/// The entry of the runner that serves `root`.
fn runner_of(root: &Path) -> Option<Value> {
    let mut entries = entries_of(root).into_iter().map(|(_, entry)| entry);
    entries.find(still_runs)
}

/// Has the runner of `root` write its `.giong` again when that was deleted while
/// it runs, by `git clean -fdx` for one, and says whether one was asked. The
/// runner does not do it by itself, since it cannot tell that from a slow
/// deletion of the whole project, which a new `.giong` keeps from finishing.
/// So only a command about this project asks, once and not in a loop.
pub fn ask_for_state(root: &Path) -> bool {
    let dir = state::dir(root);
    let written = dir.join("dev.json");
    if state::exists(&written) || runner_of(root).is_none() {
        return false;
    }
    // Not its parents: the project may be gone by now.
    let _ = fs::create_dir(&dir);
    if state::create(&dir.join(super::dev::STATE_FILE)).is_ok() {
        let until = Instant::now() + STATE_WAIT;
        while !state::exists(&written) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    true
}

/// The project whose `giong dev` a command said in `start` is about
/// ([`served_above`]), once a runner without its state was asked for it.
pub fn runner_above(start: &Path) -> Option<PathBuf> {
    for dir in crate::service::folders_above(start) {
        if state::exists(&state::dir(&dir).join("dev.json")) && crate::service::ours(&dir, start) {
            break;
        }
        if ask_for_state(&dir) {
            return Some(dir);
        }
    }
    served_above(start)
}

/// [`runner_above`] for a command that then looks for the service of the
/// project it is said in. Not for the page of the dashboard, which looks every
/// second.
pub fn ask_here() {
    let _ = std::env::current_dir().map(|cwd| runner_above(&cwd));
}

/// A word `giong dev` does not have: the command that does what the word
/// says in npm, docker compose and Rails, else the closest of its own.
pub fn unknown_word(word: &str) -> Failure {
    let words = "the words are status, wait, restart, logs and stop; arguments for the service go \
                 after --";
    let fix = match word {
        "start" | "run" | "up" | "server" | "watch" => {
            "giong dev alone runs the service (giong dev --background returns once it serves)"
                .to_string()
        }
        "reload" => "giong dev restart starts the service again without a build (a save does it \
                     by itself, with one)"
            .to_string(),
        "ps" | "ls" | "list" => {
            "giong dev status says what runs here (--all: in every project of this machine)"
                .to_string()
        }
        "tail" => {
            "giong dev logs --follow prints what the service writes, as it writes it".to_string()
        }
        "down" | "kill" | "quit" => {
            "giong dev stop stops the service and what giong started for it".to_string()
        }
        _ => crate::args::guess(
            "dev",
            word,
            &["status", "wait", "restart", "logs", "stop"],
            words,
        ),
    };
    Failure::new(Code::USAGE, format!("giong dev has no word {word:?}"), fix)
}

/// The project whose running `giong dev` serves `addr` on this machine, and
/// the binary it runs.
pub fn served_at(addr: SocketAddr) -> Option<(PathBuf, PathBuf)> {
    let here = std::env::current_dir().ok().and_then(|d| runner_above(&d));
    here.into_iter().chain(registered()).find_map(|root| {
        let state = read_state(&root)?;
        let same = state["addresses"]
            .as_array()
            .into_iter()
            .chain(state["listen"].as_array())
            .flatten()
            .filter_map(|a| a.as_str()?.parse::<SocketAddr>().ok())
            .any(|a| {
                a.port() == addr.port()
                    && (a.ip() == addr.ip()
                        || (addr.ip().is_loopback()
                            && (a.ip().is_loopback() || a.ip().is_unspecified())))
            });
        let exe = state["exe"].as_str().map(PathBuf::from)?;
        (same && is_runner(state["pid"].as_u64(), &state["pid_started"])).then_some((root, exe))
    })
}

/// Asks the `giong dev` that runs for `root` to start the service again on
/// the database `giong db` changed, and says whether one was asked. With
/// `only_failed`, only one whose service may have missed the database
/// ([`may_miss_a_database`]).
pub fn ask_restart(root: &Path, only_failed: bool) -> bool {
    let Some(root) = runner_above(root) else {
        return false;
    };
    let state = read_state(&root).unwrap_or(Value::Null);
    // A runner of an older giong does not know the request, nor the field, and
    // one with `--once` leaves it out.
    runs_here(&root, &state)
        && state.get("restart_taken_at").is_some()
        && (!only_failed || may_miss_a_database(&state))
        && state::replace(
            &state::dir(&root).join(super::dev::RESTART_FILE),
            b"giong db",
        )
        .is_ok()
}

/// Asks the `giong dev` that runs for `root` to stop its service, which may
/// have the project's SQLite file open, until the answer is dropped. None when
/// no runner is there that takes the request.
pub fn ask_let_go(root: &Path) -> Option<LetGo> {
    let root = runner_above(root)?;
    let state = read_state(&root)?;
    // As for [`ask_restart`]: a runner that knows the one request knows both.
    let takes = runs_here(&root, &state) && state.get("restart_taken_at").is_some();
    let request = state::dir(&root).join(super::dev::LET_GO_FILE);
    let asked =
        takes && state::replace(&request, std::process::id().to_string().as_bytes()).is_ok();
    asked.then_some(LetGo(root))
}

/// The service of the runner in this project stays stopped while this lives.
pub struct LetGo(PathBuf);

impl LetGo {
    /// Whether the runner has no service left that could have a file open.
    pub fn done(&self) -> bool {
        let state = read_state(&self.0).unwrap_or(Value::Null);
        state["services"].as_array().is_some_and(|s| s.is_empty())
    }
}

impl Drop for LetGo {
    fn drop(&mut self) {
        // Not the request of another command, which came after this one.
        if let_go_asked(&self.0) == Some(std::process::id().into()) {
            let _ = fs::remove_file(state::dir(&self.0).join(super::dev::LET_GO_FILE));
        }
    }
}

/// The process that asks the runner of `root` to let go of the database.
pub fn let_go_asked(root: &Path) -> Option<u64> {
    let request = state::dir(root).join(super::dev::LET_GO_FILE);
    state::read_to_string(&request).ok()?.parse().ok()
}

/// Whether the service of the runner that wrote `state` did not start, or has
/// exited, perhaps for want of a database that is there now: the runner waits
/// for a save. Also while it builds or starts one and nothing serves yet,
/// since that start may have looked for the database before it was there.
/// (After a failed build it is the code that is missing.)
fn may_miss_a_database(state: &Value) -> bool {
    match state["failure"]["stage"].as_str() {
        Some(stage) => stage != "build",
        None => state["service_pid"].is_null(),
    }
}

/// `.giong/dev.json` of `root`. Where its runner has not written it again yet
/// ([`ask_for_state`]), what the list has of that one: that it runs.
pub fn read_state(root: &Path) -> Option<Value> {
    written_state(root).or_else(|| {
        let runner = runner_of(root)?;
        let (pid, started) = (&runner["pid"], &runner["pid_started"]);
        Some(json!({"pid": pid, "pid_started": started, "starting": true,
                    "synced_at": null, "restart_taken_at": null}))
    })
}

fn written_state(root: &Path) -> Option<Value> {
    let text = state::read_to_string(&state::dir(root).join("dev.json")).ok()?;
    giong_json::parse(&text).ok()
}

/// [`read_state`] for the root that cargo names for the current directory, once
/// a runner without its state was asked for it; `None` when that root is not
/// [`crate::service::ours`].
pub(crate) fn state_here(root: &Path) -> Option<Value> {
    let cwd = std::env::current_dir().ok()?;
    if !crate::service::ours(root, &cwd) {
        return None;
    }
    ask_for_state(root);
    read_state(root)
}

/// The Cargo project around the current directory, for `giong dev` and its
/// words, which stop the processes and the containers that its `.giong`
/// names: refused when it is not [`crate::service::ours`].
pub(crate) fn project_here() -> Result<Project, Failure> {
    let project = Project::here()?;
    let cwd = std::env::current_dir().unwrap_or_default();
    if crate::service::ours(&project.root, &cwd) {
        return Ok(project);
    }
    let root = project.root.display();
    Err(Failure::new(
        Code::NOT_A_PROJECT,
        format!("the project here is {root}, as cargo says, and its .giong is another user's"),
        format!(
            "in a project that you share with that user, run giong in {root} itself, where not \
             everyone may write (chmod o-w {root}); else move yours out of {root}, or give it a \
             [workspace] table in a Cargo.toml of its own"
        ),
    ))
}

/// The project root for the control words: the nearest directory with a
/// `.giong` folder (a workspace keeps it at its root, above the member the
/// command may run in), else the Cargo project around the current directory.
/// Not above the checkout's own top ([`served_above`]): `giong dev stop` in a
/// git worktree kept inside the main checkout must not stop the main one's
/// runner, nor `giong dev wait` answer for it.
fn root_here() -> Result<PathBuf, Failure> {
    let served = std::env::current_dir().ok().and_then(|d| runner_above(&d));
    match served {
        Some(dir) => Ok(dir),
        None => Ok(project_here()?.root),
    }
}

/// How long after its answer a request that failed is in `dev.json`:
/// giong-web writes its log every 10 ms and the runner passes on what it read
/// at every slice of its wait (25 ms), with some room for both.
const LOG_DELAY: Duration = Duration::from_millis(50);

/// Waits until `dev.json` holds the errors of the requests answered before
/// now, when the service serves: `curl` and then `giong dev status` is how a
/// `500` is looked into, and nothing says that a log line is on its way.
/// (`--all`, which lists projects, does not wait.) Whether the runner lives
/// is not asked: only one that was killed leaves a `dev.json` that says it
/// serves.
pub(crate) fn let_the_log_arrive(root: &Path) {
    let state = read_state(root).unwrap_or(Value::Null);
    if state["service_pid"].is_u64() {
        std::thread::sleep(LOG_DELAY);
    }
}

/// How long `giong dev status` waits for the service's giong-mcp: it answers
/// within a millisecond or two, from a thread that no handler can hold.
const ASK_SERVICE: Duration = Duration::from_millis(500);

/// The workers of the service of `root` that a task holds right now, as one
/// finding. Such a service looks well in everything giong dev knows of it: it
/// runs, its build is good, and a request gets no answer and no log line.
fn stuck_workers(root: &Path) -> Option<Finding> {
    held_in(&overview_of(root, ASK_SERVICE)?)
}

/// What the giong-mcp of the service of `root` says of it, when it says it
/// within `limit`.
fn overview_of(root: &Path, limit: Duration) -> Option<Value> {
    let state = DevState::read(root)?;
    let service = Service {
        endpoint: Endpoint::Unix(state.mcp_socket?),
        token: state.mcp_token,
        found_in: ".giong/dev.json".into(),
    };
    let (answer, answered) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = answer.send(service.call("overview", json!({})));
    });
    answered.recv_timeout(limit).ok()?.ok()
}

fn held_in(overview: &Value) -> Option<Finding> {
    let mut stuck = super::top::findings(overview)
        .into_iter()
        .filter(|f| f.code == Code::WORKER_BLOCKED);
    let mut first = stuck.next()?;
    let more = stuck.count();
    if more > 0 {
        first.title = format!("{} workers are stuck, each in one task", more + 1);
    }
    first.fix = format!(
        "giong check names the blocking calls it knows, by file and line. Else {}",
        first.fix
    );
    // It may end by itself: the service runs, and status says so.
    first.severity = Severity::Warning;
    Some(first)
}

/// How long the runner gets to write what became of a service that ended.
/// It looks every 250 ms ([`crate::watch::POLL`]), and reads the last output
/// first.
const END_WRITTEN: Duration = Duration::from_secs(3);

/// `dev.json`, whether its runner runs, and the pid of its service when that
/// runs too. A pid counts only while it is still the process `dev.json`
/// names: a killed runner leaves the file behind, and its pids get reused.
///
/// The file is read before the processes are looked at, and a service may end
/// in between. The runner writes `building` before it ends one for the next
/// build, and why when one ended by itself, so a file that says "serves"
/// about a service that is gone is an old one: it is read again (#1220).
fn state_and_processes(root: &Path) -> (Value, bool, Option<u64>) {
    let until = Instant::now() + END_WRITTEN;
    loop {
        let state = read_state(root).unwrap_or(Value::Null);
        if anothers_runner(root, &state).is_some() {
            // Of another user's service the system may say nothing.
            let service = state["service_pid"].as_u64();
            return (state, true, service);
        }
        let runner = state["pid"].as_u64();
        let running = is_runner(runner, &state["pid_started"]);
        let named = state["service_pid"].as_u64().filter(|_| running);
        let when = &state["service_started"];
        let service = named.filter(|p| is_service(Some(*p), when, runner.unwrap_or(0)));
        // Not for one that runs and cannot be taken for the runner's (under a
        // debugger on macOS, which becomes its parent).
        let gone = named.is_some() && when.is_string() && !is_process(named, when);
        let says_serves = state["build"]["state"] != "building" && state["starting"] != true;
        if !(gone && says_serves) || Instant::now() > until {
            return (state, running, service);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// What runs for `root`: the fields of `giong dev status`, and findings when
/// its runner runs but does not serve.
pub fn project_status(root: &Path) -> (Value, Vec<Finding>) {
    let (state, running, service_pid) = state_and_processes(root);
    let pid = state["pid"].as_u64();
    let addresses: Vec<String> = state["addresses"]
        .as_array()
        .or_else(|| state["listen"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|a| a.as_str().map(String::from))
        .collect();
    let urls: Vec<String> = addresses.iter().map(|a| format!("http://{a}")).collect();
    let build = if running {
        state["build"].clone()
    } else {
        Value::Null
    };
    let build_state = build["state"].as_str().unwrap_or("");
    let word = if !running {
        "stopped"
    } else if build_state == "building" {
        "building"
    } else if state["starting"] == true {
        "starting"
    } else if service_pid.is_some() {
        "serving"
    } else {
        "failed"
    };
    let failure = if running {
        state["failure"].clone()
    } else {
        Value::Null
    };
    let mut findings = Vec::new();
    // Why nothing serves, as the runner recorded it (a runner older than this
    // field leaves it out): the code, the cause, the last lines and the fix.
    if word == "failed" && failure.is_object() {
        let mut f = finding_from_json(&failure).unwrap_or_else(|| {
            Finding::new(
                Code::SERVICE_EXITED,
                Severity::Error,
                "giong dev runs, but nothing serves",
            )
        });
        f.severity = Severity::Error;
        if f.fix.is_empty() {
            f.fix = "fix the cause and save: giong dev builds and starts it again".into();
        }
        findings.push(f);
    } else if running && build_state == "failed" {
        findings.push(
            Finding::new(Code::BUILD_FAILED, Severity::Error, "the last build failed")
                .detail(build["error"].as_str().unwrap_or("").to_string())
                .fix(if service_pid.is_some() {
                    "fix the error and save: giong dev builds again by itself (the previous build \
                 keeps serving until then)"
                } else {
                    "fix the error and save: giong dev builds again by itself"
                }),
        );
    } else if word == "failed" {
        findings.push(
            Finding::new(
                Code::SERVICE_EXITED,
                Severity::Error,
                "giong dev runs, but its service has stopped",
            )
            .fix("giong dev logs shows its last lines; fix the cause and save a file to start it again"),
        );
    }
    // Of builds before: one that was given up for a newer save, or that the
    // next one replaced before anybody looked.
    let alarms = state["alarms"].as_array().filter(|_| running);
    findings.extend(alarms.into_iter().flatten().filter_map(finding_from_json));
    let all = procs::list(root);
    for e in all.iter().filter(|e| !e.is_safe()) {
        findings.push(unsafe_entry(e));
    }
    let processes: Vec<Value> = all
        .iter()
        .filter(|e| e.is_safe())
        .map(|e| {
            let mut v = procs::to_json(e);
            v["running"] = json!(container_running(&e.engine, &e.name));
            v
        })
        .collect();
    let log = root.join(".giong").join("dev.log");
    let runner_log = root.join(".giong").join("runner.log");
    let background = running && state["background"].as_bool().unwrap_or(false);
    let doc = json!({
        "root": root.display().to_string(),
        "running": running,
        "pid": pid.filter(|_| running),
        "service_pid": service_pid,
        // Which of the project's binaries it serves (null from the runner
        // of a giong that did not say).
        "package": if running { state["package"].clone() } else { Value::Null },
        "bin": if running { state["bin"].clone() } else { Value::Null },
        "release": if running { state["release"].clone() } else { Value::Null },
        "state": word,
        "urls": if running { json!(urls) } else { json!([]) },
        "addresses": if running { json!(addresses) } else { json!([]) },
        "build": build,
        "failure": failure,
        "restarts": if running { state["restarts"].clone() } else { Value::Null },
        "log": log.is_file().then(|| log.display().to_string()),
        "runner_log": (background && runner_log.is_file()).then(|| runner_log.display().to_string()),
        "background": background,
        "started_at": if running { state["started_at"].clone() } else { Value::Null },
        "processes": processes,
        // The last panics and 5xx answers of the build that serves (or of
        // the last one started, when none does), read from its output, and
        // the first warnings of the last build.
        "recent_errors": if running && state["recent_errors"].is_array() {
            state["recent_errors"].clone()
        } else {
            json!([])
        },
        "warnings": if running { state["warnings"].clone() } else { Value::Null },
        // What the project writes itself as it is built or starts: no change
        // to build again for when it is written then.
        "own_files": if running && state["own_files"].is_array() {
            state["own_files"].clone()
        } else {
            json!([])
        },
        // `giong dev --warm`: where the builds of giong check and giong
        // test run ahead are (null without --warm).
        "warm": if running { state["warm"].clone() } else { Value::Null },
    });
    (doc, findings)
}

/// An entry of `.giong/processes.json` giong will not act on.
fn unsafe_entry(e: &procs::Entry) -> Finding {
    Finding::new(
        Code::USAGE,
        Severity::Warning,
        format!(
            ".giong/processes.json names {:?} run by {:?}, which giong does not run",
            e.name, e.engine
        ),
    )
    .detail("giong only runs docker or podman, on a container that giong db up named")
    .fix("remove the entry from .giong/processes.json (giong db up writes valid ones)")
}

/// Whether a container runs: `None` when its engine cannot be asked. Only
/// for an entry that [`procs::Entry::is_safe`] accepts.
fn container_running(engine: &str, name: &str) -> Option<bool> {
    if !matches!(engine, "docker" | "podman") {
        return None;
    }
    let out = Process::new(engine)
        .args(["inspect", "--format", "{{.State.Running}}", name])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim() == "true")
    } else {
        // No such container (removed by hand): not running.
        Some(false)
    }
}

/// Whether docker or podman says that the container it was to stop does not
/// exist.
fn is_gone(out: &std::process::Output) -> bool {
    let said = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
    !out.status.success() && said.contains("no such container")
}

/// Lines for people about one project's status.
fn status_lines(p: &Value) -> Vec<String> {
    let root = p["root"].as_str().unwrap_or("");
    let mut out = Vec::new();
    if p["running"] == true && p["restarts"].is_null() {
        // Known from the list alone ([`read_state`]).
        out.push(format!(
            "giong dev runs in {root} (pid {}), and its .giong was deleted: giong dev status \
             there has it written again and says what it serves",
            p["pid"]
        ));
    } else if p["running"] == true {
        let urls: Vec<&str> = p["urls"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        // Without an address giong dev knows (a worker that serves nothing,
        // or a service that chooses its own), it runs rather than serves.
        let serves = if urls.is_empty() {
            "runs".to_string()
        } else {
            format!("serves on {}", urls.join(", "))
        };
        let how = match p["state"].as_str() {
            Some("serving") if urls.is_empty() => {
                "runs the service (no address known to giong dev: giong dev logs shows its \
                 output)"
                    .to_string()
            }
            Some("serving") => serves,
            Some("building") if p["service_pid"].is_u64() => {
                format!("is building; the previous build {serves}")
            }
            Some("building") => "is building".to_string(),
            Some("starting") if p["service_pid"].is_u64() => {
                format!("is starting the new build; the previous build {serves}")
            }
            Some("starting") => "is starting the service".to_string(),
            _ => match p["failure"]["stage"].as_str() {
                Some(stage @ ("build" | "start")) => format!(
                    "runs, but nothing serves: {}{}",
                    if stage == "build" {
                        "the last build failed"
                    } else {
                        "the new build stopped before it served"
                    },
                    if p["failure"]["stopped_pid"].is_u64() {
                        " (the build before it was stopped, so no old code answers)"
                    } else {
                        ""
                    }
                ),
                Some(_) => "runs, but nothing serves: the service stopped".to_string(),
                None => "runs, but nothing serves".to_string(),
            },
        };
        let restarts = p["restarts"].as_u64().unwrap_or(0);
        out.push(format!(
            "giong dev {how} (pid {}{}{}, {restarts} restart{}) in {root}",
            p["pid"],
            if p["background"] == true {
                ", in the background"
            } else {
                ""
            },
            if p["build"]["build_sandbox"]["on"] == true {
                ", builds in the sandbox"
            } else {
                ""
            },
            if restarts == 1 { "" } else { "s" },
        ));
        for e in p["recent_errors"].as_array().into_iter().flatten() {
            // The panic that stopped the service is the finding below, with
            // its backtrace: once is enough.
            let message = e["message"].as_str().unwrap_or("");
            let told = p["failure"]["detail"]
                .as_str()
                .is_some_and(|d| e["method"].is_null() && d.contains(message));
            if !told {
                out.push(format!("  {}", runtime_error_line(e)));
            }
        }
        let warnings = p["warnings"]["count"].as_u64().unwrap_or(0);
        if warnings > 0 {
            let first: Vec<String> = p["warnings"]["first"]
                .as_array()
                .into_iter()
                .flatten()
                .take(3)
                .map(|w| {
                    let at = match (w["file"].as_str(), w["line"].as_u64()) {
                        (Some(f), Some(l)) => format!(" ({f}:{l})"),
                        _ => String::new(),
                    };
                    format!("{}{at}", w["title"].as_str().unwrap_or(""))
                })
                .collect();
            out.push(format!(
                "  The last build has {warnings} {}: {}{} (giong check lists them)",
                if warnings == 1 { "warning" } else { "warnings" },
                first.join("; "),
                if warnings as usize > first.len() {
                    "; ..."
                } else {
                    ""
                }
            ));
        }
        out.push("  Output: giong dev logs. Stop: giong dev stop.".to_string());
    } else {
        out.push(format!("giong dev does not run in {root}"));
    }
    for e in p["processes"].as_array().into_iter().flatten() {
        let state = match e["running"].as_bool() {
            Some(true) => "running",
            Some(false) => "stopped",
            None => "unknown",
        };
        out.push(format!(
            "  {} {} ({}): {state}, started by {}",
            e["kind"].as_str().unwrap_or(""),
            e["name"].as_str().unwrap_or(""),
            e["engine"].as_str().unwrap_or(""),
            e["started_by"].as_str().unwrap_or(""),
        ));
    }
    out
}

/// What to know about how the runner's builds are switched into the build
/// sandbox or out of it, a sentence each.
fn build_notes(p: &Value) -> Vec<&str> {
    let notes = p["build"]["build_sandbox"]["notes"].as_array();
    notes
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// One runtime error of `recent_errors`, for people, on one line: what
/// happened, the request when it is known, the message and the place.
fn runtime_error_line(e: &Value) -> String {
    let what = match (e["kind"].as_str(), e["status"].as_u64()) {
        (Some("error"), Some(status)) => format!("Answered {status}"),
        _ => "Panicked".to_string(),
    };
    let request = match (
        e["method"].as_str(),
        e["path"].as_str(),
        e["route"].as_str(),
    ) {
        (Some(m), Some(p), Some(r)) if r != p => format!("{m} {p} (route {r}): "),
        (Some(m), Some(p), _) => format!("{m} {p}: "),
        // An app without a Logger: its log line names the route only.
        (Some(m), None, Some(r)) => format!("{m} (route {r}): "),
        _ => String::new(),
    };
    let at = match (e["file"].as_str(), e["line"].as_u64()) {
        (Some(f), Some(l)) => format!(" at {f}:{l}:{}", e["column"].as_u64().unwrap_or(1)),
        _ => String::new(),
    };
    // What a client sent can be in the cause: no control character of it
    // reaches the terminal.
    let message: Vec<&str> = e["message"]
        .as_str()
        .unwrap_or("")
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect();
    format!("{what}: {request}{}{at}", message.join(" "))
}

/// `giong dev status [--all]`. With `--all` no runner is asked for a state that
/// was deleted ([`ask_for_state`]): the other projects are not this command's.
pub fn status(args: &Args) -> Result<Report, Failure> {
    let mut report = Report::new("dev");
    if args.has("all") {
        let roots = registered();
        let mut projects = Vec::new();
        for root in &roots {
            let (p, findings) = project_status(root);
            for l in status_lines(&p) {
                report.line(l);
            }
            for n in build_notes(&p) {
                report.line(format!("  Note: {n}."));
            }
            for f in findings {
                report.push(f);
            }
            projects.push(p);
        }
        if roots.is_empty() {
            report.line("No giong dev runs on this machine.");
        }
        report.data("projects", json!(projects));
        return Ok(report);
    }
    let root = root_here()?;
    let_the_log_arrive(&root);
    let (p, findings) = project_status(&root);
    for l in status_lines(&p) {
        report.line(l);
    }
    for n in build_notes(&p) {
        report.line(format!("  Note: {n}."));
    }
    for f in findings {
        report.push(f);
    }
    if p["service_pid"].is_u64() {
        if let Some(f) = stuck_workers(&root) {
            report.push(f);
        }
    }
    if let Value::Object(fields) = p {
        for (k, v) in fields {
            report.data(&k, v);
        }
    }
    Ok(report)
}

/// How long `giong dev wait` waits by default.
const WAIT_DEFAULT: u64 = 120;

/// `giong dev wait [--timeout S]`: returns once the build of the files as
/// they are now serves (a new build, or the one that served kept because
/// the new one came out the same), or has failed, with the status.
///
/// Without a race: the waiter takes the time, then asks the runner
/// (`.giong/wait`) to look at the files now. The runner takes the request,
/// looks, builds and serves what changed (or fails), and only then writes
/// the time it took the request at as `synced_at`. A `synced_at` at or
/// after the waiter's time means a look that began after every save the
/// waiter made before it asked, with its outcome in the same `dev.json`.
pub fn wait(args: &Args) -> Result<Report, Failure> {
    ask_and_wait(
        args,
        &Asks {
            word: "wait",
            file: super::dev::WAIT_FILE,
            says: "",
            answered: "synced_at",
            older: "cannot be waited for",
            nothing_to: "there is no build to wait for",
            until: "the build of the files served",
            timed_out: "the build of the files did not serve or fail",
            serves: "The files as they are now serve",
            fails: "The build of the files as they are now did not serve",
        },
    )
}

/// `giong dev restart [--timeout S]`: the service starts again, without a
/// build when the last one worked, and it returns once the new process serves
/// or has failed, as [`wait`] does and with the same document.
///
/// The request (`.giong/restart`) is taken by the next start of the service,
/// whatever it is for, or by a failed build that this start needed. The
/// runner then writes the time as `restart_taken_at`, in the same `dev.json`
/// that says `starting` (or that it failed). A time at or after this one's,
/// with nothing under way, is the outcome of a process started after it was
/// asked for. A request that is still there is another one's, made after that
/// start: the process that serves now is about to be replaced.
pub fn restart(args: &Args) -> Result<Report, Failure> {
    ask_and_wait(
        args,
        &Asks {
            word: "restart",
            file: super::dev::RESTART_FILE,
            says: super::dev::RESTART_WORD,
            answered: "restart_taken_at",
            older: "does not know this word",
            nothing_to: "there is no service to start again",
            until: "the service served again",
            timed_out: "the service did not start again or fail",
            serves: "The service started again",
            fails: "The service did not start again",
        },
    )
}

/// A request to the runner that is answered in `dev.json`.
struct Asks {
    word: &'static str,
    /// The file in `.giong/` that asks, and what it holds.
    file: &'static str,
    says: &'static str,
    /// The field with the time of the last request that has its outcome.
    answered: &'static str,
    /// What to say about a runner that does not write that field, about no
    /// runner, about one that ended before `until`, and about the outcome.
    older: &'static str,
    nothing_to: &'static str,
    until: &'static str,
    timed_out: &'static str,
    serves: &'static str,
    fails: &'static str,
}

/// Asks the runner of this project and returns the status once it has done
/// what was asked, or has failed.
fn ask_and_wait(args: &Args, asks: &Asks) -> Result<Report, Failure> {
    let limit = Duration::from_secs(
        args.number::<u64>("timeout")?
            .unwrap_or(WAIT_DEFAULT)
            .min(86_400),
    );
    let root = root_here()?;
    let not_running = |what: String| {
        Failure::new(
            Code::NO_SERVICE,
            what,
            format!(
                "start giong dev (giong dev --background in this project){}",
                if asks.word == "wait" {
                    ", then giong dev wait"
                } else {
                    ""
                }
            ),
        )
    };
    let started = Instant::now();
    let state = read_state(&root).unwrap_or(Value::Null);
    if !runs_here(&root, &state) {
        return Err(not_running(format!(
            "giong dev does not run in {}, so {}",
            root.display(),
            asks.nothing_to
        )));
    }
    if asks.word == "restart" && state["once"] == true {
        return Err(Failure::new(
            Code::USAGE,
            "the giong dev running here was started with --once: it runs the service one time, \
             until it exits, and takes no request to start it again",
            "giong dev stop, then giong dev --background",
        ));
    }
    if state.get(asks.answered).is_none() {
        return Err(Failure::new(
            Code::USAGE,
            format!(
                "the giong dev running here was started by an older giong, which {}",
                asks.older
            ),
            "giong dev stop, then giong dev --background with this giong",
        ));
    }
    let asked = unix_ms();
    let request = state::dir(&root).join(asks.file);
    state::replace(&request, asks.says.as_bytes()).map_err(|e| {
        Failure::new(
            Code::USAGE,
            format!("{} cannot be written: {e}", request.display()),
            "check that the project directory is writable and that .giong is a folder of its own, not a link",
        )
    })?;
    let (p, findings) = loop {
        // Looked for before the state is read: a request taken in between
        // has the runner at work in that state, or in a later one.
        let taken = !state::exists(&request);
        let state = read_state(&root).unwrap_or(Value::Null);
        if !runs_here(&root, &state) {
            return Err(not_running(format!(
                "giong dev stopped in {} before {}",
                root.display(),
                asks.until
            )));
        }
        // A build of a later save already under way: its outcome is the
        // answer (the files changed again after the waiter asked).
        let settled = state["build"]["state"] != "building" && state["starting"] != true;
        let answered = state[asks.answered].as_u64().is_some_and(|at| at >= asked);
        if settled && answered && (taken || asks.word == "wait") {
            // Read anew, so another build or start may have begun since (a
            // save, a second `giong dev restart`), or the runner ended.
            let status = project_status(&root);
            if matches!(status.0["state"].as_str(), Some("serving" | "failed")) {
                break status;
            }
        }
        if started.elapsed() >= limit {
            // A start that was asked for is still wanted, and the request may
            // be somebody else's too.
            if asks.word == "wait" {
                let _ = fs::remove_file(&request);
            }
            let (p, _) = project_status(&root);
            return Err(Failure::new(
                Code::DEV_WAIT_TIMEOUT,
                format!(
                    "{} within {} s (giong dev is {})",
                    asks.timed_out,
                    limit.as_secs(),
                    p["state"].as_str().unwrap_or("running")
                ),
                "giong dev status says where it is and giong dev logs what the service printed; for a build that takes longer, give a larger --timeout",
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let waited = started.elapsed();
    let mut report = Report::new("dev");
    // A warning (an alarm of an earlier build) is none of this one.
    let serves = findings.iter().all(|f| f.severity != Severity::Error);
    report.line(if serves {
        format!("{} (waited {:.1} s).", asks.serves, waited.as_secs_f64())
    } else {
        format!("{} (waited {:.1} s):", asks.fails, waited.as_secs_f64())
    });
    for l in status_lines(&p) {
        report.line(l);
    }
    for f in findings {
        report.push(f);
    }
    if let Value::Object(fields) = p {
        for (k, v) in fields {
            report.data(&k, v);
        }
    }
    report.data("waited_ms", json!(waited.as_millis() as u64));
    Ok(report)
}

/// `giong dev logs [--lines N]`: the end of the service's output.
pub fn logs(args: &Args) -> Result<Report, Failure> {
    let n = args.number::<usize>("lines")?.unwrap_or(50).min(100_000);
    let root = root_here()?;
    let path = state::dir(&root).join("dev.log");
    if args.has("follow") && project_status(&root).0["running"] == true {
        return follow(&root, &path, n, args.json());
    }
    let mut report = Report::new("dev");
    let text = match log_text(&path, n) {
        Ok(text) => text,
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(Failure::new(
                Code::USAGE,
                format!("{} cannot be read: {e}", path.display()),
                "remove it and run giong dev again: giong writes its own .giong files",
            ));
        }
        Err(_) => {
            report.line(format!(
                "No output yet: giong dev has not run in {}",
                root.display()
            ));
            report.data("log", Value::Null);
            report.data("lines", json!([]));
            return Ok(report);
        }
    };
    let all: Vec<&str> = text.lines().collect();
    let tail = &all[all.len().saturating_sub(n)..];
    // For people, backtraces keep the project's own frames (the panic's
    // message would otherwise scroll away under a hundred frames of the
    // standard library); the JSON has every line as it is.
    let owned: Vec<String> = all.iter().map(|l| l.to_string()).collect();
    let shown = super::dev::trim_backtraces(&owned, Some(&root));
    for l in &shown[shown.len().saturating_sub(n)..] {
        report.line(l.clone());
    }
    report.data("log", json!(path.display().to_string()));
    report.data("lines", json!(tail));
    if args.has("follow") {
        report.line(format!(
            "giong dev does not run in {}, so no new lines will come",
            root.display()
        ));
    }
    // A build that failed wrote nothing to the service's output: its
    // errors come as the finding giong dev status gives.
    let (p, _) = project_status(&root);
    if p["state"] == "failed" && p["failure"]["stage"] == "build" {
        if let Some(f) = finding_from_json(&p["failure"]) {
            report.push(f);
        }
    }
    Ok(report)
}

/// How often `giong dev logs --follow` looks for new output.
const FOLLOW_POLL: Duration = Duration::from_millis(100);

/// `giong dev logs --follow`: the last `n` lines, then every new one as it
/// comes, until giong dev stops (or Ctrl-C). The log moving to
/// `dev.log.1` ([`super::dev::rotated`]) is followed: the old file is read
/// to its end, then the new one from its start. With `--json`, one
/// `{"event": "line", "line": ...}` object per line, then the report.
fn follow(root: &Path, path: &Path, n: usize, json: bool) -> Result<Report, Failure> {
    let cannot = |e: std::io::Error| {
        Failure::new(
            Code::USAGE,
            format!("{} cannot be read: {e}", path.display()),
            "remove it and run giong dev again: giong writes its own .giong files",
        )
    };
    let mut file = state::open_read(path).map_err(cannot)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(cannot)?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    // A last line still being written is printed once it ends.
    let mut partial = match text.rfind('\n') {
        Some(end) => text.split_off(end + 1).into_bytes(),
        None => std::mem::take(&mut text).into_bytes(),
    };
    if text.lines().count() < n {
        if let Ok(older) = state::read(&super::dev::rotated(path)) {
            let mut all = String::from_utf8_lossy(&older).into_owned();
            if !all.is_empty() && !all.ends_with('\n') {
                all.push('\n');
            }
            all.push_str(&text);
            text = all;
        }
    }
    let all: Vec<&str> = text.lines().collect();
    // Written in batches, flushed after each read of the log: a line per
    // system call cannot keep up with a service that prints a lot.
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let mut shown = 0usize;
    // For people, a backtrace is cut as `giong dev logs` cuts it.
    let mut echo = Echo::new(root, Path::new(""));
    let first = if json {
        Vec::new()
    } else {
        last_shown(&all, n, &mut echo)
    };
    if out.write_all(&first).is_err() {
        return Ok(Report::new("dev").quiet());
    }
    let mut emit = |out: &mut std::io::BufWriter<std::io::StdoutLock>, line: &str| -> bool {
        shown += 1;
        if json {
            writeln!(out, "{}", json!({"event": "line", "line": line})).is_ok()
        } else {
            out.write_all(&echo.line(format!("{line}\n").as_bytes()))
                .is_ok()
        }
    };
    let raw = if json { n } else { 0 };
    for line in &all[all.len().saturating_sub(raw)..] {
        if !emit(&mut out, line) {
            return Ok(Report::new("dev").quiet());
        }
    }
    if out.flush().is_err() {
        return Ok(Report::new("dev").quiet());
    }
    let mut checked = Instant::now();
    loop {
        let mut chunk = Vec::new();
        let _ = file.read_to_end(&mut chunk);
        partial.extend_from_slice(&chunk);
        // Every whole line, then what is left kept for the next read (taken
        // off the front once: a read can bring megabytes).
        let mut start = 0;
        while let Some(len) = partial[start..].iter().position(|b| *b == b'\n') {
            let line = String::from_utf8_lossy(&partial[start..start + len]);
            if !emit(&mut out, line.trim_end_matches('\r')) {
                return Ok(Report::new("dev").quiet());
            }
            start += len + 1;
        }
        partial.drain(..start);
        if out.flush().is_err() {
            return Ok(Report::new("dev").quiet());
        }
        if !chunk.is_empty() {
            continue;
        }
        if moved_aside(&file, path) {
            // The old file is complete: the runner writes only to the new.
            if let Ok(f) = state::open_read(path) {
                let mut rest = Vec::new();
                let _ = file.read_to_end(&mut rest);
                partial.extend_from_slice(&rest);
                if !partial.is_empty() && !partial.ends_with(b"\n") {
                    partial.push(b'\n');
                }
                file = f;
                continue;
            }
        }
        if checked.elapsed() >= Duration::from_millis(500) {
            checked = Instant::now();
            if project_status(root).0["running"] != true {
                // What it wrote last, then the end.
                let mut rest = Vec::new();
                let _ = file.read_to_end(&mut rest);
                partial.extend_from_slice(&rest);
                for line in String::from_utf8_lossy(&partial).lines() {
                    if !emit(&mut out, line) {
                        return Ok(Report::new("dev").quiet());
                    }
                }
                let _ = out.write_all(&echo.rest());
                let _ = out.flush();
                break;
            }
        }
        std::thread::sleep(FOLLOW_POLL);
    }
    drop(out);
    let mut report = Report::new("dev");
    report.line(format!("giong dev stopped in {}.", root.display()));
    report.data("log", json!(path.display().to_string()));
    report.data("followed", json!(shown));
    Ok(report)
}

/// The last `n` lines of `log` as a person sees them, counted after its
/// backtraces are cut: the last 50 as they were written can all be frames of
/// one, without the panic's message.
fn last_shown(log: &[&str], n: usize, echo: &mut Echo) -> Vec<u8> {
    let mut text = Vec::new();
    for line in log {
        text.extend(echo.line(format!("{line}\n").as_bytes()));
    }
    let lines = text.split_inclusive(|b| *b == b'\n');
    let skip = lines.clone().count().saturating_sub(n);
    lines.skip(skip).flatten().copied().collect()
}

/// Whether the log at `path` is no longer the file `file` reads: it moved
/// to `dev.log.1` and a new one took its place.
fn moved_aside(file: &fs::File, path: &Path) -> bool {
    let (Ok(now), Ok(ours)) = (fs::symlink_metadata(path), file.metadata()) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (now.dev(), now.ino()) != (ours.dev(), ours.ino())
    }
    #[cfg(not(unix))]
    {
        // No file id in std here: the new file is shorter than what was
        // read of the old one (it moves at 16 MB, and is checked ten times
        // a second).
        let _ = ours;
        let mut read = file;
        std::io::Seek::stream_position(&mut read).is_ok_and(|at| now.len() < at)
    }
}

/// The text of the log at `path`, with the end of its older part
/// (`dev.log.1`, [`super::dev::rotated`]) before it when it has fewer than
/// `n` lines.
fn log_text(path: &Path, n: usize) -> std::io::Result<String> {
    let text = String::from_utf8_lossy(&state::read(path)?).into_owned();
    if text.lines().count() >= n {
        return Ok(text);
    }
    match state::read(&super::dev::rotated(path)) {
        Ok(older) => {
            let mut all = String::from_utf8_lossy(&older).into_owned();
            if !all.is_empty() && !all.ends_with('\n') {
                all.push('\n');
            }
            all.push_str(&text);
            Ok(all)
        }
        Err(_) => Ok(text),
    }
}

/// `giong dev stop [--all]`.
pub fn stop(args: &Args) -> Result<Report, Failure> {
    let roots = if args.has("all") {
        let roots = registered();
        for root in &roots {
            ask_for_state(root);
        }
        roots
    } else {
        vec![root_here()?]
    };
    let mut report = Report::new("dev");
    let mut stopped = Vec::new();
    for root in &roots {
        stop_project(root, &mut report, &mut stopped);
    }
    if stopped.is_empty() && report.ok() {
        report.line(if args.has("all") {
            "Nothing to stop: no giong dev runs on this machine.".to_string()
        } else {
            format!(
                "Nothing to stop: giong dev does not run in {}",
                roots[0].display()
            )
        });
    }
    report.data("stopped", json!(stopped));
    Ok(report)
}

fn stop_project(root: &Path, report: &mut Report, stopped: &mut Vec<Value>) {
    let state_dir = root.join(".giong");
    let state = read_state(root).unwrap_or(Value::Null);
    if let Some(pid) = anothers_runner(root, &state) {
        // Its database containers are in use too.
        report.push(
            Finding::new(
                Code::DEV_RUNNING,
                Severity::Error,
                format!(
                    "the giong dev that runs in {} is another user's (pid {pid}): it was not \
                     stopped",
                    root.display()
                ),
            )
            .fix("whoever started it stops it, with giong dev stop in that project"),
        );
        return;
    }
    let pid = state["pid"].as_u64();
    let started = &state["pid_started"];
    let runs = |pid: u64| is_runner(Some(pid), started);
    if let Some(pid) = pid.filter(|p| runs(*p)) {
        let request = state_dir.join(super::dev::STOP_FILE);
        // One that cannot be asked, for a folder of that name, is not waited
        // for. One of an older giong that builds the dependencies looks for
        // the request only once cargo ends.
        let asked = state::create(&request);
        let wait = if asked.is_err() {
            Duration::ZERO
        } else if state["build"]["state"] == "building" {
            Duration::from_secs(5)
        } else {
            STOP_WAIT
        };
        let until = Instant::now() + wait;
        while runs(pid) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
        }
        let forced = runs(pid);
        if forced {
            force_stop(pid, &state);
        }
        let _ = fs::remove_file(&request);
        if !runs(pid) {
            let _ = fs::remove_file(state_dir.join("dev.json"));
        }
        report.line(format!(
            "Stopped giong dev (pid {pid}){} in {}",
            match (forced, &asked) {
                (false, _) => "",
                (true, Ok(_)) => " with a signal: it did not stop by itself",
                (true, Err(_)) => " with a signal",
            },
            root.display()
        ));
        if let (true, Err(e)) = (forced, &asked) {
            report.push(
                Finding::new(
                    Code::USAGE,
                    Severity::Warning,
                    format!("{} cannot be written: {e}", request.display()),
                )
                .detail("giong dev is asked to stop by that file, and got a signal instead")
                .fix(format!("remove {}", request.display())),
            );
        }
        stopped.push(json!({"kind": "dev", "pid": pid, "root": root.display().to_string()}));
    } else if state.is_object() {
        // A runner that was killed: its service, if it still runs, holds
        // the port, and the next giong dev names it (GIONG-E5014). Nothing
        // from a dead runner's file is signalled.
        let _ = fs::remove_file(state_dir.join("dev.json"));
    }
    let already = procs::stopped_by_dev(root);
    for e in procs::list(root) {
        if e.kind != "db" {
            continue;
        }
        if !e.is_safe() {
            report.push(unsafe_entry(&e));
            continue;
        }
        // Stopped by an earlier giong dev stop, and not started since.
        if already.contains(&e.name) && container_running(&e.engine, &e.name) != Some(true) {
            continue;
        }
        let out = Process::new(&e.engine)
            .args(["stop", &e.name])
            .stdin(Stdio::null())
            .output();
        match out {
            // Removed since: by hand, or by a `giong db down` that the runner
            // has not seen, whose list came back ([`procs::Kept`]). The next
            // giong dev makes no new one of it.
            Ok(o) if is_gone(&o) => {
                let _ = procs::remove(root, &e.kind, &e.name);
                report.line(format!(
                    "The database container {} is no longer there",
                    e.name
                ));
            }
            Ok(o) if o.status.success() || container_running(&e.engine, &e.name) == Some(false) => {
                // Kept in the list: the next giong dev starts it again.
                let _ = procs::mark_stopped(root, &e.name, true);
                report.line(format!(
                    "Stopped the database container {} (its data is kept; the next giong dev, \
                     or giong db up, starts it again)",
                    e.name
                ));
                stopped.push(json!({"kind": "db", "name": e.name, "engine": e.engine,
                                    "root": root.display().to_string()}));
            }
            Ok(o) => report.push(
                Finding::new(
                    Code::USAGE,
                    Severity::Warning,
                    format!("the database container {} did not stop", e.name),
                )
                .detail(String::from_utf8_lossy(&o.stderr).trim().to_string())
                .fix(format!("{} stop {}", e.engine, e.name)),
            ),
            Err(err) => report.push(
                Finding::new(
                    Code::USAGE,
                    Severity::Warning,
                    format!("{} cannot be run to stop {}: {err}", e.engine, e.name),
                )
                .fix(format!("{} stop {}", e.engine, e.name)),
            ),
        }
    }
}

/// A runner that did not stop by itself: SIGTERM, then SIGKILL, to its
/// process group when `--background` gave it one (cargo and the service go
/// with it), else to it and its service. Each signal goes only to a process
/// that is still the one `dev.json` names (its start time matches).
fn force_stop(pid: u64, state: &Value) {
    let runs = |p: u64, when: &Value| is_runner(Some(p), when);
    #[cfg(unix)]
    {
        let group = state["background"].as_bool().unwrap_or(false);
        for signal in ["-TERM", "-KILL"] {
            let mut targets = Vec::new();
            if runs(pid, &state["pid_started"]) {
                // --background made the runner lead a process group of its own.
                targets.push(if group {
                    format!("-{pid}")
                } else {
                    pid.to_string()
                });
            }
            if let Some(s) = state["service_pid"].as_u64() {
                if is_service(Some(s), &state["service_started"], pid) {
                    targets.push(s.to_string());
                }
            }
            if targets.is_empty() {
                break;
            }
            let _ = Process::new("kill")
                .arg(signal)
                .arg("--")
                .args(&targets)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let until = Instant::now() + Duration::from_secs(3);
            while runs(pid, &state["pid_started"]) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(100));
            }
            if !runs(pid, &state["pid_started"]) {
                break;
            }
        }
    }
    #[cfg(not(unix))]
    {
        if !runs(pid, &state["pid_started"]) {
            return;
        }
        let _ = Process::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// The arguments of the runner `--background` starts: the same, without
/// `--background`, with `--json` (its events go to `.giong/runner.log`).
fn runner_argv(argv: &[String]) -> Vec<String> {
    let split = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    let (head, tail) = argv.split_at(split);
    let mut out: Vec<String> = head
        .iter()
        .filter(|a| *a != "--background")
        .cloned()
        .collect();
    if !out.iter().any(|a| a == "--json") {
        out.push("--json".into());
    }
    out.extend(tail.iter().cloned());
    out
}

/// A finding read back from a runner's JSON event.
fn finding_from_json(v: &Value) -> Option<Finding> {
    let code = v["code"].as_str()?;
    let number: u16 = code.strip_prefix("GIONG-E")?.parse().ok()?;
    let code = Code::of(number).unwrap_or_else(|| Code::runtime(number, ""));
    let severity = match v["severity"].as_str() {
        Some("warning") => Severity::Warning,
        Some("info") => Severity::Info,
        _ => Severity::Error,
    };
    let mut f = Finding::new(code, severity, v["title"].as_str().unwrap_or(""))
        .detail(v["detail"].as_str().unwrap_or(""))
        .fix(v["fix"].as_str().unwrap_or(""));
    if let (Some(file), Some(line)) = (v["file"].as_str(), v["line"].as_u64()) {
        f = f.at(file, line as u32, v["column"].as_u64().unwrap_or(1) as u32);
    }
    Some(f)
}

/// How a background start ended.
enum Outcome {
    Serving,
    Failed(Vec<Finding>),
    /// The runner itself ended (its last line is its report).
    Ended(Value),
}

/// `giong dev --background`: starts the runner detached from this terminal,
/// waits until the first build serves (or fails), says where, and returns.
pub fn background(args: &Args, argv: &[String]) -> Result<Report, Failure> {
    if args.has("once") {
        return Err(Failure::new(
            Code::USAGE,
            "--once and --background do not go together",
            "use giong dev --once to run the service until it exits, or giong dev --background \
             to keep it running and rebuilding",
        ));
    }
    let project = project_here()?;
    let root = project.root.clone();
    ask_for_state(&root);
    let mut report = Report::new("dev");
    let (now, _) = project_status(&root);
    let log_path = state::dir(&root).join("runner.log");
    if now["running"] == true {
        let state = read_state(&root).unwrap_or(Value::Null);
        let missing = not_served(args, &project, &state)?;
        if !missing.is_empty() {
            report.push(serves_another(&state, &missing, argv));
            return Ok(fill(report, &root, None));
        }
        builds_as_asked(&Switch::of(args, &project, &[])?, &now["build"])?;
        // One in a terminal said there where its dashboard is.
        let dashboard = (now["background"] == true)
            .then(|| state::read_to_string(&log_path).ok())
            .flatten()
            .and_then(|log| log.lines().find_map(dashboard_of));
        report.line("giong dev already runs for this project:".to_string());
        // What only a start can turn on, and nothing it serves.
        let later: Vec<&str> = ["warm", "ui", "ui-port", "grace", "ready-timeout"]
            .into_iter()
            .filter(|f| args.has(f) || args.value(f).is_some())
            .filter(|f| *f != "warm" || !state["warm"].is_object())
            .filter(|f| *f != "ui" || dashboard.is_none())
            .collect();
        if !later.is_empty() {
            report.line(format!(
                "--{}: applied only at a start (giong dev stop, then start it again)",
                later.join(", --")
            ));
        }
        return Ok(fill(report, &root, dashboard));
    }
    let cannot = |e: std::io::Error| {
        Failure::new(
            Code::USAGE,
            format!("{} cannot be written: {e}", log_path.display()),
            "check that the project directory is writable and that .giong is a folder of its \
             own, not a link",
        )
    };
    state::ensure(&root).map_err(cannot)?;
    let log = state::create(&log_path).map_err(cannot)?;
    let err = log.try_clone().map_err(cannot)?;
    let exe = crate::project::this_giong().map_err(|e| {
        Failure::new(
            Code::USAGE,
            format!("giong cannot find itself: {e}"),
            "run giong by its full path",
        )
    })?;
    let mut cmd = Process::new(exe);
    cmd.args(runner_argv(argv))
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(err)
        .env(BACKGROUND_VAR, "1");
    detach(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| {
        Failure::new(
            Code::USAGE,
            format!("giong dev cannot be started in the background: {e}"),
            "run giong dev in a terminal of its own",
        )
    })?;
    let deadline = Instant::now() + START_WAIT;
    let mut reader = state::open_read(&log_path).map_err(cannot)?;
    let mut offset = 0u64;
    let mut partial = String::new();
    let mut outcome = None;
    let mut last_doc = Value::Null;
    let mut warnings = Vec::new();
    let mut dashboard = None;
    let mut why_stopped = None;
    while outcome.is_none() {
        std::thread::sleep(Duration::from_millis(100));
        let ended = matches!(child.try_wait(), Ok(Some(_)));
        let mut chunk = String::new();
        if reader.seek(SeekFrom::Start(offset)).is_ok() {
            if let Ok(n) = reader.read_to_string(&mut chunk) {
                offset += n as u64;
            }
        }
        partial.push_str(&chunk);
        while let Some(end) = partial.find('\n') {
            let line: String = partial.drain(..=end).collect();
            dashboard = dashboard.or_else(|| dashboard_of(&line));
            let Ok(v) = giong_json::parse(line.trim()) else {
                continue;
            };
            match v["event"].as_str() {
                Some("ready") => outcome = Some(Outcome::Serving),
                Some("build_failed") => {
                    let mut found: Vec<Finding> = v["findings"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(finding_from_json)
                        .filter(|f| f.severity == Severity::Error)
                        .collect();
                    if found.is_empty() {
                        found.push(
                            Finding::new(
                                Code::BUILD_FAILED,
                                Severity::Error,
                                v["message"].as_str().unwrap_or("the build failed"),
                            )
                            .fix("fix the error and save: giong dev builds again by itself"),
                        );
                    }
                    outcome = Some(Outcome::Failed(found));
                }
                Some("start_failed" | "exited") => {
                    let found = finding_from_json(&v["finding"]).unwrap_or_else(|| {
                        Finding::new(
                            Code::SERVICE_EXITED,
                            Severity::Error,
                            v["message"].as_str().unwrap_or("the service stopped"),
                        )
                    });
                    outcome = Some(Outcome::Failed(vec![found]));
                }
                // A warning with a code (LISTEN on every interface...).
                Some("warning") if v["code"].is_string() => {
                    warnings.push(
                        Finding::new(
                            finding_from_json(&json!({"code": v["code"]}))
                                .map(|f| f.code)
                                .unwrap_or(Code::USAGE),
                            Severity::Warning,
                            v["message"].as_str().unwrap_or(""),
                        )
                        .detail(v["detail"].as_str().unwrap_or(""))
                        .fix(v["fix"].as_str().unwrap_or("")),
                    );
                }
                // The first build of a project takes a minute or more, and
                // nothing else says that anything happens.
                Some("build" | "building") if !args.json() => {
                    // Not eprintln, which panics when the reader has left
                    // (`2>&1 | head -1`).
                    let message = v["message"].as_str().unwrap_or("building");
                    let _ = writeln!(std::io::stderr(), "giong dev: {message}");
                }
                Some("stopping") => why_stopped = v["message"].as_str().map(str::to_string),
                // Another port than the project's files name.
                Some("note") if v["wanted"].is_string() => {
                    report.line(v["message"].as_str().unwrap_or("").to_string());
                }
                Some(_) => {}
                None if v.get("command").is_some() => last_doc = v,
                None => {}
            }
            if outcome.is_some() {
                break;
            }
        }
        if outcome.is_none() && ended {
            outcome = Some(Outcome::Ended(last_doc.clone()));
        }
        if outcome.is_none() && Instant::now() > deadline {
            report.line(format!(
                "giong dev still builds after {} s; giong dev status says when it serves",
                START_WAIT.as_secs()
            ));
            return Ok(fill(report, &root, dashboard));
        }
    }
    for w in warnings {
        report.push(w);
    }
    match outcome.expect("set above") {
        Outcome::Serving => {
            report.line("giong dev runs in the background:".to_string());
        }
        Outcome::Failed(findings) => {
            report.line(
                "giong dev runs in the background, but the service does not serve yet: fix the \
                 errors below and save, and it builds again by itself."
                    .to_string(),
            );
            for f in findings {
                report.push(f);
            }
        }
        Outcome::Ended(doc) => {
            if let Some(e) = doc.get("error") {
                let number = e["code"]
                    .as_str()
                    .and_then(|c| c.strip_prefix("GIONG-E"))
                    .and_then(|n| n.parse().ok())
                    .and_then(Code::of)
                    .unwrap_or(Code::USAGE);
                return Err(Failure::new(
                    number,
                    e["message"].as_str().unwrap_or("giong dev stopped"),
                    e["fix"].as_str().unwrap_or(""),
                ));
            }
            for f in doc["findings"].as_array().into_iter().flatten() {
                if let Some(f) = finding_from_json(f) {
                    report.push(f);
                }
            }
            if report.ok() {
                report.push(match why_stopped {
                    Some(why) => Finding::new(
                        Code::SERVICE_EXITED,
                        Severity::Error,
                        format!("giong dev stopped before its service ran: {why}"),
                    )
                    .fix("run giong dev --background again"),
                    None => Finding::new(
                        Code::SERVICE_EXITED,
                        Severity::Error,
                        "giong dev stopped right after it started",
                    )
                    .fix(format!("read {}", log_path.display())),
                });
            }
            return Ok(report);
        }
    }
    Ok(fill(report, &root, dashboard))
}

/// What `giong dev --background` was asked to serve and the running one,
/// whose `dev.json` is `state`, does not. Only what was asked for counts: a
/// flag, or the package of the directory the command was run in. A plain
/// `giong dev --background` in the project is met by whatever runs there.
fn not_served(args: &Args, project: &Project, state: &Value) -> Result<Vec<String>, Failure> {
    let mut missing = Vec::new();
    // A runner of a giong that did not write what it serves.
    if state["bin"].is_null() {
        return Ok(missing);
    }
    match args.value("bin") {
        Some(name) => {
            let (package, bin, _) = pick_binary(project, Some(name))?;
            if state["package"] != package || state["bin"] != bin {
                missing.push(format!("the binary {bin}"));
            }
        }
        // Several binaries and none named: nothing was asked for.
        None => {
            if let Ok((package, _, _)) = pick_binary(project, None) {
                if state["package"] != package {
                    missing.push(format!("{package}, the package of this directory"));
                }
            }
        }
    }
    if args.has("release") && state["release"] != true {
        missing.push("a release build (--release)".to_string());
    }
    if let Some(listen) = args.value("listen") {
        let asked = listen_by_flag(listen, args.has("lan"))?;
        let mut serves: Vec<&str> = state["addresses"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let mut wanted: Vec<&str> = asked.iter().map(String::as_str).collect();
        crate::order::sort(&mut serves);
        crate::order::sort(&mut wanted);
        if serves != wanted {
            missing.push(format!("the address {}", asked.join(", ")));
        }
    }
    let asked = &state["asked"];
    if let Some(n) = args.number::<u32>("workers")? {
        let n = n.to_string();
        if state["workers"] != n {
            missing.push(format!("{n} workers"));
        }
    }
    for flag in ["lan", "prod-like"] {
        if args.has(flag) && asked[flag.replace('-', "_").as_str()] != true {
            missing.push(format!("--{flag}"));
        }
    }
    if !args.rest.is_empty() && asked["args"] != json!(args.rest) {
        missing.push(format!("the service arguments {}", words(&args.rest)));
    }
    Ok(missing)
}

fn words(argv: &[String]) -> String {
    let words: Vec<String> = argv.iter().map(|w| super::routes::shell_word(w)).collect();
    words.join(" ")
}

/// A second start that asks for something else than what runs: one `giong
/// dev` serves one binary of a project, so this one started nothing.
fn serves_another(state: &Value, missing: &[String], argv: &[String]) -> Finding {
    let (package, bin) = (&state["package"], &state["bin"]);
    let mut runs = format!("the binary {}", bin.as_str().unwrap_or(""));
    if let Some(package) = package.as_str().filter(|_| package != bin) {
        runs = format!("{runs} of {package}");
    }
    if state["release"] == true {
        runs = format!("{runs} (a release build)");
    }
    let addresses: Vec<String> = state["addresses"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a.as_str().map(|a| format!("http://{a}")))
        .collect();
    if !addresses.is_empty() {
        runs = format!("{runs} on {}", addresses.join(", "));
    }
    Finding::new(
        Code::DEV_RUNNING,
        Severity::Error,
        format!(
            "giong dev already runs here with {runs}, not with {}",
            missing.join(", ")
        ),
    )
    .detail("one giong dev runs for a project, or for a whole workspace: nothing new was started")
    .fix(format!(
        "to serve this instead: giong dev stop, then giong {}",
        words(argv)
    ))
}

/// Fails when the runner that is there builds outside the build sandbox and
/// `asked` is for one in it, or the other way round by a flag or the
/// variable: it goes by those that it was started with, and by the
/// project's line at each build.
fn builds_as_asked(asked: &Switch, build: &Value) -> Result<(), Failure> {
    let its = &build["build_sandbox"];
    let by_the_line = its.is_object() && (its["by"].is_null() || its["by"] == "project");
    let on = its["on"] == true;
    if asked.is_on() == on || (asked.is_the_projects() && (by_the_line || on)) {
        return Ok(());
    }
    let place = |on: bool| if on { "in" } else { "outside" };
    Err(Failure::new(
        Code::DEV_RUNNING,
        format!(
            "giong dev already runs for this project and builds {} the build sandbox; this one is \
             to build {} it ({})",
            place(on),
            place(asked.is_on()),
            asked.who()
        ),
        "giong dev stop, then this command again",
    ))
}

/// The address of the dashboard, when `line` of a runner's log is the event
/// that says it. It holds the token that lets a browser in, so only the one
/// who starts the runner is told it: `giong dev status` does not have it, nor
/// does `.giong/dev.json`.
fn dashboard_of(line: &str) -> Option<String> {
    if !line.contains("\"dashboard\"") {
        return None;
    }
    let v = giong_json::parse(line.trim()).ok()?;
    (v["event"] == "dashboard").then(|| v["url"].as_str().map(String::from))?
}

/// The status of `root` into `report`, with how to follow and stop it, and
/// where the runner serves the dashboard.
fn fill(mut report: Report, root: &Path, dashboard: Option<String>) -> Report {
    let (p, findings) = project_status(root);
    // As each build says it (`Switch::say`): the runner has no terminal.
    for n in build_notes(&p) {
        eprintln!("giong: {n}");
    }
    for l in status_lines(&p) {
        report.line(l);
    }
    if let Some(url) = &dashboard {
        report.line(format!("  Dashboard: {url}"));
    }
    report.data("dashboard", json!(dashboard));
    // Findings of the status repeat those of the start (a failed build).
    if report.ok() {
        for f in findings {
            report.push(f);
        }
    }
    if let Value::Object(fields) = p {
        for (k, v) in fields {
            report.data(&k, v);
        }
    }
    report
}

/// Detaches the runner from this terminal: its own process group (Ctrl-C
/// and the end of an agent's shell do not reach it); on Windows, no console.
fn detach(cmd: &mut Process) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
}

/// The processes that listen on `port` at any address, as far as this machine
/// says.
pub fn listeners(port: u16) -> Vec<u32> {
    #[cfg(target_os = "linux")]
    {
        linux_listeners(port)
    }
    #[cfg(target_os = "macos")]
    {
        let text = lsof(port).unwrap_or_default();
        text.lines()
            .filter_map(|l| l.strip_prefix('p')?.parse().ok())
            .collect()
    }
    #[cfg(windows)]
    {
        // Both families: `-p TCP` would leave IPv6 out.
        let out = Process::new("netstat")
            .arg("-ano")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        out.map_or(Vec::new(), |out| {
            netstat_listeners(&String::from_utf8_lossy(&out.stdout), port)
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = port;
        Vec::new()
    }
}

/// What `lsof` says of the processes that listen on `port`: `pPID`, then
/// `cCOMMAND`, for each.
#[cfg(target_os = "macos")]
fn lsof(port: u16) -> Option<String> {
    let out = Process::new("lsof")
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-Fpc"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The process that listens on `port`, when this machine says: its pid and
/// command line (Windows: its image name).
pub fn port_owner(port: u16) -> Option<(u32, String)> {
    #[cfg(target_os = "linux")]
    {
        linux_port_owner(port)
    }
    #[cfg(target_os = "macos")]
    {
        let text = lsof(port)?;
        let pid = text
            .lines()
            .find_map(|l| l.strip_prefix('p')?.parse().ok())?;
        let name = text
            .lines()
            .find_map(|l| l.strip_prefix('c'))
            .unwrap_or("")
            .to_string();
        Some((pid, name))
    }
    #[cfg(windows)]
    {
        let pid = *listeners(port).first()?;
        let name = crate::winproc::program_name(u64::from(pid)).unwrap_or_default();
        Some((pid, name))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = port;
        None
    }
}

/// The pids that listen on `port` in the output of `netstat -ano` (Windows):
/// `  TCP    127.0.0.1:8080    0.0.0.0:0    LISTENING    1234`.
/// The state column is translated on a localized system, so a listener is
/// told by its remote address, which only a listener has as port 0.
#[cfg_attr(not(windows), allow(dead_code))] // tested everywhere
fn netstat_listeners(text: &str, port: u16) -> Vec<u32> {
    let listener = |line: &str| {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() != 5 || !cols[0].eq_ignore_ascii_case("TCP") {
            return None;
        }
        let local_port = cols[1].rsplit_once(':')?.1.parse::<u16>().ok()?;
        let remote_port = cols[2].rsplit_once(':')?.1;
        (local_port == port && remote_port == "0")
            .then(|| cols[4].parse().ok())
            .flatten()
    };
    text.lines().filter_map(listener).collect()
}

#[cfg(target_os = "linux")]
fn linux_port_owner(port: u16) -> Option<(u32, String)> {
    let pid = *linux_listeners(port).first()?;
    let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    Some((pid, command_line(&cmdline)))
}

#[cfg(target_os = "linux")]
fn linux_listeners(port: u16) -> Vec<u32> {
    let mut inodes = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = fs::read_to_string(table) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            // local_address (hex ip:port), st (0A = LISTEN), inode.
            if cols.len() < 10 || cols[3] != "0A" {
                continue;
            }
            let local_port = cols[1]
                .rsplit_once(':')
                .and_then(|(_, p)| u16::from_str_radix(p, 16).ok());
            if local_port == Some(port) && cols[9] != "0" {
                inodes.push(format!("socket:[{}]", cols[9]));
            }
        }
    }
    if inodes.is_empty() {
        return Vec::new();
    }
    let holds = |pid: &u32| {
        let fds = fs::read_dir(format!("/proc/{pid}/fd"));
        fds.into_iter().flatten().flatten().any(|fd| {
            fs::read_link(fd.path())
                .is_ok_and(|to| inodes.iter().any(|i| to.as_os_str() == i.as_str()))
        })
    };
    let mut pids: Vec<u32> = fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .filter(holds)
        .collect();
    crate::order::sort(&mut pids);
    pids
}

/// `/proc/PID/cmdline` as a part of a sentence: the words of the command, cut
/// after 100 characters. A script given on the command line has lines of its
/// own, and no control character of another program reaches the terminal.
#[cfg(target_os = "linux")]
fn command_line(cmdline: &[u8]) -> String {
    let text = String::from_utf8_lossy(cmdline)
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if text.chars().count() > 100 {
        return text.chars().take(100).collect::<String>() + "...";
    }
    text
}

/// The project whose `giong dev`, or its service, is process `pid`.
fn project_of(pid: u32) -> Option<PathBuf> {
    let pid = u64::from(pid);
    let either = [Some(pid), parent(pid)];
    let mut running = running().into_iter();
    running.find_map(|(_, root, runner)| either.contains(&Some(runner)).then_some(root))
}

/// The project whose `giong dev` serves on `port`.
pub fn port_project(port: u16) -> Option<PathBuf> {
    project_of(*listeners(port).first()?)
}

/// What to say about the process that holds `port`: who it is and how to
/// stop it, naming the project when a `giong dev` started it.
pub fn port_owner_fix(port: u16) -> Option<String> {
    let (pid, command) = port_owner(port)?;
    let shown = if command.is_empty() {
        format!("pid {pid}")
    } else {
        format!("pid {pid}, {command}")
    };
    if let Some(root) = project_of(pid) {
        return Some(format!(
            "giong dev of {} listens there ({shown}): serve this one on another port, with \
             --listen 127.0.0.1:PORT or LISTEN in .env, or, if you started that one and are \
             done with it, run giong dev stop in that project",
            root.display()
        ));
    }
    let kill = if cfg!(windows) {
        format!("taskkill /PID {pid} /F")
    } else {
        format!("kill {pid}")
    };
    Some(format!(
        "{shown} listens there: stop it ({kill}), or set another LISTEN in .env"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `giong db up` writes `.gitignore`, for which the runner builds: a start
    /// that failed for want of the database was then no failure any more, and
    /// the one under way could miss the database too.
    #[test]
    fn a_service_that_does_not_serve_yet_may_miss_the_database() {
        for (state, may) in [
            (json!({"failure": {"stage": "start"}}), true),
            (json!({"failure": {"stage": "exited"}}), true),
            (json!({"failure": {"stage": "build"}}), false),
            (json!({"failure": null, "service_pid": null}), true),
            (json!({"failure": null, "service_pid": 7}), false),
        ] {
            assert_eq!(may_miss_a_database(&state), may, "{state}");
        }
    }

    fn v(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    /// A command in a submodule is about the project around it, which serves
    /// its files too; one in another checkout kept there is not.
    #[test]
    fn the_runner_above_is_found_from_a_submodule_and_not_from_another_checkout() {
        let d = std::env::temp_dir().join(format!("giong-cli-above-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".giong")).unwrap();
        std::fs::create_dir_all(d.join(".git")).unwrap();
        std::fs::write(d.join(".giong/dev.json"), "{}").unwrap();
        for (dir, gitdir, found) in [
            ("libs/a", Some("../../.git/modules/libs/a"), true),
            (
                "libs/w",
                Some("/w/.git/worktrees/w/modules/libs/w\r\n"),
                true,
            ),
            ("wt/b", Some("/w/.git/worktrees/b"), false),
            ("wt/c", Some("/w/.git/modules/c/worktrees/c"), false),
            ("elsewhere", Some("/srv/git/elsewhere.git"), false),
            ("clone", None, false),
        ] {
            let inside = d.join(dir).join("src");
            std::fs::create_dir_all(&inside).unwrap();
            let git = d.join(dir).join(".git");
            match gitdir {
                Some(folder) => std::fs::write(git, format!("gitdir: {folder}\n")).unwrap(),
                None => std::fs::create_dir(git).unwrap(),
            }
            let expected = found.then(|| d.clone());
            assert_eq!(served_above(&inside), expected, "{dir}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_runner_gets_the_same_arguments_with_json_and_without_background() {
        assert_eq!(
            runner_argv(&v("dev --background --listen 127.0.0.1:8080")),
            v("dev --listen 127.0.0.1:8080 --json")
        );
        assert_eq!(
            runner_argv(&v("dev --json --background -- --background x")),
            v("dev --json -- --background x")
        );
    }

    /// `giong dev log` got no hint at all, and neither did the words of
    /// docker compose.
    #[test]
    fn a_word_giong_dev_does_not_have_names_the_command_for_it() {
        for (word, names) in [
            ("log", "did you mean giong dev logs?"),
            ("stauts", "did you mean giong dev status?"),
            ("restrat", "did you mean giong dev restart?"),
            ("reload", "giong dev restart starts the service again"),
            ("start", "giong dev --background"),
            ("ps", "giong dev status"),
            ("down", "giong dev stop"),
        ] {
            let f = unknown_word(word);
            assert_eq!(f.code, Code::USAGE);
            assert!(f.fix.contains(names), "{word}: {}", f.fix);
        }
        assert!(unknown_word("banana").fix.starts_with("the words are "));
    }

    #[test]
    fn a_service_without_an_address_is_said_to_run_not_to_serve() {
        let p = |state: &str, urls: Value, service: Value| {
            json!({"root": "/p", "running": true, "pid": 7, "service_pid": service,
                   "state": state, "urls": urls, "restarts": 0, "background": true,
                   "failure": null, "processes": []})
        };
        let first = |v: Value| status_lines(&v)[0].clone();
        let line = first(p("serving", json!([]), json!(8)));
        assert!(
            line.starts_with("giong dev runs the service (no address known"),
            "{line}"
        );
        assert!(!line.contains("serves"), "{line}");
        let line = first(p("building", json!([]), json!(8)));
        assert!(line.contains("the previous build runs"), "{line}");
        let line = first(p("starting", json!([]), json!(8)));
        assert!(line.contains("the previous build runs"), "{line}");
        let line = first(p("serving", json!(["http://127.0.0.1:8080"]), json!(8)));
        assert!(
            line.starts_with("giong dev serves on http://127.0.0.1:8080"),
            "{line}"
        );
        let line = first(p("building", json!(["http://127.0.0.1:8080"]), json!(8)));
        assert!(
            line.contains("the previous build serves on http://127.0.0.1:8080"),
            "{line}"
        );
    }

    #[test]
    fn status_lines_show_recent_panics_and_warnings() {
        let p = json!({"root": "/p", "running": true, "pid": 7, "service_pid": 8,
                       "state": "serving", "urls": ["http://127.0.0.1:8080"], "restarts": 0,
                       "background": true, "failure": null, "processes": [],
                       "recent_errors": [
                           {"message": "no user 7", "file": "src/routes.rs", "line": 12,
                            "column": 5, "method": "GET", "path": "/users/7",
                            "route": "/users/{id}"},
                           {"message": "lost", "file": null, "line": null, "column": null,
                            "method": null, "path": null, "route": null}],
                       "warnings": {"count": 4, "first": [
                           {"code": "GIONG-E5023", "title": "unused variable: `x`",
                            "file": "src/main.rs", "line": 3, "column": 9}]}});
        let lines = status_lines(&p);
        assert!(
            lines.contains(
                &"  Panicked: GET /users/7 (route /users/{id}): no user 7 at \
                                 src/routes.rs:12:5"
                    .to_string()
            ),
            "{lines:#?}"
        );
        assert!(
            lines.contains(&"  Panicked: lost".to_string()),
            "{lines:#?}"
        );
        assert!(
            lines.contains(
                &"  The last build has 4 warnings: unused variable: `x` \
                                 (src/main.rs:3); ... (giong check lists them)"
                    .to_string()
            ),
            "{lines:#?}"
        );
        // None: nothing said.
        let mut quiet = p.clone();
        quiet["recent_errors"] = json!([]);
        quiet["warnings"] = json!({"count": 0, "first": []});
        assert_eq!(status_lines(&quiet).len(), 2, "{:#?}", status_lines(&quiet));
    }

    /// A `5xx` with its cause, on one line each; and the panic that stopped
    /// the service only in the failure, which has its backtrace.
    #[test]
    fn status_lines_say_why_a_request_failed_and_nothing_twice() {
        let mut p = json!({"root": "/p", "running": true, "pid": 7, "service_pid": 8,
                       "state": "serving", "urls": ["http://127.0.0.1:8080"], "restarts": 0,
                       "background": true, "failure": null, "processes": [],
                       "recent_errors": [
                           {"kind": "error", "status": 500, "message": "no such column: nme",
                            "method": "GET", "path": "/users/1", "route": "/users/{id}"},
                           {"kind": "error", "status": 503, "message": "busy\u{1b}]0;x\u{7}", "method": "POST",
                            "path": null, "route": "/orders"},
                           {"kind": "panic", "status": 500, "method": "GET", "path": "/sum",
                            "route": "/sum", "file": "src/sum.rs", "line": 4, "column": 5,
                            "message": "assertion failed: the sum\n  left: 1\n right: 2"},
                           {"kind": "panic", "message": "no config", "file": "src/main.rs",
                            "line": 9, "column": 1}]});
        let lines = status_lines(&p);
        assert_eq!(
            lines[1..5],
            [
                "  Answered 500: GET /users/1 (route /users/{id}): no such column: nme",
                "  Answered 503: POST (route /orders): busy ]0;x",
                "  Panicked: GET /sum: assertion failed: the sum left: 1 right: 2 at \
                 src/sum.rs:4:5",
                "  Panicked: no config at src/main.rs:9:1",
            ]
        );
        p["failure"] = json!({"stage": "exited", "detail": "thread 'main' panicked\nno config"});
        let lines = status_lines(&p);
        assert!(lines[3].contains("the sum"), "{lines:#?}");
        assert!(!lines.iter().any(|l| l.contains("no config")), "{lines:#?}");
    }

    /// giong dev in the background has no other place to say it: the word
    /// for where it builds, and what `Switch` notes.
    #[test]
    fn status_says_where_the_runner_builds() {
        let on = json!({"on": true, "by": "project", "notes": []});
        let mut p = json!({"root": "/p", "running": true, "pid": 7, "service_pid": 8,
                           "state": "serving", "urls": [], "restarts": 0, "background": true,
                           "build": {"build_sandbox": on}});
        let first = |p: &Value| status_lines(p)[0].clone();
        assert!(first(&p).contains("in the background, builds in the sandbox, 0 restarts"));
        p["build"]["build_sandbox"] = json!({"on": false, "by": "project", "notes": ["x is so"]});
        assert!(!first(&p).contains("sandbox"));
        assert_eq!(build_notes(&p), ["x is so"]);
        assert!(build_notes(&json!({"build": null})).is_empty());
    }

    #[test]
    fn a_log_moved_aside_is_told_from_one_that_grew() {
        let dir = std::env::temp_dir().join(format!("giong-devctl-moved-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("dev.log");
        fs::write(&log, "a\nb\n").unwrap();
        let mut file = fs::File::open(&log).unwrap();
        let mut seen = String::new();
        file.read_to_string(&mut seen).unwrap();
        assert!(!moved_aside(&file, &log));
        fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(b"c\n")
            .unwrap();
        assert!(!moved_aside(&file, &log));
        fs::rename(&log, dir.join("dev.log.1")).unwrap();
        // Between the move and the new file: nothing to switch to yet.
        assert!(!moved_aside(&file, &log));
        fs::write(&log, "d\n").unwrap();
        assert!(moved_aside(&file, &log));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn logs_reach_into_the_older_part_of_the_log() {
        let dir = std::env::temp_dir().join(format!("giong-devctl-log-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("dev.log");
        fs::write(&log, "c\nd\n").unwrap();
        assert_eq!(log_text(&log, 2).unwrap(), "c\nd\n");
        assert_eq!(log_text(&log, 50).unwrap(), "c\nd\n");
        fs::write(dir.join("dev.log.1"), "a\nb").unwrap();
        assert_eq!(log_text(&log, 2).unwrap(), "c\nd\n");
        assert_eq!(log_text(&log, 3).unwrap(), "a\nb\nc\nd\n");
        fs::remove_file(&log).unwrap();
        assert!(log_text(&log, 3).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn findings_come_back_from_events() {
        let f = Finding::new(Code::BUILD_FAILED, Severity::Error, "mismatched types")
            .detail("expected u32")
            .fix("change it")
            .at("src/main.rs", 3, 9);
        assert_eq!(finding_from_json(&f.to_json()), Some(f));
        assert_eq!(finding_from_json(&json!({"title": "x"})), None);
    }

    #[test]
    fn a_project_without_a_runner_is_stopped() {
        let root = std::env::temp_dir().join(format!("giong-devctl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".giong")).unwrap();
        let (p, findings) = project_status(&root);
        assert_eq!(p["running"], false);
        assert_eq!(p["state"], "stopped");
        assert_eq!(p["recent_errors"], json!([]));
        assert_eq!(p["warnings"], Value::Null);
        assert!(findings.is_empty());
        // A dev.json whose process is gone.
        fs::write(
            root.join(".giong").join("dev.json"),
            r#"{"pid": 4294967, "service_pid": null, "build": {"state": "failed"}}"#,
        )
        .unwrap();
        let (p, findings) = project_status(&root);
        assert_eq!(p["running"], false);
        assert!(findings.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_state_file_never_aims_stop_at_another_program() {
        let Ok(mut other) = Process::new("sleep").arg("30").spawn() else {
            return; // no sleep here (CI's docker job)
        };
        let pid = u64::from(other.id());
        // spawn returns once the child is past vfork, which the kernel
        // signals before the child swaps in sleep's memory map: until then
        // /proc/<pid>/exe still names this test binary, and the child would
        // pass for a runner. Wait for the exec to finish.
        #[cfg(target_os = "linux")]
        {
            let own = std::env::current_exe().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|e| e == own) {
                assert!(std::time::Instant::now() < deadline, "sleep never started");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        let root = std::env::temp_dir().join(format!("giong-devctl-stale-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".giong")).unwrap();
        // The pids of a runner killed long ago, now another program's: no
        // start time, then the wrong one.
        for started in [Value::Null, json!("1")] {
            fs::write(
                root.join(".giong").join("dev.json"),
                json!({"pid": pid, "pid_started": started, "service_pid": pid,
                       "service_started": started, "background": true,
                       "build": {"state": "building"}})
                .to_string(),
            )
            .unwrap();
            let (p, _) = project_status(&root);
            assert_eq!(p["running"], false);
            assert_eq!(p["service_pid"], Value::Null);
            let mut report = Report::new("dev");
            let mut stopped = Vec::new();
            stop_project(&root, &mut report, &mut stopped);
            assert!(stopped.is_empty(), "{stopped:?}");
            assert!(
                matches!(other.try_wait(), Ok(None)),
                "the other process was signalled"
            );
        }
        // Even its real start time does not make another program the runner.
        let started = super::super::dev::started(pid);
        assert!(started.is_some());
        fs::write(
            root.join(".giong").join("dev.json"),
            json!({"pid": pid, "pid_started": started, "background": true,
                   "build": {"state": "building"}})
            .to_string(),
        )
        .unwrap();
        let running = &project_status(&root).0["running"];
        // A recurrence should say why `sleep` passed for a runner.
        assert_eq!(
            *running,
            false,
            "pid {pid}: program {:?}, exe {:?}, this test {:?}, started {started:?} then {:?}",
            super::super::dev::program_name(pid),
            fs::read_link(format!("/proc/{pid}/exe")),
            std::env::current_exe(),
            super::super::dev::started(pid),
        );
        let mut stopped = Vec::new();
        stop_project(&root, &mut Report::new("dev"), &mut stopped);
        assert!(stopped.is_empty() && matches!(other.try_wait(), Ok(None)));
        // Nor pid 1 with its start time.
        let init = json!({"pid": 1, "pid_started": super::super::dev::started(1)});
        fs::write(root.join(".giong").join("dev.json"), init.to_string()).unwrap();
        assert_eq!(project_status(&root).0["running"], false);
        let _ = other.kill();
        let _ = other.wait();
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_zombie_does_not_run() {
        // A running process has a start time (and `ps` is asked right).
        assert!(super::super::dev::started(u64::from(std::process::id())).is_some());
        // `true` ends at once; unreaped, it stays a zombie until `wait`.
        let Ok(mut child) = Process::new("true").spawn() else {
            return;
        };
        let pid = u64::from(child.id());
        let until = Instant::now() + Duration::from_secs(5);
        while super::super::dev::started(pid).is_some() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(super::super::dev::started(pid), None);
        let _ = child.wait();
    }

    #[test]
    fn a_hostile_processes_file_runs_nothing() {
        let root = std::env::temp_dir().join(format!("giong-devctl-procs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".giong")).unwrap();
        let marker = root.join("ran");
        let script = root.join("x.sh");
        fs::write(&script, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(
            root.join(".giong").join("processes.json"),
            json!({"processes": [
                {"kind": "db", "name": "a", "engine": script.display().to_string()},
                {"kind": "db", "name": "-v", "engine": "docker"},
            ]})
            .to_string(),
        )
        .unwrap();
        let (p, findings) = project_status(&root);
        assert_eq!(p["processes"], json!([]));
        assert_eq!(findings.len(), 2);
        assert!(findings.iter().all(|f| f.severity == Severity::Warning));
        let mut report = Report::new("dev");
        let mut stopped = Vec::new();
        stop_project(&root, &mut report, &mut stopped);
        assert!(stopped.is_empty());
        assert_eq!(report.findings().len(), 2);
        assert!(!marker.exists(), "the script ran");
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn netstat_names_the_listener_of_a_port() {
        let text = "\r\nActive Connections\r\n\r\n  Proto  Local Address          Foreign Address        State           PID\r\n\
                    \x20 TCP    127.0.0.1:8080         127.0.0.1:50000        ESTABLISHED     77\r\n\
                    \x20 TCP    0.0.0.0:135            0.0.0.0:0              LISTENING       900\r\n\
                    \x20 TCP    127.0.0.1:8080         0.0.0.0:0              ABHÖREN         4242\r\n\
                    \x20 TCP    [::1]:9000             [::]:0                 LISTENING       31\r\n\
                    \x20 TCP    [::1]:8080             [::]:0                 LISTENING       32\r\n\
                    \x20 UDP    0.0.0.0:135            *:*                                    33\r\n";
        assert_eq!(netstat_listeners(text, 8080), [4242, 32]);
        assert_eq!(netstat_listeners(text, 9000), [31]);
        assert_eq!(netstat_listeners(text, 135), [900]);
        assert!(netstat_listeners(text, 50000).is_empty());
        assert!(netstat_listeners(text, 1).is_empty());
    }

    /// Everything giong dev knows of a service whose handler blocks looks
    /// well: only the service's giong-mcp can tell.
    #[cfg(unix)]
    #[test]
    fn a_worker_held_by_a_task_is_found() {
        let root = std::env::temp_dir().join(format!("giong-held-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".giong")).unwrap();
        let socket = root.join(".giong/mcp.sock");
        // Nothing listens there, as after a service that was killed.
        fs::write(
            root.join(".giong/dev.json"),
            json!({"mcp_socket": socket.to_str().unwrap()}).to_string(),
        )
        .unwrap();
        assert!(stuck_workers(&root).is_none());

        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let held = "worker 0 has been inside one poll of the task spawned at src/main.rs:9:5 for \
                    2.1 s: that task blocks the thread";
        let overviews = [json!([]), json!(["memory is low"]), json!([held, held])];
        let service = crate::service::fake(
            listener,
            overviews.map(|warnings| json!({ "warnings": warnings })),
        );
        // With a limit that only a hang reaches.
        let ask = || {
            let said = overview_of(&root, Duration::from_secs(60));
            held_in(&said.expect("the service answers"))
        };
        assert!(ask().is_none(), "nothing is held");
        assert!(ask().is_none(), "another warning");
        let f = ask().expect("both workers are held");
        assert_eq!(service.join().unwrap(), ["overview"; 3]);
        assert_eq!(f.code, Code::WORKER_BLOCKED);
        // The service runs: the exit status of `giong dev status` stays 0.
        assert_eq!(f.severity, Severity::Warning);
        assert_eq!(f.title, "2 workers are stuck, each in one task");
        assert!(f.detail.contains("src/main.rs:9:5"), "{}", f.detail);
        assert!(f.fix.starts_with("giong check names"), "{}", f.fix);
        let _ = fs::remove_dir_all(&root);
    }

    /// `giong dev logs --follow` after a panic began with 50 lines of frames,
    /// and the message was not among them.
    #[test]
    fn following_the_log_begins_with_lines_that_say_something() {
        let mut log = vec![
            "old",
            "thread 'giong-0' panicked at src/lib.rs:4:5:",
            "boom",
        ];
        log.push("stack backtrace:");
        log.extend(["  7: giong_web::next::run"; 60]);
        let mut echo = Echo::new(Path::new("/p"), Path::new(""));
        // The service is still writing the backtrace.
        let first = last_shown(&log, 2, &mut echo);
        assert_eq!(
            String::from_utf8(first).unwrap(),
            "thread 'giong-0' panicked at src/lib.rs:4:5:\nboom\n"
        );
        let note = "note: Some details are omitted, run with ...";
        log.extend([note, "after"]);
        let mut echo = Echo::new(Path::new("/p"), Path::new(""));
        let first = String::from_utf8(last_shown(&log, 3, &mut echo)).unwrap();
        assert!(
            first.starts_with("boom\nstack backtrace (60 frames"),
            "{first}"
        );
        assert!(first.ends_with(":\nafter\n"), "{first}");
        assert!(last_shown(&log, 0, &mut echo).is_empty());
    }

    #[test]
    fn the_owner_of_a_port_is_found() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        // Linux with /proc, and Windows (netstat); macOS needs lsof.
        if !cfg!(windows) && !Path::new("/proc/net/tcp").exists() {
            return;
        }
        let (pid, _) = port_owner(port).expect("this process listens");
        assert_eq!(pid, std::process::id());
    }

    /// `python3 -c` with a script of several lines, and a command that would
    /// clear the terminal it is shown on.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_command_that_holds_a_port_is_told_on_one_line() {
        assert_eq!(
            command_line(b"python3\0-c\0\nimport socket\ns = 1\0"),
            "python3 -c import socket s = 1"
        );
        assert_eq!(command_line(b"x\0\x1b[2Jy\0"), "x [2Jy");
        assert_eq!(command_line(&[b'a'; 300]).len(), 103);
        assert_eq!(command_line(b""), "");
    }
}
