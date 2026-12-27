//! `giong dev --warm`: once a build serves and nothing changed for a moment,
//! the runner builds what `giong check` and `giong test` start with, so that
//! they find it done; a save stops that build at once, every process of it,
//! so the dev build of the save never waits behind it.
//!
//! The service is a std-only binary with a library and a test, so a build
//! takes about a second. Unix only: the second test stands a shell script
//! in for cargo.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use giong_json::Value;

use crate::harness::*;

const LIB: &str = "pub fn greeting() -> &'static str {\n    \"warm-ok\"\n}\n";

const SERVICE: &str = r#"use std::io::{Read, Write};
fn main() {
    let port = std::env::var("E2E_PORT").expect("E2E_PORT");
    let l = std::net::TcpListener::bind(("127.0.0.1", port.parse::<u16>().unwrap())).unwrap();
    for s in l.incoming() {
        let Ok(mut s) = s else { continue };
        let mut buf = [0u8; 1024];
        let _ = s.read(&mut buf);
        let body = devwarm::greeting();
        let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    }
}
"#;

const TEST: &str =
    "#[test]\nfn greets() {\n    assert!(devwarm::greeting().starts_with(\"warm\"));\n}\n";

fn project(tag: &str) -> TempDir {
    let dir = TempDir::new(tag);
    new_package(&dir, "devwarm", "");
    dir.write("src/lib.rs", LIB);
    dir.write("src/main.rs", SERVICE);
    dir.write("tests/greets.rs", TEST);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    dir
}

/// What the shell of the test run may set, and says how cargo builds.
const ABOUT_THE_CACHE: [&str; 2] = ["CI", "CARGO_INCREMENTAL"];

/// `giong <command> <words>` in the project, isolated from this machine's
/// runners and from the outer build's target directory.
fn in_project(dir: &TempDir, command: &str, words: &[&str], port: u16) -> Run {
    let mut run = ABOUT_THE_CACHE
        .into_iter()
        .fold(giong([command]), Run::env_remove);
    for w in words {
        run = run.arg(w);
    }
    run.arg("--json")
        .dir(dir.path())
        .env("GIONG_HOME", dir.join("home"))
        .env("E2E_PORT", port.to_string())
        .env_remove("LISTEN")
        .env_remove("CARGO_TARGET_DIR")
        .timeout(Duration::from_secs(300))
}

fn status(dir: &TempDir, port: u16) -> Value {
    in_project(dir, "dev", &["status"], port)
        .run()
        .report("dev")
}

fn answers(port: u16, body: &str) -> bool {
    let Ok(mut s) =
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(500))
    else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out.ends_with(body)
}

fn wait_for(what: &str, dir: &TempDir, timeout: Duration, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(
            start.elapsed() < timeout,
            "timed out waiting for {what}; the runner's log:\n{}",
            std::fs::read_to_string(dir.join(".giong/runner.log")).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Stops the runner, even when a test fails half-way.
struct StopOnDrop<'a>(&'a TempDir);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        let _ = in_project(self.0, "dev", &["stop"], 0)
            .timeout(Duration::from_secs(90))
            .run();
    }
}

/// Whether `pid` runs: a zombie (killed, not yet reaped, X while it is
/// being reaped) does not.
fn alive(pid: u32) -> bool {
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        let state = stat
            .rfind(')')
            .and_then(|i| stat[i + 1..].split_whitespace().next());
        if matches!(state, Some("Z" | "X")) {
            return false;
        }
    }
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Runs `cargo <args>` in the project as `giong check` and `giong test`
/// would (the same environment, with `env` in it) and gives the artifacts it
/// had to build: none when warm builds did the work.
fn rebuilt(dir: &TempDir, args: &[&str], env: &[(&str, &str)]) -> Vec<String> {
    // The cargo on PATH, without the test run's own build settings (under
    // TSan its RUSTFLAGS, which no project's dependencies are built with),
    // as giong runs it.
    let mut cmd = Command::new("cargo");
    for k in NOT_IN_A_SHELL.into_iter().chain(ABOUT_THE_CACHE) {
        cmd.env_remove(k);
    }
    let out = cmd
        .args(args)
        .envs(env.iter().copied())
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .expect("cargo runs");
    assert!(out.status.success(), "cargo {args:?} failed");
    let text = String::from_utf8_lossy(&out.stdout);
    let artifacts: Vec<Value> = text
        .lines()
        .filter_map(|l| giong_json::parse(l).ok())
        .filter(|v| v["reason"] == "compiler-artifact")
        .collect();
    assert!(
        !artifacts.is_empty(),
        "cargo {args:?} built nothing:\n{text}"
    );
    artifacts
        .iter()
        .filter(|v| v["fresh"] != true)
        .map(|v| v["target"]["name"].as_str().unwrap_or("").to_string())
        .collect()
}

