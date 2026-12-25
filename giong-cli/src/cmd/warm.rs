//! `giong dev --warm`: once a build serves and the runner has been idle for
//! [`IDLE`], the cargo commands that `giong check` and `giong test` start
//! with run in the background, at low priority, so that the next `giong
//! check` and `giong test` find their work done.
//!
//! The commands are the same, with the same arguments, environment and
//! target directory, so cargo takes what they built as its own:
//! `cargo clippy --message-format=… --workspace --all-targets` (or `cargo
//! check` without clippy, as `giong check` decides), then `cargo test
//! --no-fail-fast --no-run` with the variables of `.env` that `giong test`
//! gives. Their output is thrown away: a failure is silent, `giong check`
//! reports it.
//!
//! The runner's own builds come first. A change seen stops the warm build
//! at once, with every process it started, so it never holds cargo's lock
//! on the build directory when the next dev build wants it, and nothing
//! warms while a dev build runs (both happen on the runner's thread). Each
//! state that serves is warmed once ([`Schedule`]).
//!
//! So do the user's own commands: `giong check` and `giong test` ask the
//! runner to stop its warm build before they start cargo ([`make_way`]),
//! rather than wait for the lock behind a build at low priority (on a busy
//! machine, much longer than doing the work themselves). What the warm
//! build finished stays built; the cycle starts again once the runner has
//! been idle, and finds that work done.

use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::time::{Duration, Instant};

use giong_json::{json, Value};

use crate::state;

/// The file in `.giong/` by which `giong check` and `giong test` ask the
/// runner's warm build to make way ([`make_way`]).
pub(crate) const YIELD_FILE: &str = "warm-yield";

/// How long nothing must happen after a build serves (no change seen) before
/// the warm builds start: an agent's next edit, or an editor saving several
/// files, comes before it.
pub(crate) const IDLE: Duration = Duration::from_secs(1);

/// One warm build: what `giong check` runs first, then what `giong test`
/// runs first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Check,
    Test,
}

const STEPS: [Step; 2] = [Step::Check, Step::Test];

impl Step {
    fn name(self) -> &'static str {
        match self {
            Step::Check => "check",
            Step::Test => "test",
        }
    }
}

/// Where the warm builds are, as `.giong/dev.json` says (`warm.state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// Nothing ran yet, or a build serves and the runner waits for [`IDLE`].
    Idle,
    Running,
    /// Both builds finished, and succeeded.
    Done,
    /// Both builds finished, and one failed (`giong check` says why).
    Failed,
    /// A change stopped them; the next build that serves warms again.
    Cancelled,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Running => "running",
            State::Done => "done",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
        }
    }
}

/// When to warm, without the processes: one cycle of [`STEPS`] for each
/// state that serves, started after [`IDLE`] without a change, stopped by
/// a change or a build.
#[derive(Debug)]
pub(crate) struct Schedule {
    state: State,
    /// A build serves whose cycle has not run, or was stopped.
    pending: bool,
    /// The idle time counts from here: the last build that served, or the
    /// last change seen.
    quiet_since: Instant,
    /// The step running, as an index into [`STEPS`].
    step: Option<usize>,
    /// A step of this cycle failed.
    failed: bool,
    started: Option<Instant>,
    took: Option<Duration>,
}

impl Schedule {
    pub(crate) fn new(now: Instant) -> Schedule {
        Schedule {
            state: State::Idle,
            pending: false,
            quiet_since: now,
            step: None,
            failed: false,
            started: None,
            took: None,
        }
    }

    /// A build of the files as they are serves: a new one, the one that
    /// served when the new one came out the same, or a restart for `.env`.
    pub(crate) fn settled(&mut self, now: Instant) {
        self.pending = true;
        self.quiet_since = now;
        if self.step.is_none() {
            self.state = State::Idle;
            self.took = None;
        }
    }

