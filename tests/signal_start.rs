//! What the first `giong::signal::listen` of a process cannot start, a later
//! one does. The case runs in a child process of its own: it uses up the
//! descriptors, and what is under test happens once per process.
#![cfg(unix)]

use std::fs::File;
use std::future::{poll_fn, Future};
use std::pin::pin;
use std::process::Command;
use std::sync::Barrier;
use std::time::Duration;

use giong::signal::{self, SignalKind};

const CHILD: &str = "GIONG_SIGNAL_START_CHILD";

/// Lowers the limit on open files, then opens files until none is left.
fn use_up_descriptors() -> Vec<File> {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: each call is given a valid struct.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim), 0);
        lim.rlim_cur = 128;
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &lim), 0);
    }
    let mut files = Vec::new();
    loop {
        match File::open("/dev/null") {
            Ok(file) => files.push(file),
            Err(e) => {
                assert_eq!(e.raw_os_error(), Some(libc::EMFILE), "{e}");
                return files;
            }
        }
    }
}

/// What `signal` does: a handler, or `SIG_DFL` or `SIG_IGN` (under `nohup`).
fn action(signal: i32) -> libc::sighandler_t {
    // SAFETY: only asks for the action, into a valid struct.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        assert_eq!(libc::sigaction(signal, std::ptr::null(), &mut action), 0);
        action.sa_sigaction
    }
}

/// How many threads hand out the signals.
#[cfg(target_os = "linux")]
fn signal_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
        .filter(|name| name.trim_end() == "giong-signal")
        .count()
}

/// The first call found no descriptor for its pipe, and its error was the
/// answer to every call after it, for the life of the process.
#[test]
fn a_first_listen_that_fails_is_not_the_answer_to_every_later_one() {
    if std::env::var_os(CHILD).is_none() {
        let name = "a_first_listen_that_fails_is_not_the_answer_to_every_later_one";
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{}\n{stdout}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    let before = action(libc::SIGHUP);
    let mut files = use_up_descriptors();
    // None is free, then one, where the pipe needs two.
    for free in 0..2 {
        let e = signal::listen(SignalKind::HANGUP).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EMFILE), "{e}");
        assert_eq!(action(libc::SIGHUP), before, "a handler without a thread");
        if free == 0 {
            files.pop();
        }
    }
    // The one that was free still is, and no other.
    files.push(File::open("/dev/null").expect("a descriptor left behind"));
    assert!(File::open("/dev/null").is_err());
    drop(files);

    // Two at once: both listen, and one thread serves both.
    let together = Barrier::new(2);
    let listen = |kind| {
        together.wait();
        signal::listen(kind)
    };
    let (hangups, users) = std::thread::scope(|s| {
        let other = s.spawn(|| listen(SignalKind::USER1));
        (listen(SignalKind::HANGUP), other.join().unwrap())
    });
    let mut both = [
        (hangups.expect("the descriptors are back"), libc::SIGHUP),
        (users.expect("the descriptors are back"), libc::SIGUSR1),
    ];
    giong::block_on(async {
        for (signals, signal) in &mut both {
            let mut next = pin!(signals.recv());
            let mut raised = false;
            // Raised once the task waits: only the thread can wake it then.
            let woken = poll_fn(|cx| {
                let came = next.as_mut().poll(cx);
                if !raised {
                    assert!(came.is_pending());
                    // SAFETY: sends a signal that has a handler to this thread.
                    assert_eq!(unsafe { libc::raise(*signal) }, 0);
                    raised = true;
                }
                came
            });
            giong::time::timeout(Duration::from_secs(60), woken)
                .await
                .expect("the signal was not handed out");
        }
    });
    #[cfg(target_os = "linux")]
    assert_eq!(signal_threads(), 1);
}
