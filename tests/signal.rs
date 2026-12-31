#![cfg(unix)]
//! Signals as streams. In a test binary of their own: handlers are
//! process-wide.

use std::future::Future;
use std::time::{Duration, Instant};

use giong::error::{self, Code};
use giong::signal::{self, SignalKind};
use giong::time::{sleep, timeout};

/// Sends `signal` to a short-lived thread of its own. A signal sent to the
/// whole process may land on a worker waiting in `kevent` or `io_uring_enter`,
/// and ThreadSanitizer holds it back until that thread next calls a function
/// it intercepts, which a waiting worker never does. `raise` and the thread's
/// exit are intercepted, so the handler runs before `join` returns.
fn raise(signal: i32) {
    std::thread::spawn(move || {
        // SAFETY: sends a signal to this thread; the process has a handler.
        assert_eq!(unsafe { libc::raise(signal) }, 0);
    })
    .join()
    .unwrap();
}

#[test]
fn every_listener_sees_a_delivery() {
    giong::block_on(async {
        let mut a = signal::listen(SignalKind::USER1).unwrap();
        let mut b = signal::listen(SignalKind::USER1).unwrap();
        assert_eq!(a.kind(), SignalKind::USER1);
        raise(libc::SIGUSR1);
        timeout(Duration::from_secs(5), a.recv()).await.unwrap();
        timeout(Duration::from_secs(5), b.recv()).await.unwrap();
        // Nothing more is pending.
        assert!(timeout(Duration::from_millis(50), a.recv()).await.is_err());
    });
}

#[test]
fn deliveries_while_nobody_waits_are_kept_and_coalesce() {
    giong::block_on(async {
        let mut s = signal::listen(SignalKind::USER2).unwrap();
        raise(libc::SIGUSR2);
        raise(libc::SIGUSR2);
        sleep(Duration::from_millis(50)).await;
        timeout(Duration::from_secs(5), s.recv()).await.unwrap();
        assert!(timeout(Duration::from_millis(50), s.recv()).await.is_err());
    });
}

/// The thread that hands out the signals calls the waker of whoever waits for
/// one. A waker of the application that panicked there ended it, and no signal
/// woke anybody after that.
#[test]
fn a_waker_that_panics_does_not_end_the_signals() {
    struct Panics;
    impl std::task::Wake for Panics {
        fn wake(self: std::sync::Arc<Self>) {
            panic!("this waker panics");
        }
    }
    giong::block_on(async {
        let mut first = signal::listen(SignalKind::PIPE).unwrap();
        let mut second = signal::listen(SignalKind::PIPE).unwrap();
        let waker = std::task::Waker::from(std::sync::Arc::new(Panics));
        let mut recv = Box::pin(first.recv());
        let polled = recv
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker));
        assert!(polled.is_pending());
        for _ in 0..2 {
            let waits = giong::spawn(async move {
                timeout(Duration::from_secs(20), second.recv())
                    .await
                    .unwrap();
                second
            });
            sleep(Duration::from_millis(10)).await;
            raise(libc::SIGPIPE);
            let start = Instant::now();
            second = waits.await.unwrap();
            // A look at the end of the timeout finds a signal nobody told of.
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "nobody was woken"
            );
        }
        // The one it was to tell of is there.
        recv.await;
    });
}

#[test]
fn a_listener_on_another_thread_is_woken() {
    let mut s = signal::listen(SignalKind::WINDOW_CHANGE).unwrap();
    let waiter = std::thread::spawn(move || {
        giong::block_on(async move {
            timeout(Duration::from_secs(5), s.recv()).await.unwrap();
        })
    });
    std::thread::sleep(Duration::from_millis(50));
    raise(libc::SIGWINCH);
    waiter.join().unwrap();
}

