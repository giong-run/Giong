//! What the first log line of a process cannot start, a later one does. The
//! case runs in a child process of its own: it uses up the address space, and
//! the thread that writes the log is started once per process. A sanitizer
//! maps far more than the limit set here.
#![cfg(all(target_os = "linux", not(any(giong_tsan, giong_asan))))]

use std::hint::black_box;
use std::io::Write;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use giong_web::middleware::Logger;
use giong_web::{App, Error, Req, Request, Response, Router, Sink};

const CHILD: &str = "GIONG_LOG_START_CHILD";

/// Takes what the limit leaves of the address space, but for less than a
/// thread's stack of 2 MiB.
fn use_up_address_space() -> Vec<Vec<u8>> {
    const SPARE: usize = 512 << 10;
    let spare = black_box(Vec::<u8>::with_capacity(SPARE));
    let mut taken = Vec::with_capacity(64);
    let mut size = 1 << 30;
    while size >= SPARE {
        let mut room = Vec::new();
        match room.try_reserve_exact(size) {
            Ok(()) => taken.push(black_box(room)),
            Err(_) => size /= 2,
        }
    }
    drop(spare);
    taken
}

fn a_thread_starts() -> bool {
    match thread::Builder::new().spawn(|| ()) {
        Ok(thread) => thread.join().is_ok(),
        Err(_) => false,
    }
}

/// A line of the test's own, on the stream that the log goes to.
fn mark(text: &str) {
    let line = format!("\n== {text}\n");
    std::io::stdout().lock().write_all(line.as_bytes()).unwrap();
}

fn app(sink: Sink) -> App {
    async fn hi(_: Req) -> Result<Response, Error> {
        Ok(Response::text("hi"))
    }
    Router::new()
        .get("/{name}", hi)
        .layer(Logger::new(sink))
        .build(())
}

async fn get(app: &App, name: &str) {
    let raw = format!("GET /{name} HTTP/1.1\r\nHost: t\r\n\r\n");
    let req = Request::from_bytes(raw.as_bytes()).unwrap();
    assert_eq!(app.handle(req).await.status(), 200);
}

/// The paths of the requests logged in `output`, and the marks.
fn logged(output: &[u8]) -> Vec<String> {
    let path = |line: &str| {
        let (_, rest) = line.split_once("\"path\":\"")?;
        Some(rest.split('"').next()?.to_owned())
    };
    String::from_utf8_lossy(output)
        .lines()
        .filter_map(|l| path(l).or_else(|| l.starts_with("== ").then(|| l.to_owned())))
        .collect()
}

/// The first line found no room for the writer's thread, and every line of the
/// process then went to a buffer that nobody read.
#[test]
fn a_first_line_without_a_thread_does_not_end_the_log() {
    if std::env::var_os(CHILD).is_some() {
        return child();
    }
    let name = "a_first_line_without_a_thread_does_not_end_the_log";
    let out = Command::new("sh")
        .args(["-c", "ulimit -S -v 4194304 && exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "{}\n{stdout}\n{stderr}",
        out.status
    );
    // Written at once while there is no thread, and each line once.
    let mut lines = logged(&out.stdout);
    assert_eq!(lines.len(), 8, "{stdout}\n{stderr}");
    lines[3..7].sort_unstable();
    let want = [
        "/first", "/second", "== room", "/a", "/b", "/c", "/d", "== end",
    ];
    assert_eq!(lines, want);
    assert_eq!(logged(&out.stderr), ["/error"], "{stderr}");
}

fn child() {
    giong::block_on(async {
        let (out, err) = (app(Sink::Stdout), app(Sink::Stderr));
        let taken = use_up_address_space();
        assert!(!a_thread_starts());
        get(&out, "first").await;
        get(&err, "error").await;
        get(&out, "second").await;
        // Nothing waits for a writer that is not there: at once, unless the
        // machine pauses, where it took 2 s each time.
        let at_once = |_| {
            let start = Instant::now();
            giong_web::flush_logs();
            start.elapsed() < Duration::from_secs(1)
        };
        assert!((0..5).any(at_once));
        assert!(!a_thread_starts());
        mark("room");
        drop(taken);
    });
    assert!(a_thread_starts());

    // Four at once: one of them starts the writer. They look for each other
    // instead of sleeping, so that they go on at the same time.
    let ready = AtomicUsize::new(0);
    thread::scope(|s| {
        for name in ["a", "b", "c", "d"] {
            let ready = &ready;
            s.spawn(move || {
                giong::block_on(async {
                    let app = app(Sink::Stdout);
                    ready.fetch_add(1, Ordering::SeqCst);
                    while ready.load(Ordering::SeqCst) < 4 {
                        thread::yield_now();
                    }
                    get(&app, name).await;
                });
            });
        }
    });
    // Each waits 2 s at most, and not at all for a writer that keeps up.
    for _ in 0..15 {
        giong_web::flush_logs();
    }
    mark("end");
    let writers = std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
        .filter(|name| name.trim_end() == "giong-web-log")
        .count();
    assert_eq!(writers, 1);
}
