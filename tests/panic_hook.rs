//! `observe::install_panic_hook`: a panic on a worker is reported at once,
//! and its backtrace is symbolized on another thread. Each test runs itself
//! again in a child process, where it can set `RUST_BACKTRACE` and install
//! the hook (both process-wide) without touching other tests.

use std::process::Command;
use std::time::{Duration, Instant};

const CHILD: &str = "GIONG_TEST_PANIC_HOOK_CHILD";

/// Runs test `name` in a child with `RUST_BACKTRACE=backtrace`; its
/// standard error.
fn run_child(name: &str, backtrace: &str) -> String {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env("RUST_BACKTRACE", backtrace)
        .env_remove("RUST_LIB_BACKTRACE")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "{}{stderr}",
        String::from_utf8_lossy(&out.stdout)
    );
    stderr
}

/// Runs test `name` in a child with `RUST_BACKTRACE=1` until its standard
/// error, read as it comes, satisfies `done` (then the child is stopped)
/// or the child ends; its standard error. How long symbolizing takes on the
/// reporting thread is not known in advance (seconds under
/// ThreadSanitizer), so the child waits and the parent decides.
fn run_child_until(name: &str, done: fn(&str) -> bool) -> String {
    use std::io::Read;
    use std::sync::{Arc, Mutex};
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env("RUST_BACKTRACE", "1")
        .env_remove("RUST_LIB_BACKTRACE")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let text = Arc::new(Mutex::new(String::new()));
    let reader = {
        let (mut err, text) = (child.stderr.take().unwrap(), text.clone());
        std::thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n @ 1..) = err.read(&mut buf) {
                text.lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        })
    };
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if done(&text.lock().unwrap()) || Instant::now() > deadline {
            let _ = child.kill();
            break;
        }
        if child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.wait();
    reader.join().unwrap();
    let text = text.lock().unwrap().clone();
    text
}

#[inline(never)]
fn handler_that_panics() {
    panic!("the handler gave up");
}

/// In the child: a task on a worker panics, and the worker goes on.
fn panic_on_a_worker() -> Duration {
    giong::observe::install_panic_hook();
    giong::block_on(async {
        let started = Instant::now();
        let task = giong::spawn(async { handler_that_panics() });
        assert!(task.await.unwrap_err().is_panic());
        let took = started.elapsed();
        // The worker serves the next task as usual.
        assert_eq!(giong::spawn(async { 7 }).await.unwrap(), 7);
        took
    })
}

#[test]
fn a_worker_s_panic_is_reported_and_its_backtrace_symbolized_elsewhere() {
    let name = "a_worker_s_panic_is_reported_and_its_backtrace_symbolized_elsewhere";
    if std::env::var_os(CHILD).is_some() {
        let took = panic_on_a_worker();
        eprintln!("worker held for {took:?}");
        // The reporting thread writes the backtrace meanwhile; the parent
        // stops this process once it has read it.
        std::thread::sleep(Duration::from_secs(120));
        return;
    }
    let err = run_child_until(name, |err| {
        err.find("stack backtrace of the panic in thread '")
            .is_some_and(|at| err[at..].contains("handler_that_panics"))
            && err.contains("worker held for")
    });
    let first = err.find("panicked at").expect(&err);
    assert!(err[first..].contains("tests/panic_hook.rs"), "{err}");
    assert!(err.contains("the handler gave up"), "{err}");
    // `block_on` runs the worker on the calling thread, which keeps its name.
    let trace = err
        .find("stack backtrace of the panic in thread '")
        .expect(&err);
    assert!(err[trace..].contains("' at tests/panic_hook.rs:"), "{err}");
    assert!(trace > first, "{err}");
    assert!(err[trace..].contains("handler_that_panics"), "{err}");
}

#[test]
fn without_rust_backtrace_only_the_panic_is_reported() {
    let name = "without_rust_backtrace_only_the_panic_is_reported";
    if std::env::var_os(CHILD).is_some() {
        panic_on_a_worker();
        std::thread::sleep(Duration::from_millis(200));
        return;
    }
    let err = run_child(name, "0");
    assert!(err.contains("panicked at"), "{err}");
    assert!(err.contains("the handler gave up"), "{err}");
    assert!(!err.contains("stack backtrace"), "{err}");
}

#[test]
fn a_panic_off_the_workers_goes_to_the_hook_installed_before() {
    let name = "a_panic_off_the_workers_goes_to_the_hook_installed_before";
    if std::env::var_os(CHILD).is_some() {
        std::panic::set_hook(Box::new(|_| eprintln!("the program's own hook")));
        giong::observe::install_panic_hook();
        // A plain thread, then a blocking-pool thread: not workers.
        assert!(std::thread::spawn(|| panic!("off")).join().is_err());
        giong::block_on(async {
            let job = giong::spawn_blocking(|| panic!("blocking"));
            assert!(job.await.is_err());
        });
        return;
    }
    let err = run_child(name, "1");
    assert_eq!(err.matches("the program's own hook").count(), 2, "{err}");
    assert!(!err.contains("panicked at"), "{err}");
}