    /// A change was seen: the idle time starts again, and a step that runs
    /// stops (true: the caller stops its process). The state it was for
    /// is warmed again later unless a build replaces it.
    pub(crate) fn interrupted(&mut self, now: Instant) -> bool {
        self.quiet_since = now;
        if self.step.take().is_none() {
            return false;
        }
        self.state = State::Cancelled;
        self.pending = true;
        self.took = self.started.map(|s| now.saturating_duration_since(s));
        true
    }

    /// A dev build starts: what runs stops (true: the caller stops it), and
    /// nothing warms until a build serves again.
    pub(crate) fn building(&mut self, now: Instant) -> bool {
        let stopped = self.interrupted(now);
        self.pending = false;
        stopped
    }

    /// The step to start now, if any. `busy`: something else holds cargo's
    /// lock on the build directory for now (the build store's pass).
    pub(crate) fn next(&mut self, now: Instant, busy: bool) -> Option<Step> {
        if self.step.is_some()
            || !self.pending
            || busy
            || now.saturating_duration_since(self.quiet_since) < IDLE
        {
            return None;
        }
        self.pending = false;
        self.failed = false;
        self.step = Some(0);
        self.state = State::Running;
        self.started = Some(now);
        self.took = None;
        Some(STEPS[0])
    }

    /// The step that ran ended (`ok`: it succeeded): the next one to start.
    /// A failed step does not keep the next from running: a lint that
    /// fails clippy leaves the tests to build.
    pub(crate) fn ended(&mut self, now: Instant, ok: bool) -> Option<Step> {
        let i = self.step?;
        self.failed |= !ok;
        if let Some(next) = STEPS.get(i + 1) {
            self.step = Some(i + 1);
            return Some(*next);
        }
        self.step = None;
        self.state = if self.failed {
            State::Failed
        } else {
            State::Done
        };
        self.took = self.started.map(|s| now.saturating_duration_since(s));
        None
    }

    #[cfg(test)]
    pub(crate) fn state(&self) -> State {
        self.state
    }

    /// `warm` in `.giong/dev.json` and `giong dev status --json`.
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "state": self.state.name(),
            "step": self.step.map(|i| STEPS[i].name()),
            "took_ms": self.took.map(|t| t.as_millis() as u64),
        })
    }
}

/// The warm builds of one runner: the [`Schedule`] and the cargo it runs.
pub(crate) struct Warm {
    root: PathBuf,
    schedule: Schedule,
    child: Option<Child>,
    /// Whether `giong check` runs clippy here, asked once.
    clippy: Option<bool>,
}

impl Warm {
    pub(crate) fn new(root: &Path) -> Warm {
        Warm {
            root: root.to_path_buf(),
            schedule: Schedule::new(Instant::now()),
            child: None,
            clippy: None,
        }
    }

    /// See [`Schedule::settled`].
    pub(crate) fn settled(&mut self) {
        self.schedule.settled(Instant::now());
    }

    /// A change was seen: the build that runs stops at once. True when one
    /// did (the state changed).
    pub(crate) fn interrupt(&mut self) -> bool {
        let stopped = self.schedule.interrupted(Instant::now());
        self.kill();
        stopped
    }

    /// A dev build starts: see [`Schedule::building`].
    pub(crate) fn building(&mut self) -> bool {
        let stopped = self.schedule.building(Instant::now());
        self.kill();
        stopped
    }

    /// One turn of the runner's loop: the step that ended is reaped, the
    /// next one started. True when the state changed.
    pub(crate) fn tick(&mut self, busy: bool) -> bool {
        let now = Instant::now();
        let mut start = None;
        let mut changed = false;
        if let Some(child) = self.child.as_mut() {
            match child.try_wait() {
                Ok(None) => return false,
                Ok(Some(status)) => {
                    self.child = None;
                    start = self.schedule.ended(now, status.success());
                }
                Err(_) => {
                    self.kill();
                    start = self.schedule.ended(now, false);
                }
            }
            changed = true;
        } else if let Some(step) = self.schedule.next(now, busy) {
            start = Some(step);
            changed = true;
        }
        if let Some(step) = start {
            match self.spawn(step) {
                Ok(child) => self.child = Some(child),
                // No cargo to start: the cycle ends as failed.
                Err(_) => {
                    let mut next = self.schedule.ended(now, false);
                    while next.is_some() {
                        next = self.schedule.ended(now, false);
                    }
                }
            }
        }
        changed
    }