fn clippy_installed() -> bool {
    Command::new("cargo")
        .args(["clippy", "--version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// After an edit, once the warm builds are done, the commands `giong check`
/// and `giong test` run first have nothing left to compile, and both
/// commands succeed.
#[test]
fn after_a_warm_cycle_check_and_test_find_their_builds_done() {
    a_warm_cycle(
        "after_a_warm_cycle_check_and_test_find_their_builds_done",
        &[],
    );
}

/// Cargo 1.99 and later builds without its incremental cache when `CI` is
/// set, as the shell of a coding agent may have it, and keeps such builds
/// apart: `giong dev` has the cache, so the tests have it too.
#[test]
fn a_warm_cycle_serves_a_shell_with_ci_set() {
    a_warm_cycle("a_warm_cycle_serves_a_shell_with_ci_set", &[("CI", "1")]);
}

fn a_warm_cycle(test: &str, shell: &[(&str, &str)]) {
    if !has_command("dev") || !toolchain(test) {
        return;
    }
    let dir = project(test);
    let in_shell = |command: &str, words: &[&str], port: u16| {
        let run = in_project(&dir, command, words, port);
        shell.iter().fold(run, |run, (k, v)| run.env(k, v))
    };
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    // The address, for a start that counts once the service accepts there
    // (a request follows `dev wait` at once): see dev_ctl's `known_address`.
    dir.write(".env.example", &format!("LISTEN=127.0.0.1:{port}\n"));
    in_shell("dev", &["--background", "--warm"], port)
        .run()
        .expect_code(0);
    let v = status(&dir, port);
    assert!(v["data"]["warm"].is_object(), "{v:#}");

    dir.write("src/lib.rs", &LIB.replace("warm-ok", "warm-ok-2"));
    in_shell("dev", &["wait"], port).run().expect_code(0);
    assert!(answers(port, "warm-ok-2"));
    // At low priority, so on a busy machine after everything else.
    wait_for("the warm builds", &dir, Duration::from_secs(480), || {
        let v = status(&dir, port);
        assert_ne!(v["data"]["warm"]["state"], "failed", "{v:#}");
        v["data"]["warm"]["state"] == "done"
    });

    let check = if clippy_installed() {
        "clippy"
    } else {
        "check"
    };
    let left = rebuilt(
        &dir,
        &[
            check,
            "--message-format=json-diagnostic-rendered-ansi",
            "--workspace",
            "--all-targets",
        ],
        shell,
    );
    assert!(left.is_empty(), "giong check would still build {left:?}");
    let cached: Vec<(&str, &str)> = shell
        .iter()
        .copied()
        .chain((!shell.is_empty()).then_some(("CARGO_INCREMENTAL", "1")))
        .collect();
    let left = rebuilt(
        &dir,
        &[
            "test",
            "--no-fail-fast",
            "--no-run",
            "--message-format=json",
        ],
        &cached,
    );
    assert!(left.is_empty(), "giong test would still build {left:?}");

    let out = in_shell("check", &[], port).run();
    out.expect_code(0);
    let out = in_shell("test", &["--quick"], port).run();
    out.expect_code(0);
    assert_eq!(out.report("test")["data"]["runs"][0]["passed"], 1);
    // The service, the warm build and the tests: the library was compiled for
    // all of them at once.
    let libraries = files_below(&dir.join("target"), &|name| {
        name.starts_with("libdevwarm-") && name.ends_with(".rlib")
    });
    assert_eq!(libraries.len(), 1, "{libraries:?}");
}

/// The files below `dir` whose name is `wanted`. (What cargo removes
/// meanwhile is none.)
fn files_below(dir: &Path, wanted: &dyn Fn(&str) -> bool) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten();
    entries
        .flatten()
        .flat_map(|e| match e.path() {
            dir if dir.is_dir() => files_below(&dir, wanted),
            file if wanted(&e.file_name().to_string_lossy()) => vec![file],
            _ => Vec::new(),
        })
        .collect()
}

/// A warm build lints as soon as `giong check` would: once clippy was added while
/// `giong dev` runs, and no more with a toolchain that has none.
#[cfg(unix)]
#[test]
fn a_warm_build_lints_while_clippy_is_there() {
    if !has_command("dev") || !toolchain("a_warm_build_lints_while_clippy_is_there") {
        return;
    }
    let dir = project("devwarm-clippy");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    dir.write(".env.example", &format!("LISTEN=127.0.0.1:{port}\n"));
    let real = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    // (No cargo or rustc of the test's shall look for the toolchain.)
    let w = TempDir::new("devwarm-clippy-tools");
    let fake = fake_tool(
        &w.join("bin"),
        "cargo",
        r#"case "$1 $2" in
  "clippy --version") exec test -e "$WARM_DIR/clippy" ;;
  "metadata "*) rm -f rust-toolchain.toml ;;
  "clippy "*|"check "*|"test "*) echo "$1" >> "$WARM_DIR/ran"; exit 0 ;;
esac
exec "$REAL_CARGO" "$@""#,
        "",
    );
    w.write("ran", "");
    in_project(&dir, "dev", &["--background", "--warm"], port)
        .env("CARGO", &fake)
        .env("REAL_CARGO", &real)
        .env("WARM_DIR", w.path())
        .run()
        .expect_code(0);
    let warms = |ran: &str| {
        let limit = Duration::from_secs(120);
        wait_for(ran, &dir, limit, || w.read("ran").ends_with(ran));
    };
    warms("check\ntest\n");
    w.write("clippy", "");
    dir.write("src/lib.rs", &LIB.replace("warm-ok", "warm-ok-2"));
    warms("clippy\ntest\n");
    std::fs::remove_file(w.join("clippy")).unwrap();
    dir.write("rust-toolchain.toml", "[toolchain]\nchannel = \"1.99.0\"\n");
    dir.write("src/lib.rs", &LIB.replace("warm-ok", "warm-ok-3"));
    warms("check\ntest\n");
}

