//! `giong dev --background`, `status`, `logs` and `stop`: the words an agent
//! uses to run a service it cannot keep a terminal open for. What matters:
//! `--background` returns (it does not hold the caller's output open), the
//! state it reports is true, `stop` stops what giong started and nothing
//! else, and a stale state file from a killed runner never makes giong signal
//! a process that merely got the same pid.
//!
//! The service here is a std-only binary, so a build takes about a second;
//! every test points `GIONG_HOME` at its own directory, so `--all` sees only
//! what the test started.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::process::Child;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::harness::*;

/// A project whose binary serves "dev-ctl-ok" over HTTP on `E2E_PORT`,
/// printing a line per request, so `logs` has something to show.
const SERVICE: &str = r#"use std::io::{Read, Write};
fn main() {
    let port = std::env::var("E2E_PORT").expect("E2E_PORT");
    let l = std::net::TcpListener::bind(("127.0.0.1", port.parse::<u16>().unwrap())).unwrap();
    println!("dev-ctl service listening on {port}");
    for s in l.incoming() {
        let Ok(mut s) = s else { continue };
        let mut buf = [0u8; 1024];
        let _ = s.read(&mut buf);
        println!("dev-ctl served a request");
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\ndev-ctl-ok");
    }
}
"#;

fn project(tag: &str) -> TempDir {
    project_at(TempDir::new(tag))
}

fn project_at(dir: TempDir) -> TempDir {
    new_package(&dir, "devctl", "");
    dir.write("src/main.rs", SERVICE);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    dir
}

/// Tells giong dev the address the service binds, in `.env.example` (which
/// the service itself never reads). With it a start counts once the service
/// accepts there. Without an address it counts once the program has run for
/// a moment after its first line of output, listening or not. A test that
/// sends a request the moment giong dev says "serving" names the address.
/// Call it before the runner starts, which reads the file once.
fn known_address(dir: &TempDir, port: u16) {
    dir.write(".env.example", &format!("LISTEN=127.0.0.1:{port}\n"));
}

/// `giong dev <words>` in the project, isolated from this machine's runners.
fn dev(dir: &TempDir, words: &[&str], port: u16) -> Run {
    let mut run = giong(["dev"]);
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

fn answers(port: u16) -> bool {
    let Ok(mut s) =
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(500))
    else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out.contains("dev-ctl-ok")
}

pub fn wait_for(what: &str, timeout: Duration, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < timeout, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Stops whatever a test started, even when it fails half-way.
struct StopOnDrop<'a>(&'a TempDir);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        if !self.0.path().exists() {
            return; // a test deleted the project; it ends the runner itself
        }
        let _ = dev(self.0, &["stop"], 0)
            .timeout(Duration::from_secs(90))
            .run();
    }
}

/// Whether `pid` runs. A zombie has ended: in a container whose init does
/// not reap, a detached runner that exited stays one. X is one being reaped.
/// `kill -0` takes one for alive, so macOS asks `ps`.
#[cfg(unix)]
pub fn alive(pid: u32) -> bool {
    if cfg!(target_os = "macos") {
        let out = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return !state.is_empty() && !state.starts_with('Z');
    }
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

#[test]
fn with_nothing_running_status_logs_and_stop_say_so_and_succeed() {
    // Finding the project asks cargo.
    if !has_command("dev")
        || !toolchain("with_nothing_running_status_logs_and_stop_say_so_and_succeed")
    {
        return;
    }
    let dir = project("devctl-idle");
    for words in [
        &["status"][..],
        &["logs"],
        &["stop"],
        &["status", "--all"],
        &["stop", "--all"],
    ] {
        let out = dev(&dir, words, 0).run();
        let v = out.report("dev");
        out.expect_code(0);
        if words == ["status"] {
            assert_eq!(v["data"]["running"], false, "{}", out.dump());
            assert_eq!(v["data"]["state"], "stopped", "{}", out.dump());
        }
        if words == ["status", "--all"] {
            assert_eq!(
                v["data"]["projects"],
                giong_json::json!([]),
                "{}",
                out.dump()
            );
        }
    }
    // Nothing was started, so nothing was written into the project either.
    assert!(!dir.join(".giong/dev.json").exists());
}

#[test]
fn outside_a_project_the_words_are_a_coded_failure() {
    if !has_command("dev") {
        return;
    }
    let dir = TempDir::new("devctl-nowhere");
    std::fs::create_dir_all(dir.join("home")).unwrap();
    for words in [&["status"][..], &["logs"], &["stop"]] {
        let out = dev(&dir, words, 0).run();
        let v = out.report("dev");
        out.expect_code(2);
        assert!(v["error"]["code"].is_string(), "{}", out.dump());
    }
}

#[test]
fn background_and_once_do_not_go_together() {
    if !has_command("dev") {
        return;
    }
    let dir = project("devctl-once");
    let out = dev(&dir, &["--background", "--once"], 0).run();
    let v = out.report("dev");
    out.expect_code(2);
    assert_eq!(v["error"]["code"], "GIONG-E5000", "{}", out.dump());
    assert!(
        !dir.join(".giong/dev.json").exists(),
        "a runner was started"
    );
}

/// The whole life of a background runner, the way an agent drives it.
#[test]
fn background_serves_reports_logs_and_stops() {
    if !has_command("dev") || !toolchain("background_serves_reports_logs_and_stops") {
        return;
    }
    let dir = project("devctl-life");
    let _stop = StopOnDrop(&dir);
    let port = free_port();

    // It returns once the service serves, and does not keep our pipes open:
    // the harness would wait until its timeout otherwise.
    let started = Instant::now();
    let out = dev(&dir, &["--background"], port).run();
    let v = out.report("dev");
    out.expect_code(0);
    assert!(
        started.elapsed() < Duration::from_secs(240),
        "{}",
        out.dump()
    );
    assert_eq!(v["data"]["running"], true, "{}", out.dump());
    assert_eq!(v["data"]["background"], true, "{}", out.dump());
    wait_for("the service to answer", Duration::from_secs(30), || {
        answers(port)
    });

    let out = dev(&dir, &["status"], port).run();
    let v = out.report("dev");
    out.expect_code(0);
    assert_eq!(v["data"]["state"], "serving", "{}", out.dump());
    let runner = v["data"]["pid"].as_u64().expect("the runner's pid") as u32;
    #[cfg(unix)]
    let service = v["data"]["service_pid"]
        .as_u64()
        .expect("the service's pid") as u32;

    let out = dev(&dir, &["status", "--all"], port).run();
    let v = out.report("dev");
    let projects = v["data"]["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 1, "{}", out.dump());

    // A second start does not start a second runner.
    let out = dev(&dir, &["--background"], port).run();
    let v = out.report("dev");
    assert_eq!(
        v["data"]["pid"].as_u64(),
        Some(u64::from(runner)),
        "{}",
        out.dump()
    );

    wait_for("the request in the log", Duration::from_secs(10), || {
        dev(&dir, &["logs", "--lines", "20"], port)
            .run()
            .stdout
            .contains("dev-ctl served a request")
    });

    let out = dev(&dir, &["stop"], port).run();
    let v = out.report("dev");
    out.expect_code(0);
    assert_eq!(
        v["data"]["stopped"][0]["pid"].as_u64(),
        Some(u64::from(runner)),
        "{}",
        out.dump()
    );
    assert!(!answers(port), "the service still answers after stop");
    #[cfg(unix)]
    {
        assert!(!alive(runner), "the runner {runner} still runs after stop");
        wait_for("the service to end", Duration::from_secs(10), || {
            !alive(service)
        });
    }
    let out = dev(&dir, &["status"], port).run();
    assert_eq!(
        out.report("dev")["data"]["state"],
        "stopped",
        "{}",
        out.dump()
    );
    let out = dev(&dir, &["status", "--all"], port).run();
    assert_eq!(
        out.report("dev")["data"]["projects"],
        giong_json::json!([]),
        "{}",
        out.dump()
    );
}

/// A project fresh from `giong new` has `.env.example` and no `.env`: with
/// no LISTEN anywhere else, giong dev takes `.env.example`'s, so it knows
/// the service's address (status shows it, the probe waits for it).
#[test]
fn without_env_the_address_comes_from_env_example() {
    if !has_command("dev") || !toolchain("without_env_the_address_comes_from_env_example") {
        return;
    }
    let dir = project("devctl-example");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    dir.write(
        ".env.example",
        &format!("# The address.\nLISTEN=127.0.0.1:{port}\n"),
    );
    let out = dev(&dir, &["--background"], port).run();
    out.expect_code(0);
    wait_for("the service to answer", Duration::from_secs(240), || {
        answers(port)
    });
    let v = status(&dir, port);
    assert_eq!(
        v["data"]["addresses"],
        giong_json::json!([format!("127.0.0.1:{port}")]),
        "{v:#}"
    );
    let log = std::fs::read_to_string(dir.join(".giong/runner.log")).unwrap_or_default();
    assert!(log.contains(".env.example's"), "{log}");
}

/// "It already runs" is no answer to somebody who asks for the build sandbox
/// while the one that runs builds outside it, or the other way round.
#[test]
#[cfg(target_os = "linux")]
fn a_runner_that_builds_another_way_than_asked_is_not_taken_for_an_answer() {
    let test = "a_runner_that_builds_another_way_than_asked_is_not_taken_for_an_answer";
    if !has_command("dev") || !toolchain(test) {
        return;
    }
    let dir = project("devctl-sandbox");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    let ask = |words: &[&str], variable: Option<&str>| {
        let run = dev(&dir, words, port);
        let run = match variable {
            Some(v) => run.env("GIONG_BUILD_SANDBOX", v),
            None => run.env_remove("GIONG_BUILD_SANDBOX"),
        };
        let out = run.run();
        (out.report("dev"), out.stderr)
    };
    let refused = |v: &giong_json::Value, who: &str| {
        assert_eq!(v["error"]["code"], "GIONG-E5022", "{v:#}");
        let said = v["error"]["message"].as_str().unwrap();
        assert!(said.contains(who), "{said}");
        assert!(v["error"]["fix"]
            .as_str()
            .unwrap()
            .contains("giong dev stop"));
    };
    let (v, _) = ask(&["--background"], None);
    assert_eq!(v["ok"], true, "{v:#}");
    refused(&ask(&["--background", "--sandbox"], None).0, "(--sandbox)");
    let by_variable = ask(&["--background"], Some("1")).0;
    refused(&by_variable, "(GIONG_BUILD_SANDBOX)");
    for (words, variable) in [
        (&["--background"][..], None),
        (&["--background", "--no-sandbox"], Some("1")),
        (&["--background"], Some("0")),
    ] {
        let (v, _) = ask(words, variable);
        assert_eq!(v["ok"], true, "{words:?}: {v:#}");
    }
    ask(&["stop"], None);

    let (v, said) = ask(&["--background", "--sandbox"], None);
    if !sandbox_worked(test, &v.to_string()) {
        return;
    }
    assert_eq!(v["ok"], true, "{v:#}\n{said}");
    assert_eq!(v["data"]["build"]["build_sandbox"]["on"], true, "{v:#}");
    refused(
        &ask(&["--background", "--no-sandbox"], None).0,
        "(--no-sandbox)",
    );
    // Nobody asks for anything, and it is the safer of the two.
    assert_eq!(ask(&["--background"], None).0["ok"], true);
}

/// A first build that fails: `--background` returns with the compiler's
/// error, coded, and the runner stays to build again on the next save.
#[test]
fn background_with_a_broken_build_returns_the_error() {
    if !has_command("dev") || !toolchain("background_with_a_broken_build_returns_the_error") {
        return;
    }
    let dir = project("devctl-broken");
    let _stop = StopOnDrop(&dir);
    dir.write("src/main.rs", "fn main() { let x: u32 = \"no\"; }\n");
    let port = free_port();
    let out = dev(&dir, &["--background"], port).run();
    let v = out.report("dev");
    assert_eq!(out.code(), 1, "{}", out.dump());
    let codes = v["findings"].to_string();
    assert!(codes.contains("GIONG-E"), "{}", out.dump());
    assert!(
        out.stdout.contains("mismatched types") || out.stdout.contains("E0308"),
        "{}",
        out.dump()
    );

    // Fixing the file is enough: the runner builds and serves.
    dir.write("src/main.rs", SERVICE);
    wait_for(
        "the fixed build to answer",
        Duration::from_secs(240),
        || answers(port),
    );
}

/// The compiler's text is long: `giong dev --once` prints it where the build
/// ran, and its report names the errors without it. The JSON has it.
#[test]
fn once_prints_the_compilers_text_once() {
    if !has_command("dev") || !toolchain("once_prints_the_compilers_text_once") {
        return;
    }
    let dir = project("devctl-once-broken");
    dir.write("src/main.rs", "fn main() { let x: u32 = \"no\"; }\n");
    let port = free_port();
    let out = giong(["dev", "--once"])
        .dir(dir.path())
        .env("GIONG_HOME", dir.join("home"))
        .env_remove("LISTEN")
        .env_remove("CARGO_TARGET_DIR")
        .timeout(Duration::from_secs(300))
        .run();
    out.expect_code(1);
    let both = format!("{}{}", out.stderr, out.stdout);
    assert_eq!(both.matches("let x: u32").count(), 1, "{}", out.dump());
    assert!(
        out.stdout.contains("src/main.rs:1:26: error GIONG-E5009: "),
        "{}",
        out.dump()
    );
    let out = dev(&dir, &["--once"], port).run();
    out.expect_code(1);
    let report = out.stdout.lines().last().expect("the report is last");
    let v = giong_json::parse(report).expect("a JSON report");
    assert!(
        v["findings"][0]["detail"]
            .as_str()
            .is_some_and(|d| d.contains("let x: u32")),
        "{v:#}"
    );

    // cargo that failed with nothing from the compiler: what it said is on
    // the terminal too, once.
    dir.write("src/main.rs", "fn main() {}\n");
    dir.write("build.rs", "fn main() { panic!(\"no protoc here\"); }\n");
    let out = giong(["dev", "--once"])
        .dir(dir.path())
        .env("GIONG_HOME", dir.join("home"))
        .env_remove("LISTEN")
        .env_remove("CARGO_TARGET_DIR")
        .timeout(Duration::from_secs(300))
        .run();
    out.expect_code(1);
    assert_eq!(
        out.stderr.matches("no protoc here").count(),
        1,
        "{}",
        out.dump()
    );
    assert!(!out.stdout.contains("no protoc here"), "{}", out.dump());
    assert!(out.stdout.contains("GIONG-E5002"), "{}", out.dump());
}

/// A program that writes a lot and ends: giong dev ended with it, and with
/// what its output threads had not read yet.
#[test]
fn once_shows_the_last_line_of_a_program_that_ends() {
    if !has_command("dev") || !toolchain("once_shows_the_last_line_of_a_program_that_ends") {
        return;
    }
    let dir = project("devctl-once-last");
    dir.write(
        "src/main.rs",
        "fn main() {\n    let lines = (1..=9_000).map(|n| format!(\"{n}\\n\")).collect::<String>();\n    \
         print!(\"{lines}the last line\\n\");\n}\n",
    );
    let out = giong(["dev", "--once"])
        .dir(dir.path())
        .env("GIONG_HOME", dir.join("home"))
        .env_remove("LISTEN")
        .env_remove("CARGO_TARGET_DIR")
        .timeout(Duration::from_secs(300))
        .run();
    out.expect_code(0);
    let both = format!("{}{}", out.stderr, out.stdout);
    assert!(both.contains("the last line"), "{} bytes", both.len());
}

/// `giong dev status --json` of the project: its data and findings.
fn status(dir: &TempDir, port: u16) -> giong_json::Value {
    dev(dir, &["status"], port).run().report("dev")
}

/// `giong dev status` as a person reads it.
fn status_text(dir: &TempDir, port: u16) -> String {
    giong(["dev", "status"])
        .dir(dir.path())
        .env("GIONG_HOME", dir.join("home"))
        .env("E2E_PORT", port.to_string())
        .run()
        .stdout
}

/// Waits until the state is `failed` with a failure of `stage`, and says
/// what the status was when it never is.
fn wait_failed(dir: &TempDir, port: u16, stage: &str) {
    let start = Instant::now();
    loop {
        let v = status(dir, port);
        if v["data"]["state"] == "failed" && v["data"]["failure"]["stage"] == stage {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(240),
            "timed out waiting for a failure at {stage}; the last status: {v:#}\nthe runner's log:\n{}",
            std::fs::read_to_string(dir.join(".giong/runner.log")).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Waits until the state is `serving`, and says what the status was and
/// what the runner and the service printed when it never is (#869).
fn wait_serving(dir: &TempDir, port: u16) {
    let start = Instant::now();
    loop {
        let v = status(dir, port);
        if v["data"]["state"] == "serving" {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(240),
            "timed out waiting for the service to serve; the last status: {v:#}\n\
             the runner's log:\n{}\nthe service's log:\n{}",
            std::fs::read_to_string(dir.join(".giong/runner.log")).unwrap_or_default(),
            std::fs::read_to_string(dir.join(".giong/dev.log")).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// K's rule for development: a change that breaks the service shows the
/// error, it does not leave an old build answering. Each way a change can
/// fail (it does not compile, it stops at start-up, it stops later, its port
/// is taken) stops what served, says why in `giong dev status` with a code,
/// the cause and the fix, and the next save serves again.
#[test]
fn a_change_that_fails_stops_the_old_build_and_says_why() {
    if !has_command("dev") || !toolchain("a_change_that_fails_stops_the_old_build_and_says_why") {
        return;
    }
    let dir = project("devctl-fail");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    // The address tells giong dev which port is the service's, to name who
    // holds it (this std-only service binds it itself).
    let listen = format!("127.0.0.1:{port}");
    let out = dev(&dir, &["--background", "--listen", &listen], port).run();
    out.expect_code(0);
    wait_for("the service to answer", Duration::from_secs(240), || {
        answers(port)
    });

    // It does not compile: the old build stops.
    dir.write("src/main.rs", "fn main() { let x: u32 = \"no\"; }\n");
    wait_failed(&dir, port, "build");
    assert!(!answers(port), "an old build answers after a failed build");
    let v = status(&dir, port);
    let failure = &v["data"]["failure"];
    assert_eq!(failure["code"], "GIONG-E5009", "{v:#}");
    assert!(
        failure["detail"].as_str().unwrap_or("").contains("main.rs"),
        "{v:#}"
    );
    assert!(failure["stopped_pid"].is_u64(), "{v:#}");
    // The compiler's own text, as giong check has it, and each error's place.
    let detail = failure["detail"].as_str().unwrap_or("");
    assert!(
        detail.starts_with("error[E0308]: mismatched types") && detail.contains("let x: u32"),
        "{v:#}"
    );
    assert!(!detail.contains('\u{1b}'), "{v:#}");
    let error = &failure["errors"][0];
    assert_eq!(error["code"], "E0308", "{v:#}");
    assert_eq!(error["file"], "src/main.rs", "{v:#}");
    assert_eq!(error["line"], 1, "{v:#}");
    let text = status_text(&dir, port);
    assert!(
        text.contains("src/main.rs:1:") && text.contains("let x: u32") && text.contains("  Fix: "),
        "{text}"
    );
    assert!(!text.contains('\u{1b}'), "{text}");
    assert_eq!(v["findings"][0]["code"], "GIONG-E5009", "{v:#}");
    // The place of the first error, in the fields giong check uses.
    assert_eq!(v["findings"][0]["file"], "src/main.rs", "{v:#}");
    assert_eq!(v["findings"][0]["line"], 1, "{v:#}");
    assert!(v["findings"][0]["column"].is_u64(), "{v:#}");
    assert!(v["data"]["service_pid"].is_null(), "{v:#}");
    // giong dev logs says why too: the service's output has no word of it.
    let logs = dev(&dir, &["logs"], port).run().report("dev");
    assert_eq!(logs["findings"][0]["code"], "GIONG-E5009", "{logs:#}");
    assert!(
        logs["findings"][0]["detail"]
            .as_str()
            .unwrap_or("")
            .contains("mismatched types"),
        "{logs:#}"
    );

    // Back to working code: it serves without anything else to do.
    dir.write("src/main.rs", SERVICE);
    wait_for("the fixed build to serve", Duration::from_secs(240), || {
        status(&dir, port)["data"]["state"] == "serving"
    });
    assert!(answers(port));
    let v = status(&dir, port);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    assert!(v["data"]["failure"].is_null(), "{v:#}");

    // It compiles but stops at start-up, before it binds. The pause stands
    // for a slow start (a loaded machine, a new file scanned on Windows):
    // a build that has not bound yet has not started.
    dir.write(
        "src/main.rs",
        "fn main() { std::thread::sleep(std::time::Duration::from_millis(800)); \
         panic!(\"e2e boot failure\"); }\n",
    );
    wait_failed(&dir, port, "start");
    assert!(!answers(port), "an old build answers after a failed start");
    let v = status(&dir, port);
    let failure = &v["data"]["failure"];
    assert_eq!(failure["code"], "GIONG-E5017", "{v:#}");
    assert!(
        failure["detail"]
            .as_str()
            .unwrap_or("")
            .contains("e2e boot failure"),
        "the service's last lines are missing: {v:#}"
    );
    // The panic's message is the title, its place the finding's, and the
    // backtrace keeps only the project's own frames.
    assert_eq!(
        failure["title"], "the service panicked: e2e boot failure",
        "{v:#}"
    );
    assert_eq!(failure["file"], "src/main.rs", "{v:#}");
    assert_eq!(failure["line"], 1, "{v:#}");
    assert!(
        !failure["detail"]
            .as_str()
            .unwrap_or("")
            .contains("lang_start"),
        "{v:#}"
    );
    assert!(
        failure["fix"].as_str().is_some_and(|f| !f.is_empty()),
        "{v:#}"
    );
    assert_eq!(v["findings"][0]["code"], "GIONG-E5017", "{v:#}");

    // It starts, then stops by itself. It stops when the test asks it to
    // (a request for /crash), once giong dev has said it serves: a crash
    // timed from the service's own start could come before giong dev counts
    // the start on a slow machine, and be a failed start (#964). giong dev's
    // own check that the service accepts sends no request, so it never
    // asks for /crash.
    dir.write(
        "src/main.rs",
        &SERVICE
            .replace(
                "        println!(\"dev-ctl served a request\");",
                "        println!(\"dev-ctl served a request\");\n        \
                 if buf.starts_with(b\"GET /crash \") {\n            \
                 std::thread::spawn(|| panic!(\"e2e late crash\"));\n        }",
            )
            .replace(
                "fn main() {",
                "fn main() {\n    std::panic::set_hook(Box::new(|i| { eprintln!(\"{i}\"); \
                 std::process::exit(101); }));",
            ),
    );
    wait_for(
        "the build that crashes later to serve",
        Duration::from_secs(240),
        || status(&dir, port)["data"]["state"] == "serving",
    );
    let mut s = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(5))
        .expect("the serving build accepts");
    s.write_all(b"GET /crash HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .expect("the request for /crash is sent");
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = s.read_to_end(&mut Vec::new());
    wait_failed(&dir, port, "exited");
    let v = status(&dir, port);
    assert!(
        v["data"]["failure"]["detail"]
            .as_str()
            .unwrap_or("")
            .contains("e2e late crash"),
        "{v:#}"
    );
    assert!(!answers(port), "something answers after the crash");

    // Its port is taken: the finding names who holds it.
    // The build pauses before it binds: giong dev must not take the holder
    // answering on the port for the new build having started.
    let holder = listen_at(port).unwrap();
    dir.write(
        "src/main.rs",
        &SERVICE.replace(
            "    let l = ",
            "    std::thread::sleep(std::time::Duration::from_millis(800));\n    let l = ",
        ),
    );
    wait_failed(&dir, port, "start");
    let v = status(&dir, port);
    let failure = &v["data"]["failure"];
    assert_eq!(failure["code"], "GIONG-E5014", "{v:#}");
    if cfg!(any(target_os = "linux", windows)) {
        assert!(
            failure["fix"]
                .as_str()
                .unwrap_or("")
                .contains(&std::process::id().to_string()),
            "the fix does not name this process: {v:#}"
        );
    }
    // Naming who holds the port reads the list of runners: the runner
    // finds itself there and keeps its entry, so --all still lists it (and
    // nothing changes in the folder it watches, here, where GIONG_HOME is).
    let all = dev(&dir, &["status", "--all"], port).run().report("dev");
    assert_eq!(
        all["data"]["projects"].as_array().map(Vec::len),
        Some(1),
        "the runner left the list of runners: {all:#}"
    );
    drop(holder);
    // Any save starts it again.
    dir.write("src/main.rs", &format!("{SERVICE}\n// saved again\n"));
    wait_for(
        "the service to answer again",
        Duration::from_secs(240),
        || answers(port),
    );
}

/// How many events of this kind the background runner has written.
fn events(dir: &TempDir, event: &str) -> usize {
    std::fs::read_to_string(dir.join(".giong/runner.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| giong_json::parse(l).ok())
        .filter(|v| v["event"] == event)
        .count()
}

/// Waits until the runner has built `n` times and the build serves again.
fn wait_built(dir: &TempDir, port: u16, n: usize) -> giong_json::Value {
    wait_for(
        &format!("build number {n}"),
        Duration::from_secs(240),
        || events(dir, "built") >= n,
    );
    let mut last = giong_json::Value::Null;
    wait_for("the build to serve", Duration::from_secs(60), || {
        last = status(dir, port);
        last["data"]["state"] == "serving"
    });
    last
}

/// A change that cannot change what runs (a README, a test) still builds,
/// cargo decides that, but when the binary comes out the same, the build
/// that serves keeps serving: no restart, no state lost. A file the service
/// may read at run time restarts it even then.
#[test]
fn a_change_that_leaves_the_binary_as_it_is_does_not_restart() {
    if !has_command("dev")
        || !toolchain("a_change_that_leaves_the_binary_as_it_is_does_not_restart")
    {
        return;
    }
    let dir = project("devctl-same");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    dev(&dir, &["--background"], port).run().expect_code(0);
    wait_for("the service to answer", Duration::from_secs(240), || {
        answers(port)
    });
    let first = Service::of(dir.path());

    dir.write("README.md", "# devctl\n\nNotes.\n");
    wait_built(&dir, port, 2);
    // A restart would follow the build at once.
    std::thread::sleep(Duration::from_millis(1500));
    let v = status(&dir, port);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    assert_eq!(Service::of(dir.path()), first);
    assert_eq!(v["data"]["service_pid"].as_u64(), Some(first.pid), "{v:#}");
    assert_eq!(v["data"]["restarts"], 0, "{v:#}");
    assert!(answers(port));
    // Whoever follows the events after a save gets `ready` either way: the
    // first start's and this build's, kept.
    wait_for("the kept build's ready", Duration::from_secs(10), || {
        events(&dir, "ready") == 2
    });
    // Not in one go with the README: two saves are one build or two.
    dir.write("tests/more.rs", "#[test]\nfn more() {}\n");
    wait_built(&dir, port, 3);
    wait_for(
        "the other kept build's ready",
        Duration::from_secs(10),
        || events(&dir, "ready") == 3,
    );
    let log = std::fs::read_to_string(dir.join(".giong/runner.log")).unwrap_or_default();
    let ready: Vec<giong_json::Value> = log
        .lines()
        .filter_map(|l| giong_json::parse(l).ok())
        .filter(|v| v["event"] == "ready")
        .collect();
    assert_eq!(ready[0]["kept"], false, "{log}");
    for kept in &ready[1..] {
        assert_eq!(kept["kept"], true, "{log}");
        assert_eq!(kept["pid"].as_u64(), Some(first.pid), "{log}");
    }

    // A file outside the code that the service could read when it starts.
    dir.write("static/page.html", "<p>hello</p>\n");
    wait_built(&dir, port, 4);
    wait_for("the restart", Duration::from_secs(60), || {
        status(&dir, port)["data"]["restarts"] == 1
    });
    assert_ne!(Service::of(dir.path()), first);
    assert!(answers(port));
}

/// From the moment a save is seen until the build of it serves, `giong dev
/// status` says `building` (or `starting`), never `serving` with the old
/// code: an agent that asks right after a save must not take old answers
/// for its change. A file still being written keeps giong dev waiting for
/// it to settle; the state says `building` already.
#[test]
fn status_says_building_from_the_moment_a_change_is_seen() {
    if !has_command("dev") || !toolchain("status_says_building_from_the_moment_a_change_is_seen") {
        return;
    }
    let dir = project("devctl-seen");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    dev(&dir, &["--background"], port).run().expect_code(0);
    wait_for("the service to answer", Duration::from_secs(240), || {
        answers(port)
    });
    assert_eq!(status(&dir, port)["data"]["state"], "serving");
    let path = dir.join("README.md");
    let writer = std::thread::spawn(move || {
        let mut f = std::fs::File::create(&path).unwrap();
        for _ in 0..80 {
            f.write_all(b"a line\n").unwrap();
            f.flush().unwrap();
            // NTFS updates a file's size and time in its directory entry,
            // which is what the poller reads, only when a handle closes:
            // there the file is written in steps that each close.
            #[cfg(windows)]
            {
                drop(f);
                f = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .unwrap();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    // The file is written for 4 s and never settles before that: giong dev
    // must say building while it is, within the poller's look (250 ms at
    // most on Windows) plus however long a slow CI machine takes.
    let mut v = status(&dir, port);
    while v["data"]["state"] != "building" && !writer.is_finished() {
        std::thread::sleep(Duration::from_millis(100));
        v = status(&dir, port);
    }
    let still_writing = !writer.is_finished();
    writer.join().unwrap();
    assert!(
        still_writing,
        "never said building while the file was written: {v:#}"
    );
    assert_eq!(v["data"]["state"], "building", "{v:#}");
    wait_built(&dir, port, 2);
}

/// Linux and macOS tell giong dev of a save, elsewhere it looks at the
/// files, and `GIONG_DEV_WATCH=poll` asks for that everywhere: the `watching`
/// event says which, and a save is built either way.
#[test]
fn the_watching_event_says_how_a_save_is_seen() {
    if !has_command("dev") || !toolchain("the_watching_event_says_how_a_save_is_seen") {
        return;
    }
    let system = if cfg!(any(target_os = "linux", target_os = "macos")) {
        "events"
    } else {
        "polling"
    };
    let dir = project("devctl-watch");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    for (asked, mode) in [(None, system), (Some("poll"), "polling")] {
        let start = dev(&dir, &["--background"], port).env_remove("GIONG_DEV_WATCH");
        let start = match asked {
            Some(how) => start.env("GIONG_DEV_WATCH", how),
            None => start,
        };
        start.run().expect_code(0);
        wait_for("the watching event", Duration::from_secs(60), || {
            events(&dir, "watching") == 1
        });
        dir.write("README.md", &format!("# Watched by {mode}\n"));
        wait_built(&dir, port, 2);
        let log = std::fs::read_to_string(dir.join(".giong/runner.log")).unwrap_or_default();
        let watching = log
            .lines()
            .filter_map(|l| giong_json::parse(l).ok())
            .find(|v| v["event"] == "watching")
            .expect("counted above");
        assert_eq!(watching["watch"], mode, "{log}");
        assert!(!log.contains("looking at the files every"), "{log}");
        dev(&dir, &["stop"], port).run().expect_code(0);
    }
}

/// A container runtime that runs nothing: `docker` for `giong db` and
/// `giong dev`, keeping the one container's state, its name and its volume in
/// `FAKE_DOCKER_DIR` and every call in its `calls` file.
#[cfg(unix)]
const FAKE_DOCKER: &str = r#"echo "$*" >> "$FAKE_DOCKER_DIR/calls"
st="$FAKE_DOCKER_DIR/state"
case "$1" in
  info) case "$*" in *OSType*) echo linux ;; *) echo 27.5.1 ;; esac ;;
  inspect)
    [ -f "$st" ] || exit 1
    case "$*" in
      *State.Running*) if [ "$(cat "$st")" = running ]; then echo true; else echo false; fi ;;
      *) cat "$st" ;;
    esac ;;
  run) echo "$4" > "$FAKE_DOCKER_DIR/name"; echo running > "$st"; echo 0123456789ab ;;
  start) echo running > "$st"; echo "$2" ;;
  stop)
    [ -f "$st" ] || { echo "Error response from daemon: No such container: $2" >&2; exit 1; }
    echo exited > "$st"; echo "$2" ;;
  ps) if [ -f "$st" ]; then cat "$FAKE_DOCKER_DIR/name"; fi ;;
  rm) rm -f "$st" ;;
  exec) cat > /dev/null; echo PONG ;;
  volume)
    case "$2" in
      create) : > "$FAKE_DOCKER_DIR/volume" ;;
      inspect) [ -f "$FAKE_DOCKER_DIR/volume" ] || exit 1 ;;
    esac ;;
