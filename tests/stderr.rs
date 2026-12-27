//! What giong has to say goes to stderr, and is lost when nobody reads that
//! any more: the log collector at the other end of the pipe has ended, say.
//! `eprintln!` panics then, and took the worker or the task down with it.
#![cfg(unix)]

use std::process::{Command, Stdio};

use giong::sandbox::{FileAccess, Sandbox};

const CASE: &str = "GIONG_STDERR_CASE";

/// Runs `case` in a child process whose stderr is a pipe that nobody reads.
fn run_case(case: &str, env: &[(&str, &str)]) {
    // LeakSanitizer checks for leaks at exit by attaching to the process
    // with ptrace, which a sealed process refuses (scripts/check.sh asan).
    let asan = std::env::var("ASAN_OPTIONS").unwrap_or_default();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(CASE, case)
        .env("ASAN_OPTIONS", format!("{asan} detect_leaks=0"))
        .env_remove("GIONG_SANDBOX")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stderr.take());
    // The child goes on when its stdin ends, which is after that.
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{case}: {}\n{stdout}",
        out.status
    );
}

/// The child: runs the case its parent named.
#[test]
fn child() {
    let Ok(case) = std::env::var(CASE) else {
        return;
    };
    std::io::read_to_string(std::io::stdin()).unwrap();
    // As nobody reads it, this fails.
    let said = std::io::Write::write_all(&mut std::io::stderr(), b"anybody there?\n");
    assert_eq!(said.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
    match case.as_str() {
        "audit" => audit(),
        "seal" => seal(),
        other => panic!("unknown case {other}"),
    }
}

fn audit() {
    let sandbox = Sandbox::audit().files(FileAccess::None);
    let read = async { giong::fs::read(std::env::current_exe().unwrap()).await };
    let here = giong::Builder::new().sandbox(sandbox).block_on(read);
    here.unwrap().expect("an audit refuses nothing");
}

fn seal() {
    let sandbox = Sandbox::best_effort();
    let sealed = giong::Builder::new()
        .sandbox(sandbox)
        .block_on(giong::sandbox::seal());
    sealed.unwrap().expect("a best effort is made");
}

/// The line of an audit is written by the task whose operation it is about.
#[test]
fn an_audit_that_nobody_reads_ends_no_task() {
    run_case("audit", &[]);
}

/// So are the layers that a sandbox runs without, by a worker as it starts
/// and by the seal.
#[cfg(target_os = "linux")]
#[test]
fn a_sandbox_that_nobody_hears_of_starts() {
    run_case("seal", &[]);
    run_case("seal", &[("GIONG_DRIVER", "epoll")]);
}