#[test]
fn a_handled_signal_no_longer_ends_the_process() {
    giong::block_on(async {
        let mut s = signal::listen(SignalKind::HANGUP).unwrap();
        drop(signal::listen(SignalKind::HANGUP).unwrap());
        raise(libc::SIGHUP);
        timeout(Duration::from_secs(5), s.recv()).await.unwrap();
        drop(s);
        // Still alive after a delivery with no listener at all.
        raise(libc::SIGHUP);
        sleep(Duration::from_millis(20)).await;
    });
}

#[test]
#[cfg(target_os = "linux")]
fn real_time_signals_work() {
    giong::block_on(async {
        let rt = libc::SIGRTMIN() + 3;
        let mut s = signal::listen(SignalKind::from_raw(rt)).unwrap();
        raise(rt);
        timeout(Duration::from_secs(5), s.recv()).await.unwrap();
    });
}

#[test]
fn signals_that_cannot_be_listened_for_have_a_code() {
    for signal in [
        libc::SIGKILL,
        libc::SIGSTOP,
        libc::SIGSEGV,
        libc::SIGBUS,
        libc::SIGILL,
        libc::SIGFPE,
        0,
        -1,
        65,
        32,
    ] {
        let err = signal::listen(SignalKind::from_raw(signal)).unwrap_err();
        assert_eq!(error::code(&err), Some(Code::SignalNotAllowed), "{signal}");
    }
}

#[test]
#[cfg(target_os = "linux")]
fn sigchld_arrives_when_a_child_exits() {
    giong::block_on(async {
        let mut s = signal::listen(SignalKind::CHILD).unwrap();
        let mut child = giong::process::Command::new("true").spawn().unwrap();
        timeout(Duration::from_secs(5), s.recv()).await.unwrap();
        // Listening did not reap it.
        assert!(child.wait().await.unwrap().success());
    });
}

/// `SIGTERM` listened for here still shuts down a runtime built with
/// `shutdown_on_signals`, whichever was set up first.
#[test]
fn a_sigterm_listener_and_shutdown_on_signals_work_together() {
    let mut early = signal::listen(SignalKind::TERMINATE).unwrap();
    giong::Builder::new()
        .workers(1)
        .shutdown_on_signals(true)
        .build()
        .unwrap()
        .run(|_| async {
            let mut late = signal::listen(SignalKind::TERMINATE).unwrap();
            raise(libc::SIGTERM);
            timeout(Duration::from_secs(5), late.recv()).await.unwrap();
            timeout(Duration::from_secs(5), giong::shutdown_signal())
                .await
                .unwrap();
        })
        .unwrap();
    giong::block_on(async move {
        timeout(Duration::from_secs(5), early.recv()).await.unwrap();
    });
}

/// The thread that tells the listeners serves them all: a waker that panics
/// costs none of the others its signal.
#[test]
fn a_waker_that_panics_costs_no_other_listener_its_signal() {
    use std::sync::mpsc::{channel, Sender};
    use std::sync::Arc;
    use std::task::{Context, Wake, Waker};

    /// Says that it was called, or panics.
    struct Told(Option<Sender<()>>);
    impl Wake for Told {
        fn wake(self: Arc<Self>) {
            let told = self.0.as_ref().expect("a listener's waker");
            told.send(()).unwrap();
        }
    }

    let (tx, rx) = channel();
    let mut listeners = [None, Some(tx)].map(|told| {
        let listener = signal::listen(SignalKind::CHILD).unwrap();
        (listener, Waker::from(Arc::new(Told(told))))
    });
    for _ in 0..2 {
        for (listener, waker) in &mut listeners {
            let polled = listener.poll_recv(&mut Context::from_waker(waker));
            assert!(polled.is_pending());
        }
        raise(libc::SIGCHLD);
        rx.recv_timeout(Duration::from_secs(30)).unwrap();
        for (listener, waker) in &mut listeners {
            let polled = listener.poll_recv(&mut Context::from_waker(waker));
            assert!(polled.is_ready());
        }
    }
}
