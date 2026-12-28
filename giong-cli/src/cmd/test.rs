//! `giong test`: the project's tests, the way giong's own are run: once on the
//! driver the machine gives (io_uring on Linux when it is allowed), then again
//! on epoll, which containers under Docker's default seccomp profile get.
//! `.env` is read for the tests (development only); each failing test becomes
//! a finding with its panic message.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use giong_json::json;

use super::Command;
use crate::args::{Args, Flag, Kind};
use crate::build;
use crate::buildbox::{self, Build, Switch, Unready, NO_SANDBOX, SANDBOX};
use crate::code::Code;
use crate::dotenv;
use crate::project::{cargo, cargo_missing, Project};
use crate::report::{Failure, Finding, Report, Severity};

pub const COMMAND: Command = Command {
    name: "test",
    summary: "run the tests on io_uring and again on epoll",
    usage: "giong test [--quick] [--nextest] [--timeout <secs>] [--sandbox | --no-sandbox] \
            [-- <cargo test flags>]\n\n\
            Runs cargo test twice on Linux: on the driver giong picks here (io_uring where it is \
            allowed), then with GIONG_DRIVER=epoll, the driver containers with Docker's default \
            seccomp profile get. Elsewhere it runs once. Variables in .env that the environment \
            does not set are given to the tests. Each failing test is reported with its panic \
            message. A run that takes longer than --timeout seconds (30 minutes by default) is \
            stopped and the tests still running are named. --quick runs once; --nextest uses cargo-nextest (it does not run \
            doctests). Flags after -- go to cargo: giong test -- -p api, giong test -- users.",
    flags: &[
        Flag {
            name: "quick",
            kind: Kind::Switch,
            help: "one run, on the default driver",
        },
        Flag {
            name: "nextest",
            kind: Kind::Switch,
            help: "run with cargo nextest instead of cargo test",
        },
        Flag {
            name: "timeout",
            kind: Kind::Value,
            help: "stop a run that takes longer than this many seconds (default 1800, 0: never)",
        },
        SANDBOX,
        NO_SANDBOX,
    ],
    max_words: 0,
    run,
};

/// One run of the suite.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RunResult {
    pub passed: u64,
    pub failed: u64,
    pub ignored: u64,
    /// (test name, what it printed when it failed)
    pub failures: Vec<(String, String)>,
    /// The first compiler error, when the tests did not build.
    pub build_error: Option<String>,
    /// What the build sandbox refused in it: why the build failed.
    pub refused: Vec<Finding>,
    /// The run was stopped when its time was over.
    pub timed_out: bool,
    /// Tests libtest said had been running for over 60 seconds.
    pub slow: Vec<String>,
}

/// Reads libtest's (or nextest's) output.
pub fn parse_output(out: &str) -> RunResult {
    let mut r = RunResult::default();
    let mut current: Option<(String, String)> = None;
    let mut sections: Vec<(String, String)> = Vec::new();
    // A summary whose "test result: " came without its counts: libtest
    // writes the line in pieces, flushing each, so a process a test left
    // running can write a line of its own between them ("test result: beat"
    // then "ok. 2 passed; ..."). The counts come on a later line.
    let mut counts_pending = false;
    // The names between "failures:" and the summary: all that there is of them
    // with `-q` and `--nocapture`.
    let mut listed: Option<Vec<&str>> = None;
    for line in out.lines() {
        let t = line.trim();
        if t == "failures:" {
            listed = Some(Vec::new());
        } else if t.starts_with("test result: FAILED") {
            for name in listed.take().unwrap_or_default() {
                if !r.failures.iter().any(|(n, _)| n == name) {
                    r.failures.push((name.to_string(), String::new()));
                }
            }
        } else if let Some(names) = listed.as_mut().filter(|_| line.starts_with("    ")) {
            names.push(t);
        } else if !t.is_empty() {
            listed = None;
        }
        // libtest: "test users::create has been running for over 60 seconds"
        if let Some(name) = t
            .strip_prefix("test ")
            .and_then(|rest| rest.strip_suffix(" has been running for over 60 seconds"))
        {
            r.slow.push(name.to_string());
        }
        // libtest: "test result: FAILED. 3 passed; 1 failed; 0 ignored; ..."
        let summary = match t.strip_prefix("test result: ") {
            Some(rest) => {
                counts_pending = !rest.contains(" passed;");
                Some(rest)
            }
            None if counts_pending && t.contains(" passed;") && t.contains(" failed;") => {
                counts_pending = false;
                Some(t)
            }
            None => None,
        };
        if let Some(rest) = summary {
            for part in rest.split(';') {
                let words: Vec<&str> = part.split_whitespace().collect();
                let n = |i: usize| words.get(i).and_then(|w| w.parse::<u64>().ok());
                for (i, w) in words.iter().enumerate() {
                    let count = if i > 0 { n(i - 1) } else { None };
                    match (*w, count) {
                        ("passed", Some(c)) => r.passed += c,
                        ("failed", Some(c)) => r.failed += c,
                        ("ignored", Some(c)) => r.ignored += c,
                        _ => {}
                    }
                }
            }
            continue;
        }
        // nextest: "Summary [   1.2s] 10 tests run: 9 passed, 1 failed, 0 skipped"
        if t.starts_with("Summary [") {
            for part in t.split([',', ':']) {
                let words: Vec<&str> = part.split_whitespace().collect();
                if let [count, what, ..] = words.as_slice() {
                    if let Ok(c) = count.parse::<u64>() {
                        match *what {
                            "passed" => r.passed += c,
                            "failed" => r.failed += c,
                            "skipped" => r.ignored += c,
                            _ => {}
                        }
                    }
                }
            }
            continue;
        }
        if r.build_error.is_none()
            && (t.starts_with("error[") || t.starts_with("error: could not compile"))
        {
            r.build_error = Some(t.to_string());
        }
        if let Some(name) = t
            .strip_prefix("---- ")
            .and_then(|s| s.strip_suffix(" stdout ----"))
        {
            if let Some(done) = current.take() {
                sections.push(done);
            }
            current = Some((name.to_string(), String::new()));
            continue;
        }
        if let Some((_, text)) = current.as_mut() {
            if t == "failures:" || t.starts_with("test result:") {
                sections.push(current.take().unwrap());
            } else {
                text.push_str(line);
                text.push('\n');
            }
            continue;
        }
        // "test users::create ... FAILED" (libtest) or "FAIL [ 0.1s] crate test" (nextest)
        let failed_name = t
            .strip_prefix("test ")
            .and_then(|s| s.strip_suffix(" ... FAILED"))
            .map(str::to_string)
            .or_else(|| {
                t.strip_prefix("FAIL [")
                    .and_then(|s| s.split_once(']'))
                    .map(|(_, rest)| rest.split_whitespace().last().unwrap_or("").to_string())
            });
        if let Some(name) = failed_name.filter(|n| !n.is_empty()) {
            if !r.failures.iter().any(|(n, _)| *n == name) {
                r.failures.push((name, String::new()));
            }
        }
    }
    if let Some(done) = current.take() {
        sections.push(done);
    }
    for (name, text) in sections {
        // The panic message, without the backtrace.
        let short: String = text
            .lines()
            .take_while(|l| !l.starts_with("stack backtrace:") && !l.starts_with("note: run with"))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
        match r.failures.iter_mut().find(|(n, _)| *n == name) {
            Some(f) => f.1 = short,
            None => r.failures.push((name, short)),
        }
    }
    // With --nocapture there are no sections: the panic is printed where it
    // happened, on the test's own thread.
    for (name, text) in r.failures.iter_mut().filter(|(_, t)| t.is_empty()) {
        let start = format!("thread '{name}'");
        let mut lines = out
            .lines()
            .skip_while(|l| !(l.starts_with(&start) && l.contains(" panicked at ")));
        if let Some(first) = lines.next() {
            let mut found = vec![first];
            found.extend(lines.take_while(|l| {
                !l.trim().is_empty()
                    && !l.starts_with("stack backtrace:")
                    && !l.starts_with("note: ")
                    && !l.starts_with("test ")
                    && !l.starts_with("thread '")
            }));
            *text = found.join("\n");
        }
    }
    r
}