esac
exit 0"#;

/// A port for the Redis of `giong db up`, which has to be free until that has
/// written `db_json`, and the thread that then listens there.
#[cfg(unix)]
fn redis_once_recorded(db_json: PathBuf) -> (u16, std::thread::JoinHandle<TcpListener>) {
    let port = free_port();
    let listener = std::thread::spawn(move || {
        let start = Instant::now();
        while !db_json.exists() {
            assert!(start.elapsed() < Duration::from_secs(60), "no db.json");
            std::thread::sleep(Duration::from_millis(20));
        }
        listen_at(port).unwrap()
    });
    (port, listener)
}

/// `giong dev stop` stops the database container `giong db up` started
/// (its data kept): the next `giong dev` starts it again, rather than
/// starting a service whose database does not answer.
#[cfg(unix)]
#[test]
fn the_next_start_starts_the_database_that_stop_stopped() {
    if !has_command("dev") || !toolchain("the_next_start_starts_the_database_that_stop_stopped") {
        return;
    }
    let dir = TempDir::new("devctl-db");
    // giong db up starts Redis for a manifest that names giong-redis: in a
    // table cargo ignores, so the build stays offline.
    new_package(
        &dir,
        "devctl",
        "\n[package.metadata.e2e]\ngiong-redis = \"1\"\n",
    );
    dir.write("src/main.rs", SERVICE);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    // Stops the runner if the test fails half-way (the container is fake).
    let _stop = StopOnDrop(&dir);
    // Where giong dev does not watch: its calls are not changes.
    let fake = dir.join("target/fake");
    fake_tool(&fake, "docker", FAKE_DOCKER, "");
    let with_docker = |run: Run| {
        run.env("PATH", path_with(&fake))
            .env("FAKE_DOCKER_DIR", &fake)
    };
    let calls = || std::fs::read_to_string(fake.join("calls")).unwrap_or_default();
    let port = free_port();
    let (redis, listener) = redis_once_recorded(dir.join(".giong/db.json"));
    let out = with_docker(
        giong(["db", "up", "--json", "--port", &redis.to_string()])
            .dir(dir.path())
            .env("GIONG_HOME", dir.join("home")),
    )
    .timeout(Duration::from_secs(120))
    .run();
    out.expect_code(0);
    let _redis = listener.join().unwrap();

    let out = with_docker(dev(&dir, &["--background"], port)).run();
    out.expect_code(0);
    wait_for("the service to answer", Duration::from_secs(240), || {
        answers(port)
    });
    let out = with_docker(dev(&dir, &["stop"], port)).run();
    out.expect_code(0);
    assert_eq!(
        out.report("dev")["data"]["stopped"][1]["kind"],
        "db",
        "{}",
        out.dump()
    );
    assert!(
        calls().contains("\nstop giong-devctl-redis-"),
        "{}",
        calls()
    );
    let v = with_docker(dev(&dir, &["status"], port))
        .run()
        .report("dev");
    assert_eq!(v["data"]["processes"][0]["running"], false, "{v:#}");
    // A second stop has nothing left to stop.
    let out = with_docker(dev(&dir, &["stop"], port)).run();
    assert_eq!(
        out.report("dev")["data"]["stopped"],
        giong_json::json!([]),
        "{}",
        out.dump()
    );

    let before = calls().matches("\nstart ").count();
    let out = with_docker(dev(&dir, &["--background"], port)).run();
    out.expect_code(0);
    assert_eq!(
        calls().matches("\nstart ").count(),
        before + 1,
        "{}",
        calls()
    );
    wait_for("the service to answer", Duration::from_secs(240), || {
        answers(port)
    });
    let v = with_docker(dev(&dir, &["status"], port))
        .run()
        .report("dev");
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    assert_eq!(v["data"]["processes"][0]["running"], true, "{v:#}");
    let out = with_docker(dev(&dir, &["stop"], port)).run();
    out.expect_code(0);
}

/// The same in a workspace: `giong db up` is said in the member whose database
/// it is, and the one `giong dev` of the workspace is at its root. The
/// container was not in `giong dev status`, and `giong dev stop` left it
/// running.
#[cfg(unix)]
#[test]
fn a_members_database_stops_and_starts_with_the_workspaces_dev() {
    if !toolchain("a_members_database_stops_and_starts_with_the_workspaces_dev") {
        return;
    }
    let dir = TempDir::new("devctl-member-db");
    members_database(&dir, "svc/api", "");
    // A member need not lie below the root: it names its workspace then.
    let dir = TempDir::new("devctl-beside-db");
    let beside = TempDir::new("devctl-beside-api");
    let root = format!("workspace = \"{}\"\n", dir.path().display());
    members_database(&dir, &beside.path().display().to_string(), &root);
}

/// The database of the member at `api` of the workspace in `dir`.
#[cfg(unix)]
fn members_database(dir: &TempDir, api: &str, workspace: &str) {
    dir.write(
        "Cargo.toml",
        &format!("[workspace]\nmembers = [\"{api}\"]\n"),
    );
    dir.write(
        &format!("{api}/Cargo.toml"),
        &format!(
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{workspace}\n\
             [package.metadata.e2e]\ngiong-redis = \"1\"\n"
        ),
    );
    dir.write(&format!("{api}/src/main.rs"), SERVICE);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let _stop = StopOnDrop(dir);
    let fake = dir.join("target/fake");
    fake_tool(&fake, "docker", FAKE_DOCKER, "");
    let port = free_port();
    let with_docker = |run: Run| {
        run.env("PATH", path_with(&fake))
            .env("FAKE_DOCKER_DIR", &fake)
    };
    let calls = || std::fs::read_to_string(fake.join("calls")).unwrap_or_default();
    let (redis, listener) = redis_once_recorded(dir.join(api).join(".giong/db.json"));
    let db = |words: &[&str]| {
        let run = giong(["db", "--json"].iter().chain(words))
            .dir(dir.join(api))
            .env("GIONG_HOME", dir.join("home"));
        let out = with_docker(run).timeout(Duration::from_secs(120)).run();
        out.expect_code(0);
    };
    db(&["up", "--port", &redis.to_string()]);
    let _redis = listener.join().unwrap();

    let v = with_docker(dev(dir, &["status"], port)).run().report("dev");
    let listed = &v["data"]["processes"][0];
    assert_eq!(listed["dir"], api, "{v:#}");
    let out = with_docker(dev(dir, &["stop"], port)).run();
    let v = out.report("dev");
    assert_eq!(v["data"]["stopped"][0]["kind"], "db", "{}", out.dump());
    assert!(calls().contains("\nstop giong-api-redis-"), "{}", calls());

    let out = with_docker(dev(dir, &["--background"], port)).run();
    out.expect_code(0);
    assert_eq!(calls().matches("\nstart ").count(), 1, "{}", calls());
    let v = with_docker(dev(dir, &["status"], port)).run().report("dev");
    assert_eq!(v["data"]["processes"][0]["running"], true, "{v:#}");

    // As `git clean -fdx` does. The runner writes what both held again.
    let db_json = format!("{api}/.giong/db.json");
    let recorded = dir.read(&db_json);
    for giong in [".giong".into(), format!("{api}/.giong")] {
        std::fs::remove_dir_all(dir.join(giong)).unwrap();
    }
    db(&["down"]);
    let v = with_docker(dev(dir, &["status"], port)).run().report("dev");
    assert_eq!(v["data"]["processes"], giong_json::json!([]), "{v:#}");
    assert_eq!(dir.read(&db_json), recorded);
}

/// Users who share a project can meet the giong dev of another one. The system
/// tells less of it, but it runs: it was taken for one that had been killed,
/// and `giong dev stop` deleted its state.
#[cfg(target_os = "linux")]
#[test]
fn another_users_giong_dev_runs_and_is_left_alone() {
    use std::os::unix::{fs::PermissionsExt, process::CommandExt};
    let dir = TempDir::new("devctl-anothers");
    dir.write(
        "Cargo.toml",
        "[package]\nname = \"shared\"\nversion = \"0.1.0\"\n",
    );
    dir.write("src/main.rs", "fn main() {}\n");
    // This process is the runner.
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let mut after_name = stat[stat.rfind(')').unwrap() + 1..].split_whitespace();
    let started = after_name.nth(19).unwrap().to_string();
    let pid = std::process::id();
    let port = free_port();
    dir.write(
        ".giong/dev.json",
        &format!(
            "{{\"pid\": {pid}, \"pid_started\": \"{started}\", \"synced_at\": null, \
             \"addresses\": [\"127.0.0.1:{port}\"], \"build\": {{\"state\": \"ok\"}}}}\n"
        ),
    );
    // Whoever may write in the project may delete the file.
    for shared in [".", ".giong"] {
        let mode = std::fs::Permissions::from_mode(0o777);
        std::fs::set_permissions(dir.join(shared), mode).unwrap();
    }
    let exe = dir.join("giong");
    // By a program of its own: what another test starts while this one has the
    // copy open to write it holds it open too, and nobody can run it then.
    let copied = std::process::Command::new("cp")
        .arg(GIONG)
        .arg(&exe)
        .status();
    assert!(copied.unwrap().success());
    let run = |words: &[&str]| {
        std::process::Command::new(&exe)
            .args(words)
            .arg("--json")
            .current_dir(dir.path())
            .env("GIONG_HOME", dir.join("home"))
            .uid(65534)
            .output()
    };
    let status = match run(&["dev", "status"]) {
        Ok(out) => giong_json::parse(&String::from_utf8_lossy(&out.stdout)).unwrap(),
        Err(e) => {
            eprintln!("skipped: only root can run a program as another user: {e}");
            return;
        }
    };
    assert_eq!(status["data"]["running"], true, "{status:#}");
    let out = run(&["dev", "stop"]).unwrap();
    let v = giong_json::parse(&String::from_utf8_lossy(&out.stdout)).unwrap();
    assert_eq!(out.status.code(), Some(1), "{v:#}");
    assert_eq!(v["findings"][0]["code"], "GIONG-E5022", "{v:#}");
    let title = v["findings"][0]["title"].as_str().unwrap();
    assert!(title.contains("is another user's"), "{title}");
    assert!(dir.join(".giong/dev.json").exists());
}

/// Outside a checkout the folders above may be anybody's, and whoever leaves
/// a `.giong` in one can leave a Cargo.toml beside it: cargo then names that
/// folder as the project, or as the workspace of the package. Its files would
/// say what `giong dev stop` stops.
#[cfg(unix)]
#[test]
fn a_project_above_with_a_strangers_giong_folder_is_refused() {
    let name = "a_project_above_with_a_strangers_giong_folder_is_refused";
    if !has_command("dev") || !toolchain(name) {
        return;
    }
    let dir = TempDir::new("devctl-stranger");
    dir.write(
        "open/.giong/dev.json",
        "{\"mcp_socket\": \"/nowhere/mcp.sock\"}\n",
    );
    dir.write(
        "open/.giong/processes.json",
        "{\"processes\": [{\"kind\": \"db\", \"name\": \"giong-mine-postgres-3fa2c1\", \
         \"engine\": \"docker\"}]}\n",
    );
    if let Err(e) = std::os::unix::fs::chown(dir.join("open/.giong"), Some(65534), None) {
        eprintln!("skipped: only root can give a folder away: {e}");
        return;
    }
    std::fs::create_dir_all(dir.join("open/work")).unwrap();
    let fake = dir.join("fake");
    fake_tool(&fake, "docker", FAKE_DOCKER, "");
    let run_in = |at: &str, words: &[&str]| {
        giong(words.iter().copied())
            .arg("--json")
            .dir(dir.join(at))
            .env("PATH", path_with(&fake))
            .env("FAKE_DOCKER_DIR", &fake)
            .env("GIONG_HOME", dir.join("home"))
            .env_remove("GIONG_MCP")
            .env_remove("LISTEN")
            .timeout(Duration::from_secs(300))
            .run()
    };
    let run = |words: &[&str]| run_in("open/work", words);
    let refused_in = |at: &str, words: &[&str]| {
        let out = run_in(at, words);
        let error = &out.report("dev")["error"];
        assert_eq!(error["code"], "GIONG-E5001", "{}", out.dump());
        let message = error["message"].as_str().unwrap_or("");
        assert!(message.contains("another user"), "{}", out.dump());
        let fix = error["fix"].as_str().unwrap_or("");
        assert!(fix.contains("chmod o-w "), "{}", out.dump());
        let calls = std::fs::read_to_string(fake.join("calls")).unwrap_or_default();
        assert!(!calls.contains("stop "), "{calls}");
    };
    let refused = |words: &[&str]| refused_in("open/work", words);

    dir.write("open/Cargo.toml", "[workspace]\n");
    refused(&["dev", "stop"]);
    refused(&["dev", "status"]);
    let out = run(&["routes"]);
    let v = out.report("routes");
    assert_eq!(v["error"]["code"], "GIONG-E5057", "{}", out.dump());

    dir.write("open/Cargo.toml", "[workspace]\nmembers = [\"work\"]\n");
    dir.write(
        "open/work/Cargo.toml",
        "[package]\nname = \"work\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    dir.write("open/work/src/main.rs", "fn main() {}\n");
    refused(&["dev", "stop"]);
    refused(&["dev", "--once"]);
    let out = run(&["dev", "--background"]);
    run(&["dev", "stop", "--all"]);
    let v = out.report("dev");
    assert_eq!(v["error"]["code"], "GIONG-E5001", "{}", out.dump());

    // A project that several users share has the .giong of the first of them:
    // it counts for a command said in the root, unless everyone may write
    // there. What the message says to do is what helps.
    let open_to = |mode| {
        let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
        std::fs::set_permissions(dir.join("open"), mode).unwrap();
    };
    open_to(0o777);
    refused_in("open", &["dev", "status"]);
    refused_in("open", &["dev", "--once"]);
    open_to(0o775);
    let v = run_in("open", &["dev", "status"]).report("dev");
    assert_eq!(v["data"]["running"], false, "{v:#}");
    let v = run_in("open", &["dev", "wait"]).report("dev");
    assert_eq!(v["error"]["code"], "GIONG-E5057", "{v:#}");

    // Without a .giong the workspace is one like any other.
    std::fs::remove_dir_all(dir.join("open/.giong")).unwrap();
    run(&["dev", "stop"]).expect_code(0);
}

/// A coding agent's git worktree inside the main checkout
/// (`.claude/worktrees/<name>`): what is saved there is no change to the main
/// project, and `giong dev`'s words said there are about the worktree, so its
/// `stop` leaves the main checkout's service alone.
#[test]
fn a_worktree_inside_the_project_is_a_project_of_its_own() {
    if !has_command("dev") || !toolchain("a_worktree_inside_the_project_is_a_project_of_its_own") {
        return;
    }
    let dir = project("devctl-worktree");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    // Where the main project does not watch: runners add themselves here.
    let home = dir.join("target/home");
    let at = |cwd: &std::path::Path, words: &[&str]| {
        dev(&dir, words, port)
            .dir(cwd)
            .env("GIONG_HOME", &home)
            .run()
    };
    at(dir.path(), &["--background"]).expect_code(0);
    wait_serving(&dir, port);
    let builds = status(&dir, port)["data"]["builds"].clone();

    // What `git worktree add .claude/worktrees/a` leaves, with a source file
    // that does not compile: a build of it could not go unseen.
    let tree = ".claude/worktrees/a";
    dir.write(
        &format!("{tree}/.git"),
        &format!("gitdir: {}\n", dir.join(".git/worktrees/a").display()),
    );
    for file in ["Cargo.toml", ".env.example"] {
        let text = std::fs::read_to_string(dir.join(file)).unwrap();
        dir.write(&format!("{tree}/{file}"), &text);
    }
    dir.write(&format!("{tree}/src/main.rs"), "fn main() { not rust }\n");
    let inside = dir.join(tree);

    let v = at(&inside, &["status"]).report("dev");
    assert_eq!(v["data"]["running"], false, "{v:#}");
    let out = at(&inside, &["stop"]);
    assert_eq!(
        out.report("dev")["data"]["stopped"],
        giong_json::json!([]),
        "{}",
        out.dump()
    );
    // `wait` looks at every file of the main project before it answers.
    at(dir.path(), &["wait"]).expect_code(0);
    let v = status(&dir, port);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    assert_eq!(v["data"]["builds"], builds, "{v:#}");
    assert!(answers(port), "the main checkout stopped serving");
}

/// Two worktrees of one repository name the same port in the files they
/// share: the second is served on the next free one, and its service told so.
/// An address of its own is kept, and refused when it is in use.
#[test]
fn a_worktree_is_served_on_a_free_port() {
    if !has_command("dev") || !toolchain("a_worktree_is_served_on_a_free_port") {
        return;
    }
    let main = project("devctl-port-main");
    let _stop = StopOnDrop(&main);
    // The ones after it are looked for by giong dev, not by another test.
    let port = free_ports(8);
    known_address(&main, port);
    let home = main.join("target/home");
    let at = |dir: &TempDir, words: &[&str], port: u16| {
        dev(dir, words, port).env("GIONG_HOME", &home).run()
    };
    at(&main, &["--background"], port).expect_code(0);
    assert!(answers(port));

    let tree = project("devctl-port-tree");
    let _stop_tree = StopOnDrop(&tree);
    tree.write("src/main.rs", &service_by_listen());
    known_address(&tree, port);
    // An address of the command line or the environment is meant for this
    // one; so is the example's while this is no worktree.
    let address = format!("127.0.0.1:{port}");
    let start = || dev(&tree, &["--background"], port).env("GIONG_HOME", &home);
    let worktree = || linked_worktree(&tree, "tree");
    for (from, run) in [
        ("--listen", start().arg("--listen").arg(&address)),
        ("LISTEN", start().env("LISTEN", &address)),
        ("no worktree", start()),
    ] {
        worktree();
        if from == "no worktree" {
            tree.write(".git", "gitdir: ../.git/modules/tree\n");
        }
        let out = run.run();
        assert_ne!(out.code(), 0, "{from}: {}", out.dump());
        assert!(out.stdout.contains("GIONG-E5014"), "{from}: {}", out.dump());
        at(&tree, &["stop"], port);
    }

    worktree();
    // As a person reads it: the JSON has the address in its data.
    let out = giong(["dev", "--background"])
        .dir(tree.path())
        .env("GIONG_HOME", &home)
        .env_remove("LISTEN")
        .env_remove("CARGO_TARGET_DIR")
        .timeout(Duration::from_secs(300))
        .run();
    out.expect_code(0);
    let v = status(&tree, port);
    let served = v["data"]["addresses"][0].as_str().unwrap_or("").to_string();
    let other: u16 = served.rsplit(':').next().unwrap().parse().unwrap();
    assert!((port + 1..=port + 50).contains(&other), "{v:#}");
    assert!(answers(other) && answers(port));
    // It says why, and who has the port the files name.
    let holder = format!("giong dev of {}", main.path().display());
    let notes = port_notes(&tree);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains(&served) && notes[0].contains(&holder));
    assert_eq!(out.stdout.matches(&*notes[0]).count(), 1, "{}", out.dump());
}