    /// The runner stops: so does what runs.
    pub(crate) fn stop(&mut self) {
        self.building();
    }

    pub(crate) fn to_json(&self) -> Value {
        self.schedule.to_json()
    }

    fn spawn(&mut self, step: Step) -> std::io::Result<Child> {
        let mut words: Vec<String> = Vec::new();
        let mut env = Vec::new();
        match step {
            Step::Check => {
                let root = self.root.clone();
                let clippy = *self
                    .clippy
                    .get_or_insert_with(|| super::check::clippy_installed(&root));
                words.push(if clippy { "clippy" } else { "check" }.into());
                words.push(crate::build::MESSAGE_FORMAT.into());
                words.extend(super::check::cargo_args_with(&[]));
            }
            Step::Test => {
                words.extend(
                    super::test::cargo_words(false)
                        .iter()
                        .map(|w| w.to_string()),
                );
                words.push("--no-run".into());
                env = super::test::env_from_dotenv(&self.root).0;
            }
        }
        let cargo = crate::project::cargo().get_program().to_os_string();
        let mut cmd = leashed(&cargo);
        cmd.args(&words)
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            // giong check and giong test run in the user's shell, not
            // in a runner that --background started.
            .env_remove(super::devctl::BACKGROUND_VAR)
            .current_dir(&self.root)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(test)]
        super::test::without_outer_build(&mut cmd);
        cmd.spawn()
    }

    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            kill_tree(&mut child);
        }
    }
}

impl Drop for Warm {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Before `giong check` or `giong test` starts cargo: when a `giong dev
/// --warm` runs in the project, it is asked to stop its warm build now and
/// to wait until it has been idle again ([`YIELD_FILE`]). Nothing when no
/// runner warms.
pub(crate) fn make_way(root: &Path) {
    let dir = state::dir(root);
    let Ok(text) = state::read_to_string(&dir.join("dev.json")) else {
        return;
    };
    let warms = giong_json::parse(&text).is_ok_and(|v| v["warm"].is_object());
    if warms {
        let _ = state::create(&dir.join(YIELD_FILE));
    }
}

/// What [`leashed`] has `sh` run before the build. The build's standard
/// input is a pipe whose other end only the runner holds, and a process of
/// the build's group reads it: when the runner goes, however it goes, the
/// read ends and the whole group is killed. The build itself reads nothing,
/// and runs at the lowest priority where there is a `nice`.
#[cfg(unix)]
const LEASH: &str = r#"exec 3<&0 </dev/null
(read -r _ <&3; kill -KILL 0) &
exec 3<&-
command -v nice >/dev/null 2>&1 && exec nice -n 19 "$@"
exec "$@"
"#;

/// The command that runs `program` as a warm build: at low priority, in a
/// process group of its own, so that [`kill_tree`] stops all of it with one
/// signal to the group and no signal reaches the runner's group.
///
/// On Unix the group is on a leash ([`LEASH`]): outside the runner's group,
/// Ctrl-C in the terminal no longer reaches the build, so the build ends
/// when the runner's end of its standard input closes (the runner exits,
/// or drops the [`Child`]).
fn leashed(program: &std::ffi::OsStr) -> Process {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut cmd = Process::new("sh");
        cmd.args(["-c", LEASH, "sh"])
            .arg(program)
            .stdin(Stdio::piped())
            .process_group(0);
        cmd
    }
    #[cfg(not(unix))]
    {
        let mut cmd = Process::new(program);
        cmd.stdin(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // Its children (rustc) get the same class.
            const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
            cmd.creation_flags(BELOW_NORMAL_PRIORITY_CLASS);
        }
        cmd
    }
}