/// Whether a variable changes how cargo builds rather than what the tests
/// see: `.env` is the service's configuration, so these stay out of it.
fn is_build_setting(key: &str) -> bool {
    key.starts_with("CARGO")
        || key.starts_with("RUSTC")
        || key.starts_with("RUSTUP_")
        || key.starts_with("GIONG_BUILD_SANDBOX")
        || matches!(key, "RUSTFLAGS" | "RUSTDOCFLAGS")
}

/// The variables of the `.env` files in `settings` ([`dotenv::folders`])
/// that the environment does not set already, and the names of those left
/// out because they are build settings.
pub(crate) fn env_from_dotenv(settings: &[PathBuf]) -> (Vec<(String, String)>, Vec<String>) {
    let mut env = Vec::new();
    let mut build = Vec::new();
    for v in dotenv::of_service(settings, ".env") {
        if is_build_setting(&v.key) {
            build.push(v.key);
        } else if std::env::var_os(&v.key).is_none() {
            env.push((v.key, v.value));
        }
    }
    (env, build)
}

/// What cargo's environment gets so that the tests and the service of `giong
/// dev` share what they compile ([`build::incremental_in_ci`]). `extra` is what
/// cargo gets after its own words ([`cargo_words`]).
pub(crate) fn as_giong_dev_builds(
    root: &Path,
    nextest: bool,
    extra: &[String],
) -> Option<(String, String)> {
    if !giong_dev_was_here(root) || changes_the_build(nextest, extra) {
        return None;
    }
    let (key, value) = build::incremental_in_ci(root, build::FOR_TESTS)?;
    Some((key.into(), value.into()))
}

/// Whether `giong dev` runs or ran in `root`. A CI job that builds once has
/// nothing to share with it, and no use for the cache it would write.
fn giong_dev_was_here(root: &Path) -> bool {
    let dir = crate::state::dir(root);
    let left = |file: &&str| dir.join(file).is_file();
    ["dev.json", "dev.log"].iter().any(left)
}

/// Whether the arguments for cargo ask for another profile than that of `giong
/// dev`, or set something of cargo's configuration, which may be the cache.
fn changes_the_build(nextest: bool, extra: &[String]) -> bool {
    // To nextest `--profile` names a profile of its own.
    let profile = ["--profile", "--cargo-profile"][usize::from(nextest)];
    let own = extra.iter().take_while(|arg| *arg != "--");
    own.flat_map(|arg| buildbox::flags_of(arg))
        .any(|(name, _)| [profile, "--release", "-r", "--config"].contains(&&*name))
}

/// The unit tests build small projects with cargo while they run inside
/// `cargo test` themselves: the outer run's build settings (a sanitizer's
/// RUSTFLAGS, its target directory and target, its GIONG_DRIVER) are not the
/// inner project's.
#[cfg(test)]
pub(crate) fn without_outer_build(cmd: &mut std::process::Command) {
    for var in [
        "RUSTFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_RUSTFLAGS",
        "RUSTDOCFLAGS",
        "CARGO_ENCODED_RUSTDOCFLAGS",
        "CARGO_BUILD_TARGET",
        "CARGO_TARGET_DIR",
        "TSAN_OPTIONS",
        "GIONG_DRIVER",
    ] {
        cmd.env_remove(var);
    }
}

/// For the tests that build a small project: `false`, with a note, where no
/// cargo can be started (CI's docker job runs the test binaries in a plain
/// container, without a toolchain).
#[cfg(test)]
pub(crate) fn cargo_here() -> bool {
    let ok = cargo()
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("skipped: no cargo here to build the test project with");
    }
    ok
}

/// How often the run checks whether cargo ended and the limit passed.
pub const POLL: Duration = Duration::from_millis(100);

/// How long the output may stay open once cargo ended: a process that left
/// the run's group (or, on Windows, any process a test left running) keeps
/// the pipes open, and `cargo test` itself does not wait for it either.
pub const LEFT_OPEN: Duration = Duration::from_secs(2);

/// How long to wait for the next piece of a command's output: when it has
/// `ended`, for what is still on its way, and no longer than `until` before.
pub fn next_look(ended: Option<Instant>, until: Option<Instant>) -> Duration {
    let last = ended.map(|at| at + LEFT_OPEN).or(until);
    last.map_or(POLL, |t| {
        t.saturating_duration_since(Instant::now()).min(POLL)
    })
}

/// Stops what is left of the run's process group after cargo ended. Only on
/// Unix, where the group outlives its leader; elsewhere [`LEFT_OPEN`] bounds
/// the wait.
fn stop_group(child: &std::process::Child) {
    #[cfg(unix)]
    kill_group(child.id());
    #[cfg(not(unix))]
    let _ = child;
}

