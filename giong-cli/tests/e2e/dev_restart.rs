//! `giong dev restart`: the service started again without a build. What
//! matters: the answer is about a process started after it was asked for,
//! whatever the runner did at that moment, and it always comes.
//!
//! As in `dev_ctl`, the service is std-only and every test has its own
//! `GIONG_HOME`. A build that has to be under way when something happens
//! waits for a file (`Gate`), so no test counts on how long one takes.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use giong_json::Value;

use crate::harness::*;

/// Answers every request with `VERSION`, on `LISTEN`.
const SERVICE: &str = r#"use std::io::{Read, Write};
const VERSION: &str = "one";
fn main() {
    let l = std::net::TcpListener::bind(std::env::var("LISTEN").unwrap()).unwrap();
    println!("listening");
    for mut s in l.incoming().flatten() {
        let _ = s.read(&mut [0u8; 1024]);
        let _ = write!(s, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{VERSION}");
    }
}
"#;

/// A build script that says it runs, waits until the gate is open, and fails
/// when the gate says so.
const GATE: &str = r#"fn main() {
    let gate = std::path::PathBuf::from(std::env::var("E2E_GATE").unwrap());
    std::fs::write(gate.join("reached"), "").unwrap();
    while gate.join("closed").exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(!gate.join("broken").exists(), "the gate is broken");
}
"#;

struct Project {
    dir: TempDir,
    /// Outside the project, where the runner sees no change.
    gate: TempDir,
    port: u16,
}

impl Project {
    fn new(tag: &str) -> Project {
        let dir = TempDir::new(tag);
        new_package(&dir, "again", "");
        dir.write("src/main.rs", SERVICE);
        let port = free_port();
        dir.write(".env.example", &format!("LISTEN=127.0.0.1:{port}\n"));
        std::fs::create_dir_all(dir.join("home")).unwrap();
        let gate = TempDir::new("gate");
        Project { dir, gate, port }
    }

    fn dev(&self, words: &[&str]) -> Run {
        giong(["dev"].iter().chain(words))
            .dir(self.dir.path())
            .env("GIONG_HOME", self.dir.join("home"))
            .env("E2E_GATE", self.gate.path())
            .env_remove("LISTEN")
            .timeout(Duration::from_secs(300))
    }

    fn json(&self, words: &[&str], code: i32) -> Value {
        let out = self.dev(words).arg("--json").run();
        let v = out.report("dev");
        out.expect_code(code);
        v
    }

    /// The process that serves.
    fn service(&self) -> Service {
        let v = self.json(&["status"], 0);
        assert_eq!(v["data"]["state"], "serving", "{v:#}");
        let service = Service::of(self.dir.path());
        assert_eq!(
            v["data"]["service_pid"].as_u64(),
            Some(service.pid),
            "{v:#}"
        );
        service
    }

    /// The process that serves, which `answer` of a command has to name.
    fn named_by(&self, answer: &Value) -> Service {
        let service = self.service();
        let named = answer["data"]["service_pid"].as_u64();
        assert_eq!(named, Some(service.pid), "{answer:#}");
        service
    }

    fn body(&self) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        s.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out.rsplit("\r\n\r\n").next().unwrap_or("").to_string()
    }

    /// How many times the runner built.
    fn builds(&self) -> usize {
        self.dir
            .read(".giong/runner.log")
            .matches("\"event\":\"build\"")
            .count()
    }

    fn request(&self) -> PathBuf {
        self.dir.join(".giong/restart")
    }
}