/// Stops `child` and every process under it (cargo, rustc, a build script,
/// the linker), and reaps it.
///
/// On Unix `child` leads a process group ([`leashed`]), and the group is
/// killed, with no process stopped first. Stopping the tree, to walk it by
/// parent, is what this did before, inside the runner's own group, and it
/// could end the runner: a group that the kernel finds orphaned while it
/// has a stopped member gets SIGHUP, every process of it. On macOS the
/// kernel can find that when a process whose parent was just killed exits,
/// and a test process that stopped and killed such a tree died of SIGHUP.
fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let group = child.id();
        signal_group(group);
        let _ = child.kill();
        let _ = child.wait();
        // Off Linux, a process forked while the signal went to the group
        // can miss it (on Linux a fork with a fatal signal pending fails):
        // again until the group is empty, a few times at most.
        #[cfg(not(target_os = "linux"))]
        for _ in 0..10 {
            if !signal_group(group) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = Process::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// SIGKILL to every process of `group`. False when it has none, and from
/// BusyBox's `kill` always: it signals the group, but answers with a failure
/// for the `--` before it, which it takes for a process id it cannot read.
/// Only the repeats off Linux go by the answer.
#[cfg(unix)]
fn signal_group(group: u32) -> bool {
    Process::new("kill")
        .args(["-s", "KILL", "--", &format!("-{group}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Every process under `root`, by parent: from `/proc` on Linux, from
/// `ps` elsewhere.
#[cfg(all(test, unix))]
fn descendants(root: u32) -> Vec<u32> {
    let pairs = parents();
    let mut out = Vec::new();
    let mut queue = vec![root];
    while let Some(p) = queue.pop() {
        for &(pid, ppid) in &pairs {
            if ppid == p && pid != root && !out.contains(&pid) {
                out.push(pid);
                queue.push(pid);
            }
        }
    }
    out
}

/// (pid, parent pid) of every process.
#[cfg(all(test, target_os = "linux"))]
fn parents() -> Vec<(u32, u32)> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // After the command name, which may hold spaces and ')': the
            // state, then the parent.
            let rest = &stat[stat.rfind(')')? + 1..];
            let ppid = rest.split_whitespace().nth(1)?.parse().ok()?;
            Some((pid, ppid))
        })
        .collect()
}

#[cfg(all(test, unix, not(target_os = "linux")))]
fn parents() -> Vec<(u32, u32)> {
    let Ok(out) = Process::new("ps")
        .args(["-A", "-o", "pid=", "-o", "ppid="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            Some((w.next()?.parse().ok()?, w.next()?.parse().ok()?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn nothing_warms_before_a_build_serves() {
        let t = Instant::now();
        let mut s = Schedule::new(t);
        assert_eq!(s.next(after(t, 60_000), false), None);
        assert_eq!(s.state(), State::Idle);
        assert_eq!(s.to_json()["state"], "idle");
    }

    #[test]
    fn a_build_that_serves_is_warmed_once_after_the_idle_time() {
        let t = Instant::now();
        let mut s = Schedule::new(t);
        s.settled(t);
        // Not before the runner has been idle for IDLE.
        assert_eq!(s.next(after(t, 10), false), None);
        let at = t + IDLE;
        assert_eq!(s.next(at, false), Some(Step::Check));
        assert_eq!(s.to_json()["state"], "running");
        assert_eq!(s.to_json()["step"], "check");
        // One step at a time.
        assert_eq!(s.next(after(at, 1), false), None);
        assert_eq!(s.ended(after(at, 500), true), Some(Step::Test));
        assert_eq!(s.to_json()["step"], "test");
        assert_eq!(s.ended(after(at, 900), true), None);
        assert_eq!(s.state(), State::Done);
        assert_eq!(s.to_json()["took_ms"], 900);
        assert_eq!(s.to_json()["step"], giong_json::Value::Null);
        // Nothing changed: no second cycle.
        assert_eq!(s.next(after(at, 60_000), false), None);
        // A new build that serves (or the same one, kept) is warmed again.
        s.settled(after(at, 70_000));
        assert_eq!(s.state(), State::Idle);
        assert_eq!(s.next(after(at, 70_000) + IDLE, false), Some(Step::Check));
    }

    #[test]
    fn a_change_stops_the_cycle_and_restarts_the_idle_time() {
        let t = Instant::now();
        let mut s = Schedule::new(t);
        s.settled(t);
        let at = t + IDLE;
        assert_eq!(s.next(at, false), Some(Step::Check));
        let change = after(at, 300);
        assert!(s.interrupted(change), "the running step must be stopped");
        assert_eq!(s.state(), State::Cancelled);
        assert_eq!(s.to_json()["took_ms"], 300);
        // A second change with nothing running stops nothing.
        assert!(!s.interrupted(change));
        // The change built nothing new (a file nothing reads): the same
        // state is warmed again once the runner is idle again.
        assert_eq!(s.next(change + IDLE / 2, false), None);
        assert_eq!(s.next(change + IDLE, false), Some(Step::Check));
    }

    #[test]
    fn a_dev_build_comes_first_and_a_failed_one_is_not_warmed() {
        let t = Instant::now();
        let mut s = Schedule::new(t);
        s.settled(t);
        assert_eq!(s.next(t + IDLE, false), Some(Step::Check));
        assert_eq!(s.ended(after(t, 1500), true), Some(Step::Test));
        // The dev build starts: the test build stops.
        assert!(s.building(after(t, 1600)));
        assert_eq!(s.state(), State::Cancelled);
        // It failed: nothing serves the files as they are, nothing warms.
        assert_eq!(s.next(after(t, 60_000), false), None);
        // The next one serves.
        s.settled(after(t, 70_000));
        assert_eq!(s.next(after(t, 70_000) + IDLE, false), Some(Step::Check));
    }

    #[test]
    fn it_waits_while_the_build_directory_is_busy() {
        let t = Instant::now();
        let mut s = Schedule::new(t);
        s.settled(t);
        assert_eq!(s.next(t + IDLE, true), None);
        assert_eq!(s.next(after(t, 5000), false), Some(Step::Check));
    }

    #[test]
    fn a_failed_step_still_builds_the_tests_and_ends_failed() {
        let t = Instant::now();
        let mut s = Schedule::new(t);
        s.settled(t);
        assert_eq!(s.next(t + IDLE, false), Some(Step::Check));
        assert_eq!(s.ended(after(t, 2000), false), Some(Step::Test));
        assert_eq!(s.ended(after(t, 3000), true), None);
        assert_eq!(s.state(), State::Failed);
        assert_eq!(s.next(after(t, 60_000), false), None);
    }

    #[test]
    fn check_and_test_ask_only_a_runner_that_warms_to_make_way() {
        let root = std::env::temp_dir().join(format!("giong-warm-yield-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = state::ensure(&root).unwrap();
        let asked = || dir.join(YIELD_FILE).exists();
        // No giong dev.
        make_way(&root);
        assert!(!asked());
        // A giong dev without --warm.
        state::replace(&dir.join("dev.json"), br#"{"pid": 1, "warm": null}"#).unwrap();
        make_way(&root);
        assert!(!asked());
        state::replace(
            &dir.join("dev.json"),
            br#"{"pid": 1, "warm": {"state": "running"}}"#,
        )
        .unwrap();
        make_way(&root);
        assert!(asked());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A tree as a warm build makes one: a child with children of its own,
    /// started as [`leashed`] starts cargo. Gives it with every process
    /// under it (the four of the tree and the one that holds the leash).
    #[cfg(unix)]
    fn tree() -> (Child, Vec<u32>) {
        let mut cmd = leashed(std::ffi::OsStr::new("sh"));
        let child = cmd
            .args([
                "-c",
                "sh -c 'sleep 600 & sleep 600 & wait' & sleep 600 & wait",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let root = child.id();
        let start = Instant::now();
        let mut under = Vec::new();
        while under.len() < 5 && start.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
            under = descendants(root);
        }
        assert_eq!(under.len(), 5, "{under:?}");
        (child, under)
    }

    /// Killed, and at most a zombie until init reaps it (X while it does).
    #[cfg(unix)]
    fn gone(pid: u32) -> bool {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let state = stat
            .rfind(')')
            .and_then(|i| stat[i + 1..].split_whitespace().next().map(String::from));
        !Process::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
            || matches!(state.as_deref(), Some("Z" | "X"))
    }

    #[cfg(unix)]
    fn assert_all_gone(pids: &[u32]) {
        let start = Instant::now();
        while !pids.iter().all(|p| gone(*p)) && start.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        for pid in pids {
            assert!(gone(*pid), "process {pid} still runs");
        }
    }

    /// The process group of `pid`: from `/proc` on Linux, where `ps` may be
    /// BusyBox's, which cannot be asked about one process; from `ps`
    /// elsewhere. Panics when it cannot tell, so that no check passes on an
    /// answer that is missing.
    #[cfg(target_os = "linux")]
    fn group_of(pid: u32) -> u32 {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap_or_else(|e| panic!("no /proc/{pid}/stat: {e}"));
        // After the command name, which may hold spaces and ')': the
        // state, the parent, then the group.
        let rest = &stat[stat.rfind(')').expect("a command name") + 1..];
        rest.split_whitespace()
            .nth(2)
            .and_then(|w| w.parse().ok())
            .unwrap_or_else(|| panic!("no process group in {stat:?}"))
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn group_of(pid: u32) -> u32 {
        let out = Process::new("ps")
            .args(["-o", "pgid=", "-p", &pid.to_string()])
            .stdin(Stdio::null())
            .output()
            .expect("ps runs");
        let told = String::from_utf8_lossy(&out.stdout);
        told.trim().parse().unwrap_or_else(|_| {
            panic!(
                "ps gave no process group for {pid}: {:?}, {told:?}, {:?}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )
        })
    }

    /// The tree stops whole: a child's children too. It is a process group
    /// of its own, apart from the one that kills it, so that no signal for
    /// it (and none the kernel sends its group) reaches the runner.
    #[cfg(unix)]
    #[test]
    fn kill_tree_stops_the_children_of_children() {
        let (mut child, under) = tree();
        let root = child.id();
        assert_ne!(group_of(std::process::id()), root);
        for pid in &under {
            assert_eq!(group_of(*pid), root, "process {pid}");
        }
        kill_tree(&mut child);
        assert_all_gone(&under);
    }

    /// Outside the runner's group, Ctrl-C in the terminal does not reach
    /// the warm build, and a runner that is killed stops nothing itself:
    /// the build ends when the runner's end of its standard input closes,
    /// which is all a runner that died does.
    #[cfg(unix)]
    #[test]
    fn a_warm_build_ends_when_its_runner_is_gone() {
        use std::os::unix::process::ExitStatusExt;
        let (mut child, under) = tree();
        drop(child.stdin.take());
        assert_all_gone(&under);
        let status = child.wait().unwrap();
        assert_eq!(status.signal(), Some(9), "{status:?}");
    }

    /// Killing trees must not end the process that does it: when it stopped
    /// them first, inside its own group, a kill on macOS could leave that
    /// group, this process with it, with SIGHUP from the kernel.
    #[cfg(unix)]
    #[test]
    fn killing_trees_over_and_over_leaves_this_process_alone() {
        for _ in 0..20 {
            let (mut child, under) = tree();
            kill_tree(&mut child);
            assert_all_gone(&under);
        }
    }
}
