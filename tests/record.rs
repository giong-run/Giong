//! Record and replay (feature `unstable-record`): a replay of a recording
//! sees exactly what the recorded run saw, without the kernel.

#![cfg(all(feature = "unstable-record", unix))]

use std::cell::RefCell;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use giong::error::Code;
use giong::net::{TcpListener, TcpStream};
use giong::record::Recording;
use giong::Builder;

/// A fresh directory under the target directory, for one test.
fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("record")
        .join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Microseconds since `start` on giong's clock: differs from run to run,
/// and must not in a replay.
fn micros(start: std::time::Instant) -> u128 {
    giong::time::turn_clock()
        .saturating_duration_since(start)
        .as_micros()
}

/// A program whose output depends on timing: clients race to an echo
/// server, each after a sleep, under a timeout; a file is written and
/// read back. Two real runs almost never print the same thing.
async fn program(file: PathBuf) -> Vec<String> {
    let log = Rc::new(RefCell::new(Vec::new()));
    let start = giong::time::turn_clock();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    giong::spawn(async move {
        loop {
            let Ok(stream) = listener.accept().await else {
                return;
            };
            giong::spawn(async move {
                loop {
                    let Ok(bytes) = stream.recv().await else {
                        return;
                    };
                    if bytes.is_empty() {
                        return;
                    }
                    let mut reply = b"echo:".to_vec();
                    reply.extend_from_slice(&bytes);
                    if stream.write_all(reply).await.0.is_err() {
                        return;
                    }
                }
            });
        }
    });

    let mut clients = Vec::new();
    for i in 0..4u64 {
        let log = log.clone();
        clients.push(giong::spawn(async move {
            giong::time::sleep(Duration::from_micros(200 * (4 - i))).await;
            let stream = TcpStream::connect(addr).await.unwrap();
            let msg = format!("client {i} at {}us", micros(start));
            stream.write_all(msg.clone().into_bytes()).await.0.unwrap();
            let got = giong::time::timeout(Duration::from_millis(500), stream.recv()).await;
            let line = match got {
                Ok(Ok(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
                Ok(Err(e)) => format!("error {e}"),
                Err(_) => "timed out".to_owned(),
            };
            log.borrow_mut()
                .push(format!("{line} (done at {}us)", micros(start)));
        }));
    }
    for c in clients {
        c.await.unwrap();
    }

    let contents = format!("written at {}us", micros(start));
    giong::fs::write(&file, contents.into_bytes())
        .await
        .unwrap();
    let back = giong::fs::read(&file).await.unwrap();
    log.borrow_mut()
        .push(format!("file: {}", String::from_utf8_lossy(&back)));
    let answer = giong::spawn_blocking(|| 6 * 7).await.unwrap();
    log.borrow_mut().push(format!("blocking: {answer}"));

    let lines = log.borrow().clone();
    lines
}

fn record(dir: &Path, file: &Path) -> Vec<String> {
    Builder::new()
        .record(dir)
        .block_on(program(file.to_owned()))
        .unwrap()
}

fn replay(dir: &Path, file: &Path) -> Vec<String> {
    Builder::new()
        .replay(dir.join("worker-0.giongrec"))
        .block_on(program(file.to_owned()))
        .unwrap()
}

/// The message of the panic `f` raises.
fn panic_message(f: impl FnOnce()) -> String {
    let err = panic::catch_unwind(AssertUnwindSafe(f)).expect_err("expected a panic");
    match err.downcast::<String>() {
        Ok(s) => *s,
        Err(err) => err.downcast_ref::<&str>().unwrap().to_string(),
    }
}

#[test]
fn a_replay_sees_what_the_recorded_run_saw() {
    let dir = scratch("same");
    let file = dir.join("data.txt");
    let recorded = record(&dir, &file);
    assert_eq!(recorded.len(), 6, "{recorded:#?}");

    // The file is gone: replay reads what the recorded run read.
    std::fs::remove_file(&file).unwrap();
    let replayed = replay(&dir, &file);
    assert_eq!(replayed, recorded);
    assert!(!file.exists(), "replay wrote to the disk");

    // And again: a recording replays as often as needed.
    assert_eq!(replay(&dir, &file), recorded);

    let rec = Recording::open(dir.join("worker-0.giongrec")).unwrap();
    assert!(rec.is_complete());
    assert_eq!((rec.worker(), rec.workers()), (0, 1));
    let mut text = Vec::new();
    rec.dump(&mut text).unwrap();
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains("poll main task"), "{text}");
    assert!(text.contains("clock read"), "{text}");
    assert!(
        rec.events().any(|e| e.data().starts_with(b"echo:client")),
        "{text}"
    );
}

#[test]
fn two_recordings_of_one_program_differ_and_say_where() {
    let a = scratch("diff-a");
    let b = scratch("diff-b");
    record(&a, &a.join("f"));
    record(&b, &b.join("f"));
    let ra = Recording::open(a.join("worker-0.giongrec")).unwrap();
    let rb = Recording::open(b.join("worker-0.giongrec")).unwrap();
    assert_eq!(ra.first_difference(&ra), None);
    // Clock reads differ at the least.
    let at = ra.first_difference(&rb).expect("two real runs differ");
    assert!(at < ra.len().max(rb.len()));
}

#[test]
fn a_program_that_asks_for_something_else_diverges() {
    let dir = scratch("diverge");
    let file = dir.join("data.txt");
    record(&dir, &file);
    let message = panic_message(|| {
        let _ = Builder::new()
            .replay(dir.join("worker-0.giongrec"))
            .block_on(async {
                // The recorded program bound a listener and spawned; this
                // one reads a file first.
                let _ = giong::fs::read("/etc/hostname").await;
            });
    });
    assert!(message.starts_with("GIONG-E0042"), "{message}");
    assert!(message.contains("event #"), "{message}");
}

#[test]
fn a_recording_cut_short_replays_up_to_its_end() {
    let dir = scratch("cut");
    let file = dir.join("data.txt");
    record(&dir, &file);
    let path = dir.join("worker-0.giongrec");
    let bytes = std::fs::read(&path).unwrap();
    // A process killed in the middle of writing: a torn last event.
    let cut = dir.join("cut.giongrec");
    std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
    let rec = Recording::open(&cut).unwrap();
    assert!(!rec.is_complete());
    let message = panic_message(|| {
        let _ = Builder::new().replay(&cut).block_on(program(file.clone()));
    });
    assert!(message.starts_with("GIONG-E0044"), "{message}");
    assert!(message.contains("crashed"), "{message}");
}

#[test]
fn a_file_that_is_no_recording_is_refused_with_its_code() {
    let dir = scratch("invalid");
    let path = dir.join("worker-0.giongrec");
    std::fs::write(&path, b"not a recording").unwrap();
    let err = Recording::open(&path).unwrap_err();
    assert_eq!(giong::error::code(&err), Some(Code::RecordingInvalid));
    let err = Builder::new().replay(&path).block_on(async {}).unwrap_err();
    assert_eq!(giong::error::code(&err), Some(Code::RecordingInvalid));
}

#[test]
fn a_recording_that_cannot_be_created_fails_the_start_with_its_code() {
    let dir = scratch("unwritable");
    let blocker = dir.join("file");
    std::fs::write(&blocker, b"").unwrap();
    // A directory cannot be made under a file.
    let err = Builder::new()
        .record(blocker.join("sub"))
        .block_on(async {})
        .unwrap_err();
    assert_eq!(giong::error::code(&err), Some(Code::RecordFailed));
}

#[test]
fn work_from_another_thread_is_refused_by_replay() {
    let dir = scratch("foreign");
    Builder::new()
        .workers(2)
        .record(&dir)
        .build()
        .unwrap()
        .run(|worker| async move {
            if worker == 0 {
                giong::handle().spawn_on(1, || async {}).await.unwrap();
            }
            giong::time::sleep(Duration::from_millis(20)).await;
        })
        .unwrap();
    // Worker 1 ran work sent from worker 0.
    let message = panic_message(|| {
        let _ = Builder::new()
            .replay(dir.join("worker-1.giongrec"))
            .build()
            .unwrap()
            .run(|worker| async move {
                if worker == 0 {
                    giong::handle().spawn_on(1, || async {}).await.unwrap();
                }
                giong::time::sleep(Duration::from_millis(20)).await;
            });
    });
    assert!(message.starts_with("GIONG-E0043"), "{message}");
}

/// Datagrams, a channel between tasks, a scope whose deadline cuts a slow
/// child, and tasks that yield: all replay as recorded.
async fn datagrams_and_scopes() -> Vec<String> {
    let log = Rc::new(RefCell::new(Vec::new()));
    let start = giong::time::turn_clock();
    let server = giong::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    giong::spawn(async move {
        while let Ok((d, from)) = server.recv_from().await {
            let mut reply = b"pong:".to_vec();
            reply.extend_from_slice(d.as_slice());
            let _ = server.send_to(reply, from).await;
        }
    });
    let (tx, mut rx) = giong::sync::mpsc::bounded::<String>(2);
    for i in 0..3 {
        let tx = tx.clone();
        giong::spawn(async move {
            let client = giong::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            for _ in 0..i {
                giong::yield_now().await;
            }
            client
                .send_to(format!("ping {i}").into_bytes(), addr)
                .await
                .0
                .unwrap();
            let got = client.recv().await.unwrap();
            let _ = tx
                .send(format!(
                    "{} after {}us",
                    String::from_utf8_lossy(got.as_slice()),
                    micros(start)
                ))
                .await;
        });
    }
    drop(tx);
    while let Some(line) = rx.recv().await {
        log.borrow_mut().push(line);
    }
    let scope = giong::task::Scope::with_timeout(Duration::from_millis(5));
    let out = scope
        .run(async {
            drop(scope.spawn(async {
                giong::time::sleep(Duration::from_secs(10)).await;
                Ok(())
            }));
            giong::time::sleep(Duration::from_secs(10)).await;
            Ok(())
        })
        .await;
    log.borrow_mut().push(format!(
        "scope: {:?} at {}us",
        out.map_err(|e| e.kind()),
        micros(start)
    ));
    let lines = log.borrow().clone();
    lines
}

#[test]
fn datagrams_channels_and_deadlines_replay_as_recorded() {
    let dir = scratch("udp");
    let recorded = Builder::new()
        .record(&dir)
        .block_on(datagrams_and_scopes())
        .unwrap();
    assert_eq!(recorded.len(), 4, "{recorded:#?}");
    assert!(
        recorded[3].starts_with("scope: Err(TimedOut)"),
        "{recorded:#?}"
    );
    let replayed = Builder::new()
        .replay(dir.join("worker-0.giongrec"))
        .block_on(datagrams_and_scopes())
        .unwrap();
    assert_eq!(replayed, recorded);
}

/// Descriptors passed over a Unix socket: the replay hands the program
/// stand-ins it owns, and reads through them replay as recorded. Passing
/// descriptors over a stream socket is Linux-only (`send_with_fds`).
#[cfg(target_os = "linux")]
async fn passing_descriptors(file: PathBuf) -> Vec<String> {
    use std::os::fd::{AsFd, OwnedFd};
    let mut log = Vec::new();
    std::fs::write(&file, b"passed along").ok();
    let (a, b) = giong::net::UnixStream::pair().unwrap();
    let opened = giong::fs::File::open(&file).await.unwrap();
    let sent = std::fs::File::open("/dev/null").unwrap();
    let (res, _) = a.send_with_fds(b"x".to_vec(), &[sent.as_fd()]).await;
    log.push(format!("sent {}", res.unwrap()));
    let (res, buf) = b.recv_with_fds(vec![0u8; 8]).await;
    let (n, fds): (usize, Vec<OwnedFd>) = res.unwrap();
    log.push(format!(
        "got {:?} and {} descriptor(s)",
        &buf[..n],
        fds.len()
    ));
    drop(fds);
    let (res, buf) = opened.read_at(vec![0u8; 64], 0).await;
    let n = res.unwrap();
    log.push(String::from_utf8_lossy(&buf[..n]).into_owned());
    log
}

#[cfg(target_os = "linux")]
#[test]
fn passed_descriptors_replay_as_stand_ins() {
    let dir = scratch("fds");
    let file = dir.join("data.txt");
    let recorded = Builder::new()
        .record(&dir)
        .block_on(passing_descriptors(file.clone()))
        .unwrap();
    assert_eq!(recorded[1], "got [120] and 1 descriptor(s)");
    assert_eq!(recorded[2], "passed along");
    // The replay reads what the recorded run read, not what is on disk.
    std::fs::write(&file, b"changed since").unwrap();
    let replayed = Builder::new()
        .replay(dir.join("worker-0.giongrec"))
        .block_on(passing_descriptors(dir.join("elsewhere.txt")))
        .unwrap();
    assert_eq!(replayed, recorded);
}

/// Fills the queue of the receiver at `path`, whatever length the system gives
/// it: from other sockets, each until its own buffer is used up. Returns the
/// number of messages.
#[cfg(target_os = "linux")]
fn fill_queue(path: &Path) -> usize {
    let mut queued = 0;
    loop {
        let other = std::os::unix::net::UnixDatagram::unbound().unwrap();
        other.set_nonblocking(true).unwrap();
        let refused = (0..).find(|_| other.send_to(b"another's", path).is_err());
        match refused.unwrap() {
            0 => return queued,
            sent => queued += sent,
        }
    }
}

/// Senders that wait for a full receiver, by address and connected, next to
/// a receiver that takes its time.
#[cfg(target_os = "linux")]
async fn senders_of_a_full_receiver(path: PathBuf) -> Vec<String> {
    use giong::net::UnixDatagram;
    let _ = std::fs::remove_file(&path);
    let receiver = UnixDatagram::bind(&path).unwrap();
    // Full from the start.
    let queued = fill_queue(&path);
    for sender in 0..4 {
        let path = path.clone();
        giong::spawn(async move {
            let socket = UnixDatagram::unbound().unwrap();
            let connected = sender % 2 == 0;
            if connected {
                socket.connect(&path).unwrap();
            }
            for i in 0..20 {
                let message = format!("{sender}: {i}").into_bytes();
                let res = if connected {
                    socket.send(message).await.0
                } else {
                    socket.send_to(message, &path).await.0
                };
                res.unwrap();
            }
        });
    }
    let start = giong::time::turn_clock();
    let mut got = Vec::new();
    for n in 0..queued + 80 {
        if n % 8 == 0 {
            giong::time::sleep(Duration::from_millis(1)).await;
        }
        let (res, message) = receiver.recv(Vec::with_capacity(64)).await;
        res.unwrap();
        let message = String::from_utf8(message).unwrap();
        got.push(format!("{message} at {}us", micros(start)));
    }
    got
}

/// Whether there is room is the kernel's word, which a replay must not ask.
#[cfg(target_os = "linux")]
#[test]
fn waits_for_a_full_receiver_replay_as_recorded() {
    let dir = scratch("room");
    // A path short enough for a socket, whatever the target directory.
    let path = std::env::temp_dir().join(format!("giong-{}-record.sock", std::process::id()));
    let recorded = Builder::new()
        .record(&dir)
        .block_on(senders_of_a_full_receiver(path.clone()))
        .unwrap();
    let file = dir.join("worker-0.giongrec");
    let asked = Recording::open(&file)
        .unwrap()
        .events()
        .filter(|event| event.to_string().contains("has room"))
        .count();
    assert!(asked > 0, "no sender had to wait");
    let replayed = Builder::new()
        .replay(&file)
        .block_on(senders_of_a_full_receiver(path.clone()))
        .unwrap();
    assert_eq!(replayed, recorded);
    let _ = std::fs::remove_file(&path);
}

/// A message that waits for a full receiver, in a process that has `spare`
/// descriptors left.
#[cfg(target_os = "linux")]
async fn a_late_message(path: PathBuf, spare: u64) -> String {
    use giong::net::UnixDatagram;
    let _ = std::fs::remove_file(&path);
    let receiver = UnixDatagram::bind(&path).unwrap();
    let queued = fill_queue(&path);
    let sender = UnixDatagram::unbound().unwrap();
    let start = giong::time::turn_clock();
    leave_descriptors(spare);
    let late = giong::spawn(async move { sender.send_to(b"late".to_vec(), &path).await.0 });
    giong::time::sleep(Duration::from_millis(20)).await;
    for _ in 0..queued {
        receiver.recv(Vec::with_capacity(64)).await.0.unwrap();
    }
    let (_, message) = receiver.recv(Vec::with_capacity(64)).await;
    let sent = late.await.unwrap().unwrap();
    format!("{sent} of {message:?} after {}us", micros(start))
}

/// Lowers the limit on open files so that `spare` more can be opened.
#[cfg(target_os = "linux")]
fn leave_descriptors(spare: u64) {
    // SAFETY: plain system calls on a new descriptor and a valid `rlimit`.
    unsafe {
        let next = libc::dup(0);
        assert!(next >= 0);
        libc::close(next);
        let mut limit = std::mem::zeroed::<libc::rlimit>();
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
        limit.rlim_cur = next as u64 + spare;
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
    }
}

/// A process that has no descriptor left to watch the receiver with tries on
/// a timer. Its replay does too, though it has some. In a process of its own,
/// as the limit is the process's.
#[cfg(target_os = "linux")]
#[test]
fn a_wait_without_a_descriptor_left_replays_as_recorded() {
    const NAME: &str = "a_wait_without_a_descriptor_left_replays_as_recorded";
    const CHILD: &str = "GIONG_TEST_RECORD_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{said}");
        return;
    }
    let dir = scratch("no-descriptor");
    let path = std::env::temp_dir().join(format!("giong-{}-record.sock", std::process::id()));
    let recorded = Builder::new()
        .record(&dir)
        .block_on(a_late_message(path.clone(), 0))
        .unwrap();
    leave_descriptors(64);
    let replayed = Builder::new()
        .replay(dir.join("worker-0.giongrec"))
        .block_on(a_late_message(path.clone(), 32))
        .unwrap();
    assert_eq!(replayed, recorded);
    let _ = std::fs::remove_file(&path);
}