/// Opens the gate, so that no build script waits on, and stops the runner.
impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.gate.join("closed"));
        let _ = self.dev(&["stop"]).timeout(Duration::from_secs(90)).run();
    }
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn restart_starts_a_new_process_of_the_same_build() {
    if !toolchain("restart_starts_a_new_process_of_the_same_build") {
        return;
    }
    let p = Project::new("restart");
    p.json(&["--background"], 0);
    let first = p.service();
    let waited = p.json(&["wait"], 0);

    let v = p.json(&["restart"], 0);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    let second = p.named_by(&v);
    assert_ne!(second, first);
    assert_eq!(p.body(), "one");
    assert_eq!(v["data"]["restarts"], 1, "{v:#}");
    // The same build, and no other one.
    assert_eq!(v["data"]["build"], waited["data"]["build"]);
    assert_eq!(p.builds(), 1);
    // The document of `giong dev wait`.
    let keys = |v: &Value| -> Vec<String> {
        let data = v["data"].as_object().unwrap();
        data.keys().cloned().collect()
    };
    assert_eq!(keys(&v), keys(&waited));

    let out = p.dev(&["restart", "--timeout", "100"]).run();
    out.expect_code(0);
    assert!(
        out.stdout.starts_with("The service started again (waited "),
        "{}",
        out.dump()
    );
    assert_ne!(p.service(), second);

    // The runner says who asked, not that the database changed.
    let log = p.dir.read(".giong/runner.log");
    assert_eq!(log.matches("giong dev restart asked for it").count(), 2);
    assert!(!log.contains("giong db"), "{log}");
}

#[test]
fn restart_without_a_runner_says_to_start_one() {
    if !toolchain("restart_without_a_runner_says_to_start_one") {
        return;
    }
    let p = Project::new("restart-idle");
    let restart = p.json(&["restart"], 2);
    assert_eq!(restart["error"]["code"], "GIONG-E5057", "{restart:#}");
    let wait = p.json(&["wait"], 2);
    assert_eq!(restart["error"]["code"], wait["error"]["code"]);
    assert!(!p.dir.join(".giong/restart").exists());
}

/// Nothing to start after a failed build: it is built again, and what comes
/// of that is the answer.
#[test]
fn restart_after_a_failed_build_builds() {
    if !toolchain("restart_after_a_failed_build_builds") {
        return;
    }
    let p = Project::new("restart-failed");
    p.dir.write("build.rs", GATE);
    p.gate.write("broken", "");
    p.json(&["--background"], 1);
    assert_eq!(p.builds(), 1);

    let v = p.json(&["restart"], 1);
    assert_eq!(v["data"]["state"], "failed", "{v:#}");
    assert_eq!(v["data"]["failure"]["stage"], "build", "{v:#}");
    assert_eq!(p.builds(), 2);

    // Nothing changed in the project, so no save would do it.
    std::fs::remove_file(p.gate.join("broken")).unwrap();
    let v = p.json(&["restart"], 0);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    assert_eq!(p.builds(), 3);
    assert_eq!(p.body(), "one");
}

/// Asked for while a build runs: the process of that build is started after
/// the request, so it is the answer, and the service starts once.
#[test]
fn restart_during_a_build_is_answered_by_the_start_after_it() {
    if !toolchain("restart_during_a_build_is_answered_by_the_start_after_it") {
        return;
    }
    let p = Project::new("restart-building");
    p.dir.write("build.rs", GATE);
    p.json(&["--background"], 0);
    let first = p.service();

    p.gate.write("closed", "");
    std::fs::remove_file(p.gate.join("reached")).unwrap();
    p.dir
        .write("src/main.rs", &SERVICE.replace("\"one\"", "\"two\""));
    wait_for("the build to begin", || p.gate.join("reached").exists());

    // One that does not wait for so long: its request stands.
    let v = p.json(&["restart", "--timeout", "0"], 2);
    assert_eq!(v["error"]["code"], "GIONG-E5029", "{v:#}");
    let written = || std::fs::metadata(p.request()).and_then(|m| m.modified());
    let stands = written().unwrap();
    std::thread::scope(|s| {
        let asked = s.spawn(|| p.json(&["restart"], 0));
        wait_for("the second request", || {
            written().is_ok_and(|at| at != stands)
        });
        std::fs::remove_file(p.gate.join("closed")).unwrap();
        let v = asked.join().unwrap();
        assert_ne!(p.named_by(&v), first);
    });
    assert_eq!(p.body(), "two");
    // The runner has seen every request once it answers this.
    let v = p.json(&["wait"], 0);
    assert!(!p.request().exists());
    assert_eq!(v["data"]["restarts"], 1, "{v:#}");
}