#[cfg(unix)]
fn kill_group(pid: u32) {
    // The group process_group(0) made: cargo, the test binary, what it spawned.
    let _ = std::process::Command::new("kill")
        .args(["-s", "KILL", "--", &format!("-{pid}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Stops cargo and everything it started.
fn stop_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    kill_group(child.id());
    #[cfg(not(unix))]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
}

/// What a run streams to stderr while it runs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Echo {
    Nothing,
    All,
    /// The lines [`echo_again`] keeps.
    Progress,
}

/// Whether a line of a second run is shown as it comes: libtest's and
/// nextest's progress and results, not a failure's output and backtrace,
/// which the first run showed and the findings carry.
fn echo_again(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("running ")
        || t.starts_with("Running ")
        || t.starts_with("Doc-tests ")
        || (t.starts_with("test ") && !line.starts_with(' '))
        || ["PASS [", "FAIL [", "SIGSEGV [", "TIMEOUT [", "Summary ["]
            .iter()
            .any(|p| t.starts_with(p))
}

/// Whether a line of cargo's says what it does now ("   Compiling a v0.1.0"):
/// the first build of a project takes minutes. What went wrong comes as
/// findings.
fn is_status(line: &str) -> bool {
    let line = crate::build::strip_ansi(line);
    let word = line.split_whitespace().next().unwrap_or("");
    line.starts_with(' ')
        && [
            "Adding",
            "Blocking",
            "Compiling",
            "Downloaded",
            "Downloading",
            "Finished",
            "Locking",
            "Updating",
        ]
        .contains(&word)
}

/// A failing test as a finding: where it panicked, what it printed, and how
/// to run it again through giong (with `.env`, as this run had).
/// `only_here`: it passed on the other driver.
fn failure_finding(name: &str, text: &str, driver: &str, only_here: bool) -> Finding {
    let mut f = Finding::new(
        Code::TEST_FAILED,
        Severity::Error,
        format!("{name} failed on the {driver} driver"),
    )
    .detail(if text.is_empty() {
        "it printed nothing".to_string()
    } else {
        text.to_string()
    })
    .fix(if only_here {
        format!(
            "it passes on the other driver: run GIONG_DRIVER={driver} giong test --quick -- \
             {name} -- --nocapture; a test that takes one recv() for one message is a common \
             cause (TCP keeps no message boundaries)"
        )
    } else {
        format!(
            "giong test --quick -- {name} -- --nocapture runs it alone and shows all it printed"
        )
    });
    if let Some((file, line, column)) = panic_place(text) {
        f = f.at(file, line, column);
    }
    f
}

/// The place of the first panic in a test's output: `panicked at
/// tests/service.rs:81:9:` (Rust 1.73 on) or `panicked at 'msg',
/// src/lib.rs:3:5` (before). Only a relative path, a file of the project.
fn panic_place(text: &str) -> Option<(String, u32, u32)> {
    let line = text.lines().find(|l| l.contains(" panicked at "))?;
    let rest = line.split_once(" panicked at ")?.1.trim_end_matches(':');
    // The older form puts the message first, quoted: the place is last.
    let at = if rest.starts_with('\'') {
        rest.rsplit_once(", ")?.1
    } else {
        rest
    };
    let mut parts = at.rsplitn(3, ':');
    let column = parts.next()?.parse().ok()?;
    let line = parts.next()?.parse().ok()?;
    let file = parts.next()?;
    let relative = !file.is_empty()
        && !Path::new(file).has_root()
        && !file.contains(':')
        && !file.starts_with("..");
    relative.then(|| (file.replace('\\', "/"), line, column))
}

/// The words after `cargo` that start a run, before the arguments after
/// `--`. `giong dev --warm` builds what the first run (`cargo test`, the
/// environment of [`env_from_dotenv`]) needs ahead, with `--no-run`.
pub(crate) fn cargo_words(nextest: bool) -> &'static [&'static str] {
    if nextest {
        &["nextest", "run", "--no-fail-fast"]
    } else {
        &["test", "--no-fail-fast"]
    }
}

/// Runs the suite once, streaming what `echo` says to stderr, and stops it at
/// `until`.
#[allow(clippy::too_many_arguments)]
fn run_once(
    root: &Path,
    driver: Option<&str>,
    nextest: bool,
    extra: &[String],
    env: &[(String, String)],
    echo: Echo,
    until: Option<Instant>,
    // When it is on, all is built by now (`run`); what cargo still compiles
    // here, the documentation's examples, is in it.
    sandbox: Build,
) -> Result<(RunResult, String), Failure> {
    let mut cmd = sandbox.cargo_that_runs(root, env);
    cmd.args(cargo_words(nextest))
        .args(extra)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(test)]
    without_outer_build(&mut cmd);
    if let Some(d) = driver {
        cmd.env("GIONG_DRIVER", d);
    }
    // Its own process group, so a timeout stops cargo and the test binary it runs.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().map_err(cargo_missing)?;
    // Both streams, in the order they come, read on two threads.
    let (tx, rx) = std::sync::mpsc::channel::<(bool, String)>();
    let mut readers = Vec::new();
    let (out, err) = (child.stdout.take(), child.stderr.take());
    for (is_error, stream) in [
        out.map(|s| (false, Box::new(s) as Box<dyn std::io::Read + Send>)),
        err.map(|s| (true, Box::new(s) as Box<dyn std::io::Read + Send>)),
    ]
    .into_iter()
    .flatten()
    {
        let tx = tx.clone();
        readers.push(std::thread::spawn(move || {
            for line in crate::build::lossy_lines(stream) {
                if tx.send((is_error, line)).is_err() {
                    break;
                }
            }
        }));
    }
    drop(tx);
    let (mut all, mut errors, mut said) = (String::new(), String::new(), String::new());
    let stderr = std::io::stderr();
    let mut timed_out = false;
    // When cargo ended; the pipes can stay open after it, held by a process
    // a test started and left running (a server it never stopped).
    let mut ended: Option<(Instant, std::process::ExitStatus)> = None;
    loop {
        match rx.recv_timeout(next_look(ended.map(|(at, _)| at), until)) {
            Ok((is_error, line)) => {
                // With CARGO_TERM_COLOR=always, as CI sets it, cargo's words
                // and nextest's are in colour here too.
                let plain = crate::build::strip_ansi(&line);
                let stream = if is_error { &mut errors } else { &mut said };
                stream.push_str(&plain);
                stream.push('\n');
                if echo == Echo::All || (echo == Echo::Progress && echo_again(&plain)) {
                    let _ = writeln!(stderr.lock(), "{line}");
                }
                all.push_str(&plain);
                all.push('\n');
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        // After every line too: output that never pauses must not keep the
        // run from seeing that cargo ended or that the limit passed.
        match ended {
            // The wait is for output still buffered, not for a writer that
            // never stops.
            Some((at, _)) if at.elapsed() >= LEFT_OPEN => break,
            Some(_) => {}
            None => {
                if let Some(status) = child.try_wait().map_err(cargo_missing)? {
                    ended = Some((Instant::now(), status));
                    // What the tests left running, so it does not hold the
                    // pipes, a port or a file into the next run (the epoll one).
                    stop_group(&child);
                } else if until.is_some_and(|end| Instant::now() >= end) {
                    timed_out = true;
                    stop_tree(&mut child);
                    break;
                }
            }
        }
    }
    if ended.is_none() && !timed_out {
        for r in readers {
            let _ = r.join();
        }
    }
    let status = match ended {
        Some((_, status)) => status,
        None => child.wait().map_err(cargo_missing)?,
    };
    // One stream after the other, not as they came: with `--nocapture` a panic
    // is on standard error, and could come amid the names of what failed.
    let mut result = parse_output(&(errors.clone() + &said));
    result.timed_out = timed_out;
    if status.success() {
        // cargo's word is the last one: a test that passed may print what looks
        // like a failed one, or like the compiler's, and nextest tries again.
        result.failed = 0;
        result.failures.clear();
        result.build_error = None;
    } else if result.failed > 0 || !result.failures.is_empty() {
        // What ran was built, but for the documentation's tests, which come
        // last.
        result.build_error = docs_error(&errors);
    }
    result.refused = sandbox.refused();
    if let Some(f) = result.refused.first() {
        result.build_error = Some(f.title.clone());
    }
    if !status.success()
        && !timed_out
        && result.failed == 0
        && result.failures.is_empty()
        && result.build_error.is_none()
    {
        result.build_error = Some(last_error(&all));
    }
    Ok((result, all))
}

/// The first compiler error of the documentation's tests of a package of which
/// none could run, by what cargo wrote on standard error: what the tests print
/// comes on the other stream, at any time.
fn docs_error(stderr: &str) -> Option<String> {
    let mut first: Option<String> = None;
    // Whether these are such tests, and not one of them that failed alone, which
    // says so here with `--nocapture`.
    let mut docs = false;
    for line in stderr.lines() {
        let t = line.trim();
        if t.starts_with("Doc-tests ") || t.starts_with("Running ") {
            docs = t.starts_with("Doc-tests ");
            first = None;
        } else if t.starts_with("error: doctest failed") {
            if docs && first.is_some() {
                return first;
            }
        } else if t == "Couldn't compile the test." || t.starts_with("Test executable failed") {
            docs = false;
        } else if t.starts_with("error") {
            first = first.or_else(|| Some(t.to_string()));
        }
    }
    None
}

/// Why a cargo that wrote `all` did not get as far as a test.
fn last_error(all: &str) -> String {
    all.lines()
        .rev()
        .find(|l| l.trim_start().starts_with("error"))
        .unwrap_or("cargo test failed without a test failing")
        .trim()
        .to_string()
}

fn run(args: &Args) -> Result<Report, Failure> {
    let project = Project::here()?;
    let switch = |p: &Project| Switch::of(args, p, &args.rest);
    let sandbox = switch(&project)?;
    let nextest = args.has("nextest");
    if nextest {
        let ok = cargo()
            .args(["nextest", "--version"])
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            return Err(Failure::new(
                Code::NEXTEST_MISSING,
                "cargo-nextest is not installed",
                "cargo install cargo-nextest --locked, or leave out --nextest",
            ));
        }
    }
    let timeout = match args.number::<u64>("timeout")?.unwrap_or(1800) {
        0 => None,
        secs => Some(Duration::from_secs(secs)),
    };
    let (mut env, mut build_settings) = env_from_dotenv(&project.settings_here());
    if sandbox.is_on() {
        // There it names the sandbox's own program around rustdoc.
        let given = env.len();
        env.retain(|(k, _)| k != "RUSTDOC");
        if env.len() < given {
            build_settings.push("RUSTDOC".into());
        }
    }
    // A warm build of `giong dev --warm` that runs now makes way rather
    // than hold cargo's lock (src/cmd/warm.rs).
    super::warm::make_way(&project.root);
    let mut r = Report::new("test");
    r.data(
        "dotenv",
        json!(env.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>()),
    );
    let dotenv: Vec<String> = env.iter().map(|(k, _)| k.clone()).collect();
    env.extend(as_giong_dev_builds(&project.root, nextest, &args.rest));
    if !build_settings.is_empty() {
        r.push(
            Finding::new(
                Code::DOTENV_BUILD_SETTING,
                Severity::Warning,
                format!(".env sets {}: left out", build_settings.join(", ")),
            )
            .detail(
                ".env is the service's configuration; a cargo or rustc setting in it would change \
                 how the tests are built, and only for giong test.",
            )
            .fix(
                if build_settings.iter().any(|k| k == "GIONG_BUILD_SANDBOX") {
                    "set it in the shell, and delete it from .env (GIONG_BUILD_SANDBOX: or write \
                 build-sandbox = true under [package.metadata.giong] in Cargo.toml; other \
                 settings may be in .cargo/config.toml)"
                } else {
                    "set it in the shell or in .cargo/config.toml, and delete it from .env"
                },
            ),
        );
    }
    let user_driver = std::env::var("GIONG_DRIVER").ok().filter(|d| !d.is_empty());
    let mut drivers: Vec<(String, Option<&str>)> = vec![(
        user_driver
            .clone()
            .map_or_else(|| "default".to_string(), |d| d.to_string()),
        None,
    )];
    let epoll_again =
        cfg!(target_os = "linux") && !args.has("quick") && user_driver.as_deref() != Some("epoll");
    if epoll_again {
        drivers.push(("epoll".into(), Some("epoll")));
    } else if !cfg!(target_os = "linux") && !args.has("quick") {
        r.push(
            Finding::new(
                Code::DRIVER_NOT_HERE,
                Severity::Info,
                "the tests ran once: the epoll driver is Linux only",
            )
            .detail("On Linux, giong test runs the suite again on epoll, which containers without io_uring get.")
            .fix("run giong test on Linux (or in CI) before a release"),
        );
    }
    let echo = !args.json();
    sandbox.say();
    r.data("build_sandbox", sandbox.to_json());
    let prepare = |until: Option<Instant>| {
        let mut show = if echo { show_status } else { |_: &str| {} };
        let (dir, rest) = (&project.root, &args.rest);
        let build = Build::prepare_until(dir, "test", rest, &sandbox, until, &mut show);
        build.map(|b| b.with_dotenv(&dotenv))
    };
    let mut runs = Vec::new();
    let mut began = Instant::now();
    let end = |began: Instant| timeout.and_then(|t| began.checked_add(t));
    let mut first = None;
    // Without the sandbox it is a part of the first run, and here that counts
    // it too.
    let mut building = String::new();
    if sandbox.is_on() {
        let built = build_in_sandbox(
            &project.root,
            nextest,
            &args.rest,
            &env,
            echo,
            &prepare,
            end(began),
            timeout,
            &sandbox,
            &mut r,
        )?;
        match built {
            Ok(build) => {
                let took = began.elapsed().as_secs_f64();
                building = format!("; the build before it took {took:.1} s of that");
                first = Some(build);
            }
            // It will not build on the other driver either.
            Err(result) => {
                runs.push(one_run(&drivers[0].0, &result, began.elapsed()));
                drivers.clear();
            }
        }
    }
    let mut failed_first: Vec<String> = Vec::new();
    for (index, (label, driver)) in drivers.into_iter().enumerate() {
        if index > 0 {
            began = Instant::now();
        }
        let until = end(began);
        if echo {
            eprintln!("giong test: running on {label} driver");
        }
        // The first run shows all cargo prints; a later one its progress
        // and results only: its failures come as findings.
        let shown = match (echo, index) {
            (false, _) => Echo::Nothing,
            (true, 0) => Echo::All,
            (true, _) => Echo::Progress,
        };
        // What was found out for the build holds for the first run, which comes
        // right after it. The tests may take long: files can have changed by
        // the second.
        let ready = match first.take() {
            Some(build) => Ok(build),
            None if index == 0 => prepare(until),
            None => match sandbox.look_again(&project, &args.rest, switch) {
                Ok(now) if now.is_on() != sandbox.is_on() => Err(Unready::Failure(Failure::new(
                    Code::BUILD_SANDBOX,
                    format!(
                        "the build sandbox came on while the tests ran ({}): nothing more is \
                             built outside it",
                        now.who()
                    ),
                    "run giong test again",
                ))),
                Ok(_) => prepare(until),
                Err(f) => Err(Unready::Failure(f)),
            },
        };
        let result = match ready {
            Ok(build) => {
                let root = &project.root;
                run_once(root, driver, nextest, &args.rest, &env, shown, until, build)?.0
            }
            // As when the run's own cargo says it: the run before counts.
            Err(why) => not_run(why),
        };
        if result.timed_out {
            let limit = timeout.map_or(0, |t| t.as_secs());
            let mut still = if result.slow.is_empty() {
                "libtest named no test running for over 60 seconds".to_string()
            } else {
                format!("running for over 60 seconds: {}", result.slow.join(", "))
            };
            still += &std::mem::take(&mut building);
            r.push(
                Finding::new(
                    Code::TEST_TIMEOUT,
                    Severity::Error,
                    format!("the {label} run took over {limit} s and was stopped"),
                )
                .detail(still)
                .fix(
                    "a test waits for something that never comes: give every wait a deadline \
                     (giong::time::timeout), or raise --timeout for a suite that is slow",
                ),
            );
        }
        if !result.refused.is_empty() {
            for f in &result.refused {
                r.push(f.clone());
            }
        } else if let Some(err) = &result.build_error {
            r.push(
                Finding::new(
                    Code::BUILD_FAILED,
                    Severity::Error,
                    "the tests do not build",
                )
                .detail(err.clone())
                .fix("giong check shows every error with its place"),
            );
        }
        for (name, text) in &result.failures {
            let only_here = index > 0 && !failed_first.contains(name);
            r.push(failure_finding(name, text, &label, only_here));
        }
        if result.failed > 0 && result.failures.is_empty() {
            r.push(
                Finding::new(
                    Code::TEST_FAILED,
                    Severity::Error,
                    format!(
                        "{} failed on the {label} driver, without a name",
                        result.failed
                    ),
                )
                .detail("the output has only the number of the failed tests")
                .fix("run giong test --quick without the arguments that change its output"),
            );
        }
        building.clear();
        runs.push(one_run(&label, &result, began.elapsed()));
        if result.build_error.is_some() || result.timed_out {
            break; // It will not build (or finish) on the other driver either.
        }
        if index == 0 {
            failed_first = result.failures.iter().map(|(n, _)| n.clone()).collect();
        }
    }
    let total_failed: u64 = runs.iter().map(|x| x["failed"].as_u64().unwrap_or(0)).sum();
    for run in &runs {
        r.line(format!(
            "{} driver: {} passed, {} failed, {} ignored ({} s)",
            run["driver"].as_str().unwrap_or(""),
            run["passed"],
            run["failed"],
            run["ignored"],
            run["seconds"]
        ));
    }
    r.data("runs", json!(runs));
    r.data("failed", json!(total_failed));
    Ok(r)
}

/// What a run comes to that cannot begin, for `why`.
fn not_run(why: Unready) -> RunResult {
    let mut result = RunResult::default();
    match why {
        Unready::Late => result.timed_out = true,
        Unready::Cargo(said) => {
            result.build_error = Some(last_error(&String::from_utf8_lossy(&said)));
        }
        Unready::Failure(f) => {
            result.build_error = Some(f.what.clone());
            let finding = Finding::new(f.code, Severity::Error, f.what).fix(f.fix);
            result.refused.push(finding);
        }
    }
    result
}

/// A run on `driver` that took `time`, for `--json`.
fn one_run(driver: &str, result: &RunResult, time: Duration) -> giong_json::Value {
    json!({
        "driver": driver,
        "passed": result.passed,
        "failed": result.failed,
        "ignored": result.ignored,
        "failures": result.failures.iter().map(|(n, _)| n).collect::<Vec<_>>(),
        "seconds": (time.as_secs_f64() * 10.0).round() / 10.0,
        "built": result.build_error.is_none(),
        "timed_out": result.timed_out,
    })
}

/// The arguments of the `cargo test` that builds in the sandbox what a run
/// with `extra` needs. cargo refuses some of those together with `--no-run`,
/// and most of nextest's own in any case. What the run then finds missing it
/// compiles itself, in the sandbox's inner layer.
fn to_build(nextest: bool, extra: &[String]) -> Vec<String> {
    // Of nextest's, those that cargo has too and that have a say in what is
    // built. `-j` is how many tests run at once there.
    const ALONE: &[&str] = &[
        "--workspace",
        "--all",
        "--lib",
        "--bins",
        "--examples",
        "--tests",
        "--benches",
        "--all-targets",
        "--all-features",
        "--no-default-features",
        "--release",
        "-r",
        "--locked",
        "--offline",
        "--frozen",
        "--ignore-rust-version",
    ];
    const WITH_A_VALUE: &[&str] = &[
        "--package",
        "-p",
        "--exclude",
        "--bin",
        "--example",
        "--test",
        "--bench",
        "--features",
        "-F",
        "--target",
        "--target-dir",
        "--manifest-path",
        "--config",
        "-Z",
        "--cargo-profile",
        "--build-jobs",
    ];
    let mut words = vec!["--no-run".to_string()];
    let mut extra = extra.iter().take_while(|a| *a != "--");
    while let Some(arg) = extra.next() {
        match arg.as_str() {
            "--no-run" => {}
            "--message-format" => {
                extra.next();
            }
            _ if arg.starts_with("--message-format=") => {}
            // cargo has no way to build only what the documentation's examples
            // use: the library, and what it needs. This one builds the tests in
            // the library ([`stands_in`]), and all that it needs.
            "--doc" => words.push("--lib".into()),
            _ if !nextest => words.push(arg.clone()),
            _ => {
                for (name, value) in buildbox::flags_of(arg) {
                    if ALONE.contains(&&*name) {
                        words.push(name);
                    } else if WITH_A_VALUE.contains(&&*name) {
                        let value = value.map(String::from).or_else(|| extra.next().cloned());
                        let Some(value) = value else { continue };
                        words.push(match &*name {
                            "--cargo-profile" => "--profile".into(),
                            "--build-jobs" => "--jobs".into(),
                            _ => name,
                        });
                        words.push(value);
                    }
                }
            }
        }
    }
    words
}

/// Whether what [`to_build`] builds for a run with `extra` has more in it than
/// the run needs, which may not even compile.
fn stands_in(extra: &[String]) -> bool {
    extra
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--doc")
}

/// What tells a message of the compiler's from another one of the same title
/// and place: what the linker says, the use of a macro. A lint's notes do not:
/// what switched it on is in the first of its kind in a target.
fn reason(f: &Finding) -> &str {
    let name = f
        .title
        .rsplit_once(" [")
        .and_then(|(_, n)| n.strip_suffix(']'));
    let is_error = |n: &str| n.starts_with('E') && n[1..].parse::<u32>().is_ok();
    match name {
        Some(lint) if !is_error(lint) => "",
        _ => &f.detail,
    }
}

/// Whether `line` is cargo's word for a `cargo::warning` of a build script:
/// `warning: ring@0.17.8: ...`.
fn is_a_scripts_warning(line: &str) -> bool {
    let line = crate::build::plain(line);
    let package = line
        .strip_prefix("warning: ")
        .and_then(|rest| rest.split_once(": "));
    package.is_some_and(|(p, _)| p.contains('@') && !p.contains(' '))
}

/// Shows a line of cargo's that says what it does now.
fn show_status(line: &str) {
    if is_status(line) {
        eprintln!("{line}");
    }
}

/// Builds the tests in the build sandbox, when it is on, before cargo runs
/// them outside it: tests are the project's own code and may need the
/// network. `extra` are the run's arguments, and `env` is that of the run: with
/// another one cargo would compile again there, or not at all here (`env!` of a
/// variable of `.env`). Gives the run's own [`Build`], or, with the findings in
/// `r`, what a run comes to that does not build, or not by `until`.
#[allow(clippy::too_many_arguments)]
fn build_in_sandbox(
    root: &Path,
    nextest: bool,
    extra: &[String],
    env: &[(String, String)],
    echo: bool,
    prepare: &dyn Fn(Option<Instant>) -> Result<Build, Unready>,
    until: Option<Instant>,
    timeout: Option<Duration>,
    switch: &Switch,
    r: &mut Report,
) -> Result<Result<Build, RunResult>, Failure> {
    if echo {
        eprintln!("giong test: building in the sandbox (the tests run outside it)");
    }
    let progress: fn(&str) = if echo { show_status } else { |_| {} };
    // But for the loader's variables, which are the tests': cargo takes no
    // account of them, and a path in one may be relative to where a program
    // starts, which for the giong around a compiler is in that crate.
    let env = env.iter().filter(|(k, _)| !buildbox::is_for_the_loader(k));
    let env: Vec<(&str, &str)> = env.map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let sandbox = prepare(until);
    let run = sandbox.as_ref().ok().map(|b| b.again(switch));
    let words = to_build(nextest, extra);
    let outcome = build::run_showing(root, "test", &words, &env, sandbox, progress, until)?;
    let of_sandbox = |f: &Finding| [Code::BUILD_REFUSED, Code::BUILD_SANDBOX].contains(&f.code);
    // Then the run says whether what it needs compiles.
    let is_no_verdict =
        stands_in(extra) && !outcome.given_up && !outcome.findings.iter().any(of_sandbox);
    if let Some(again) = run.filter(|_| outcome.ok || is_no_verdict) {
        return again().map(Ok);
    }
    let mut result = RunResult {
        build_error: Some("the tests do not build".into()),
        ..RunResult::default()
    };
    if outcome.given_up {
        let limit = timeout.map_or(0, |t| t.as_secs());
        result.timed_out = true;
        r.push(
            Finding::new(
                Code::TEST_TIMEOUT,
                Severity::Error,
                format!("building the tests took over {limit} s and was stopped"),
            )
            .detail(match outcome.compiled {
                0 => "cargo had compiled nothing by then: it may still have been downloading, or \
                      waiting for another cargo"
                    .to_string(),
                n => format!("cargo had compiled {n} crates by then"),
            })
            .fix(
                "raise --timeout where a first build takes longer; or a build script or a macro \
                 waits for something that never comes",
            ),
        );
    }
    // The errors come with the report, and build scripts' warnings as cargo
    // tells them: one may be the reason.
    let mut told = HashSet::new();
    for line in outcome.stderr_tail.iter().filter(|_| echo) {
        if is_a_scripts_warning(line) && told.insert(line) {
            eprintln!("{line}");
        }
    }
    // One comes once per target that compiles the file, as for the library and
    // for its tests: keep one.
    let mut seen = HashSet::new();
    let rendered = outcome
        .rendered
        .iter()
        .map(Some)
        .chain(std::iter::repeat(None));
    for (f, text) in outcome.findings.into_iter().zip(rendered) {
        let place = f.place.as_ref().map(|p| (p.file.clone(), p.line, p.column));
        if !seen.insert((f.title.clone(), place, reason(&f).to_string())) {
            continue;
        }
        match text {
            _ if f.severity == Severity::Error => r.push(f),
            Some(text) if echo => eprint!("{text}"),
            _ => {}
        }
    }
    Ok(Err(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_build_settings_stay_out() {
        for key in [
            "RUSTFLAGS",
            "CARGO_TARGET_DIR",
            "RUSTC_WRAPPER",
            "RUSTUP_TOOLCHAIN",
            "GIONG_BUILD_SANDBOX",
        ] {
            assert!(is_build_setting(key), "{key}");
        }
        for key in ["DATABASE_URL", "RUST_LOG", "RUST_BACKTRACE"] {
            assert!(!is_build_setting(key), "{key}");
        }
    }

    #[test]
    fn what_cargo_does_now_is_shown_and_not_what_went_wrong() {
        for line in [
            "   Compiling serde v1.0.228",
            "\u{1b}[1m\u{1b}[32m    Finished\u{1b}[0m `test` profile in 3 s",
            " Downloading crates ...",
        ] {
            assert!(is_status(line), "{line}");
        }
        for line in [
            "error: could not compile `x`",
            "  Compile error",
            "Finished",
            "",
        ] {
            assert!(!is_status(line), "{line}");
        }
    }

    /// The first of its kind in a target has a note, which for the library and
    /// for its tests may be another one.
    #[test]
    fn the_note_of_the_lint_makes_no_other_message() {
        let of = |title: &str, detail: &str| {
            let f = Finding::new(Code::BUILD_FAILED, Severity::Error, title).detail(detail);
            reason(&f).to_string()
        };
        let lint = "unused variable: `x` [unused_variables]";
        assert_eq!(of(lint, "= note: `-D warnings`"), of(lint, ""));
        for title in [
            "mismatched types [E0308]",
            "linking with `cc` failed",
            "a [b] c",
        ] {
            assert_ne!(of(title, "one"), of(title, "two"), "{title}");
        }
        assert!(is_a_scripts_warning(
            "\u{1b}[33mwarning\u{1b}[0m: a@1.0.0: old"
        ));
        for other in [
            "warning: unused manifest key: a@b",
            "error: a@1.0.0: no",
            "a@1: b",
        ] {
            assert!(!is_a_scripts_warning(other), "{other}");
        }
    }

    /// It does not come to a wait of no time, again and again, when the limit
    /// is over and somebody has the output of a cargo that has ended.
    #[test]
    fn the_wait_for_output_goes_by_the_end_of_cargo() {
        let ago = |s| Instant::now().checked_sub(Duration::from_secs(s));
        assert_eq!(next_look(None, None), POLL);
        assert_eq!(next_look(None, ago(1)), Duration::ZERO);
        assert_eq!(next_look(Some(Instant::now()), ago(1)), POLL);
        assert_eq!(next_look(ago(3), None), Duration::ZERO);
    }

    #[test]
    fn libtest_output() {
        let out = "\
running 3 tests
test a ... ok
test users::create ... FAILED
test b ... ignored

failures:

---- users::create stdout ----

thread 'users::create' panicked at tests/x.rs:3:5:
assertion `left == right` failed
  left: 500
 right: 201
stack backtrace:
   0: something

failures:
    users::create

test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.1s

running 2 tests
test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.0s
";
        let r = parse_output(out);
        assert_eq!((r.passed, r.failed, r.ignored), (3, 1, 1));
        assert_eq!(r.failures.len(), 1);
        assert_eq!(r.failures[0].0, "users::create");
        assert!(
            r.failures[0].1.contains("right: 201"),
            "{}",
            r.failures[0].1
        );
        assert!(!r.failures[0].1.contains("backtrace"));
        assert!(r.build_error.is_none());
    }

    /// A process a test left running writes between the pieces of libtest's
    /// summary line: the counts still count.
    #[test]
    fn a_summary_split_by_another_writer_still_counts() {
        let out = "running 2 tests\nbeat\ntest result: beat\nok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.21s\n\nrunning 3 tests\ntest result: FAILED\nbeat\n. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.1s\n";
        let r = parse_output(out);
        assert_eq!((r.passed, r.failed, r.ignored), (4, 1, 0));
        // Without a summary waiting for its counts, such a line is not one.
        let r = parse_output("note: 1 passed; 1 failed; elsewhere\n");
        assert_eq!((r.passed, r.failed), (0, 0));
    }

    /// A failing test's finding points at the line that panicked, and its
    /// fix runs the test again through giong (with .env), not bare cargo.
    #[test]
    fn a_failure_points_at_its_line_and_reruns_through_giong() {
        let text = "thread 'health_and_ready' panicked at tests/service.rs:81:9:\n\
                    assertion `left == right` failed\n  left: 500\n right: 200";
        let f = failure_finding("health_and_ready", text, "default", false);
        assert_eq!(f.code, Code::TEST_FAILED);
        let place = f.place.as_ref().expect("a place");
        assert_eq!(
            (place.file.as_str(), place.line, place.column),
            ("tests/service.rs", 81, 9)
        );
        assert!(
            f.fix
                .contains("giong test --quick -- health_and_ready -- --nocapture"),
            "{}",
            f.fix
        );
        assert!(!f.fix.contains("run cargo test"), "{}", f.fix);
        // Failing on epoll alone: run it again on epoll, through giong.
        let f = failure_finding("health_and_ready", text, "epoll", true);
        assert!(
            f.fix
                .contains("GIONG_DRIVER=epoll giong test --quick -- health_and_ready"),
            "{}",
            f.fix
        );
        // Older Rust: "panicked at 'msg', src/lib.rs:3:5"; no place: none.
        let old = "thread 'a' panicked at 'boom', src/lib.rs:3:5\n";
        let place = failure_finding("a", old, "default", false).place.unwrap();
        assert_eq!(
            (place.file.as_str(), place.line, place.column),
            ("src/lib.rs", 3, 5)
        );
        assert!(failure_finding("a", "", "default", false).place.is_none());
        // A panic inside a dependency (an absolute path) is not a place in
        // the project.
        let dep = "thread 'a' panicked at /home/u/.cargo/registry/src/x/lib.rs:9:1:\nboom";
        assert!(failure_finding("a", dep, "default", false).place.is_none());
    }

    /// The second run (epoll) shows its progress and results, not its
    /// failures' whole output again: the findings carry it.
    #[test]
    fn the_second_run_echoes_progress_only() {
        for shown in [
            "running 3 tests",
            "test users::create ... FAILED",
            "test result: FAILED. 1 passed; 1 failed; 0 ignored",
            "     Running tests/service.rs (target/debug/deps/service-1)",
            "        FAIL [   0.010s] api tests::b",
        ] {
            assert!(echo_again(shown), "{shown}");
        }
        for hidden in [
            "---- users::create stdout ----",
            "thread 'users::create' panicked at tests/x.rs:3:5:",
            "   0: std::panicking::begin_panic",
            "             at /rustc/abc/library/std/src/panicking.rs:1:1",
            "failures:",
            "    users::create",
        ] {
            assert!(!echo_again(hidden), "{hidden}");
        }
    }

    /// With --nocapture the panic is printed where it happened, outside any
    /// section: it is still the failure's text.
    #[test]
    fn a_panic_printed_without_capture_is_found() {
        let out = "running 2 tests\ntest ok ... ok\n\
                   thread 'health_and_ready' (7) panicked at tests/service.rs:6:5:\n\
                   assertion `left == right` failed\n  left: 1\n right: 2\n\
                   note: run with `RUST_BACKTRACE=1`\ntest health_and_ready ... FAILED\n\n\
                   failures:\n\nfailures:\n    health_and_ready\n\n\
                   test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let r = parse_output(out);
        assert_eq!(r.failures.len(), 1);
        let text = &r.failures[0].1;
        assert!(
            text.starts_with("thread 'health_and_ready' (7) panicked at tests/service.rs:6:5:"),
            "{text}"
        );
        assert!(text.ends_with(" right: 2"), "{text}");
        assert!(panic_place(text).is_some());
    }

    /// Then the summary has their number, and the list above it their names.
    #[test]
    fn failures_that_only_the_list_names_are_found() {
        let of = |list: &str, n: u32| {
            let out = format!(
                "\nrunning 3 tests\nmine\n\nthread 'b::two' (9) panicked at src/lib.rs:3:5:\n\
                 no\nnote: run with `RUST_BACKTRACE=1`\nF.F\nfailures:\n\nfailures:\n{list}\ntest result: FAILED. 1 passed; \
                 {n} failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n"
            );
            parse_output(&out)
        };
        let r = of("    a::one\n    b::two\n", 2);
        let texts = ["", "thread 'b::two' (9) panicked at src/lib.rs:3:5:\nno"];
        let names = ["a::one", "b::two"].map(String::from);
        let want: Vec<_> = names.into_iter().zip(texts.map(String::from)).collect();
        assert_eq!((r.failed, r.failures), (2, want));
        // What a test wrote is no list.
        let r = of("    a::one\nsomething else\n", 2);
        assert_eq!((r.failed, r.failures.len()), (2, 0));
    }

    #[test]
    fn nextest_output() {
        let out = "        PASS [   0.003s] api tests::a\n        FAIL [   0.010s] api tests::b\n     Summary [   0.2s] 3 tests run: 1 passed, 1 failed, 1 skipped\n";
        let r = parse_output(out);
        assert_eq!((r.passed, r.failed, r.ignored), (1, 1, 1));
        assert_eq!(r.failures[0].0, "tests::b");
    }

    #[test]
    fn build_errors() {
        let r = parse_output("   Compiling x\nerror[E0425]: cannot find value `y`\n --> src/lib.rs:1:1\nerror: could not compile `x`\n");
        assert_eq!(
            r.build_error.as_deref(),
            Some("error[E0425]: cannot find value `y`")
        );
    }

    /// Whatever runs before and after them.
    #[test]
    fn documentation_that_does_not_build() {
        let bad = "   Doc-tests a\nerror[E0432]: unresolved import `x`\nerror: aborting due to 1 \
                   previous error\nerror: doctest failed, to rerun pass `-p a --doc`\n";
        let unit = "error: test failed, to rerun pass `-p b --lib`\n";
        let fails = "   Doc-tests b\nerror: doctest failed, to rerun pass `-p b --doc`\n";
        let end = "error: 2 targets failed:\n    `-p a --doc`\n    `-p b --doc`\n";
        let first = Some("error[E0432]: unresolved import `x`".to_string());
        assert_eq!(docs_error(&format!("{unit}{bad}{fails}{end}")), first);
        assert_eq!(docs_error(&format!("{fails}{bad}{end}")), first);
        assert_eq!(docs_error(&format!("{unit}{fails}{end}")), None);
        // Of `--nocapture`: these are one example's words.
        for said in [
            "Couldn't compile the test.",
            "Test executable failed (exit status: 101).",
        ] {
            let alone = bad.replace("error: aborting", &format!("{said}\nerror: aborting"));
            assert_eq!(docs_error(&alone), None, "{said}");
        }
    }

    /// A real project with one test that passes and one that fails only on
    /// epoll: the failure is reported for that driver alone.
    #[test]
    fn runs_a_real_suite() {
        if !cargo_here() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("giong-test-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"suite\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/lib.rs"),
            "#[test]\nfn fine() {}\n#[test]\nfn needs_url() { assert_eq!(std::env::var(\"FROM_DOTENV\").as_deref(), Ok(\"yes\")); }\n\
             #[test]\nfn not_on_epoll() { assert_ne!(std::env::var(\"GIONG_DRIVER\").as_deref(), Ok(\"epoll\"), \"epoll!\"); }\n",
        )
        .unwrap();
        std::fs::write(dir.join(".env"), "FROM_DOTENV=yes\n").unwrap();
        let (env, _) = env_from_dotenv(std::slice::from_ref(&dir));
        let (first, _) = run_once(
            &dir,
            None,
            false,
            &[],
            &env,
            Echo::Nothing,
            None,
            Build::default(),
        )
        .unwrap();
        assert_eq!((first.passed, first.failed), (3, 0), "{first:?}");
        let (second, _) = run_once(
            &dir,
            Some("epoll"),
            false,
            &[],
            &env,
            Echo::Nothing,
            None,
            Build::default(),
        )
        .unwrap();
        assert_eq!((second.passed, second.failed), (2, 1));
        assert_eq!(second.failures[0].0, "not_on_epoll");
        assert!(second.failures[0].1.contains("epoll!"));
        // What a test prints is not the compiler's word, whether it passes or
        // not, and a failure without a name counts.
        std::fs::write(
            dir.join("src/lib.rs"),
            "#[test]\nfn says() { println!(\"error[E0001]: no\");\n\
             assert!(std::env::var(\"GIONG_DRIVER\").is_err()); }\n",
        )
        .unwrap();
        for driver in [None, Some("epoll")] {
            let extra = ["--", "-q", "--nocapture"].map(String::from);
            let (says, all) = run_once(
                &dir,
                driver,
                false,
                &extra,
                &env,
                Echo::Nothing,
                None,
                Build::default(),
            )
            .unwrap();
            assert!(all.contains("error[E0001]"), "{all}");
            assert_eq!(says.build_error, None, "{all}");
            let failed = u64::from(driver.is_some());
            assert_eq!(says.failed, failed, "{all}");
            let names: Vec<_> = says.failures.iter().map(|(n, _)| &**n).collect();
            assert_eq!(names, ["says"][..failed as usize], "{all}");
        }
        std::fs::write(dir.join("src/lib.rs"), "fn broken( {}\n").unwrap();
        let (broken, _) = run_once(
            &dir,
            None,
            false,
            &[],
            &env,
            Echo::Nothing,
            None,
            Build::default(),
        )
        .unwrap();
        // The first error, not cargo's last word (`could not compile`).
        std::fs::write(dir.join("src/lib.rs"), "fn broken() -> u8 { \"\" }\n").unwrap();
        for colour in ["never", "always"] {
            let mut env = env.clone();
            env.push(("CARGO_TERM_COLOR".into(), colour.into()));
            let (mismatched, _) = run_once(
                &dir,
                None,
                false,
                &[],
                &env,
                Echo::Nothing,
                None,
                Build::default(),
            )
            .unwrap();
            assert_eq!(
                mismatched.build_error.as_deref(),
                Some("error[E0308]: mismatched types"),
                "{colour}"
            );
        }
        assert!(broken.build_error.is_some(), "{broken:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_a_run_needs_is_built_before_it() {
        let words = |nextest: bool, extra: &str| {
            let extra: Vec<String> = extra.split_whitespace().map(String::from).collect();
            to_build(nextest, &extra)[1..].join(" ")
        };
        for (extra, built) in [
            ("", ""),
            ("-p api users -qr -- --nocapture", "-p api users -qr"),
            ("--doc -p api", "--lib -p api"),
            ("--no-run --message-format short users", "users"),
            ("--message-format=short --profile ci", "--profile ci"),
        ] {
            assert_eq!(words(false, extra), built, "{extra}");
        }
        for (extra, built) in [
            ("--profile ci -E test(x) --retries 2 --no-capture users", ""),
            (
                "-p api --partition count:1/2 --features=a,b -Fc",
                "-p api --features a,b -F c",
            ),
            ("--cargo-profile release -j 1", "--profile release"),
            (
                "--build-jobs=2 --cargo-profile=x -r",
                "--jobs 2 --profile x -r",
            ),
            (
                "--workspace --exclude x --no-run -p",
                "--workspace --exclude x",
            ),
            ("-rFx -rp api -j2 -vFy", "-r -F x -r -p api -F y"),
        ] {
            assert_eq!(words(true, extra), built, "{extra}");
        }
    }

    #[test]
    fn giong_dev_was_where_it_left_a_file() {
        let d = std::env::temp_dir().join(format!("giong-test-beside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".giong")).unwrap();
        assert!(!giong_dev_was_here(&d));
        for file in ["dev.json", "dev.log"] {
            std::fs::write(d.join(".giong").join(file), "").unwrap();
            assert!(giong_dev_was_here(&d), "{file}");
            std::fs::remove_file(d.join(".giong").join(file)).unwrap();
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn tests_in_another_profile_are_not_built_as_giong_dev_builds() {
        let changes = |nextest: bool, extra: &str| {
            let extra: Vec<String> = extra.split_whitespace().map(String::from).collect();
            changes_the_build(nextest, &extra)
        };
        for extra in ["", "-p api users -- --release", "-prest -q", "-F rt -jr"] {
            assert!(!changes(false, extra) && !changes(true, extra), "{extra}");
        }
        for extra in [
            "--release",
            "-p api -r",
            "-qr",
            "--config profile.test.incremental=false",
            "--config=build.incremental=false users",
        ] {
            assert!(changes(false, extra) && changes(true, extra), "{extra}");
        }
        for (extra, of_nextest) in [
            ("--profile ci", false),
            ("--profile=ci", false),
            ("--cargo-profile release", true),
            ("--cargo-profile=release", true),
        ] {
            assert!(changes(of_nextest, extra), "{extra}");
            assert!(!changes(!of_nextest, extra), "{extra}");
        }
        assert!(!changes(true, "-P release"));
    }

    /// With `--nocapture` a panic goes to standard error, and libtest's list of
    /// the names to standard output: here each comes amid the other.
    #[test]
    fn a_panic_amid_the_list_of_names_hides_neither() {
        if !cargo_here() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("giong-test-amid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"amid\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n\n\
             [[test]]\nname = \"amid\"\nharness = false\n",
        )
        .unwrap();
        // In place of libtest: the same words, and time for each to be read.
        std::fs::write(
            dir.join("tests/amid.rs"),
            "use std::{io::Write, process::exit, thread::sleep, time::Duration};\n\
             fn main() {\n\
             for (is_error, text) in [\n\
             (true, \"\\nthread 'says' (7) panicked at src/lib.rs:3:1:\\n\"),\n\
             (false, \"\\nfailures:\\n\\nfailures:\\n\"),\n\
             (true, \"it is wet\\nnote: run with `RUST_BACKTRACE=1`\\n\"),\n\
             (false, \"    says\\n\\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\\n\"),\n\
             ] {\n\
             if is_error { eprint!(\"{text}\") } else { print!(\"{text}\") }\n\
             std::io::stdout().flush().unwrap();\n\
             sleep(Duration::from_millis(300));\n}\nexit(101)\n}\n",
        )
        .unwrap();
        let (r, all) = run_once(
            &dir,
            None,
            false,
            &["--test".into(), "amid".into()],
            &[],
            Echo::Nothing,
            None,
            Build::default(),
        )
        .unwrap();
        let text = "thread 'says' (7) panicked at src/lib.rs:3:1:\nit is wet";
        let want = vec![("says".to_string(), text.to_string())];
        assert_eq!((r.failed, r.failures), (1, want), "{all}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A test that leaves a process running, which holds the output pipes
    /// and writes to them every 20 ms, and a test that prints bytes that are
    /// not UTF-8: the run ends with cargo, not at
    /// the limit, reads every line, and stops what was left running.
    #[cfg(unix)]
    #[test]
    fn a_process_left_running_does_not_hold_the_run() {
        if !cargo_here() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("giong-test-leak-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"leak\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        let pid_file = dir.join("left.pid");
        std::fs::write(
            dir.join("src/lib.rs"),
            format!(
                "#[test]\nfn leaves_a_process() {{\n\
                 let c = std::process::Command::new(\"sh\").args([\"-c\", \"while :; do echo beat; sleep 0.02; done\"]).spawn().unwrap();\n\
                 std::fs::write({pid_file:?}, c.id().to_string()).unwrap();\n\
                 std::mem::forget(c);\n}}\n\
                 #[test]\nfn prints_bytes() {{\n\
                 use std::io::Write;\n\
                 let mut e = std::io::stderr();\n\
                 for _ in 0..20_000 {{ e.write_all(b\"\\xff\\xfe not utf-8\\n\").unwrap(); }}\n}}\n"
            ),
        )
        .unwrap();
        let mut build = cargo();
        build.args(["test", "--no-run", "-q"]).current_dir(&dir);
        without_outer_build(&mut build);
        assert!(build.status().unwrap().success());
        let started = Instant::now();
        let (r, all) = run_once(
            &dir,
            None,
            false,
            &[],
            &[],
            Echo::Nothing,
            Some(Instant::now() + Duration::from_secs(60)),
            Build::default(),
        )
        .unwrap();
        let took = started.elapsed();
        assert!(!r.timed_out, "{r:?}");
        // The output's lines with "test", to show how a count went missing.
        let lines: Vec<&str> = all.lines().filter(|l| l.contains("test")).collect();
        assert_eq!((r.passed, r.failed), (2, 0), "{r:?}\n{}", lines.join("\n"));
        assert!(r.build_error.is_none(), "{r:?}");
        assert!(
            all.matches("not utf-8").count() >= 20_000,
            "{} lines",
            all.lines().count()
        );
        assert!(took < Duration::from_secs(30), "{took:?}");
        // The process the test left was stopped with the run's group.
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let alive = || {
            // A stopped process nobody has reaped yet is not running, nor is
            // one being reaped right now: after Z it is X for a moment.
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid.trim())) {
                return !stat
                    .rsplit_once(") ")
                    .is_some_and(|(_, rest)| rest.starts_with(['Z', 'X']));
            }
            std::process::Command::new("kill")
                .args(["-0", pid.trim()])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive(), "the left process {} still runs", pid.trim());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A test that never ends, printing every 20 ms: the run stops at the
    /// limit, cargo and the test binary with it.
    #[test]
    fn stops_a_hung_suite() {
        if !cargo_here() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("giong-test-hang-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"hang\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/lib.rs"),
            "#[test]\nfn forever() {\n\
             use std::io::Write;\n\
             // Output that never pauses for long: the limit still applies.\n\
             loop {\n\
             let _ = std::io::stderr().write_all(b\"still trying\\n\");\n\
             std::thread::sleep(std::time::Duration::from_millis(20));\n\
             }\n}\n",
        )
        .unwrap();
        // Build first, so the limit measures the test, not the compiler.
        let mut build = cargo();
        build.args(["test", "--no-run", "-q"]).current_dir(&dir);
        without_outer_build(&mut build);
        assert!(build.status().unwrap().success());
        let started = Instant::now();
        let (r, _) = run_once(
            &dir,
            None,
            false,
            &[],
            &[],
            Echo::Nothing,
            Some(Instant::now() + Duration::from_secs(3)),
            Build::default(),
        )
        .unwrap();
        assert!(r.timed_out);
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "{:?}",
            started.elapsed()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