/// [`SERVICE`] on the address that giong dev gives it.
fn service_by_listen() -> String {
    let text = SERVICE
        .replace("\"E2E_PORT\").expect(\"E2E_PORT\")", "\"LISTEN\").unwrap()")
        .replace("(\"127.0.0.1\", port.parse::<u16>().unwrap())", "&*port");
    assert!(text.contains("bind(&*port)") && text.contains("\"LISTEN\""));
    text
}

/// Makes `dir` what `git worktree add` leaves.
fn linked_worktree(dir: &TempDir, name: &str) {
    dir.write(".git", &format!("gitdir: /repo/.git/worktrees/{name}\n"));
}

/// What the background runner said of a port other than the files' one.
fn port_notes(dir: &TempDir) -> Vec<String> {
    dir.read(".giong/runner.log")
        .lines()
        .filter_map(|l| giong_json::parse(l).ok())
        .filter(|v| v["event"] == "note" && v["wanted"].is_string())
        .map(|v| v["message"].as_str().unwrap().to_string())
        .collect()
}

/// A service that binds once the services of three worktrees have started, so
/// that each runner chose its port before any of them had one: by itself, or
/// with the socket of giong dev as giong takes it. Where `target/late` is, it
/// binds a second after another one answers at its address, and still does: a
/// giong dev that looks whether the port is free answers for a moment too.
const MEETS: &str = r#"use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};
fn main() {
    let address = std::env::var("LISTEN").unwrap();
    let meet = std::path::PathBuf::from(std::env::var("E2E_MEET").unwrap());
    std::fs::write(meet.join(std::process::id().to_string()), "").unwrap();
    let start = Instant::now();
    while std::fs::read_dir(&meet).unwrap().count() < 3 && start.elapsed().as_secs() < 60 {
        std::thread::sleep(Duration::from_millis(10));
    }
    if std::fs::remove_file("target/late").is_ok() {
        let (start, to) = (Instant::now(), address.parse().unwrap());
        let answers = || TcpStream::connect_timeout(&to, Duration::from_millis(100)).is_ok();
        while start.elapsed().as_secs() < 120 {
            if answers() {
                std::thread::sleep(Duration::from_secs(1));
                if answers() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    #[cfg(unix)]
    let (inherited, _ready) = {
        use std::os::fd::FromRawFd;
        let fd = |key: &str| -> Option<i32> {
            std::env::var(key).ok()?.split('=').next()?.parse().ok()
        };
        let mut ready = fd("GIONG_DEV_READY")
            .map(|fd| unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) });
        if let Some(ready) = &mut ready {
            ready.write_all(b"\n").unwrap();
        }
        let l = fd("GIONG_DEV_LISTEN").map(|fd| unsafe { TcpListener::from_raw_fd(fd) });
        (l, ready)
    };
    #[cfg(not(unix))]
    let inherited: Option<TcpListener> = None;
    let l = inherited.unwrap_or_else(|| TcpListener::bind(&address).unwrap());
    let name = std::env::var("E2E_NAME").unwrap();
    for mut s in l.incoming().flatten() {
        let _ = s.read(&mut [0u8; 1024]);
        let _ = write!(s, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{name}");
    }
}
"#;

/// `giong dev` started in three worktrees at the same moment finds the same
/// port free three times: each is served on one of its own all the same, and
/// says which, once.
#[test]
fn worktrees_started_at_once_get_a_port_each() {
    if !has_command("dev") || !toolchain("worktrees_started_at_once_get_a_port_each") {
        return;
    }
    // The service binds by itself; off Windows also with a giong that takes
    // the sockets of giong dev.
    for shares in [false, true] {
        if shares && cfg!(windows) {
            continue;
        }
        let port = free_ports(8);
        let home = TempDir::new("devctl-at-once-home");
        let meet = TempDir::new("devctl-at-once-meet");
        let trees: Vec<TempDir> = (0..3)
            .map(|n| {
                let dir = if shares {
                    project_with_giong("devctl-at-once")
                } else {
                    project("devctl-at-once")
                };
                dir.write("src/main.rs", MEETS);
                known_address(&dir, port);
                linked_worktree(&dir, &format!("t{n}"));
                dir
            })
            .collect();
        trees[0].write("target/late", "");
        let _stop: Vec<StopOnDrop> = trees.iter().map(StopOnDrop).collect();
        let outs: Vec<Out> = std::thread::scope(|s| {
            let runs: Vec<_> = (0..3)
                .map(|n| {
                    // All three have to be built before the first one binds.
                    let run = giong(["dev", "--background", "--ready-timeout", "240"])
                        .dir(trees[n].path())
                        .env("GIONG_HOME", home.path())
                        .env("E2E_MEET", meet.path())
                        .env("E2E_NAME", format!("tree {n}"))
                        .env_remove("LISTEN")
                        .env_remove("CARGO_TARGET_DIR")
                        .timeout(Duration::from_secs(300));
                    s.spawn(move || run.run())
                })
                .collect();
            runs.into_iter().map(|r| r.join().unwrap()).collect()
        });
        let mut ports = Vec::new();
        for (n, (tree, out)) in trees.iter().zip(&outs).enumerate() {
            let log = tree.read(".giong/runner.log");
            assert_eq!(out.code(), 0, "tree {n}: {}\n{log}", out.dump());
            let v = status(tree, port);
            let served = v["data"]["addresses"][0].as_str().unwrap().to_string();
            let own: u16 = served.rsplit(':').next().unwrap().parse().unwrap();
            assert_eq!(body_of(own), Some(format!("tree {n}")), "{v:#}\n{log}");
            // The port it went on from is no start that failed.
            assert_eq!(v["data"]["restarts"], 0, "{v:#}\n{log}");
            let notes = port_notes(tree);
            assert_eq!(notes.len(), usize::from(own != port), "{notes:?}\n{log}");
            for note in &notes {
                assert!(note.contains(&served), "{served}: {notes:?}");
                assert_eq!(out.stdout.matches(&**note).count(), 1, "{}", out.dump());
            }
            ports.push(own);
        }
        ports.sort_unstable();
        ports.dedup();
        assert_eq!(ports.len(), 3, "{ports:?}");
    }
}

/// Nothing serves while the code does not compile, and the port is free for
/// another program: a worktree goes on to the next one then too.
#[test]
fn a_worktree_that_lost_its_port_takes_the_next() {
    if !has_command("dev") || !toolchain("a_worktree_that_lost_its_port_takes_the_next") {
        return;
    }
    // Only Linux closes the port of sockets that giong dev hands down.
    for shares in [false, true] {
        if shares && !cfg!(target_os = "linux") {
            continue;
        }
        let dir = if shares {
            project_with_giong("devctl-lost-port")
        } else {
            project("devctl-lost-port")
        };
        let _stop = StopOnDrop(&dir);
        let port = free_ports(8);
        dir.write("src/main.rs", MEETS);
        known_address(&dir, port);
        linked_worktree(&dir, "lost");
        // Nobody to meet.
        for n in 0..3 {
            dir.write(&format!("target/meet/{n}"), "");
        }
        let at = |words: &[&str]| {
            dev(&dir, words, port)
                .env("GIONG_HOME", dir.join("target/home"))
                .env("E2E_MEET", dir.join("target/meet"))
                .env("E2E_NAME", "lost")
                .run()
        };
        at(&["--background"]).expect_code(0);
        let (body, log) = (body_of(port), dir.read(".giong/runner.log"));
        assert_eq!(body.as_deref(), Some("lost"), "{port}: {log}");
        assert_eq!(port_notes(&dir), [""; 0]);

        dir.write("src/main.rs", "fn main() { let x: u32 = \"no\"; }\n");
        at(&["wait"]).expect_code(1);
        let mut other = None;
        wait_for("the port to be free", Duration::from_secs(30), || {
            other = listen_at(port).ok();
            other.is_some()
        });
        dir.write("src/main.rs", MEETS);
        let out = at(&["wait"]);
        out.expect_code(0);
        let v = out.report("dev");
        let served = v["data"]["addresses"][0].as_str().unwrap().to_string();
        let own: u16 = served.rsplit(':').next().unwrap().parse().unwrap();
        assert_ne!(own, port);
        assert_eq!(body_of(own).as_deref(), Some("lost"), "{}", out.dump());
        let notes = port_notes(&dir);
        assert!(notes.len() == 1 && notes[0].contains(&served), "{notes:?}");
    }
}

/// What the service says of its own bind counts, whatever a look at the port
/// finds: the program that had it may have ended since, and Windows lets a
/// plain bind succeed where giong's is refused. It is another port of the
/// service when the next one is refused too: that ends the search.
#[test]
fn a_port_refused_to_the_service_is_gone_on_from() {
    if !has_command("dev") || !toolchain("a_port_refused_to_the_service_is_gone_on_from") {
        return;
    }
    let dir = project("devctl-refused-port");
    let _stop = StopOnDrop(&dir);
    let port = free_ports(8);
    // `target/refused` names the address that somebody has for a moment, and
    // `target/second` is there when the service binds a second port too.
    let binds = r#"
    let mut starts = std::fs::OpenOptions::new().create(true).append(true)
        .open("target/starts").unwrap();
    writeln!(starts, "{port}").unwrap();
    if std::fs::read_to_string("target/refused").is_ok_and(|a| a == port) {
        eprintln!("cannot listen: Address already in use (os error 98)");
        std::process::exit(1);
    }
    let second = std::env::var("E2E_PORT").unwrap();
    let _second = std::path::Path::new("target/second").exists()
        .then(|| std::net::TcpListener::bind(format!("127.0.0.1:{second}")).unwrap());
    let l = "#;
    let service = service_by_listen().replacen("\n    let l = ", binds, 1);
    assert!(service.contains("target/second"));
    dir.write("src/main.rs", &service);
    dir.write("target/refused", &format!("127.0.0.1:{port}"));
    known_address(&dir, port);
    linked_worktree(&dir, "refused");
    let second = listen_at(0).unwrap();
    let second_port = second.local_addr().unwrap().port();
    let at = |words: &[&str]| {
        dev(&dir, words, second_port)
            .env("GIONG_HOME", dir.join("target/home"))
            .run()
    };
    let starts = || -> Vec<String> {
        let all = dir.read("target/starts");
        all.lines().map(String::from).collect()
    };
    at(&["--background"]).expect_code(0);
    let addresses = || status(&dir, port)["data"]["addresses"].clone();
    let served = addresses();
    let own = served[0].as_str().unwrap().to_string();
    assert_eq!(starts(), [format!("127.0.0.1:{port}"), own.clone()]);
    assert_ne!(own, format!("127.0.0.1:{port}"));
    assert!(answers(own.rsplit(':').next().unwrap().parse().unwrap()));
    let notes = port_notes(&dir);
    assert!(notes.len() == 1 && notes[0].contains(&own), "{notes:?}");

    dir.write("target/second", "");
    let changed = service.replace("listening on", "listens on");
    assert_ne!(changed, service);
    dir.write("src/main.rs", &changed);
    let out = at(&["wait"]);
    out.expect_code(1);
    assert!(out.stdout.contains("GIONG-E5014"), "{}", out.dump());
    let tried = starts().split_off(2);
    assert!(tried.len() == 2 && tried[0] == own, "{tried:?}");
    // The next save starts on the address it had.
    assert_eq!(addresses(), served);
    drop(second);
    std::fs::remove_file(dir.join("target/second")).unwrap();
    dir.write("src/main.rs", &service);
    at(&["wait"]).expect_code(0);
    assert_eq!(addresses(), served);
    assert_eq!(port_notes(&dir), notes);
}

/// While a service gets ready to bind its port, another giong dev's may take
/// it and answer there. That is no sign of one's own, whether or not one has
/// served before: a worktree goes on to the next port, and the main checkout
/// is told that its port is in use.
#[test]
fn another_giong_devs_service_is_not_taken_for_the_own_one() {
    if !has_command("dev") || !toolchain("another_giong_devs_service_is_not_taken_for_the_own_one")
    {
        return;
    }
    let home = TempDir::new("devctl-answers-home");
    let port = free_ports(8);
    let of = |tag: &str, code: &str| {
        let dir = project(tag);
        dir.write("src/main.rs", code);
        known_address(&dir, port);
        // Nobody to meet.
        for n in 0..3 {
            dir.write(&format!("target/meet/{n}"), "");
        }
        dir
    };
    let run = |dir: &TempDir, words: &[&str]| {
        dev(dir, words, port)
            .env("GIONG_HOME", home.path())
            .env("E2E_MEET", dir.join("target/meet"))
            .env("E2E_NAME", "own")
    };
    let start = ["--background", "--ready-timeout", "240"];
    let other = of("devctl-answers-other", &service_by_listen());
    linked_worktree(&other, "other");
    let _stop_other = StopOnDrop(&other);
    // The other one takes the port once the service that is `late` waits for
    // somebody to answer there.
    let other_takes_the_port = |dir: &TempDir| {
        wait_for("the service to start", Duration::from_secs(200), || {
            !dir.join("target/late").exists()
        });
        run(&other, &["--background"]).run().expect_code(0);
        assert!(answers(port));
    };

    let tree = of("devctl-answers-tree", MEETS);
    linked_worktree(&tree, "tree");
    let _stop_tree = StopOnDrop(&tree);
    run(&tree, &start).run().expect_code(0);
    assert_eq!(body_of(port).as_deref(), Some("own"));
    tree.write("src/main.rs", "fn main() { let x: u32 = \"no\"; }\n");
    run(&tree, &["wait"]).run().expect_code(1);
    wait_for("the port to be free", Duration::from_secs(30), || {
        is_free(port)
    });
    tree.write("target/late", "");
    tree.write("src/main.rs", MEETS);
    other_takes_the_port(&tree);
    let out = run(&tree, &["wait"]).run();
    out.expect_code(0);
    let v = out.report("dev");
    let served = v["data"]["addresses"][0].as_str().unwrap().to_string();
    let own: u16 = served.rsplit(':').next().unwrap().parse().unwrap();
    assert_ne!(own, port, "{v:#}\n{}", tree.read(".giong/runner.log"));
    assert_eq!(body_of(own).as_deref(), Some("own"));

    dev(&other, &["stop"], port).run().expect_code(0);
    let main = of("devctl-answers-main", MEETS);
    let _stop_main = StopOnDrop(&main);
    main.write("target/late", "");
    let first = run(&main, &start);
    let first = std::thread::spawn(move || first.run());
    other_takes_the_port(&main);
    let out = first.join().unwrap();
    assert_ne!(out.code(), 0, "{}", out.dump());
    assert!(out.stdout.contains("GIONG-E5014"), "{}", out.dump());

    // The same port of the other IP version is another address: the service
    // counts as started there at once, not after --ready-timeout.
    if TcpListener::bind(("::1", port)).is_err() {
        eprintln!("no IPv6 here: the same port of ::1 is not tried");
        return;
    }
    let six = of("devctl-answers-six", MEETS);
    let _stop_six = StopOnDrop(&six);
    six.write(".env", &format!("LISTEN=[::1]:{port}\n"));
    let out = run(&six, &start).run();
    out.expect_code(0);
    assert!(out.elapsed < Duration::from_secs(200), "{}", out.dump());
}

/// Code that makes the file `here` and goes on once there is one named `on`.
fn says_and_waits(here: &str, on: &str) -> String {
    format!(
        "\n    std::fs::write({here:?}, \"\").unwrap();\n    \
         while !std::path::Path::new({on:?}).exists() {{\n        \
         std::thread::sleep(std::time::Duration::from_millis(10));\n    }}\n"
    )
}

/// While a port is another one's when the service starts, one that shares it
/// may be up without a sign. Once it is free again the service has to bind it:
/// one that never does has not started, however long it lives.
#[test]
fn a_port_that_is_free_again_is_no_sign_of_the_service() {
    if !has_command("dev") || !toolchain("a_port_that_is_free_again_is_no_sign_of_the_service") {
        return;
    }
    let dir = project("devctl-never-binds");
    let _stop = StopOnDrop(&dir);
    let port = free_ports(1);
    let builds = says_and_waits("target/builds", "target/build");
    dir.write("build.rs", &format!("fn main() {{{builds}}}\n"));
    dir.write(
        "src/main.rs",
        "fn main() {\n    loop {\n        std::thread::sleep(std::time::Duration::from_secs(1));\n    \
         }\n}\n",
    );
    known_address(&dir, port);
    let start = dev(&dir, &["--background", "--ready-timeout", "5"], port)
        .env("GIONG_HOME", dir.join("target/home"));
    let started = std::thread::spawn(move || start.run());
    wait_for("the build", Duration::from_secs(100), || {
        dir.join("target/builds").exists()
    });
    let other = listen_at(port).unwrap();
    other.set_nonblocking(true).unwrap();
    dir.write("target/build", "");
    wait_for("a look at the port", Duration::from_secs(100), || {
        other.accept().is_ok()
    });
    drop(other);
    let out = started.join().unwrap();
    out.expect_code(1);
    assert!(out.stdout.contains("GIONG-E5018"), "{}", out.dump());
}

/// A giong dev that wants to know whether a port is free listens there for a
/// moment, and so may any program. An answer that is gone again is no sign of
/// the service, nor that the port is taken: the service counts as started
/// once it binds, no sooner and no later.
#[test]
fn a_port_that_answers_for_a_moment_is_neither_taken_nor_served() {
    if !has_command("dev")
        || !toolchain("a_port_that_answers_for_a_moment_is_neither_taken_nor_served")
    {
        return;
    }
    let dir = project("devctl-answers-once");
    let _stop = StopOnDrop(&dir);
    let port = free_ports(1);
    // The build and the service each say that they are there and go on once
    // the test says so: neither goes by unseen.
    let builds = says_and_waits("target/builds", "target/build");
    dir.write("build.rs", &format!("fn main() {{{builds}}}\n"));
    let listen = "\n    let l = ";
    let waits = says_and_waits("target/up", "target/bind") + &listen[1..];
    let service = service_by_listen().replacen(listen, &waits, 1);
    assert!(service.contains("target/bind"));
    dir.write("src/main.rs", &service);
    known_address(&dir, port);

    let start = dev(&dir, &["--background", "--ready-timeout", "240"], port)
        .env("GIONG_HOME", dir.join("target/home"));
    let (say, started) = std::sync::mpsc::channel();
    std::thread::spawn(move || say.send(start.run()));
    // Nothing of this comes any more once giong dev has given up, or takes the
    // service for started: said at once, with what it said.
    let wait = |what: &str, pause: Duration, ok: &mut dyn FnMut() -> bool| {
        let since = Instant::now();
        while !ok() {
            if let Ok(out) = started.try_recv() {
                panic!("before {what}: {}", out.dump());
            }
            let log = || dir.read(".giong/runner.log");
            assert!(
                since.elapsed().as_secs() < 100,
                "waited in vain for {what}: {}",
                log()
            );
            std::thread::sleep(pause);
        }
    };
    let comes = |file: &str| {
        let pause = Duration::from_millis(10);
        wait(file, pause, &mut || dir.join(file).exists());
    };
    let listens = || {
        let moment = listen_at(port).unwrap();
        moment.set_nonblocking(true).unwrap();
        moment
    };
    // Gone as soon as giong dev has found it: no sleep that may last. Whether
    // it was found once more by then: this thread did not run for that long.
    let found = |moment: TcpListener| {
        let what = "a look at the port";
        wait(what, Duration::ZERO, &mut || moment.accept().is_ok());
        moment.accept().is_ok()
    };

    // At the look before the service starts the port is taken.
    comes("target/builds");
    let moment = listens();
    dir.write("target/build", "");
    found(moment);
    // At a later one it is not any more, and then it is again.
    comes("target/up");
    std::thread::sleep(Duration::from_millis(500));
    let again = found(listens());
    // Long enough for a start that took that for its service.
    std::thread::sleep(Duration::from_secs(2));
    let told = started.try_recv().ok();
    dir.write("target/bind", "");
    if let Some(out) = &told {
        assert!(again, "nothing listens yet: {}", out.dump());
    }
    let out = told.unwrap_or_else(|| started.recv().unwrap());
    out.expect_code(0);
    assert!(out.elapsed < Duration::from_secs(200), "{}", out.dump());
    wait_for("the service", Duration::from_secs(100), || answers(port));
}

/// A worktree's runner that was killed left its service behind: the next one
/// waits for the port that service had, not for the one the files name, which
/// the main checkout goes on holding.
#[cfg(unix)]
#[test]
fn a_new_runner_in_a_worktree_does_not_wait_for_the_main_checkouts_port() {
    if !has_command("dev")
        || !toolchain("a_new_runner_in_a_worktree_does_not_wait_for_the_main_checkouts_port")
    {
        return;
    }
    let (_main, port) = held_ports(8);
    let dir = project("devctl-left-worktree");
    let _stop = StopOnDrop(&dir);
    dir.write("src/main.rs", &service_by_listen());
    known_address(&dir, port);
    linked_worktree(&dir, "left");
    // Where the project does not watch: a runner adds itself there, and one
    // killed as it starts a service again leaves no word of that service.
    let home = dir.join("target/home");
    let start = || {
        let run = dev(&dir, &["--background"], port).env("GIONG_HOME", &home);
        run.run().expect_code(0);
        status(&dir, port)["data"].clone()
    };
    let mut now = start();
    // Nobody told the service to end, so it gets a second to do it by itself
    // and then a signal. The wait for the port was another second, always: a
    // slow machine may take as long, but not each time.
    let quick = (0..5).any(|_| {
        let runner = now["pid"].as_u64().unwrap() as u32;
        let killed = Command::new("kill")
            .args(["-KILL", &runner.to_string()])
            .status();
        assert!(killed.unwrap().success());
        wait_for("the runner to end", Duration::from_secs(10), || {
            !alive(runner)
        });
        let next = start();
        assert_eq!(next["addresses"], now["addresses"]);
        now = next;
        let log = dir.read(".giong/runner.log");
        let events: Vec<giong_json::Value> = log
            .lines()
            .filter_map(|l| giong_json::parse(l).ok())
            .collect();
        let waits = events
            .iter()
            .position(|v| {
                v["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("still finishing"))
            })
            .unwrap_or_else(|| panic!("no service was left behind: {log}"));
        let at = |n: usize| events[n]["time"].as_u64().unwrap();
        at(waits + 1) - at(waits) < 2000
    });
    assert!(quick, "{}", dir.read(".giong/runner.log"));
}

/// [`status`] once the runner has written its state again: a busy machine may
/// not let it do so within the time a command waits for it.
fn status_again(dir: &TempDir, port: u16) -> giong_json::Value {
    let mut last = giong_json::Value::Null;
    wait_for("the runner's state", Duration::from_secs(60), || {
        last = status(dir, port);
        assert_eq!(last["data"]["running"], true, "{last:#}");
        last["data"]["restarts"].is_u64()
    });
    last
}

/// `git clean -fdx` deletes `.giong` with everything else that git ignores.
/// `giong dev status` said that nothing runs, and nothing could stop the runner
/// that served on: the next command of the project has it write `.giong` again.
#[test]
fn a_runner_whose_state_was_deleted_is_found_again() {
    if !has_command("dev") || !toolchain("a_runner_whose_state_was_deleted_is_found_again") {
        return;
    }
    let dir = project("devctl-cleaned");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    dev(&dir, &["--background"], port).run().expect_code(0);
    wait_serving(&dir, port);
    let before = status(&dir, port);
    std::fs::remove_dir_all(dir.join(".giong")).unwrap();
    // Windows does not delete the program of a service that runs.
    if !cfg!(windows) {
        std::fs::remove_dir_all(dir.join("target")).unwrap();
        // `cargo check` or an editor's own makes one without the program.
        std::fs::create_dir_all(dir.join("target/debug")).unwrap();
    }
    let v = status_again(&dir, port);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    for same in ["pid", "service_pid"] {
        assert_eq!(v["data"][same], before["data"][same], "{v:#}");
    }

    // The log goes on in a new file.
    let logged = || {
        let v = dev(&dir, &["logs"], port).run().report("dev");
        v["data"]["lines"].to_string().contains("served a request")
    };
    assert!(!logged());
    assert!(answers(port));
    wait_for("the request in the log", Duration::from_secs(60), logged);

    std::fs::remove_dir_all(dir.join(".giong")).unwrap();
    dir.write("src/main.rs", &service_saying("cleaned-up"));
    dev(&dir, &["wait"], port).run().expect_code(0);
    assert_eq!(body_of(port).as_deref(), Some("cleaned-up"));
    std::fs::remove_dir_all(dir.join(".giong")).unwrap();
    let out = dev(&dir, &["stop"], port).run();
    let v = out.report("dev");
    assert_eq!(v["data"]["stopped"][0]["pid"], before["data"]["pid"]);
    assert!(!out.stdout.contains("with a signal"), "{}", out.dump());
    assert!(!answers(port));
}

/// Two runners served a git worktree whose `.giong` was deleted: the second
/// `giong dev` found none, and took the next free port. `giong dev stop` then
/// stopped one of them.
#[test]
fn a_second_start_finds_the_runner_whose_state_was_deleted() {
    let test = "a_second_start_finds_the_runner_whose_state_was_deleted";
    if !has_command("dev") || !toolchain(test) {
        return;
    }
    let dir = project("devctl-cleaned-twice");
    let _stop = StopOnDrop(&dir);
    dir.write("src/main.rs", &service_by_listen());
    dir.write(".git", "gitdir: /w/.git/worktrees/tree\n");
    let port = free_ports(8);
    known_address(&dir, port);
    let start = |words: &[&str]| {
        let run = dev(&dir, words, port).timeout(Duration::from_secs(120));
        run.run()
    };
    // As a runner that was killed leaves it in the list.
    let killed = giong_json::json!({"pid": 3999999, "pid_started": "1", "started_at": 1,
                                    "root": dir.path().display().to_string()});
    let killed = dir.write("home/run/3999999.json", &killed.to_string());
    start(&["--background"]).expect_code(0);
    assert!(!killed.exists());
    let pid = status(&dir, port)["data"]["pid"].clone();
    let clean = || std::fs::remove_dir_all(dir.join(".giong")).unwrap();

    clean();
    let out = start(&["--background"]);
    assert_eq!(out.report("dev")["data"]["pid"], pid, "{}", out.dump());
    assert!(!answers(port + 1), "a second one runs: {}", out.dump());
    clean();
    let out = start(&[]);
    let v = out.report("dev");
    assert_eq!(v["error"]["code"], "GIONG-E5022", "{}", out.dump());

    clean();
    dev(&dir, &["stop"], port).run().expect_code(0);
    assert_eq!(status(&dir, port)["data"]["running"], false);
    assert!(!answers(port));
}

/// A project may be deleted slowly, `.giong` first and a `target` of many
/// gigabytes after it. The runner took that for `git clean` and made `.giong`
/// again, and the directory could not go: nobody has asked it to. Nor do
/// commands about other projects, which know it by the list of runners alone.
/// Unix only: on Windows no other project is told who holds the port.
#[cfg(unix)]
#[test]
fn a_deletion_that_takes_long_is_not_disturbed() {
    if !has_command("dev") || !toolchain("a_deletion_that_takes_long_is_not_disturbed") {
        return;
    }
    let dir = project("devctl-slowly");
    let _stop = StopOnDrop(&dir);
    let other = takes_sockets("devctl-slowly-other", HOLDS_A_REQUEST);
    let port = free_port();
    known_address(&dir, port);
    known_address(&other, port);
    // One list of runners, where neither project watches.
    let home = other.join("target/home");
    let at = |dir: &TempDir, words: &[&str]| {
        let run = dev(dir, words, port).env("GIONG_HOME", &home);
        run.timeout(Duration::from_secs(120)).run()
    };
    at(&dir, &["--background"]).expect_code(0);
    let pid = status(&dir, port)["data"]["pid"].clone();
    std::fs::remove_dir_all(dir.join(".giong")).unwrap();

    for _ in 0..2 {
        let out = at(&other, &["--background"]);
        let v = out.report("dev");
        assert_eq!(v["error"]["code"], "GIONG-E5014", "{}", out.dump());
        let holder = format!("giong dev of {} listens there", dir.path().display());
        let fix = v["error"]["fix"].as_str().unwrap_or("");
        assert!(fix.contains(&holder), "{}", out.dump());
        let out = at(&other, &["status", "--all"]);
        let v = out.report("dev");
        let listed = &v["data"]["projects"][0];
        assert_eq!(listed["pid"], pid, "{}", out.dump());
        assert_eq!(listed["running"], true, "{}", out.dump());
        // Longer than a runner waits before it takes a project for deleted.
        std::thread::sleep(Duration::from_secs(4));
    }
    assert!(!dir.join(".giong").exists());

    let out = at(&other, &["stop", "--all"]);
    let v = out.report("dev");
    assert_eq!(v["data"]["stopped"][0]["pid"], pid, "{}", out.dump());
    assert!(!answers(port));
}

/// The database container of the project is in `.giong` too, and the password
/// its data was made with. After `git clean -fdx` nothing stopped the container,
/// `giong db up` could not start it again, and what `giong db down` removed came
/// back with the state of the runner.
#[cfg(unix)]
#[test]
fn a_database_stays_known_though_giong_was_deleted() {
    use std::os::unix::fs::PermissionsExt;
    let test = "a_database_stays_known_though_giong_was_deleted";
    if !has_command("dev") || !toolchain(test) {
        return;
    }
    let dir = TempDir::new("devctl-cleaned-db");
    let redis = "\n[package.metadata.e2e]\ngiong-redis = \"1\"\n";
    new_package(&dir, "devctl", redis);
    dir.write("src/main.rs", SERVICE);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let _stop = StopOnDrop(&dir);
    let fake = dir.join("target/fake");
    fake_tool(&fake, "docker", FAKE_DOCKER, "");
    let port = free_port();
    known_address(&dir, port);
    let with_docker = |run: Run| {
        let run = run.env("FAKE_DOCKER_DIR", &fake);
        run.env("PATH", path_with(&fake)).run()
    };
    let at = |words: &[&str]| with_docker(dev(&dir, words, port));
    let db = |words: &[&str]| {
        let run = giong(["db", "--json"].iter().chain(words)).dir(dir.path());
        let run = run.env("GIONG_HOME", dir.join("home"));
        let out = with_docker(run.timeout(Duration::from_secs(120)));
        out.expect_code(0);
        out.report("db")["data"].clone()
    };
    // The runner may write there at that moment, right after a start.
    let clean = || {
        wait_for("the deletion", Duration::from_secs(60), || {
            std::fs::remove_dir_all(dir.join(".giong")).is_ok()
        })
    };
    let calls = |what: &str| dir.read("target/fake/calls").matches(what).count();

    let (redis, listener) = redis_once_recorded(dir.join(".giong/db.json"));
    db(&["up", "--port", &redis.to_string()]);
    let _redis = listener.join().unwrap();
    let recorded = dir.read(".giong/db.json");
    let name = dir.read("target/fake/name").trim().to_string();
    at(&["--background"]).expect_code(0);

    clean();
    status_again(&dir, port);
    let out = at(&["stop"]);
    let stopped = &out.report("dev")["data"]["stopped"];
    assert_eq!(stopped[0]["kind"], "dev", "{}", out.dump());
    assert_eq!(stopped[1]["name"], name, "{}", out.dump());
    assert_eq!(dir.read(".giong/db.json"), recorded);
    let file = std::fs::metadata(dir.join(".giong/db.json")).unwrap();
    assert_eq!(file.permissions().mode() & 0o777, 0o600);
    at(&["--background"]).expect_code(0);
    assert_eq!(calls("\nstart "), 1);
    let v = at(&["status"]).report("dev");
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    assert_eq!(v["data"]["processes"][0]["running"], true, "{v:#}");

    clean();
    assert_eq!(db(&["down"])["removed"][0], name);
    let v = at(&["status"]).report("dev");
    assert_eq!(v["data"]["processes"], giong_json::json!([]), "{v:#}");
    let out = at(&["stop"]);
    let v = out.report("dev");
    assert_eq!(v["data"]["stopped"][1], giong_json::Value::Null, "{v:#}");
    at(&["--background"]).expect_code(0);
    assert_eq!(calls("\nrun "), 1, "{}", dir.read("target/fake/calls"));

    // The data was kept, and so was what opens it.
    clean();
    assert_eq!(db(&["up"])["databases"][0]["action"], "created");
    assert_eq!(dir.read(".giong/db.json"), recorded);

    // Removed by hand: neither stopped nor started again.
    std::fs::remove_file(fake.join("state")).unwrap();
    let v = at(&["stop"]).report("dev");
    assert_eq!(v["data"]["stopped"][1], giong_json::Value::Null, "{v:#}");
    let v = at(&["status"]).report("dev");
    assert_eq!(v["data"]["processes"], giong_json::json!([]), "{v:#}");
}

/// `git clean -fdx` deletes `.env` and `target` as well. A change of `.env` only
/// starts the last build again, whose program was gone: nothing served until
/// the next save. Unix only: Windows does not delete the program of a service
/// that runs.
#[cfg(unix)]
#[test]
fn a_changed_env_builds_what_was_deleted() {
    if !has_command("dev") || !toolchain("a_changed_env_builds_what_was_deleted") {
        return;
    }
    let dir = project("devctl-cleaned-env");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    dir.write(".env", "GREETING=hello\n");
    dev(&dir, &["--background"], port).run().expect_code(0);
    let before = served_by(&dir, port);
    std::fs::remove_dir_all(dir.join("target")).unwrap();
    std::fs::remove_file(dir.join(".env")).unwrap();
    let out = dev(&dir, &["wait"], port).run();
    out.expect_code(0);
    let v = out.report("dev");
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    assert_ne!(served_by(&dir, port), before);
}

/// A runner is asked for its state while it builds, while it waits for a start
/// and while it runs the service once, too.
#[test]
fn a_busy_runner_whose_state_was_deleted_is_found_again() {
    let test = "a_busy_runner_whose_state_was_deleted_is_found_again";
    if !has_command("dev") || !toolchain(test) {
        return;
    }
    let dir = project("devctl-cleaned-busy");
    let nap = "std::thread::sleep(std::time::Duration::from_millis(20));";
    dir.write(
        "build.rs",
        &format!("fn main() {{ while !std::path::Path::new(\"target/go\").exists() {{ {nap} }} }}"),
    );
    dir.write(
        "src/main.rs",
        "fn main() { std::thread::sleep(std::time::Duration::from_secs(500)); }\n",
    );
    // Before cargo makes it: it renames one of its own to that, also over an
    // empty one made since, and a file on its way into that one has nowhere to
    // go. What is there when cargo starts stays.
    std::fs::create_dir_all(dir.join("target")).unwrap();
    let port = free_port();
    known_address(&dir, port);
    let found = |state: &str| {
        wait_for(state, Duration::from_secs(240), || {
            status(&dir, port)["data"]["state"] == state
        });
        std::fs::remove_dir_all(dir.join(".giong")).unwrap();
        let v = status_again(&dir, port);
        assert_eq!(v["data"]["state"], state, "{v:#}");
    };
    let stop = || {
        let out = dev(&dir, &["stop"], port).run();
        out.expect_code(0);
        assert!(!out.stdout.contains("with a signal"), "{}", out.dump());
    };
    let start = ["--background", "--grace", "0", "--ready-timeout", "600"];
    std::thread::scope(|s| {
        // In here: what the threads wait for has to end when the test fails.
        let _stop = StopOnDrop(&dir);
        let started = s.spawn(|| dev(&dir, &start, port).run());
        found("building");
        dir.write("target/go", "");
        found("starting");
        stop();
        started.join().unwrap();

        dir.write("src/main.rs", SERVICE);
        let once = s.spawn(|| dev(&dir, &["--once"], port).run());
        found("serving");
        stop();
        once.join().unwrap().expect_code(0);
    });
    assert!(!answers(port));
}

/// A project deleted while `giong dev` runs, as an agent's worktree is once
/// its work is merged: the runner stops the service, gives the port back and
/// leaves, since no `giong dev stop` can name it any more. Unix only: Windows
/// does not delete a directory a process runs in.
#[cfg(unix)]
#[test]
fn a_runner_leaves_when_its_project_is_deleted() {
    if !has_command("dev") || !toolchain("a_runner_leaves_when_its_project_is_deleted") {
        return;
    }
    let dir = project("devctl-deleted");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    dev(&dir, &["--background"], port).run().expect_code(0);
    wait_serving(&dir, port);
    let v = status(&dir, port);
    let pid = v["data"]["pid"].as_u64().unwrap() as u32;
    let service = v["data"]["service_pid"].as_u64().unwrap() as u32;
    assert!(alive(pid) && alive(service), "{v:#}");

    // A build or a log line may put a file back while it is deleted.
    wait_for("the project to be deleted", Duration::from_secs(30), || {
        let _ = std::fs::remove_dir_all(dir.path());
        !dir.path().exists()
    });
    let since = Instant::now();
    while (alive(pid) || alive(service)) && since.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let left: Vec<u32> = [pid, service].into_iter().filter(|p| alive(*p)).collect();
    for p in &left {
        let _ = Command::new("kill").args(["-9", &p.to_string()]).status();
    }
    assert!(
        left.is_empty(),
        "still running 120 s later: {left:?} of [{pid}, {service}]"
    );
    assert!(!answers(port), "the service still answers");
    assert!(
        !dir.path().exists(),
        "the runner made the directory again: {:?}",
        std::fs::read_dir(dir.path()).map(|d| d.flatten().map(|e| e.path()).collect::<Vec<_>>())
    );
}

/// Two projects with the same LISTEN (every `giong new` project has
/// 127.0.0.1:8080 in `.env.example`): the second gets `GIONG-E5014` naming
/// the first, never the service's panic and its backtrace. With a giong
/// that takes giong dev's sockets, giong dev binds first and says so before
/// it builds; with a service that binds by itself, the finding still names
/// the holder, and its last lines keep no frame of the standard library.
/// Unix only: on Windows giong dev binds nothing itself (no socket hand-off),
/// and Windows lets the second service bind the same port, so there is no
/// holder to name.
#[cfg(unix)]
#[test]
fn a_second_project_on_the_same_port_is_told_who_holds_it() {
    if !has_command("dev") || !toolchain("a_second_project_on_the_same_port_is_told_who_holds_it") {
        return;
    }
    let port = free_port();
    let example = format!("LISTEN=127.0.0.1:{port}\n");
    let first = project("devctl-port-a");
    let _stop = StopOnDrop(&first);
    first.write(".env.example", &example);
    // One list of runners for the three, where the first does not watch
    // (a runner's entry there would be a change to it).
    let home = first.join("target/home");
    dev(&first, &["--background"], port)
        .env("GIONG_HOME", &home)
        .run()
        .expect_code(0);
    wait_for(
        "the first service to answer",
        Duration::from_secs(240),
        || answers(port),
    );
    let holder = format!("giong dev of {} listens there", first.path().display());

    // A service on a giong of its own (a path dependency named giong).
    let second = TempDir::new("devctl-port-b");
    new_package(
        &second,
        "devctlb",
        "\n[dependencies]\ngiong = { path = \"fakegiong\" }\n",
    );
    second.write(
        "fakegiong/Cargo.toml",
        "[package]\nname = \"giong\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    second.write("fakegiong/src/lib.rs", "");
    second.write(".env.example", &example);
    let out = dev(&second, &["--background"], port)
        .env("GIONG_HOME", &home)
        .run();
    let v = out.report("dev");
    assert_ne!(out.code(), 0, "{}", out.dump());
    assert_eq!(v["error"]["code"], "GIONG-E5014", "{}", out.dump());
    assert!(
        v["error"]["fix"].as_str().unwrap_or("").contains(&holder),
        "the fix does not name the first project: {}",
        out.dump()
    );
    assert!(!out.stdout.contains("panicked"), "{}", out.dump());

    // A service that binds the port by itself and panics.
    let third = project("devctl-port-c");
    let _stop_third = StopOnDrop(&third);
    third.write(".env.example", &example);
    let out = dev(&third, &["--background"], port)
        .env("GIONG_HOME", &home)
        .run();
    let v = out.report("dev");
    assert_eq!(out.code(), 1, "{}", out.dump());
    let f = &v["findings"][0];
    assert_eq!(f["code"], "GIONG-E5014", "{}", out.dump());
    assert!(
        f["fix"].as_str().unwrap_or("").contains(&holder),
        "the fix does not name the first project: {}",
        out.dump()
    );
    assert_eq!(f["file"], "src/main.rs", "{}", out.dump());
    assert!(!out.stdout.contains("lang_start"), "{}", out.dump());
    assert!(answers(port), "the first project stopped serving");
}

/// A service that could not start until `.env` gave it a setting, then
/// did: that start is a restart like any other (`giong db up` writing
/// `DATABASE_URL` is the usual case).
#[test]
fn a_start_after_a_failed_one_counts_as_a_restart() {
    if !has_command("dev") || !toolchain("a_start_after_a_failed_one_counts_as_a_restart") {
        return;
    }
    let dir = project("devctl-recover");
    let _stop = StopOnDrop(&dir);
    dir.write(
        "src/main.rs",
        &SERVICE.replace(
            "fn main() {",
            "fn main() {\n    std::env::var(\"E2E_NEEDED\").expect(\"E2E_NEEDED is not set\");",
        ),
    );
    let port = free_port();
    // With its address known, the start counts only once the service
    // accepts there, which one that panics never does, however slowly the
    // machine starts it (#861).
    known_address(&dir, port);
    let out = dev(&dir, &["--background"], port)
        .env_remove("E2E_NEEDED")
        .run();
    assert_eq!(out.code(), 1, "{}", out.dump());
    dir.write(".env", "E2E_NEEDED=1\n");
    wait_serving(&dir, port);
    assert!(answers(port));
    let v = status(&dir, port);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    assert_eq!(v["data"]["restarts"], 1, "{v:#}");
}

/// A program with no address whose main thread panics, and whose panic
/// hook then takes its time (a backtrace on a slow Windows machine): it
/// is still up after the moment that counts as started for a program
/// without an address, but it has not started. `--background` waits for
/// it to exit and returns the panic (#861).
///
/// That is about a panic giong dev has read by that moment. Where the
/// system holds a new program back before its first run, the program can
/// reach main only after its start counted: giong dev then says "serving"
/// first and "exited" a moment later, a known limit of a service without an
/// address (#908), and there is nothing here to check. macOS does that on
/// some machines, for about 0.3 s and longer when busy, and at every start:
/// cargo writes the program as a new file at each build there, also when
/// nothing changed. The program prints when it has said its panic, which is
/// set against the time of the runner's `ready` event to tell the two apart.
#[test]
fn a_main_panic_without_an_address_is_no_start_however_long_it_takes() {
    if !has_command("dev")
        || !toolchain("a_main_panic_without_an_address_is_no_start_however_long_it_takes")
    {
        return;
    }
    let dir = project("devctl-slow-panic");
    let _stop = StopOnDrop(&dir);
    dir.write(
        "src/main.rs",
        "fn main() {\n    let hook = std::panic::take_hook();\n    \
         std::panic::set_hook(Box::new(move |info| {\n        hook(info);\n        \
         let now = std::time::SystemTime::now();\n        \
         let at = now.duration_since(std::time::UNIX_EPOCH).unwrap();\n        \
         eprintln!(\"panicked at {}\", at.as_millis());\n        \
         std::thread::sleep(std::time::Duration::from_secs(2));\n    }));\n    \
         std::env::var(\"E2E_NEEDED\").expect(\"E2E_NEEDED is not set\");\n}\n",
    );
    let port = free_port();
    let out = dev(&dir, &["--background"], port)
        .env_remove("E2E_NEEDED")
        .run();
    if out.code() == 0 {
        // The start counted. The program ends by itself two seconds after
        // its panic; then its output and the runner's events say which of
        // the two came first.
        wait_failed(&dir, port, "exited");
        let runner = std::fs::read_to_string(dir.join(".giong/runner.log")).unwrap_or_default();
        let service = std::fs::read_to_string(dir.join(".giong/dev.log")).unwrap_or_default();
        let ready = runner
            .lines()
            .filter_map(|l| giong_json::parse(l).ok())
            .filter(|v| v["event"] == "ready")
            .filter_map(|v| v["time"].as_u64())
            .next_back();
        let panicked = service
            .lines()
            .filter_map(|l| l.trim().strip_prefix("panicked at "))
            .filter_map(|ms| ms.parse::<u64>().ok())
            .next_back();
        let (Some(ready), Some(panicked)) = (ready, panicked) else {
            panic!(
                "the start counted, and the logs do not say when:\n{}\nthe runner's log:\n{runner}\nthe service's output:\n{service}",
                out.dump()
            );
        };
        // A panic printed a tenth of a second before the start counted was
        // there to be read.
        assert!(
            panicked + 100 > ready,
            "giong dev counted the start {} ms after the program's main thread \
             panicked:\n{}\nthe runner's log:\n{runner}\nthe service's output:\n{service}",
            ready - panicked,
            out.dump()
        );
        eprintln!(
            "the system held the program back: its main panicked {} ms after the start counted \
             (#908); nothing to check",
            panicked.saturating_sub(ready)
        );
        return;
    }
    assert_eq!(out.code(), 1, "{}", out.dump());
    assert!(
        out.stdout.contains("E2E_NEEDED is not set"),
        "{}",
        out.dump()
    );
}

/// A program without an address counts as started a moment after its own
/// code began, not a moment after the spawn: a system that checks a new
/// program before its first run (macOS, #908) holds it back before `main`,
/// so a moment after the spawn may find it not started at all. The program
/// here begins `main` 150 ms late, as such a system would make it, and says
/// so; the runner's `ready` event must come 300 ms after that line.
///
/// A line that is written, or read, only as the runner stops waiting for one
/// changes nothing: alive counts then, as it must, and on a busy machine that
/// is one start or another (#1258). So up to eight are made, and one that
/// counted from the line is enough. A runner that counts from the spawn makes
/// none: its starts count 150 ms after the line and a look later, or sooner.
#[test]
fn a_start_without_an_address_counts_from_when_main_began() {
    if !has_command("dev") || !toolchain("a_start_without_an_address_counts_from_when_main_began") {
        return;
    }
    let dir = project("devctl-main-sign");
    let _stop = StopOnDrop(&dir);
    dir.write(
        "src/main.rs",
        "fn main() {\n    std::thread::sleep(std::time::Duration::from_millis(150));\n    \
         let now = std::time::SystemTime::now();\n    \
         let at = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();\n    \
         eprintln!(\"main of {} began at {at}\", std::process::id());\n    \
         loop {\n        std::thread::sleep(std::time::Duration::from_secs(1));\n    }\n}\n",
    );
    let port = free_port();
    // How long after the spawn the runner waits for a line.
    let waits = if cfg!(target_os = "macos") { 2000 } else { 300 };
    let (mut starts, mut in_time) = (Vec::new(), false);
    while starts.len() < 8 {
        if !starts.is_empty() {
            let out = dev(&dir, &["stop"], port).run();
            assert_eq!(out.code(), 0, "{}", out.dump());
        }
        let out = dev(&dir, &["--background"], port).run();
        assert_eq!(out.code(), 0, "{}", out.dump());
        let (built, ready, began) = built_ready_began(&dir, &out);
        // The two stamps are wall-clock times of two processes, and a machine
        // may set its clock while the test runs: a Windows runner had them
        // 286 ms apart, although the runner waits its 300 ms by a clock that
        // cannot go back (#1075). A start counted from the spawn would be
        // 150 ms after `main` began, so half of that difference is the slack:
        // 75 ms.
        if ready + 75 >= began + 300 {
            return;
        }
        // The spawn comes after the build. A line this long after the build
        // may have come when the runner no longer waited.
        in_time |= began + 75 < built + waits;
        starts.push(format!(
            "main began {} ms after the build, and the start counted {} ms after that",
            began.saturating_sub(built),
            ready as i64 - began as i64
        ));
    }
    let starts = starts.join("\n");
    assert!(
        !in_time,
        "giong dev counted no start 300 ms after the program's main began:\n{starts}"
    );
    eprintln!("the system held every start back until giong dev waited no more:\n{starts}");
}

/// When the build of the start `out` tells of was done, when that start
/// counted, and when its `main` began by its own word, in Unix ms. On a busy
/// machine `--background` can be back before the program has written its line:
/// the start counted without it then.
fn built_ready_began(dir: &TempDir, out: &Out) -> (u64, u64, u64) {
    let (mut runner, mut service) = (String::new(), String::new());
    let since = Instant::now();
    while since.elapsed() < Duration::from_secs(60) {
        runner = std::fs::read_to_string(dir.join(".giong/runner.log")).unwrap_or_default();
        service = std::fs::read_to_string(dir.join(".giong/dev.log")).unwrap_or_default();
        let events: Vec<_> = runner
            .lines()
            .filter_map(|l| giong_json::parse(l).ok())
            .collect();
        let last = |event: &str| events.iter().rfind(|v| v["event"] == event);
        if let (Some(built), Some(ready)) = (last("built"), last("ready")) {
            let line = format!("main of {} began at ", ready["pid"].as_u64().unwrap_or(0));
            let began = service
                .lines()
                .filter_map(|l| l.trim().strip_prefix(line.as_str()))
                .find_map(|ms| ms.parse().ok());
            if let (Some(built), Some(ready), Some(began)) =
                (built["time"].as_u64(), ready["time"].as_u64(), began)
            {
                return (built, ready, began);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "the logs do not say when the start counted and when main began:\n{}\nthe runner's \
         log:\n{runner}\nthe service's output:\n{service}",
        out.dump()
    );
}

/// A service whose main thread panics and catches it (`catch_unwind`)
/// before it binds is still running: once it accepts at its address it has
/// started, though its output said its main thread panicked. Where the
/// panic line is read only after the first accept (seen on Windows), it
/// starts at --ready-timeout.
#[test]
fn a_main_panic_caught_before_the_bind_still_starts() {
    if !has_command("dev") || !toolchain("a_main_panic_caught_before_the_bind_still_starts") {
        return;
    }
    let dir = project("devctl-caught-panic");
    let _stop = StopOnDrop(&dir);
    dir.write(
        "src/main.rs",
        &SERVICE.replace(
            "fn main() {",
            "fn main() {\n    let _ = std::panic::catch_unwind(|| panic!(\"caught before the bind\"));",
        ),
    );
    let port = free_port();
    known_address(&dir, port);
    let out = dev(&dir, &["--background", "--ready-timeout", "20"], port).run();
    assert_eq!(out.code(), 0, "{}", out.dump());
    assert!(answers(port));
    let v = status(&dir, port);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
}

/// A runner killed with SIGKILL (or a reboot) leaves `.giong/dev.json`
/// behind. Its pid can belong to any other process of this user later; giong
/// must not report it as giong dev, refuse to start because of it, or signal
/// it on `stop`.
/// The start time the way giong dev records it (Linux: field 22 of
/// /proc/<pid>/stat; elsewhere `ps -o lstart=`).
#[cfg(unix)]
fn started(pid: u32) -> Option<String> {
    if cfg!(target_os = "linux") {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &stat[stat.rfind(')')? + 1..];
        return rest.split_whitespace().nth(19).map(String::from);
    }
    let out = Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|t| !t.is_empty())
}

#[cfg(unix)]
#[test]
fn a_stale_state_file_never_touches_a_process_that_reused_the_pid() {
    if !has_command("dev") {
        return;
    }
    let spawn =
        || -> Child { start_program(Command::new("sleep").arg("300").stdin(Stdio::null())) };
    struct Reap(Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let (a, b) = (Reap(spawn()), Reap(spawn()));
    let (pa, pb) = (a.0.id(), b.0.id());
    // First as an old giong wrote it (no start times), then with the start
    // times of the two sleeps, so only the program and parent checks stand
    // between `stop` and them.
    for with_times in [false, true] {
        let dir = project("devctl-stale");
        let (ta, tb) = if with_times {
            (started(pa), started(pb))
        } else {
            (None, None)
        };
        // As a runner that was building writes it: the shortest wait in `stop`.
        let exe = std::fs::canonicalize("/bin/sleep").unwrap_or_else(|_| "/bin/sleep".into());
        dir.write(
            ".giong/dev.json",
            &giong_json::json!({
                "pid": pa, "service_pid": pb, "background": true, "exe": exe.display().to_string(),
                "pid_started": ta, "service_started": tb,
                "started_at": 1_700_000_000_000u64, "addresses": ["127.0.0.1:1"],
                "build": {"state": "building"}
            })
            .to_string(),
        );
        std::fs::create_dir_all(dir.join("home/run")).unwrap();
        std::fs::write(
            dir.join(format!("home/run/{pa}.json")),
            giong_json::json!({"pid": pa, "root": dir.path().display().to_string(),
                               "started_at": 1_700_000_000_000u64})
            .to_string(),
        )
        .unwrap();

        let out = dev(&dir, &["status"], 0).run();
        let v = out.report("dev");
        assert_eq!(
            v["data"]["running"],
            false,
            "a `sleep` that got the pid is reported as giong dev (start times: {with_times}): {}",
            out.dump()
        );
        for words in [&["stop"][..], &["stop", "--all"]] {
            let out = dev(&dir, words, 0).timeout(Duration::from_secs(90)).run();
            out.report("dev");
            for p in [pa, pb] {
                assert!(
                    alive(p),
                    "`giong dev {words:?}` signalled pid {p}, a sleep that reused the pid \
                     (start times: {with_times})"
                );
            }
        }
    }
    drop((a, b));
}

/// What the service answers, made from SERVICE with another body.
fn service_saying(body: &str) -> String {
    assert_eq!(body.len(), 10, "SERVICE sends a Content-Length of 10");
    SERVICE.replace("dev-ctl-ok", body)
}

/// The body the service on `port` answers, if it answers.
fn body_of(port: u16) -> Option<String> {
    let mut s =
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(500))
            .ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out.split_once("\r\n\r\n").map(|(_, b)| b.to_string())
}

/// `giong dev wait` with no runner is a coded failure that says to start one.
#[test]
fn wait_without_a_runner_says_to_start_one() {
    if !has_command("dev") || !toolchain("wait_without_a_runner_says_to_start_one") {
        return;
    }
    let dir = project("devctl-wait-idle");
    let out = dev(&dir, &["wait"], 0).run();
    let v = out.report("dev");
    out.expect_code(2);
    assert_eq!(v["error"]["code"], "GIONG-E5057", "{}", out.dump());
    assert!(
        v["error"]["fix"]
            .as_str()
            .unwrap_or("")
            .contains("giong dev --background"),
        "{}",
        out.dump()
    );
    // Nothing was asked of a runner that is not there.
    assert!(!dir.join(".giong/wait").exists());
}

/// The loop an agent runs: save, `giong dev wait`, send a request. Right
/// after the save, with no pause, `wait` returns only once the build of the
/// saved files serves, so the request gets the new answer, never the old
/// one; a save that does not compile comes back as the compiler's error
/// (exit 1); one that builds the same binary returns as soon as that is
/// known.
#[test]
fn wait_returns_once_the_saved_files_serve_or_fail() {
    if !has_command("dev") || !toolchain("wait_returns_once_the_saved_files_serve_or_fail") {
        return;
    }
    let dir = project("devctl-wait");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    dev(&dir, &["--background"], port).run().expect_code(0);
    wait_for("the service to answer", Duration::from_secs(240), || {
        answers(port)
    });
    // Nothing changed: it answers at once.
    let out = dev(&dir, &["wait"], port).run();
    let v = out.report("dev");
    out.expect_code(0);
    assert_eq!(v["data"]["state"], "serving", "{}", out.dump());
    assert!(v["data"]["waited_ms"].is_u64(), "{}", out.dump());

    for (round, body) in ["dev-wait-1", "dev-wait-2", "dev-wait-3"]
        .into_iter()
        .enumerate()
    {
        dir.write("src/main.rs", &service_saying(body));
        let out = dev(&dir, &["wait"], port).run();
        let v = out.report("dev");
        out.expect_code(0);
        assert_eq!(v["data"]["state"], "serving", "{}", out.dump());
        assert_eq!(
            body_of(port).as_deref(),
            Some(body),
            "round {round}: the request right after wait got another answer: {}",
            out.dump()
        );
    }

    // A save that does not compile: the compiler's error, coded.
    dir.write("src/main.rs", "fn main() { let x: u32 = \"no\"; }\n");
    let out = dev(&dir, &["wait"], port).run();
    let v = out.report("dev");
    assert_eq!(out.code(), 1, "{}", out.dump());
    assert_eq!(v["data"]["state"], "failed", "{}", out.dump());
    assert_eq!(v["findings"][0]["code"], "GIONG-E5009", "{}", out.dump());
    // A command that asks the service says that giong dev runs and why it has
    // none to ask, not that giong dev has to be started.
    let routes_say = |why: &str| {
        let out = giong(["routes", "--json"])
            .dir(dir.path())
            .env("GIONG_HOME", dir.join("home"))
            .env_remove("GIONG_MCP")
            .run();
        let v = out.report("routes");
        assert_eq!(out.code(), 2, "{}", out.dump());
        assert_eq!(v["error"]["code"], "GIONG-E5057", "{}", out.dump());
        let message = v["error"]["message"].as_str().unwrap_or("");
        assert!(
            message.contains("giong dev runs here") && message.contains(why),
            "{}",
            out.dump()
        );
    };
    routes_say("the build failed");

    // Fixed: it serves again.
    dir.write("src/main.rs", &service_saying("dev-wait-4"));
    dev(&dir, &["wait"], port).run().expect_code(0);
    assert_eq!(body_of(port).as_deref(), Some("dev-wait-4"));

    // The same binary: the build that serves is kept, and wait says so.
    dir.write("README.md", "# devctl\n");
    let out = dev(&dir, &["wait"], port).run();
    out.expect_code(0);
    assert_eq!(out.report("dev")["data"]["state"], "serving");
    assert_eq!(body_of(port).as_deref(), Some("dev-wait-4"));

    // As .env.example offers it: the service then has no socket of giong dev.
    dir.write(".env", "GIONG_MCP=127.0.0.1:7777\n");
    let out = dev(&dir, &["wait"], port).run();
    out.expect_code(0);
    assert_eq!(out.report("dev")["data"]["state"], "serving");
    routes_say("GIONG_MCP is set for its service");
}

/// A service that takes giong dev's sockets as giong does (the protocol is in
/// the runtime's `src/net/inherit.rs`) and then goes on for two minutes after
/// it was asked to end: a request or a stream that a client keeps open.
#[cfg(unix)]
const HOLDS_A_REQUEST: &str = r#"use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
extern "C" {
    fn signal(signal: i32, handler: usize) -> usize;
}
static STOPPING: AtomicBool = AtomicBool::new(false);
fn main() {
    let ignore = 1;
    unsafe { signal(15, ignore) };
    let fd = |key: &str| -> i32 {
        let v = std::env::var(key).unwrap();
        v.split('=').next().unwrap().parse().unwrap()
    };
    let l = unsafe { std::net::TcpListener::from_raw_fd(fd("GIONG_DEV_LISTEN")) };
    let mut ready = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd("GIONG_DEV_READY")) };
    l.set_nonblocking(true).unwrap();
    ready.write_all(b"\n").unwrap();
    std::thread::spawn(move || {
        let mut byte = [0u8];
        if ready.read(&mut byte).unwrap_or(0) == 1 {
            STOPPING.store(true, Ordering::SeqCst);
            let _ = ready.write_all(b"d");
            std::thread::sleep(Duration::from_secs(120));
        }
    });
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(Duration::from_millis(5));
        if STOPPING.load(Ordering::SeqCst) {
            continue;
        }
        let Ok((mut s, _)) = l.accept() else { continue };
        let _ = s.set_nonblocking(false);
        let _ = s.read(&mut [0u8; 1024]);
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\ndev-ctl-ok");
    }
}
"#;

/// A project with a giong that takes sockets.
fn project_with_giong(tag: &str) -> TempDir {
    let dir = TempDir::new(tag);
    new_package(
        &dir,
        "devctl",
        "\n[dependencies]\ngiong = { path = \"fakegiong\" }\n",
    );
    dir.write(
        "fakegiong/Cargo.toml",
        "[package]\nname = \"giong\"\nversion = \"1.6.0\"\nedition = \"2021\"\n",
    );
    dir.write("fakegiong/src/lib.rs", "");
    std::fs::create_dir_all(dir.join("home")).unwrap();
    dir
}

/// A save that does not compile is told at once, though the build that served
/// still finishes a request: `giong dev wait` used to stall for as long as
/// that request, up to `--grace`, and `giong dev status` said `building`.
#[cfg(unix)]
#[test]
fn a_failed_build_is_told_while_the_old_one_still_finishes_a_request() {
    if !has_command("dev")
        || !toolchain("a_failed_build_is_told_while_the_old_one_still_finishes_a_request")
    {
        return;
    }
    let dir = takes_sockets("devctl-open-request", HOLDS_A_REQUEST);
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    dev(&dir, &["--background", "--grace", "600"], port)
        .run()
        .expect_code(0);
    assert!(answers(port));
    let old = status(&dir, port)["data"]["service_pid"].as_u64().unwrap() as u32;

    dir.write(
        "src/main.rs",
        &format!("{HOLDS_A_REQUEST}\nconst BROKEN: u32 = \"no\";\n"),
    );
    let out = dev(&dir, &["wait"], port).run();
    let v = out.report("dev");
    assert!(alive(old), "the old build had ended: {}", out.dump());
    assert_eq!(out.code(), 1, "{}", out.dump());
    assert_eq!(v["findings"][0]["code"], "GIONG-E5009", "{}", out.dump());

    // Only Linux closes a port that another process still holds: there a
    // client is refused at once.
    if cfg!(target_os = "linux") {
        let client = TcpStream::connect(("127.0.0.1", port));
        assert_eq!(
            client.map_err(|e| e.kind()).err(),
            Some(std::io::ErrorKind::ConnectionRefused)
        );
    }
    // A second save that does not compile lets the old build finish too.
    dir.write(
        "src/main.rs",
        &format!("{HOLDS_A_REQUEST}\nconst BROKEN: u32 = \"not yet\";\n"),
    );
    dev(&dir, &["wait"], port).run().expect_code(1);
    assert!(alive(old), "the old build was ended by the second save");
    // The next good one serves, without waiting for the old one.
    dir.write("src/main.rs", HOLDS_A_REQUEST);
    dev(&dir, &["wait"], port).run().expect_code(0);
    assert!(alive(old), "the old build had ended");
    assert!(answers(port));
    // Neither ends before its requests do, and `giong dev stop` would wait.
    let new = status(&dir, port)["data"]["service_pid"].clone();
    let _ = Command::new("kill")
        .args(["-KILL", &old.to_string(), &new.to_string()])
        .status();
}

/// A project whose `service` takes giong dev's sockets, as [`HOLDS_A_REQUEST`]
/// does: for giong dev it is built on giong.
#[cfg(unix)]
fn takes_sockets(tag: &str, service: &str) -> TempDir {
    let dir = project_with_giong(tag);
    dir.write("src/main.rs", service);
    dir
}

/// A build that hangs before it binds its address is not waited for once the
/// next save is there, or `giong dev stop` asked: both used to wait for all of
/// `--ready-timeout`. The third save in a row that hangs is no different.
#[test]
fn a_start_that_hangs_ends_at_the_next_save_and_at_a_stop() {
    let test = "a_start_that_hangs_ends_at_the_next_save_and_at_a_stop";
    if !has_command("dev") || !toolchain(test) {
        return;
    }
    // Without giong dev's sockets, and with them.
    hangs_and_is_mended(&project("devctl-hangs"), SERVICE);
    #[cfg(unix)]
    hangs_and_is_mended(
        &takes_sockets("devctl-hangs-shared", HOLDS_A_REQUEST),
        HOLDS_A_REQUEST,
    );
}

fn hangs_and_is_mended(dir: &TempDir, service: &str) {
    let _stop = StopOnDrop(dir);
    let port = free_port();
    known_address(dir, port);
    let start = ["--background", "--grace", "0", "--ready-timeout", "600"];
    dev(dir, &start, port).run().expect_code(0);
    let hang = |seconds: u32| {
        let sleep = format!("std::thread::sleep(std::time::Duration::from_secs({seconds}));");
        let built = events(dir, "built");
        dir.write("src/main.rs", &format!("fn main() {{ {sleep} }}\n"));
        wait_for("the build that hangs", Duration::from_secs(240), || {
            events(dir, "built") > built && status(dir, port)["data"]["state"] == "starting"
        });
    };
    hang(500);
    hang(502);
    hang(503);
    dir.write("src/main.rs", service);
    dev(dir, &["wait", "--timeout", "60"], port)
        .run()
        .expect_code(0);
    assert!(answers(port));

    hang(501);
    dev(dir, &["stop"], port).run().expect_code(0);
    assert_eq!(
        events(dir, "stopping"),
        1,
        "the runner had to be ended by a signal"
    );
}

/// A build that has bound its address takes requests, though it is not called
/// ready for a moment more: a save in that moment used to end it half a second
/// later, with the requests it had. The services here save a file themselves
/// then, at their first start.
#[test]
fn a_save_does_not_end_a_start_that_has_bound() {
    let test = "a_save_does_not_end_a_start_that_has_bound";
    if !has_command("dev") || !toolchain(test) {
        return;
    }
    // Binds past the second in which no save ends a start.
    let slow = r#"let first = !std::path::Path::new("saved.txt").exists();
    if first { std::thread::sleep(std::time::Duration::from_millis(1200)); }"#;
    let save = r#"std::fs::write("saved.txt", "").unwrap();"#;

    // The first connection is giong dev's, which looks whether it accepts.
    let binds = "println!(\"dev-ctl service listening on {port}\");";
    let service = SERVICE
        .replacen("let port", &format!("{slow}\n    let port"), 1)
        .replacen(
            binds,
            &format!("if first {{ let _ = l.accept(); {save} }}"),
            1,
        );
    let dir = project("devctl-bound-save");
    dir.write("src/main.rs", &service);
    saves_once_bound(&dir);

    #[cfg(unix)]
    {
        let binds = "ready.write_all(b\"\\n\").unwrap();";
        let nap = "std::thread::sleep(Duration::from_millis(50));";
        let service = HOLDS_A_REQUEST.replacen(
            binds,
            &format!("{slow}\n    {binds}\n    if first {{ {nap} {save} }}"),
            1,
        );
        saves_once_bound(&takes_sockets("devctl-bound-save-shared", &service));
    }
}

fn saves_once_bound(dir: &TempDir) {
    let _stop = StopOnDrop(dir);
    let port = free_port();
    known_address(dir, port);
    dev(dir, &["--background", "--grace", "0"], port)
        .run()
        .expect_code(0);
    wait_for("the save", Duration::from_secs(60), || {
        dir.join("saved.txt").exists()
    });
    dev(dir, &["wait"], port).run().expect_code(0);
    // The start that saved it, and the one for that save.
    assert_eq!(events(dir, "ready"), 2);
}

/// A program the service started before it bound its address inherits the
/// listening socket: `giong dev stop` left the port open with nobody to
/// answer there, and the next `giong dev` was refused it.
#[cfg(target_os = "linux")]
#[test]
fn a_stop_closes_the_port_though_a_child_of_the_service_holds_it() {
    let test = "a_stop_closes_the_port_though_a_child_of_the_service_holds_it";
    if !has_command("dev") || !toolchain(test) {
        return;
    }
    let main = "fn main() {";
    let child = r#"
    let child = std::process::Command::new("sleep").arg("300").spawn().unwrap();
    std::fs::write("target/child", child.id().to_string()).unwrap();"#;
    let service = HOLDS_A_REQUEST.replacen(main, &format!("{main}{child}"), 1);
    let dir = takes_sockets("devctl-child", &service);
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    dev(&dir, &["--background", "--grace", "0"], port)
        .run()
        .expect_code(0);
    assert!(answers(port));
    let child = std::fs::read_to_string(dir.join("target/child")).unwrap();
    dev(&dir, &["stop"], port).run().expect_code(0);
    let runs = alive(child.parse().unwrap());
    let client = TcpStream::connect(("127.0.0.1", port));
    let _ = Command::new("kill").args(["-KILL", &child]).status();
    assert!(runs, "the child of the service had ended");
    assert_eq!(
        client.map_err(|e| e.kind()).err(),
        Some(std::io::ErrorKind::ConnectionRefused)
    );
}

/// A service may write a line without an end (a dump, a body it logs): the
/// log has all of it, and the runner, its state file and what it answers have
/// the start of it.
#[test]
fn a_line_of_many_megabytes_goes_to_the_log_only() {
    if !has_command("dev") || !toolchain("a_line_of_many_megabytes_goes_to_the_log_only") {
        return;
    }
    let dir = project("devctl-long-line");
    let line = "eprint!(\"{}\", \"x\".repeat(5 << 20)); eprintln!(\" its end\");";
    dir.write(
        "src/main.rs",
        &format!("fn main() {{ {line} std::process::exit(3); }}\n"),
    );
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    let out = dev(&dir, &["--background"], port).run();
    assert_eq!(out.code(), 1);
    wait_failed(&dir, port, "start");
    let state = dir.read(".giong/dev.json");
    assert!(state.contains("xxxx"), "the start of the line is missing");
    assert!(state.len() < 100_000, "dev.json has {} bytes", state.len());
    let log = dir.read(".giong/dev.log");
    assert_eq!(
        log.lines().map(str::len).collect::<Vec<_>>(),
        [(5 << 20) + 8]
    );
}

/// `SIGTERM` to the runner alone, as an editor or a script that started it
/// sends: the service ends with it. Nobody told it, unless it was one built
/// with giong on Linux, and it kept the port.
#[cfg(unix)]
#[test]
fn a_runner_told_to_end_takes_its_service_along() {
    if !has_command("dev") || !toolchain("a_runner_told_to_end_takes_its_service_along") {
        return;
    }
    let dir = project("devctl-sigterm");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    dev(&dir, &["--background"], port).run().expect_code(0);
    let v = status(&dir, port);
    let pid = |key: &str| v["data"][key].as_u64().unwrap() as u32;
    let (runner, service) = (pid("pid"), pid("service_pid"));
    let told = Command::new("kill").arg(runner.to_string()).status();
    assert!(told.unwrap().success());
    wait_for("both to end", Duration::from_secs(30), || {
        !alive(runner) && !alive(service)
    });
    assert!(!answers(port));
}

/// The time of `event` number `n` (from 0) in the runner's log, in unix ms.
#[cfg(unix)]
fn event_time(dir: &TempDir, event: &str, n: usize) -> u64 {
    std::fs::read_to_string(dir.join(".giong/runner.log"))
        .unwrap()
        .lines()
        .filter_map(|l| giong_json::parse(l).ok())
        .filter(|v| v["event"] == event)
        .nth(n)
        .and_then(|v| v["time"].as_u64())
        .unwrap_or_else(|| panic!("no {event} number {n}"))
}

/// A build whose listener says that it is asked for connections has started:
/// `giong dev` used to look on for 200 ms more, at every save.
#[cfg(unix)]
#[test]
fn a_build_that_says_it_accepts_has_started() {
    if !has_command("dev") || !toolchain("a_build_that_says_it_accepts_has_started") {
        return;
    }
    let dir = project_with_giong("devctl-accepts");
    let bound = "ready.write_all(b\"\\n\").unwrap();";
    assert!(HOLDS_A_REQUEST.contains(bound));
    let service = HOLDS_A_REQUEST.replace(
        bound,
        "let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis();
    std::fs::write(\"target/bound\", now.to_string()).unwrap();
    ready.write_all(b\"\\na\").unwrap();",
    );
    dir.write("src/main.rs", &service);
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    dev(&dir, &["--background", "--grace", "0"], port)
        .run()
        .expect_code(0);
    // The best of a few: a busy machine makes any one of them late, and none
    // of them could be under 200 ms.
    let mut waited = Vec::new();
    for round in 0..6 {
        if round > 0 {
            // Another binary: one that is the same is not started.
            let main = "fn main() {";
            let next = service.replacen(main, &format!("{main} println!(\"round {round}\");"), 1);
            dir.write("src/main.rs", &next);
            dev(&dir, &["wait"], port).run().expect_code(0);
        }
        let bound: u64 = std::fs::read_to_string(dir.join("target/bound"))
            .unwrap()
            .parse()
            .unwrap();
        waited.push(event_time(&dir, "ready", round).saturating_sub(bound));
        if waited[round] < 150 {
            return;
        }
    }
    panic!("ready came {waited:?} ms after each build said that it accepts");
}

/// A build that binds and then dies has not started, and is never `ready`.
/// The first one's listener does not say that it is asked for connections,
/// as with an older giong. The second has two and only one of them says so:
/// the other one's worker failed before it accepted.
#[cfg(unix)]
#[test]
fn a_build_that_dies_before_all_its_listeners_accept_has_not_started() {
    let name = "a_build_that_dies_before_all_its_listeners_accept_has_not_started";
    if !has_command("dev") || !toolchain(name) {
        return;
    }
    for (tag, signs) in [
        ("devctl-dies-bound", "\\n"),
        ("devctl-dies-half", "\\n\\na"),
    ] {
        let dir = project_with_giong(tag);
        let _stop = StopOnDrop(&dir);
        let port = free_port();
        known_address(&dir, port);
        // One of a few: on a slow machine a build is still there after the
        // 200 ms, and it counts as started then, rightly. So each one dies
        // sooner than the one before, but not within the 30 ms that a build
        // has whose listeners all accept.
        let mut late = Vec::new();
        let caught = (0..6).any(|round| {
            let lives = [100, 90, 80, 70, 60, 60][round];
            dir.write(
                "src/main.rs",
                &format!(
                    r#"use std::io::Write;
use std::os::fd::FromRawFd;
fn main() {{
    println!("round {round}");
    let fd = std::env::var("GIONG_DEV_READY").unwrap();
    let fd = fd.split('=').next().unwrap().parse().unwrap();
    let mut ready = unsafe {{ std::os::unix::net::UnixStream::from_raw_fd(fd) }};
    ready.write_all(b"{signs}").unwrap();
    std::thread::sleep(std::time::Duration::from_millis({lives}));
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis();
    std::fs::write("target/died", now.to_string()).unwrap();
    std::process::exit(3);
}}
"#
                ),
            );
            let words = if round == 0 { "--background" } else { "wait" };
            dev(&dir, &[words], port).run();
            let mut v = giong_json::Value::Null;
            wait_for("the build to have died", Duration::from_secs(60), || {
                v = status(&dir, port);
                v["data"]["state"] == "failed"
            });
            let caught = v["data"]["failure"]["stage"] == "start";
            // Every one before it was ready, and died after that.
            let ready = round + usize::from(!caught);
            assert_eq!(events(&dir, "ready"), ready, "{tag}: {v:#}");
            if !caught {
                let died = std::fs::read_to_string(dir.join("target/died")).unwrap();
                let died: i64 = died.parse().unwrap();
                late.push(event_time(&dir, "ready", round) as i64 - died);
            }
            caught
        });
        assert!(
            caught,
            "{tag}: every build was ready before it died, {late:?} ms after its last word"
        );
    }
}

/// `giong dev stop` ends the wait for a save at once: the runner used to see
/// it when that wait of 250 ms was over.
#[cfg(unix)]
#[test]
fn a_stop_ends_the_wait_for_a_save() {
    if !has_command("dev") || !toolchain("a_stop_ends_the_wait_for_a_save") {
        return;
    }
    let dir = project("devctl-stop-seen");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    // The best of a few: a busy machine makes any one of them late. None could
    // be this soon without: the runner has just begun a wait when it has
    // answered `giong dev wait`.
    let mut seen = Vec::new();
    for _ in 0..6 {
        dev(&dir, &["--background"], port).run().expect_code(0);
        let pid = status(&dir, port)["data"]["pid"].as_u64().unwrap() as u32;
        dev(&dir, &["wait"], port).run().expect_code(0);
        let asked = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64;
        dir.write(".giong/stop", "");
        wait_for("the runner to end", Duration::from_secs(60), || !alive(pid));
        seen.push(event_time(&dir, "stopping", 0).saturating_sub(asked));
        if seen[seen.len() - 1] < 100 {
            return;
        }
    }
    panic!("the runner saw giong dev stop after {seen:?} ms");
}

/// A runner ends at once at Ctrl-C or a signal of its own, its service a
/// moment later, or never when nobody told it. Started again right away,
/// `giong dev` was refused its port by the service it had just stopped.
#[cfg(unix)]
#[test]
fn a_new_runner_waits_for_the_service_of_the_one_before() {
    if !has_command("dev") || !toolchain("a_new_runner_waits_for_the_service_of_the_one_before") {
        return;
    }
    let dir = project("devctl-left-over");
    // It would end at a line that no runner reads any more.
    let served = "println!(\"dev-ctl served a request\");";
    assert!(SERVICE.contains(served));
    dir.write("src/main.rs", &SERVICE.replace(served, ""));
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    let start = || {
        dev(&dir, &["--background"], port).run().expect_code(0);
    };
    let pids = || {
        let v = status(&dir, port);
        let pid = |key: &str| v["data"][key].as_u64().unwrap() as u32;
        (pid("pid"), pid("service_pid"))
    };
    start();
    let (runner, service) = pids();
    let killed = Command::new("kill")
        .args(["-KILL", &runner.to_string()])
        .status();
    assert!(killed.unwrap().success());
    wait_for("the runner to end", Duration::from_secs(10), || {
        !alive(runner)
    });
    // No giong service: nothing told it that its runner died.
    assert!(alive(service));
    start();
    assert!(
        !alive(service),
        "the service of the first runner still runs"
    );
    assert!(answers(port));

    // A pid that is another program's by now is let be.
    dev(&dir, &["stop"], port).run().expect_code(0);
    let mut other = start_program(Command::new("sleep").arg("300"));
    let sleep = std::fs::canonicalize("/bin/sleep").unwrap_or_else(|_| "/bin/sleep".into());
    for exe in [sleep, dir.join("target/debug/devctl")] {
        dir.write(
            ".giong/dev.json",
            &giong_json::json!({
                "pid": runner, "pid_started": "1", "exe": exe.display().to_string(),
                "service_pid": other.id(), "service_started": started(other.id()),
            })
            .to_string(),
        );
        start();
        dev(&dir, &["stop"], port).run().expect_code(0);
        assert!(
            other.try_wait().unwrap().is_none(),
            "giong dev ended a program that is not its service ({})",
            exe.display()
        );
    }
    let _ = other.kill();
    let _ = other.wait();
}

/// The same for a build that was stopped before its runner ended, because the
/// next one failed, and is still at a request: off Linux it holds the port.
#[cfg(unix)]
#[test]
fn a_new_runner_waits_for_a_build_stopped_before_the_last_one_ended() {
    if !has_command("dev")
        || !toolchain("a_new_runner_waits_for_a_build_stopped_before_the_last_one_ended")
    {
        return;
    }
    let dir = takes_sockets("devctl-left-stopped", HOLDS_A_REQUEST);
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    let start = || {
        dev(&dir, &["--background", "--grace", "1"], port)
            .run()
            .expect_code(0);
    };
    dev(&dir, &["--background", "--grace", "600"], port)
        .run()
        .expect_code(0);
    let v = status(&dir, port);
    let pid = |key: &str| v["data"][key].as_u64().unwrap() as u32;
    let (runner, old) = (pid("pid"), pid("service_pid"));
    dir.write("src/main.rs", "fn main() { let x: u32 = \"no\"; }\n");
    dev(&dir, &["wait"], port).run().expect_code(1);
    let killed = Command::new("kill")
        .args(["-KILL", &runner.to_string()])
        .status();
    assert!(killed.unwrap().success());
    wait_for("the runner to end", Duration::from_secs(10), || {
        !alive(runner)
    });
    assert!(alive(old), "it ignores SIGTERM");
    dir.write("src/main.rs", HOLDS_A_REQUEST);
    start();
    assert!(!alive(old), "the stopped build still runs");
    assert!(answers(port));
}

/// `giong dev status` reads `dev.json`, then looks at the processes it names.
/// A service that ended in between, for the next build or by itself, was one
/// that "has stopped", without a reason, though the runner had written
/// `building` by then, or was about to write why (#1220).
#[cfg(unix)]
#[test]
fn status_never_takes_a_service_that_just_ended_for_one_that_has_stopped() {
    let name = "status_never_takes_a_service_that_just_ended_for_one_that_has_stopped";
    if !has_command("dev") || !toolchain(name) {
        return;
    }
    let dir = project("devctl-just-ended");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    dev(&dir, &["--background"], port).run().expect_code(0);
    let signal = |name: &str, pid: u64| {
        let sent = Command::new("kill").args([name, &pid.to_string()]).status();
        assert!(sent.unwrap().success());
    };
    // What status says when the service ends while the runner cannot run, and
    // `then` happens a moment after status began.
    let ends_unseen = |then: &dyn Fn(u64)| {
        let v = status(&dir, port);
        let pid = |key: &str| v["data"][key].as_u64().unwrap();
        let (runner, service) = (pid("pid"), pid("service_pid"));
        signal("-STOP", runner);
        signal("-KILL", service);
        wait_for("the service to end", Duration::from_secs(10), || {
            !alive(service as u32)
        });
        let told = std::thread::scope(|s| {
            let told = s.spawn(|| status(&dir, port));
            std::thread::sleep(Duration::from_millis(300));
            then(runner);
            told.join().unwrap()
        });
        signal("-CONT", runner);
        told
    };

    // The runner sees it, and says why nothing serves.
    let v = ends_unseen(&|runner| signal("-CONT", runner));
    assert_eq!(v["data"]["state"], "failed", "{v:#}");
    assert_eq!(v["data"]["failure"]["stage"], "exited", "{v:#}");
    dir.write("src/main.rs", &service_saying("dev-again1"));
    dev(&dir, &["wait"], port).run().expect_code(0);

    // It was ended for the next build.
    let state = dir.join(".giong/dev.json");
    let v = ends_unseen(&|_| {
        let doc = std::fs::read_to_string(&state).unwrap();
        let mut doc = giong_json::parse(&doc).unwrap();
        doc["build"]["state"] = giong_json::json!("building");
        std::fs::write(dir.join(".giong/next"), doc.to_string()).unwrap();
        std::fs::rename(dir.join(".giong/next"), &state).unwrap();
    });
    assert_eq!(v["data"]["state"], "building", "{v:#}");
    assert_eq!(v["ok"], true, "{v:#}");
}

/// A build script that takes a minute when `target/slow` is there, and says
/// which process it is.
const SLOW_BUILD: &str = r#"fn main() {
    println!("cargo::rerun-if-changed=src/main.rs");
    if std::fs::remove_file("target/slow").is_ok() {
        std::fs::write("target/pid", std::process::id().to_string()).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}
"#;

/// A save while the build of the save before it still runs: that build is
/// stopped, with all it started, and the newest files are built at once.
/// `giong dev stop` ends a build the same way.
#[test]
fn a_newer_save_ends_the_build_of_the_older_one() {
    if !has_command("dev") || !toolchain("a_newer_save_ends_the_build_of_the_older_one") {
        return;
    }
    let dir = project("devctl-newer-save");
    dir.write("build.rs", SLOW_BUILD);
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    dev(&dir, &["--background"], port).run().expect_code(0);
    wait_serving(&dir, port);
    assert_eq!(events(&dir, "built"), 1);

    // Gives the pid of the build script that takes a minute.
    let slow_build = |body: &str| {
        let marker = dir.join("target/pid");
        let _ = std::fs::remove_file(&marker);
        dir.write("target/slow", "");
        dir.write("src/main.rs", &service_saying(body));
        let mut script = None;
        wait_for("the slow build", Duration::from_secs(240), || {
            script = std::fs::read_to_string(&marker)
                .ok()
                .and_then(|p| p.parse::<u32>().ok());
            script.is_some()
        });
        script.unwrap()
    };
    let script = slow_build("dev-older-");
    dir.write("src/main.rs", &service_saying("dev-newer-"));
    dev(&dir, &["wait"], port).run().expect_code(0);
    assert_eq!(body_of(port).as_deref(), Some("dev-newer-"));
    let log = std::fs::read_to_string(dir.join(".giong/runner.log")).unwrap_or_default();
    assert_eq!(events(&dir, "built"), 2, "the older save was built: {log}");
    #[cfg(unix)]
    assert!(!alive(script), "its build script still runs");

    let last = slow_build("dev-last--");
    dev(&dir, &["stop"], port).run().expect_code(0);
    assert_eq!(
        events(&dir, "stopping"),
        1,
        "the runner had to be ended by a signal"
    );
    // The runner waits for the cargo that started it. It sleeps for a minute.
    #[cfg(unix)]
    wait_for("the build script to end", Duration::from_secs(30), || {
        !alive(last)
    });
    let _ = (script, last); // Windows has no `alive` here
}

/// `giong dev stop` ends the first build of a project as well, which no save
/// ends: at once, with cargo and the build script that does not come to an
/// end, so that the next cargo finds the build directory free.
#[test]
fn a_stop_ends_the_first_build_with_all_it_started() {
    if !has_command("dev") || !toolchain("a_stop_ends_the_first_build_with_all_it_started") {
        return;
    }
    for words in [&["--background"][..], &[]] {
        let dir = project("devctl-stop-first");
        dir.write("build.rs", SLOW_BUILD);
        dir.write("target/slow", "");
        let _stop = StopOnDrop(&dir);
        let port = free_port();
        known_address(&dir, port);
        let run = dev(&dir, words, port);
        let runner = std::thread::spawn(move || run.run());
        let mut script = None;
        wait_for("the build script", Duration::from_secs(240), || {
            let pid = std::fs::read_to_string(dir.join("target/pid")).ok();
            script = pid.and_then(|p| p.parse::<u32>().ok());
            script.is_some()
        });
        dev(&dir, &["stop"], port).run().expect_code(0);
        let out = runner.join().unwrap();
        // Not by a signal.
        if words.is_empty() {
            out.expect_code(0);
            assert!(!out.dump().contains("watching "), "{}", out.dump());
        } else {
            assert_eq!(events(&dir, "stopping"), 1, "{}", out.dump());
            assert_eq!(events(&dir, "watching"), 0, "{}", out.dump());
            // It did not come to run, and the cause is said.
            out.expect_code(1);
            let why = "stopped before its service ran: giong dev stop asked to stop";
            assert!(out.dump().contains(why), "{}", out.dump());
        }
        #[cfg(unix)]
        wait_for("the build script to end", Duration::from_secs(30), || {
            !alive(script.unwrap())
        });
        let start = Instant::now();
        let next = as_from_a_shell(&mut Command::new("cargo"))
            .args(["build", "--quiet"])
            .current_dir(dir.path())
            .status();
        assert!(next.unwrap().success());
        assert!(start.elapsed() < Duration::from_secs(45), "{words:?}");
    }
}

/// Saves at the moments that matter, made by a cargo that stands in for the
/// real one: `during` is run before the build and `after` once the program
/// is linked and before cargo says so, each once, and `log` has a line for the
/// start of each build and one for the end of each that was not given up
/// before that. `after` comes last: the runner may see that save before this
/// cargo has ended. A save is one rename: the runner ends a build with all that
/// it started, a `cp` too that has emptied the file and not yet written it.
#[cfg(unix)]
#[test]
fn what_is_saved_while_a_build_runs_is_in_the_one_that_serves() {
    if !has_command("dev")
        || !toolchain("what_is_saved_while_a_build_runs_is_in_the_one_that_serves")
    {
        return;
    }
    let dir = project("devctl-saved-during");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    let real = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let steps = TempDir::new("devctl-saved-during-steps");
    let fake = fake_tool(
        &steps.join("bin"),
        "cargo",
        r#"[ "$1" = build ] || exec "$REAL_CARGO" "$@"
step() { [ -e "$STEPS/$1" ] && mv "$STEPS/$1" "$STEPS/ran" && . "$STEPS/ran"; }
save() { cp "$STEPS/next" "$STEPS/now" && mv "$STEPS/now" "$1"; }
echo start >> "$STEPS/log"
step during
out=$("$REAL_CARGO" "$@")
code=$?
echo end >> "$STEPS/log"
step after
printf '%s\n' "$out"
exit $code"#,
        "",
    );
    let run = |words: &[&str]| {
        dev(&dir, words, port)
            .env("CARGO", &fake)
            .env("REAL_CARGO", &real)
            .env("STEPS", steps.path())
            .timeout(Duration::from_secs(120))
            .run()
    };
    let builds = || {
        let log = std::fs::read_to_string(steps.join("log")).unwrap_or_default();
        let _ = std::fs::remove_file(steps.join("log"));
        log.lines().collect::<Vec<_>>().join(" ")
    };
    run(&["--background"]).expect_code(0);
    assert_eq!(builds(), "start end");
    let built = events(&dir, "built");

    // The program is linked when the save comes, and never started.
    steps.write("next", &service_saying("dev-saved2"));
    steps.write("after", "save src/main.rs");
    dir.write("src/main.rs", &service_saying("dev-saved1"));
    run(&["wait"]).expect_code(0);
    assert_eq!(body_of(port).as_deref(), Some("dev-saved2"));
    assert_eq!(builds(), "start end start end");
    assert_eq!(events(&dir, "built"), built + 1, "the older save served");

    // `.env` alone needs no build, but this one was given up for it.
    steps.write("next", "SAID=1\n");
    steps.write("during", "save .env; sleep 60");
    dir.write("src/main.rs", &service_saying("dev-saved3"));
    run(&["wait"]).expect_code(0);
    assert_eq!(body_of(port).as_deref(), Some("dev-saved3"));
    assert_eq!(builds(), "start start end");

    // A build that may be one of the dependencies' is left to end: given up,
    // it would start over.
    let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap();
    steps.write("next", &service_saying("dev-saved4"));
    let during = "save src/main.rs; sleep 1; echo slept >> \"$STEPS/log\"";
    steps.write("during", during);
    dir.write(
        "Cargo.toml",
        &format!("{manifest}\n[package.metadata.test]\nn = 1\n"),
    );
    run(&["wait"]).expect_code(0);
    assert_eq!(body_of(port).as_deref(), Some("dev-saved4"));
    let log = builds();
    assert!(log.starts_with("start slept end"), "given up: {log}");
}

/// What rustup does when the first cargo of a toolchain is started that is not
/// installed: it installs it, for minutes. The first cargo after a change is the
/// one that says what the project's line of the sandbox is, and `giong dev stop`
/// ends that one like a build. (A stand-in for both: `$HELD/toolchain` has the
/// pid of the cargo that is waited for.)
#[cfg(unix)]
#[test]
fn a_toolchain_that_takes_long_to_install_holds_up_no_stop() {
    if !has_command("dev") || !toolchain("a_toolchain_that_takes_long_to_install_holds_up_no_stop")
    {
        return;
    }
    let dir = project("devctl-toolchain");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    let real = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let held = TempDir::new("devctl-toolchain-held");
    let fake = fake_tool(
        &held.join("bin"),
        "cargo",
        r#"[ -e "$HELD/installs" ] || exec "$REAL_CARGO" "$@"
echo "info: syncing channel updates for '1.99.0'" >&2
echo "$1 $$" > "$HELD/now" && mv "$HELD/now" "$HELD/toolchain"
sleep 300"#,
        "",
    );
    dev(&dir, &["--background"], port)
        .env("CARGO", &fake)
        .env("REAL_CARGO", &real)
        .env("HELD", held.path())
        .env_remove("GIONG_BUILD_SANDBOX")
        .run()
        .expect_code(0);
    wait_serving(&dir, port);
    // As a `git switch` changes both.
    let manifest = dir.read("Cargo.toml");
    held.write("installs", "");
    dir.write("rust-toolchain.toml", "[toolchain]\nchannel = \"1.99.0\"\n");
    dir.write("Cargo.toml", &format!("{manifest}\n[features]\nn = []\n"));
    let mut waits = String::new();
    wait_for("the toolchain", Duration::from_secs(60), || {
        waits = std::fs::read_to_string(held.join("toolchain")).unwrap_or_default();
        !waits.is_empty()
    });
    let (subcommand, pid) = waits.trim().split_once(' ').unwrap();
    assert_eq!(subcommand, "metadata");
    assert!(answers(port), "the service ended for it");
    let _ = std::fs::remove_file(dir.join("rust-toolchain.toml"));
    assert_eq!(status(&dir, port)["data"]["state"], "building");
    dev(&dir, &["stop"], port).run().expect_code(0);
    assert_eq!(
        events(&dir, "stopping"),
        1,
        "a signal had to end the runner"
    );
    assert!(!alive(pid.parse().unwrap()), "rustup still runs");
}

/// The toolchain may be named above the project, for all of a repository. An
/// install that is ended leaves a part of it, which rustup does not go on with:
/// a save does not end one, nor the build after it, which compiles every
/// dependency again. One that fails is told as it said, once, and tried again
/// for the next build.
#[cfg(unix)]
#[test]
fn a_save_ends_no_install_of_a_toolchain() {
    if !has_command("dev") || !toolchain("a_save_ends_no_install_of_a_toolchain") {
        return;
    }
    let repository = TempDir::new("devctl-installs");
    let dir = project_at(repository.inside("app"));
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    let real = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let held = TempDir::new("devctl-installs-held");
    let fake = fake_tool(
        &held.join("bin"),
        "cargo",
        r#"[ -e "$HELD/installs" ] || exec "$REAL_CARGO" "$@"
echo "$1" >> "$HELD/calls"
echo $$ > "$HELD/now" && mv "$HELD/now" "$HELD/$1"
if [ "$1" = metadata ]; then ends=installed; else ends=built; fi
while [ ! -e "$HELD/$ends" ]; do sleep 0.05; done
[ "$1" = metadata ] && [ -e "$HELD/fails" ] || exec "$REAL_CARGO" "$@"
echo "error: could not download file for channel 1.99.0" >&2
exit 1"#,
        "",
    );
    dev(&dir, &["--background"], port)
        .env("CARGO", &fake)
        .env("REAL_CARGO", &real)
        .env("HELD", held.path())
        .env_remove("GIONG_BUILD_SANDBOX")
        .run()
        .expect_code(0);
    wait_serving(&dir, port);
    let calls = || std::fs::read_to_string(held.join("calls")).unwrap_or_default();
    let log = || std::fs::read_to_string(dir.join(".giong/runner.log")).unwrap_or_default();
    let save = |what: &str| {
        dir.write(
            "src/main.rs",
            &SERVICE.replace("ok\"", &format!("{what}\"")),
        )
    };
    let installs = "rustup installs the toolchain";
    // It names a toolchain that a cargo of the test's shall not look for.
    let named = |yes: bool| match yes {
        true => {
            drop(repository.write("rust-toolchain.toml", "[toolchain]\nchannel = \"1.99.0\"\n"))
        }
        false => std::fs::remove_file(repository.join("rust-toolchain.toml")).unwrap(),
    };

    held.write("installs", "");
    named(true);
    save("v2");
    let pid_of = |subcommand: &str| -> u32 {
        wait_for(subcommand, Duration::from_secs(60), || {
            held.join(subcommand).exists()
        });
        held.read(subcommand).trim().parse().unwrap()
    };
    let pid = pid_of("metadata");
    save("v3");
    wait_for("the word about it", Duration::from_secs(60), || {
        log().contains(installs)
    });
    assert!(alive(pid), "a save ended the install");
    assert_eq!(calls(), "metadata\n");
    named(false);
    held.write("installed", "");
    let pid = pid_of("build");
    save("v4");
    wait_for("the word about it", Duration::from_secs(60), || {
        log().contains("still building")
    });
    assert!(alive(pid), "a save ended the build of the dependencies");
    held.write("built", "");
    dev(&dir, &["wait"], port).run().expect_code(0);
    assert!(answer_of(port, "/").ends_with("dev-ctl-v4"));

    // (No name for its cargo from here on: it fails before it looks.)
    held.write("fails", "");
    held.write("calls", "");
    named(true);
    save("v5");
    wait_failed(&dir, port, "build");
    let why = status(&dir, port)["data"]["failure"].to_string();
    assert!(
        why.contains("could not download file for channel 1.99.0"),
        "{why}"
    );
    assert_eq!(calls(), "metadata\n", "cargo was asked again for its words");
    named(false);
    std::fs::remove_file(held.join("fails")).unwrap();
    save("v6");
    dev(&dir, &["wait"], port).run().expect_code(0);
    assert!(answer_of(port, "/").ends_with("dev-ctl-v6"));
}

/// Whether a build is in the sandbox is said as it starts, by the status too.
#[cfg(unix)]
#[test]
fn status_names_the_sandbox_of_the_build_that_runs() {
    if !has_command("dev") || !toolchain("status_names_the_sandbox_of_the_build_that_runs") {
        return;
    }
    let dir = project("devctl-sandbox-now");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    let real = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let held = TempDir::new("devctl-sandbox-now-held");
    let fake = fake_tool(
        &held.join("bin"),
        "cargo",
        r#"if [ "$1" = build ] && [ -e "$HELD/hold" ]; then
  : > "$HELD/builds"
  while [ -e "$HELD/hold" ]; do sleep 0.05; done
fi
exec "$REAL_CARGO" "$@""#,
        "",
    );
    dev(&dir, &["--background"], port)
        .env("CARGO", &fake)
        .env("REAL_CARGO", &real)
        .env("HELD", held.path())
        .env_remove("GIONG_BUILD_SANDBOX")
        .run()
        .expect_code(0);
    wait_serving(&dir, port);
    let by = || status(&dir, port)["data"]["build"]["build_sandbox"]["by"].clone();
    assert_eq!(by(), giong_json::Value::Null);
    held.write("hold", "");
    let manifest = dir.read("Cargo.toml");
    let line = "[package.metadata.giong]\nbuild-sandbox = false\n";
    dir.write("Cargo.toml", &format!("{manifest}\n{line}"));
    wait_for("the build", Duration::from_secs(60), || {
        held.join("builds").exists()
    });
    assert_eq!(by(), "project");
    std::fs::remove_file(held.join("hold")).unwrap();
    dev(&dir, &["wait"], port).run().expect_code(0);
    assert_eq!(by(), "project");
}

/// Cargo exits a moment after it said that the build is done. The service
/// starts, and an error is told, without that moment: the stand-in for cargo
/// here stays until the test lets it go.
#[cfg(unix)]
#[test]
fn a_build_serves_or_fails_before_cargo_exits() {
    if !has_command("dev") || !toolchain("a_build_serves_or_fails_before_cargo_exits") {
        return;
    }
    let dir = project("devctl-cargo-exit");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    let real = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let tools = TempDir::new("devctl-cargo-exit-bin");
    // The stand-ins also go when the test ends early: their directory does.
    let held = TempDir::new("devctl-cargo-exit-held");
    let fake = fake_tool(
        tools.path(),
        "cargo",
        r#"[ "$1" = build ] || exec "$REAL_CARGO" "$@"
"$REAL_CARGO" "$@"
code=$?
echo $$ >> "$HELD/pids"
while [ -d "$HELD" ] && [ ! -e "$HELD/go" ]; do sleep 0.05; done
exit $code"#,
        "",
    );
    let run = |words: &[&str]| {
        dev(&dir, words, port)
            .env("CARGO", &fake)
            .env("REAL_CARGO", &real)
            .env("HELD", held.path())
            .timeout(Duration::from_secs(120))
            .run()
    };
    let staying = || -> Vec<u32> {
        let pids = std::fs::read_to_string(held.join("pids")).unwrap_or_default();
        let pids = pids.lines().filter_map(|p| p.parse().ok());
        pids.filter(|p| alive(*p)).collect()
    };
    run(&["--background"]).expect_code(0);
    assert!(answers(port));

    dir.write("src/main.rs", &service_saying("dev-newer-"));
    run(&["wait"]).expect_code(0);
    assert_eq!(body_of(port).as_deref(), Some("dev-newer-"));

    dir.write("src/main.rs", "fn main() { 1 + }");
    run(&["wait"]).expect_code(1);
    let v = status(&dir, port);
    assert_eq!(v["data"]["failure"]["stage"], "build", "{v:#}");
    // Each of the three cargos is past its build and has not exited, and no
    // later build ended one.
    let mut pids = Vec::new();
    wait_for("the third cargo to stay", Duration::from_secs(60), || {
        pids = staying();
        pids.len() == 3
    });
    held.write("go", "");
    wait_for("the cargos to exit", Duration::from_secs(60), || {
        staying().is_empty()
    });
}

/// A build script that writes into the project looks like a save during every
/// build: the builds given up for it are counted, and the service serves.
#[test]
fn a_build_that_writes_into_the_project_still_serves() {
    if !has_command("dev") || !toolchain("a_build_that_writes_into_the_project_still_serves") {
        return;
    }
    let dir = project("devctl-generated");
    dir.write(
        "build.rs",
        r#"fn main() {
    println!("cargo::rerun-if-changed=src/main.rs");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    std::fs::write("generated.txt", now.as_nanos().to_string()).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
}
"#,
    );
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    dev(&dir, &["--background"], port).run().expect_code(0);
    dir.write("src/main.rs", &service_saying("dev-gen-ok"));
    dev(&dir, &["wait"], port).run().expect_code(0);
    // What the build wrote is a change too, so one more start may come: this
    // service is ended before the next one binds the port.
    let mut body = None;
    wait_for("an answer", Duration::from_secs(60), || {
        body = body_of(port);
        body.is_some()
    });
    assert_eq!(body.as_deref(), Some("dev-gen-ok"));
}

/// A build that takes longer than `--timeout` ends the wait with a coded
/// error that says what giong dev is doing; the runner goes on.
#[test]
fn wait_ends_at_its_timeout_with_a_coded_error() {
    if !has_command("dev") || !toolchain("wait_ends_at_its_timeout_with_a_coded_error") {
        return;
    }
    let dir = project("devctl-wait-slow");
    let _stop = StopOnDrop(&dir);
    // A build script that takes 20 s once the file `slow` is there.
    dir.write(
        "build.rs",
        "fn main() {\n    println!(\"cargo:rerun-if-changed=slow\");\n    if \
         std::path::Path::new(\"slow\").exists() {\n        \
         std::thread::sleep(std::time::Duration::from_secs(20));\n    }\n}\n",
    );
    let port = free_port();
    known_address(&dir, port);
    dev(&dir, &["--background"], port).run().expect_code(0);
    wait_for("the service to answer", Duration::from_secs(240), || {
        answers(port)
    });
    dir.write("slow", "1\n");
    // The wait below is to end while the build runs, not before giong dev
    // has seen the change: a slow Windows runner once took over 3 s to see
    // it (#1095), and the wait then ended with giong dev still serving the
    // old build. The build takes 20 s once it is seen.
    wait_for("giong dev to say building", Duration::from_secs(60), || {
        status(&dir, port)["data"]["state"] == "building"
    });
    let out = dev(&dir, &["wait", "--timeout", "3"], port).run();
    let v = out.report("dev");
    out.expect_code(2);
    assert_eq!(v["error"]["code"], "GIONG-E5029", "{}", out.dump());
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("building"),
        "{}",
        out.dump()
    );
    // A longer wait sees it through.
    let out = dev(&dir, &["wait", "--timeout", "120"], port).run();
    out.expect_code(0);
    assert!(answers(port));
}

/// SERVICE with a handler that panics on `/boom`, caught and answered with
/// a `500` and the line giong-web's `Logger` writes for it, and a warning
/// in its code.
const PANICKY: &str = r##"use std::io::{Read, Write};
fn main() {
    let unused_here = 1;
    let port = std::env::var("E2E_PORT").expect("E2E_PORT");
    let l = std::net::TcpListener::bind(("127.0.0.1", port.parse::<u16>().unwrap())).unwrap();
    println!("dev-ctl service listening on {port}");
    for s in l.incoming() {
        let Ok(mut s) = s else { continue };
        let mut buf = [0u8; 1024];
        let n = s.read(&mut buf).unwrap_or(0);
        if buf[..n].starts_with(b"GET /boom") {
            let caught = std::panic::catch_unwind(|| -> () { panic!("no user 7") });
            assert!(caught.is_err());
            println!(r#"{{"level":"error","event":"request","method":"GET","path":"/boom","route":"/boom","status":500,"error":{{"code":"GIONG-E1210","detail":"internal error","cause":"the handler panicked: no user 7"}}}}"#);
            let _ = s.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            continue;
        }
        if buf[..n].starts_with(b"GET /leave") {
            std::process::exit(3);
        }
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\ndev-ctl-ok");
    }
}
"##;

/// After a request panics in a handler, `giong dev status` names the panic,
/// where it happened and the request (`recent_errors`), and the last
/// build's warnings; a new build that serves starts with none.
#[test]
fn status_names_recent_panics_and_the_builds_warnings() {
    if !has_command("dev") || !toolchain("status_names_recent_panics_and_the_builds_warnings") {
        return;
    }
    let dir = project("devctl-panics");
    let _stop = StopOnDrop(&dir);
    dir.write("src/main.rs", PANICKY);
    let port = free_port();
    dev(&dir, &["--background"], port).run().expect_code(0);
    wait_for("the service to answer", Duration::from_secs(240), || {
        answers(port)
    });
    let v = status(&dir, port);
    assert_eq!(v["data"]["recent_errors"], giong_json::json!([]), "{v:#}");
    let warnings = &v["data"]["warnings"];
    assert!(warnings["count"].as_u64() >= Some(1), "{v:#}");
    assert!(
        warnings["first"][0]["title"]
            .as_str()
            .unwrap_or("")
            .contains("unused_here"),
        "{v:#}"
    );
    assert_eq!(warnings["first"][0]["file"], "src/main.rs", "{v:#}");

    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(b"GET /boom HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    assert!(out.starts_with("HTTP/1.1 500"), "{out}");
    let mut v = status(&dir, port);
    // Both halves of it: the request from the log line on stdout, the place
    // from the panic hook's lines on stderr, read in either order.
    wait_for("the panic in status", Duration::from_secs(10), || {
        v = status(&dir, port);
        let e = &v["data"]["recent_errors"][0];
        e["route"] == "/boom" && !e["file"].is_null()
    });
    assert_eq!(
        v["data"]["recent_errors"].as_array().map(Vec::len),
        Some(1),
        "{v:#}"
    );
    let e = &v["data"]["recent_errors"][0];
    assert_eq!(e["message"], "no user 7", "{v:#}");
    assert_eq!(e["method"], "GET", "{v:#}");
    assert_eq!(e["file"], "src/main.rs", "{v:#}");
    assert_eq!(e["line"], 12, "{v:#}");
    // A new build that serves starts with no panics, and no warnings.
    dir.write(
        "src/main.rs",
        &PANICKY.replace("    let unused_here = 1;\n", ""),
    );
    dev(&dir, &["wait"], port).run().expect_code(0);
    let v = status(&dir, port);
    assert_eq!(v["data"]["recent_errors"], giong_json::json!([]), "{v:#}");
    assert_eq!(v["data"]["warnings"]["count"], 0, "{v:#}");
}

/// SERVICE that answers `/broken/...` with a `500` and writes giong-web's log
/// line for it 12 ms later: giong-web's log writer waits 10 ms for more lines
/// before it writes.
const BROKEN: &str = r##"use std::io::{Read, Write};
fn main() {
    let port = std::env::var("E2E_PORT").expect("E2E_PORT");
    let l = std::net::TcpListener::bind(("127.0.0.1", port.parse::<u16>().unwrap())).unwrap();
    println!("dev-ctl service listening on {port}");
    for s in l.incoming() {
        let Ok(mut s) = s else { continue };
        let mut buf = [0u8; 1024];
        let n = s.read(&mut buf).unwrap_or(0);
        let head = String::from_utf8_lossy(&buf[..n]);
        let path = head.split(' ').nth(1).unwrap_or("").to_string();
        if path.starts_with("/broken/") {
            let _ = s.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            drop(s);
            std::thread::sleep(std::time::Duration::from_millis(12));
            println!(r#"{{"level":"error","event":"request","method":"GET","path":"{path}","route":"/broken/{{id}}","status":500,"error":{{"code":"GIONG-E1210","detail":"the cause is in its log","cause":"no such column: nme"}}}}"#);
            continue;
        }
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\ndev-ctl-ok");
    }
}
"##;

/// The answer to `GET path`, once the service has closed the connection.
fn answer_of(port: u16, path: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
        .unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

/// A handler's error is a `500` whose cause only the service's log has:
/// `giong dev status` right after the request holds it, with the request.
///
/// It takes three things, each asked for in a way that a busy machine, which
/// only ever makes something later, cannot fail: the runner writes an error as
/// it reads it, `status` waits for the line, and so the two meet.
#[test]
fn status_has_the_cause_of_a_500_right_after_the_request() {
    if !has_command("dev") || !toolchain("status_has_the_cause_of_a_500_right_after_the_request") {
        return;
    }
    let dir = project("devctl-broken-handler");
    let _stop = StopOnDrop(&dir);
    dir.write("src/main.rs", BROKEN);
    let port = free_port();
    known_address(&dir, port);
    dev(&dir, &["--background"], port).run().expect_code(0);
    wait_for("the service to answer", Duration::from_secs(240), || {
        answers(port)
    });
    assert_eq!(
        status(&dir, port)["data"]["recent_errors"],
        giong_json::json!([])
    );

    // A runner that writes the errors only at its look at the files, every
    // 250 ms, never writes two of them closer together than that.
    let until = Instant::now() + Duration::from_secs(120);
    let written = |path: &str| loop {
        // The time and the text of one file: each write makes a new one.
        let read = std::fs::File::open(dir.join(".giong/dev.json")).and_then(|mut f| {
            let mut text = String::new();
            f.read_to_string(&mut text)?;
            Ok((f.metadata()?.modified()?, text))
        });
        match read {
            Ok((at, text)) if text.contains(&format!("\"{path}\"")) => break at,
            _ => std::thread::sleep(Duration::from_millis(5)),
        }
        assert!(Instant::now() < until, "{path} does not come to dev.json");
    };
    let mut before = None;
    let mut closest = Duration::MAX;
    for n in 0..60 {
        let path = format!("/broken/a{n}");
        let out = answer_of(port, &path);
        assert!(out.starts_with("HTTP/1.1 500"), "{out}");
        let at = written(&path);
        if let Some(gap) = before.and_then(|b| at.duration_since(b).ok()) {
            closest = closest.min(gap);
        }
        before = Some(at);
        if closest < Duration::from_millis(200) {
            break;
        }
    }
    assert!(
        closest < Duration::from_millis(200),
        "the runner keeps an error for its next look at the files: {closest:?} at best"
    );

    let mut last = giong_json::Value::Null;
    let mut shortest = Duration::MAX;
    let at_once = (0..60).any(|n| {
        let path = format!("/broken/b{n}");
        let out = answer_of(port, &path);
        assert!(out.starts_with("HTTP/1.1 500"), "{out}");
        let asked = Instant::now();
        last = status(&dir, port);
        shortest = shortest.min(asked.elapsed());
        let errors = last["data"]["recent_errors"].as_array().unwrap();
        errors.iter().any(|e| e["path"] == path.as_str())
    });
    assert!(
        at_once,
        "status missed 60 requests that had just failed; the last one: {last:#}"
    );
    // The line comes 12 ms after the answer, and the runner passes on what it
    // read every 25 ms.
    assert!(
        shortest >= Duration::from_millis(12 + 25),
        "status did not wait for the line: {shortest:?}"
    );
    let errors = last["data"]["recent_errors"].as_array().unwrap();
    assert!(errors.len() <= 5, "{last:#}");
    let e = errors.last().expect("found above");
    assert_eq!(e["kind"], "error", "{last:#}");
    assert_eq!(e["message"], "no such column: nme", "{last:#}");
    assert_eq!(e["method"], "GET", "{last:#}");
    assert_eq!(e["route"], "/broken/{id}", "{last:#}");
    assert_eq!(e["status"], 500, "{last:#}");
    assert_eq!(e["code"], "GIONG-E1210", "{last:#}");
    assert!(e["at"].is_u64(), "{last:#}");
    // Each request once.
    let mut paths: Vec<&str> = errors.iter().filter_map(|e| e["path"].as_str()).collect();
    paths.dedup();
    assert_eq!(paths.len(), errors.len(), "{last:#}");
    let text = status_text(&dir, port);
    assert!(
        text.contains("Answered 500: GET /broken/") && text.contains("no such column: nme"),
        "{text}"
    );
}

/// A service that stops as it starts, on an error of giong with a code of its
/// own, gives that code, message and fix, not "the service stopped"; and the
/// errors with it are its own, not the panics of a build that is gone. The
/// MCP tools say the same.
#[test]
fn a_failed_start_gives_giongs_code_and_only_its_own_errors() {
    if !has_command("dev") || !toolchain("a_failed_start_gives_giongs_code_and_only_its_own_errors")
    {
        return;
    }
    let dir = project("devctl-coded");
    let _stop = StopOnDrop(&dir);
    dir.write("src/main.rs", PANICKY);
    let port = free_port();
    known_address(&dir, port);
    dev(&dir, &["--background"], port).run().expect_code(0);
    wait_for("the service to answer", Duration::from_secs(240), || {
        answers(port)
    });
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(b"GET /boom HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let _ = s.read_to_string(&mut String::new());
    wait_for("the panic in status", Duration::from_secs(10), || {
        status(&dir, port)["data"]["recent_errors"][0]["message"] == "no user 7"
    });

    // The panic was caught, so it is not why the service stops later.
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(b"GET /leave HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let _ = s.read_to_string(&mut String::new());
    wait_failed(&dir, port, "exited");
    let v = status(&dir, port);
    let failure = &v["data"]["failure"];
    assert_eq!(
        failure["title"], "the service stopped with status 3",
        "{v:#}"
    );
    assert_eq!(failure["file"], giong_json::Value::Null, "{v:#}");

    // As a service of giong new does when an applied migration was edited,
    // in the colours some loggers print to a pipe too. What it prints on
    // stdout comes through another pipe, so it can be read last.
    dir.write(
        "src/main.rs",
        r#"fn main() {
    eprintln!("devctl: applied migrations/0001_init.sql");
    eprintln!("\u{1b}[31mdevctl: GIONG-E5043: migrations/0001_init.sql changed after it was applied: undo the change\u{1b}[0m");
    println!("devctl: bye");
    std::process::exit(1);
}
"#,
    );
    let out = dev(&dir, &["wait"], port).run();
    out.expect_code(1);
    let v = out.report("dev");
    let failure = &v["data"]["failure"];
    assert_eq!(failure["code"], "GIONG-E5043", "{v:#}");
    assert_eq!(failure["stage"], "start", "{v:#}");
    assert_eq!(
        failure["title"],
        "the service stopped with status 1: migrations/0001_init.sql changed after it was \
         applied: undo the change",
        "{v:#}"
    );
    assert!(
        failure["fix"]
            .as_str()
            .is_some_and(|f| f.contains("giong db new <name>")),
        "{v:#}"
    );
    assert!(
        failure["detail"]
            .as_str()
            .is_some_and(|d| d.contains("GIONG-E5043") && !d.contains('\u{1b}')),
        "{v:#}"
    );
    assert_eq!(v["findings"][0]["code"], "GIONG-E5043", "{v:#}");
    assert_eq!(v["data"]["recent_errors"], giong_json::json!([]), "{v:#}");
    let text = status_text(&dir, port);
    assert!(
        text.contains("error GIONG-E5043: ") && !text.contains("no user 7"),
        "{text}"
    );

    let call = |id: u64, tool: &str, arguments: giong_json::Value| {
        giong_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                           "params": {"name": tool, "arguments": arguments}})
        .to_string()
    };
    let calls = [
        call(1, "dev", giong_json::json!({"action": "status"})),
        call(2, "dev_status", giong_json::json!({})),
    ];
    let out = giong(["mcp"])
        .dir(dir.path())
        .env("GIONG_HOME", dir.join("home"))
        .stdin((calls.join("\n") + "\n").into_bytes())
        .run();
    for (id, at) in [(1, ["data", "failure"]), (2, ["dev", "failure"])] {
        let answer = out
            .stdout
            .lines()
            .filter_map(|l| giong_json::parse(l).ok())
            .find(|m| m["id"] == id)
            .unwrap_or_else(|| panic!("no answer to {id}\n{}", out.dump()));
        let failure = &answer["result"]["structuredContent"][at[0]][at[1]];
        assert_eq!(failure["code"], "GIONG-E5043", "{answer:#}");
        assert_eq!(failure["fix"], v["data"]["failure"]["fix"], "{answer:#}");
    }

    // A panic at start-up is among the errors: it is that build's.
    dir.write("src/main.rs", "fn main() { panic!(\"no config\"); }\n");
    let out = dev(&dir, &["wait"], port).run();
    out.expect_code(1);
    let v = out.report("dev");
    assert_eq!(v["data"]["failure"]["code"], "GIONG-E5017", "{v:#}");
    let errors = v["data"]["recent_errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{v:#}");
    assert_eq!(errors[0]["message"], "no config", "{v:#}");
    assert_eq!(errors[0]["kind"], "panic", "{v:#}");
}

/// What a person sees when a service fails as it starts: the cause in one
/// line, what to do, and of the backtrace only the project's own frames (those
/// of a handler on giong are 80 and push the message off the screen). The log
/// has them all.
#[test]
fn a_failed_start_says_its_cause_and_where_to_set_a_variable() {
    if !has_command("dev")
        || !toolchain("a_failed_start_says_its_cause_and_where_to_set_a_variable")
    {
        return;
    }
    let dir = project("devctl-unset");
    let port = free_port();
    known_address(&dir, port);
    let once = || {
        giong(["dev", "--once"])
            .dir(dir.path())
            .env("GIONG_HOME", dir.join("home"))
            .env_remove("LISTEN")
            .env_remove("SHOP_KEY")
            .env_remove("CARGO_TARGET_DIR")
            .timeout(Duration::from_secs(300))
    };
    dir.write(
        "src/main.rs",
        "fn main() {\n    let key = std::env::var(\"SHOP_KEY\").expect(\"SHOP_KEY\");\n    \
         println!(\"{key}\");\n}\n",
    );
    let out = once().run();
    out.expect_code(1);
    assert!(
        out.stderr.contains("SHOP_KEY: NotPresent"),
        "{}",
        out.dump()
    );
    assert!(out.stderr.contains("stack backtrace ("), "{}", out.dump());
    assert!(!out.stderr.contains("core::panicking"), "{}", out.dump());
    let log = dir.read(".giong/dev.log");
    assert!(log.contains("core::panicking"), "{log}");
    assert!(
        out.stdout.contains("Fix: set SHOP_KEY in .env"),
        "{}",
        out.dump()
    );

    dir.write(
        "src/main.rs",
        "fn main() {\n    eprintln!(\"devctl: SHOP_KEY is not set\");\n    \
         std::process::exit(1);\n}\n",
    );
    let out = once().arg("--json").run();
    out.expect_code(1);
    let report = out.stdout.lines().last().expect("the report is last");
    let v = giong_json::parse(report).expect("a JSON report");
    let f = &v["findings"][0];
    assert_eq!(f["code"], "GIONG-E5017", "{v:#}");
    assert_eq!(
        f["title"], "the service stopped with status 1: SHOP_KEY is not set",
        "{v:#}"
    );
    assert!(
        f["fix"]
            .as_str()
            .is_some_and(|f| f.starts_with("set SHOP_KEY in .env")),
        "{v:#}"
    );

    // As an error of anyhow is printed, which `main` returned.
    dir.write(
        "src/main.rs",
        "fn main() {\n    eprintln!(\"Error: PORT is not set\\n\\nCaused by:\\n    \
         environment variable not found\n\nStack backtrace:\n   0: anyhow::Error::msg\n             \
         at /cargo/anyhow/src/lib.rs:1:1\");\n    std::process::exit(1);\n}\n",
    );
    let out = once().arg("--json").run();
    out.expect_code(1);
    let report = out.stdout.lines().last().expect("the report is last");
    let v = giong_json::parse(report).expect("a JSON report");
    let f = &v["findings"][0];
    assert_eq!(
        f["title"],
        "the service stopped with status 1: PORT is not set Caused by: environment variable \
         not found",
        "{v:#}"
    );
    assert!(
        f["fix"]
            .as_str()
            .is_some_and(|f| f.starts_with("set PORT in .env")),
        "{v:#}"
    );
}

/// `giong dev --background` said nothing until the first build served, a
/// minute or more in a new project; and `giong dev logs --follow` printed
/// every frame of a backtrace, which `giong dev logs` cuts.
#[test]
fn a_person_sees_that_it_builds_and_short_backtraces() {
    if !has_command("dev") || !toolchain("a_person_sees_that_it_builds_and_short_backtraces") {
        return;
    }
    let dir = project("devctl-person");
    let _stop = StopOnDrop(&dir);
    dir.write("src/main.rs", PANICKY);
    let port = free_port();
    known_address(&dir, port);
    let for_people = |words: &[&str]| {
        giong(words.iter().copied())
            .dir(dir.path())
            .env("GIONG_HOME", dir.join("home"))
            .env("E2E_PORT", port.to_string())
            .env_remove("LISTEN")
            .env_remove("CARGO_TARGET_DIR")
            .timeout(Duration::from_secs(300))
    };
    let out = for_people(&["dev", "--background"]).run();
    out.expect_code(0);
    assert!(out.stderr.contains("giong dev: building"), "{}", out.dump());

    let follow = for_people(&["dev", "logs", "--follow", "--lines", "1000"]);
    let follow = std::thread::spawn(move || follow.run());
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(b"GET /boom HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let _ = s.read_to_string(&mut String::new());
    // All of the panic is in the log once the request after it is.
    wait_for("the panic in the log", Duration::from_secs(60), || {
        let log = dir.read(".giong/dev.log");
        log.contains("core::panicking") && log.contains("RUST_BACKTRACE=full")
    });
    dev(&dir, &["stop"], port).run().expect_code(0);
    let out = follow.join().unwrap();
    assert!(out.stdout.contains("no user 7"), "{}", out.dump());
    assert!(out.stdout.contains("stack backtrace ("), "{}", out.dump());
    assert!(!out.stdout.contains("core::panicking"), "{}", out.dump());

    // Whoever read these lines may be gone (`2>&1 | head -1`): the start goes
    // on, and stdout still says where it serves.
    let mut child = start_program(
        as_from_a_shell(&mut Command::new(GIONG))
            .args(["dev", "--background"])
            .current_dir(dir.path())
            .env("GIONG_HOME", dir.join("home"))
            .env("E2E_PORT", port.to_string())
            .env_remove("LISTEN")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    );
    drop(child.stderr.take());
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{:?}: {said}", out.status);
    assert!(said.contains("giong dev serves on"), "{said}");
}

/// SERVICE that prints a line per request with its path, and on `/flood` 180,000 lines
/// (18 MB), past the 16 MB at which `.giong/dev.log` moves to `dev.log.1`.
#[cfg(unix)]
const CHATTY: &str = r#"use std::io::{Read, Write};
fn main() {
    let port = std::env::var("E2E_PORT").expect("E2E_PORT");
    let l = std::net::TcpListener::bind(("127.0.0.1", port.parse::<u16>().unwrap())).unwrap();
    println!("dev-ctl service listening on {port}");
    for s in l.incoming() {
        let Ok(mut s) = s else { continue };
        let mut buf = [0u8; 1024];
        let got = s.read(&mut buf).unwrap_or(0);
        let head = String::from_utf8_lossy(&buf[..got]);
        let path = head.split(' ').nth(1).unwrap_or("").to_string();
        if path == "/flood" {
            let mut out = std::io::stdout().lock();
            for i in 0..180_000 {
                writeln!(out, "flood {i:06} {}", "x".repeat(86)).unwrap();
            }
        } else {
            println!("request {path}");
        }
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\ndev-ctl-ok");
    }
}
"#;

#[cfg(unix)]
fn get(port: u16, path: &str) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
    // One write: the service reads the request in one read.
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
        .unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
}

/// `giong dev logs --follow` prints every new line as it comes, through
/// the log moving to `dev.log.1` without losing or repeating one, and
/// ends when giong dev stops.
#[cfg(unix)]
#[test]
fn logs_follow_prints_new_lines_across_the_move_until_dev_stops() {
    if !has_command("dev")
        || !toolchain("logs_follow_prints_new_lines_across_the_move_until_dev_stops")
    {
        return;
    }
    use std::io::BufRead;
    let dir = project("devctl-follow");
    let _stop = StopOnDrop(&dir);
    dir.write("src/main.rs", CHATTY);
    let port = free_port();
    dev(&dir, &["--background"], port).run().expect_code(0);
    wait_for("the service to answer", Duration::from_secs(240), || {
        answers(port)
    });
    let mut child = start_program(
        Command::new(GIONG)
            .args(["dev", "logs", "-f", "--json", "--lines", "1000"])
            .current_dir(dir.path())
            .env("GIONG_HOME", dir.join("home"))
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    );
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    // Waits for a printed log line that satisfies `ok`, keeping count of
    // the flood lines seen on the way.
    let mut floods = Vec::new();
    let mut doc = giong_json::Value::Null;
    let mut until = |what: &str, ok: &dyn Fn(&str) -> bool, floods: &mut Vec<u32>| {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = rx
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
            let v = giong_json::parse(&line).unwrap();
            if v.get("command").is_some() {
                doc = v;
                assert!(ok(""), "the report came before {what}: {doc:#}");
                return;
            }
            let text = v["line"].as_str().unwrap().to_string();
            if let Some(n) = text.strip_prefix("flood ") {
                floods.push(n[..6].parse().unwrap());
            }
            if ok(&text) {
                return;
            }
        }
    };
    get(port, "/one");
    until("request /one", &|l| l == "request /one", &mut floods);
    get(port, "/flood");
    get(port, "/two");
    until("request /two", &|l| l == "request /two", &mut floods);
    assert!(
        dir.join(".giong/dev.log.1").exists(),
        "the log did not move aside"
    );
    assert_eq!(floods.len(), 180_000, "lines were lost or repeated");
    assert!(floods.windows(2).all(|w| w[1] == w[0] + 1));
    dev(&dir, &["stop"], port).run().expect_code(0);
    until("the report", &|l| l.is_empty(), &mut floods);
    let status = child.wait().unwrap();
    assert!(status.success(), "{status:?}");
    assert_eq!(doc["command"], "dev", "{doc:#}");
    reader.join().unwrap();
}

/// The numbers of a debug build are not those of the service: `giong bench
/// <url>` of a service that `giong dev` runs says so, and of its release
/// build it does not.
#[test]
fn a_benchmark_of_the_debug_build_says_so() {
    if !toolchain("a_benchmark_of_the_debug_build_says_so") {
        return;
    }
    let dir = project("devctl-bench");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    let bench_at = |from: &std::path::Path, port: u16| {
        let out = giong(["bench", "--rate", "20", "--conns", "1", "--warmup", "0"])
            .arg("--duration")
            .arg("0.2")
            .arg(format!("http://localhost:{port}/"))
            .arg("--json")
            .dir(from)
            .env("GIONG_HOME", dir.join("home"))
            .run();
        let v = out.report("bench");
        out.expect_code(0);
        let findings = v["findings"].as_array().unwrap().clone();
        findings.into_iter().find(|f| f["code"] == "GIONG-E5077")
    };
    let bench = |from: &std::path::Path| bench_at(from, port);
    dev(&dir, &["--background"], port).run().expect_code(0);
    let found = bench(dir.path()).expect("a warning about the debug build");
    assert_eq!(found["severity"], "warning");
    assert!(found["fix"].as_str().unwrap().contains("giong bench"));
    // The same from another folder: the runner is found by its address.
    let elsewhere = TempDir::new("devctl-bench-elsewhere");
    assert!(bench(elsewhere.path()).is_some());

    // What a runner that was killed left behind says nothing of the program
    // that has its port now.
    let mut left = giong_json::parse(&dir.read(".giong/dev.json")).unwrap();
    dev(&dir, &["stop"], port).run().expect_code(0);
    let other = listen_at(0).unwrap();
    let address = other.local_addr().unwrap();
    left["pid_started"] = giong_json::json!("1");
    left["addresses"] = giong_json::json!([address.to_string()]);
    dir.write(".giong/dev.json", &left.to_string());
    std::thread::spawn(move || {
        for mut s in other.incoming().flatten() {
            std::thread::spawn(move || {
                let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                while s.read(&mut [0u8; 1024]).is_ok_and(|n| n > 0) {
                    let _ = s.write_all(answer);
                }
            });
        }
    });
    assert_eq!(bench_at(dir.path(), address.port()), None);

    dev(&dir, &["--background", "--release"], port)
        .run()
        .expect_code(0);
    assert_eq!(bench(dir.path()), None);
}

/// A service that starts only on a database that `giong db` prepared: it
/// needs the folder of the file, and refuses a file that says `old`.
const NEEDS_DATABASE: &str = r#"use std::io::{Read, Write};
fn main() {
    let text = std::fs::read_to_string("data/devctl.db").unwrap_or_default();
    if !std::path::Path::new("data").is_dir() || text.ends_with("old") {
        eprintln!("the database is not ready");
        std::process::exit(1);
    }
    std::fs::write("data/devctl.db", "SQLite format 3\0new").unwrap();
    let l = std::net::TcpListener::bind(std::env::var("LISTEN").unwrap()).unwrap();
    for mut s in l.incoming().flatten() {
        let _ = s.read(&mut [0u8; 1024]);
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\ndev-ctl-ok");
    }
}
"#;

/// `giong db <words>` in the project, which ends with `code`.
fn db_in(dir: &TempDir, words: &[&str], code: i32) -> giong_json::Value {
    let mut run = giong(["db"]);
    for w in words {
        run = run.arg(*w);
    }
    let out = run
        .arg("--json")
        .dir(dir.path())
        .env("GIONG_HOME", dir.join("home"))
        .env_remove("DATABASE_URL")
        .run();
    let v = out.report("db");
    out.expect_code(code);
    v
}

/// What serves once the runner has taken every request made so far.
fn served_by(dir: &TempDir, port: u16) -> Service {
    let out = dev(dir, &["wait"], port).run();
    out.report("dev");
    out.expect_code(0);
    assert!(answers(port), "{}", out.dump());
    let service = Service::of(dir.path());
    let v = status(dir, port);
    assert_eq!(
        v["data"]["service_pid"].as_u64(),
        Some(service.pid),
        "{v:#}"
    );
    service
}

/// The service failed to start for want of its database: `giong db up` or
/// `giong db reset` prepared it, and giong dev still waited for a save of a
/// source file that had nothing wrong. It starts again now, and a service
/// that serves is started again on another file only when it has to be.
#[test]
fn giong_db_starts_the_service_that_failed_without_its_database() {
    if !toolchain("giong_db_starts_the_service_that_failed_without_its_database") {
        return;
    }
    let dir = project("devctl-db");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    dir.write("src/main.rs", NEEDS_DATABASE);
    dir.write(
        ".env",
        &format!("LISTEN=127.0.0.1:{port}\nDATABASE_URL=sqlite:data/devctl.db\n"),
    );
    let db = |words: &[&str]| db_in(&dir, words, 0);
    let served = || served_by(&dir, port);

    dev(&dir, &["--background"], port).run().expect_code(1);
    wait_failed(&dir, port, "start");
    let v = db(&["up", "--engine", "sqlite"]);
    let log = std::fs::read_to_string(dir.join(".giong/runner.log")).unwrap_or_default();
    assert_eq!(v["data"]["restart_asked"], true, "{v:#}\n{log}");
    let first = served();
    // Nothing waits for the database any more: up leaves the service alone.
    let v = db(&["up", "--engine", "sqlite"]);
    assert_eq!(v["data"]["restart_asked"], false, "{v:#}");
    assert_eq!(served(), first);

    // A reset gives it another file, so the service that serves goes over
    // to it.
    let v = db(&["reset", "--yes"]);
    assert_eq!(v["data"]["restart_asked"], true, "{v:#}");
    assert!(v["data"]["moved"]["to"].is_string(), "{v:#}");
    let second = served();
    assert_ne!(second, first);
    assert_eq!(dir.read("data/devctl.db"), "SQLite format 3\0new");

    // The case of a changed migration: the service refuses its file, and
    // the reset alone brings it back.
    dir.write("data/devctl.db", "SQLite format 3\0old");
    dir.write(".env", &(dir.read(".env") + "TOUCHED=1\n"));
    wait_failed(&dir, port, "start");
    let builds = events(&dir, "build");
    let v = db(&["reset", "--yes"]);
    assert_eq!(v["data"]["restart_asked"], true, "{v:#}");
    served();
    assert_eq!(events(&dir, "build"), builds, "it was built again");
}

/// A service that has its SQLite file open in WAL mode, as far as another
/// program can tell: SQLite holds a shared lock on it then, idle or not.
const HOLDS_DATABASE: &str = r#"use std::io::{Read, Write};
#[cfg(unix)]
fn share(file: &std::fs::File) {
    use std::os::fd::AsRawFd;
    extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }
    // F_SETLK with F_RDLCK for 510 bytes, as `struct flock` is laid out.
    let (set, lock) = if cfg!(target_os = "linux") {
        (6, [0i64, 0x4000_0002, 510, 0])
    } else {
        (8, [0x4000_0002i64, 510, 1 << 32, 0])
    };
    assert_ne!(unsafe { fcntl(file.as_raw_fd(), set, lock.as_ptr()) }, -1);
}
// An open file is enough.
#[cfg(not(unix))]
fn share(_: &std::fs::File) {}

fn main() {
    std::fs::create_dir_all("data").unwrap();
    let mut db = std::fs::File::options().read(true).append(true).create(true).open("data/devctl.db").unwrap();
    share(&db);
    if db.metadata().unwrap().len() == 0 {
        write!(db, "SQLite format 3\0{}", std::process::id()).unwrap();
    }
    let l = std::net::TcpListener::bind(std::env::var("LISTEN").unwrap()).unwrap();
    for mut s in l.incoming().flatten() {
        let _ = s.read(&mut [0u8; 1024]);
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\ndev-ctl-ok");
    }
}
"#;

/// SQLite gives a database to nobody while a service has it open: giong dev
/// stops its service for a reset, and starts it once on the emptied database.
/// It does so too when the reset is refused, since another program has the file
/// open.
#[test]
fn a_service_lets_go_of_its_database_for_a_reset() {
    if !toolchain("a_service_lets_go_of_its_database_for_a_reset") {
        return;
    }
    let dir = project("devctl-letgo");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    dir.write("src/main.rs", HOLDS_DATABASE);
    dir.write(
        ".env",
        &format!("LISTEN=127.0.0.1:{port}\nDATABASE_URL=sqlite:data/devctl.db\n"),
    );
    let request = dir.join(".giong/let-go");
    // Left by a reset that was killed: no process has this number.
    let nobody = u32::MAX.to_string();
    dir.write(".giong/let-go", &nobody);
    dev(&dir, &["--background"], port).run().expect_code(0);
    let first = served_by(&dir, port);
    dir.write(".giong/let-go", &nobody);
    wait_for("the request to go", Duration::from_secs(60), || {
        !request.exists()
    });
    assert_eq!(served_by(&dir, port), first);

    let v = db_in(&dir, &["reset", "--yes"], 0);
    assert_eq!(v["data"]["restart_asked"], true, "{v:#}");
    let kept = std::fs::read(dir.join(v["data"]["moved"]["to"].as_str().unwrap())).unwrap();
    assert_eq!(kept, format!("SQLite format 3\0{}", first.pid).as_bytes());
    let second = served_by(&dir, port);
    assert_ne!(second, first);
    // What the new service wrote, or the tables of the `sqlite3` shell where
    // there is one.
    let database = || std::fs::read(dir.join("data/devctl.db")).unwrap();
    let new = database();
    assert_ne!(new, kept);
    assert!(!request.exists());
    assert_eq!(status(&dir, port)["data"]["restarts"], 1);

    struct ByHand(std::process::Child);
    impl Drop for ByHand {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let exe = format!("target/debug/devctl{}", std::env::consts::EXE_SUFFIX);
    let other = free_port();
    let _by_hand = ByHand(start_program(
        Command::new(dir.join(exe))
            .current_dir(dir.path())
            .env("LISTEN", format!("127.0.0.1:{other}")),
    ));
    wait_for("the other service", Duration::from_secs(60), || {
        answers(other)
    });
    let v = db_in(&dir, &["reset", "--yes"], 2);
    assert_eq!(v["error"]["code"], "GIONG-E5033", "{v:#}");
    assert_ne!(served_by(&dir, port), second);
    assert_eq!(database(), new);
    assert!(!request.exists());
}

/// `giong dev --once` runs its service one time: a reset neither waits for it to
/// let go of the database nor says that it starts again.
#[test]
fn a_reset_asks_nothing_of_a_runner_with_once() {
    if !toolchain("a_reset_asks_nothing_of_a_runner_with_once") {
        return;
    }
    let dir = project("devctl-once-db");
    let port = free_port();
    dir.write("src/main.rs", HOLDS_DATABASE);
    let database = |name: &str| {
        dir.write(
            ".env",
            &format!("LISTEN=127.0.0.1:{port}\nDATABASE_URL=sqlite:data/{name}.db\n"),
        );
    };
    database("devctl");
    std::thread::scope(|s| {
        s.spawn(|| dev(&dir, &["--once"], port).run());
        // Dropped before the scope waits for the thread, whatever fails here.
        let _stop = StopOnDrop(&dir);
        wait_for("the service", Duration::from_secs(300), || answers(port));

        // Nobody takes this request: a reset that asks puts its own in its place.
        let nobody = u32::MAX.to_string();
        dir.write(".giong/let-go", &nobody);
        let v = db_in(&dir, &["reset", "--yes"], 2);
        assert_eq!(v["error"]["code"], "GIONG-E5033", "{v:#}");
        assert!(dir.join(".giong/let-go").exists(), "it asked");

        // A database that nothing has open is emptied, and nothing is started.
        dir.write("data/other.db", "SQLite format 3\0rows");
        database("other");
        let v = db_in(&dir, &["reset", "--yes"], 0);
        assert!(v["data"]["moved"]["to"].is_string(), "{v:#}");
        assert_eq!(v["data"]["restart_asked"], false, "{v:#}");
    });
}

/// A repository can hold a folder, or a link, with the name of a request to
/// the runner: that is none, and it is there at every look. The service was
/// started again for ever, or never served.
#[test]
fn a_folder_named_as_a_request_asks_nothing() {
    if !has_command("dev") || !toolchain("a_folder_named_as_a_request_asks_nothing") {
        return;
    }
    let dir = project("devctl-requests");
    let _stop = StopOnDrop(&dir);
    let port = free_port();
    known_address(&dir, port);
    for name in ["stop", "restart", "wait"] {
        dir.write(&format!(".giong/{name}/kept"), "");
    }
    // Where the project does not watch: a runner adds itself there.
    dev(&dir, &["--background"], port)
        .env("GIONG_HOME", dir.join("target/home"))
        .run()
        .expect_code(0);
    // The runner has looked for requests again and again by the time it has
    // seen this save.
    dir.write("src/main.rs", &service_saying("dev-ctl-v2"));
    let v = wait_built(&dir, port, 2);
    assert_eq!(body_of(port).as_deref(), Some("dev-ctl-v2"));
    let log = dir.read(".giong/runner.log");
    assert_eq!(v["data"]["restarts"], 1, "{v:#}\n{log}");
    assert!(!log.contains("giong db changed"), "{log}");
    let state = giong_json::parse(&dir.read(".giong/dev.json")).unwrap();
    assert!(state["synced_at"].is_null(), "{state:#}");
    // It cannot be asked, so it is told at once.
    let out = dev(&dir, &["stop"], port).run();
    out.expect_code(0);
    assert!(out.elapsed < Duration::from_secs(30), "{:?}", out.elapsed);
    assert_eq!(status(&dir, port)["data"]["running"], false);
    // It says what is in the way, for the next one to be asked.
    let v = out.report("dev");
    let folder = dir.join(".giong").join("stop");
    let fix = format!("remove {}", folder.display());
    assert_eq!(v["findings"][0]["fix"], fix, "{v:#}");
}