#[test]
fn two_restarts_at_once_are_both_answered() {
    if !toolchain("two_restarts_at_once_are_both_answered") {
        return;
    }
    let p = Project::new("restart-two");
    p.json(&["--background"], 0);
    let first = p.service();
    let pids: Vec<u64> = std::thread::scope(|s| {
        let ask = || {
            let v = p.json(&["restart"], 0);
            assert_ne!(v["data"]["restarts"], 0, "{v:#}");
            v["data"]["service_pid"].as_u64().unwrap()
        };
        let both = [s.spawn(ask), s.spawn(ask)];
        both.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let last = p.service();
    assert_ne!(last, first);
    assert!(pids.contains(&last.pid), "{pids:?} {last:?}");
}

/// Whoever finds no request reads next that a start is under way, or what came
/// of it: an earlier `giong dev restart` was told in between that all is done,
/// with the pid of a process that was about to be replaced.
#[test]
fn a_request_is_gone_only_when_the_state_says_so() {
    if !toolchain("a_request_is_gone_only_when_the_state_says_so") {
        return;
    }
    let p = Project::new("restart-taken");
    p.json(&["--background"], 0);
    let mut serves = p.service();
    // More than once: what must not be there would last for a moment.
    for _ in 0..5 {
        p.dir.write(".giong/restart", "");
        let start = Instant::now();
        let mut state = Value::Null;
        while state.is_null() {
            assert!(start.elapsed() < Duration::from_secs(120), "never taken");
            if !p.request().exists() {
                // Windows may refuse a file at the moment it is replaced.
                let text = std::fs::read_to_string(p.dir.join(".giong/dev.json"));
                state = giong_json::parse(&text.unwrap_or_default()).unwrap_or(Value::Null);
            }
        }
        assert!(
            state["starting"] == true || Service::in_state(&state).as_ref() != Some(&serves),
            "{state:#}"
        );
        let v = p.json(&["wait"], 0);
        let next = p.named_by(&v);
        assert_ne!(next, serves);
        serves = next;
    }
}

/// `cargo clean` took the binary away: the build that serves was stopped for a
/// start that could not come.
#[test]
fn restart_builds_when_the_binary_is_gone() {
    if !toolchain("restart_builds_when_the_binary_is_gone") {
        return;
    }
    let p = Project::new("restart-clean");
    p.json(&["--background"], 0);
    let first = p.service();
    if cfg!(windows) {
        // The service runs a copy in there, and Windows keeps a program that
        // runs: `cargo clean` gets only as far as cargo's own.
        std::fs::remove_file(p.dir.join("target/debug/again.exe")).unwrap();
    } else {
        std::fs::remove_dir_all(p.dir.join("target")).unwrap();
    }
    let v = p.json(&["restart"], 0);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    assert_ne!(p.named_by(&v), first);
    assert_eq!(p.builds(), 2);
}

/// A service that shares no sockets with the next one ends before that one
/// starts. Whoever looks in between (`giong dev status`, another `giong dev
/// restart`) was told that it had stopped by itself.
#[cfg(unix)]
#[test]
fn a_restart_is_under_way_before_the_old_service_ends() {
    if !toolchain("a_restart_is_under_way_before_the_old_service_ends") {
        return;
    }
    let p = Project::new("restart-slow");
    // Ends when the test says so, and not when it is asked to.
    let service = SERVICE.replace(
        "fn main() {",
        r#"extern "C" { fn signal(signal: i32, action: usize) -> usize; }
fn main() {
    const SIGTERM: i32 = 15;
    const SIG_IGN: usize = 1;
    unsafe { signal(SIGTERM, SIG_IGN) };
    let leave = format!("{}/leave-{}", std::env::var("E2E_GATE").unwrap(), std::process::id());
    std::thread::spawn(move || {
        while !std::path::Path::new(&leave).exists() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::process::exit(0);
    });"#,
    );
    p.dir.write("src/main.rs", &service);
    p.json(&["--background", "--grace", "600"], 0);
    let first = p.service();
    std::thread::scope(|s| {
        let asked = s.spawn(|| p.json(&["restart"], 0));
        wait_for("the restart to be under way", || {
            p.json(&["status"], 0)["data"]["state"] == "starting"
        });
        p.gate.write(&format!("leave-{}", first.pid), "");
        let v = asked.join().unwrap();
        assert_ne!(p.named_by(&v), first);
    });
    // The runner waits for this one too when it stops.
    p.gate.write(&format!("leave-{}", p.service().pid), "");
}

/// `giong dev --once` runs the service one time and looks at no request.
#[test]
fn restart_does_not_wait_for_a_service_that_runs_once() {
    if !toolchain("restart_does_not_wait_for_a_service_that_runs_once") {
        return;
    }
    let p = Project::new("restart-once");
    let listen = format!("127.0.0.1:{}", p.port);
    let run = p.dev(&["--once", "--listen", &listen]);
    let once = std::thread::spawn(move || run.run());
    wait_for("the service", || {
        TcpStream::connect(("127.0.0.1", p.port)).is_ok()
    });
    let asked = p.json(&["restart", "--timeout", "0"], 2);
    p.json(&["stop"], 0);
    let once = once.join().unwrap();
    assert_eq!(asked["error"]["code"], "GIONG-E5000", "{asked:#}");
    let what = asked["error"]["message"].as_str().unwrap();
    assert!(what.contains("--once"), "{what}");
    assert!(!p.request().exists());
    once.expect_code(0);
}

/// The runner ends while `giong dev restart` waits, or is one that does not
/// know the request: neither is waited for.
#[test]
fn restart_does_not_wait_for_a_runner_that_cannot_answer() {
    if !toolchain("restart_does_not_wait_for_a_runner_that_cannot_answer") {
        return;
    }
    let p = Project::new("restart-gone");
    p.dir.write("build.rs", GATE);
    p.json(&["--background"], 0);

    let state = p.dir.read(".giong/dev.json");
    let older = state.replace("\"restart_taken_at\"", "\"unknown\"");
    assert_ne!(older, state);
    p.dir.write(".giong/dev.json", &older);
    let v = p.json(&["restart"], 2);
    assert_eq!(v["error"]["code"], "GIONG-E5000", "{v:#}");
    let what = v["error"]["message"].as_str().unwrap();
    assert!(what.contains("older giong"), "{what}");
    assert!(!p.request().exists());
    p.dir.write(".giong/dev.json", &state);

    p.gate.write("closed", "");
    std::fs::remove_file(p.gate.join("reached")).unwrap();
    p.dir
        .write("src/main.rs", &SERVICE.replace("\"one\"", "\"two\""));
    wait_for("the build to begin", || p.gate.join("reached").exists());
    std::thread::scope(|s| {
        let asked = s.spawn(|| p.json(&["restart"], 2));
        wait_for("the request", || p.request().exists());
        p.json(&["stop"], 0);
        let v = asked.join().unwrap();
        assert_eq!(v["error"]["code"], "GIONG-E5057", "{v:#}");
    });
}

/// `giong dev --background --ui` started the dashboard and did not say where:
/// its address has a token, so nobody could guess it.
#[test]
fn background_says_where_the_dashboard_is() {
    if !toolchain("background_says_where_the_dashboard_is") {
        return;
    }
    let p = Project::new("restart-ui");
    let port = free_port().to_string();
    let v = p.json(&["--background", "--ui-port", &port], 0);
    let url = v["data"]["dashboard"].as_str().unwrap_or_default();
    assert!(url.starts_with("http://127.0.0.1:"), "{v:#}");
    assert!(url.contains("/#t="), "{url}");
    // The same for who starts it again, as text too, and for nobody else.
    let out = p.dev(&["--background"]).run();
    assert!(
        out.stdout.contains(&format!("  Dashboard: {url}\n")),
        "{}",
        out.dump()
    );
    let status = p.json(&["status"], 0).to_string();
    assert!(!status.contains("#t="), "{status}");
}
