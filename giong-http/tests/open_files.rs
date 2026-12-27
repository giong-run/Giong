//! A server out of file descriptors says so (GIONG-E1123) instead of
//! leaving new clients waiting in silence, and one that starts when there are
//! none learns later how much memory is left. The tests run themselves again
//! in a child process with a low limit on open files, since the limit is
//! process-wide.

#![cfg(target_os = "linux")]

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::Duration;

use giong::net::TcpListener;
use giong_http::{Request, Response, Server};

const CHILD: &str = "GIONG_HTTP_TEST_OPEN_FILES_CHILD";

/// Open files the child may hold: its own descriptors and a few
/// connections, far fewer than the clients below.
const LIMIT: u64 = 48;

#[test]
fn a_server_out_of_file_descriptors_says_so() {
    if std::env::var_os(CHILD).is_some() {
        return child();
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_server_out_of_file_descriptors_says_so",
            "--nocapture",
            // On one CPU libtest writes `test <name> ... ` before the test's
            // own output, on the same line, which would hide the address.
            "--quiet",
        ])
        .env(CHILD, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let addr = loop {
        let line = lines
            .next()
            .expect("the child printed its address")
            .unwrap();
        if let Some(addr) = line.strip_prefix("listening on ") {
            break addr.to_owned();
        }
    };
    // The kernel completes these in the listen queue; the server accepts
    // until it holds LIMIT descriptors.
    let clients: Vec<_> = (0..2 * LIMIT)
        .map(|_| TcpStream::connect(&addr).unwrap())
        .collect();
    let out = child.wait_with_output().unwrap();
    drop(clients);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let line = stderr
        .lines()
        .find(|l| l.contains("GIONG-E1123"))
        .unwrap_or_else(|| panic!("no GIONG-E1123 line in:\n{stderr}"));
    assert!(
        line.starts_with("giong-http: GIONG-E1123 could not accept "),
        "{line}"
    );
    assert!(line.contains("(os error 24)"), "{line}");
    assert!(
        line.contains(&format!("(open files: {LIMIT}, hard limit ")),
        "{line}"
    );
    assert!(line.ends_with("see docs/errors/E1123.md"), "{line}");
    // At most once a minute: one line, however many accepts failed.
    assert_eq!(stderr.matches("GIONG-E1123").count(), 1, "{stderr}");
}

/// Leaves this process [`LIMIT`] open files.
fn limit_open_files() {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `getrlimit` and `setrlimit` read and write the struct given.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim), 0);
        lim.rlim_cur = LIMIT;
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &lim), 0);
    }
}

/// Serves for a second and a half with at most LIMIT open files.
fn child() {
    limit_open_files();
    let rt = giong::Builder::new()
        .workers(1)
        .raise_open_files_limit(false)
        .build()
        .unwrap();
    let handle = rt.handle();
    let server = std::thread::spawn(move || {
        rt.run(|_| async {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            println!("listening on {}", listener.local_addr().unwrap());
            Server::new()
                .serve(listener, |_: Request| async { Response::text("ok") })
                .await;
        })
        .unwrap();
    });
    std::thread::sleep(Duration::from_millis(1500));
    handle.shutdown();
    server.join().unwrap();
}

/// A server looks up how much memory the process may use and how much is left
/// as it starts, which takes descriptors. If there are none then, it looks
/// again: `min_free_memory` would be off for the life of the process.
#[test]
fn a_server_started_out_of_file_descriptors_learns_the_memory_left() {
    const NAME: &str = "a_server_started_out_of_file_descriptors_learns_the_memory_left";
    if std::env::var_os(CHILD).is_none() {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let ran = String::from_utf8_lossy(&out.stdout).contains("1 passed");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && ran, "{err}");
        return;
    }
    limit_open_files();
    giong::Builder::new()
        .raise_open_files_limit(false)
        .block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut all = Vec::new();
            let none_left = loop {
                match File::open("/dev/null") {
                    Ok(file) => all.push(file),
                    Err(e) => break e,
                }
            };
            assert_eq!(none_left.raw_os_error(), Some(libc::EMFILE));
            let _serving = giong::spawn(async move {
                // A tebibyte: more than any machine that runs this has left.
                let server = Server::new().min_free_memory(1 << 40);
                let answer = |_: Request| async { Response::text("ok") };
                server.serve(listener, answer).await;
            });
            // It has started by the time this task runs again.
            giong::yield_now().await;
            drop(all);
            let ask = move || {
                let mut client = TcpStream::connect(addr).unwrap();
                let limit = Some(Duration::from_secs(60));
                client.set_read_timeout(limit).unwrap();
                // A server that refuses the connection may have closed it
                // before the request arrives.
                let _ = client.write_all(b"GET / HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n");
                let mut answer = Vec::new();
                let _ = client.read_to_end(&mut answer);
                String::from_utf8_lossy(&answer).into_owned()
            };
            let answer = giong::spawn_blocking(ask).await.unwrap();
            assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
            assert!(answer.contains("GIONG-E1121"), "{answer}");
        })
        .unwrap();
}