/// A save while a warm build runs stops it at once, the processes it
/// started too, before the save's own build; the next state that serves is
/// warmed again. A request to make way (what `giong check` and `giong test`
/// send) stops it too, and `giong dev stop` stops what runs. The stand-in for
/// cargo builds for the runner and sleeps for the warm builds.
#[test]
fn an_edit_stops_the_running_warm_build_and_all_it_started() {
    if !has_command("dev") || !toolchain("an_edit_stops_the_running_warm_build_and_all_it_started")
    {
        return;
    }
    let dir = project("devwarm-cancel");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    // The address, for a start that counts once the service accepts there
    // (a request follows `dev wait` at once): see dev_ctl's `known_address`.
    dir.write(".env.example", &format!("LISTEN=127.0.0.1:{port}\n"));
    let real = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let tools = TempDir::new("devwarm-cancel-bin");
    let fake = fake_tool(
        tools.path(),
        "cargo",
        r#"case "$1" in
  clippy|check|test)
    if [ "$2" = "--version" ]; then exec "$REAL_CARGO" "$@"; fi
    echo $$ > "$WARM_DIR/warm.pid.tmp" && mv "$WARM_DIR/warm.pid.tmp" "$WARM_DIR/warm.pid"
    sleep 600 &
    echo $! > "$WARM_DIR/sleep.pid.tmp" && mv "$WARM_DIR/sleep.pid.tmp" "$WARM_DIR/sleep.pid"
    wait
    exit 1
    ;;
esac
exec "$REAL_CARGO" "$@""#,
        "",
    );
    // Outside the project: a file written there would be a change.
    let w = TempDir::new("devwarm-cancel-pids");
    let run = |words: &[&str]| {
        in_project(&dir, "dev", words, port)
            .env("CARGO", &fake)
            .env("REAL_CARGO", &real)
            .env("WARM_DIR", w.path())
    };
    run(&["--background", "--warm"]).run().expect_code(0);
    let pids = || -> Option<(u32, u32)> {
        let read = |name: &str| {
            std::fs::read_to_string(w.join(name))
                .ok()?
                .trim()
                .parse::<u32>()
                .ok()
        };
        Some((read("warm.pid")?, read("sleep.pid")?))
    };
    let mut first = None;
    wait_for("a warm build", &dir, Duration::from_secs(240), || {
        first = pids();
        first.is_some()
    });
    let (cargo, sleep) = first.unwrap();
    assert!(alive(cargo) && alive(sleep));
    // The runner publishes a step once it has started it, so the stand-in's
    // files can be there a moment before the status names the step (#922).
    let mut v = status(&dir, port);
    wait_for(
        "the status to say the warm build runs",
        &dir,
        Duration::from_secs(30),
        || {
            v = status(&dir, port);
            v["data"]["warm"]["state"] == "running"
        },
    );
    assert_eq!(v["data"]["warm"]["step"], "check", "{v:#}");

    let _ = std::fs::remove_file(w.join("warm.pid"));
    let _ = std::fs::remove_file(w.join("sleep.pid"));
    dir.write("src/lib.rs", &LIB.replace("warm-ok", "warm-ok-2"));
    // `dev wait` returns once the save's build serves: the warm build was
    // stopped before that build began.
    let out = run(&["wait"]).run();
    out.expect_code(0);
    assert!(answers(port, "warm-ok-2"));
    assert!(!alive(cargo), "the warm cargo {cargo} still runs");
    assert!(
        !alive(sleep),
        "what the warm cargo started ({sleep}) still runs"
    );

    // The new state is warmed in its turn.
    let mut second = None;
    wait_for("the next warm build", &dir, Duration::from_secs(60), || {
        second = pids();
        second.is_some()
    });
    let (cargo, sleep) = second.unwrap();
    assert!(alive(cargo) && alive(sleep));

    // `giong check` and `giong test` ask it to make way before they start
    // cargo (with this stand-in for cargo they would wait on it, so the
    // request is made as they make it): it stops, then starts again once
    // the runner has been idle.
    let _ = std::fs::remove_file(w.join("warm.pid"));
    let _ = std::fs::remove_file(w.join("sleep.pid"));
    dir.write(".giong/warm-yield", "");
    wait_for(
        "the warm build to make way",
        &dir,
        Duration::from_secs(30),
        || !alive(cargo) && !alive(sleep),
    );
    let mut third = None;
    wait_for(
        "the warm build to start again",
        &dir,
        Duration::from_secs(60),
        || {
            third = pids();
            third.is_some()
        },
    );
    let (cargo, sleep) = third.unwrap();
    assert!(alive(cargo) && alive(sleep));

    // giong dev stop stops it too.
    run(&["stop"]).run().expect_code(0);
    wait_for(
        "the warm build to stop",
        &dir,
        Duration::from_secs(30),
        || !alive(cargo) && !alive(sleep),
    );

    // The warm build is a process group of its own, which Ctrl-C in the
    // runner's terminal does not signal, and a runner that a signal ends
    // stops nothing itself: the build ends with its runner all the same.
    // The signal here is SIGKILL, not Ctrl-C's SIGINT: a test started in
    // the background of a script (`cargo test &`) has SIGINT ignored, the
    // runner it starts has too, and SIGINT would end nothing.
    #[cfg(unix)]
    {
        let _ = std::fs::remove_file(w.join("warm.pid"));
        let _ = std::fs::remove_file(w.join("sleep.pid"));
        run(&["--background", "--warm"]).run().expect_code(0);
        let mut fourth = None;
        wait_for(
            "a warm build of the new runner",
            &dir,
            Duration::from_secs(240),
            || {
                fourth = pids();
                fourth.is_some()
            },
        );
        let (cargo, sleep) = fourth.unwrap();
        assert!(alive(cargo) && alive(sleep));
        let v = status(&dir, port);
        let runner = v["data"]["pid"].as_u64().expect("the runner's pid") as u32;
        // To the runner's group, as Ctrl-C signals it (--background made
        // the runner lead one, with the service in it). Whether the signal
        // was sent is seen in the wait below, which wants the runner gone,
        // and not in what `kill` answers: BusyBox's signals the group and
        // answers with a failure, for the `--` it takes for a process id.
        Command::new("kill")
            .args(["-s", "KILL", "--", &format!("-{runner}")])
            .stderr(Stdio::null())
            .status()
            .expect("kill runs");
        wait_for(
            "the warm build to end with its runner",
            &dir,
            Duration::from_secs(30),
            || !alive(runner) && !alive(cargo) && !alive(sleep),
        );
    }
}
