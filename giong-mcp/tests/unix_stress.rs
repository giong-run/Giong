//! DIAGNOSTIC for #597, not for merging: loops the Unix socket scenario of
//! `it_listens_on_loopback_or_a_unix_socket_only` on Windows in variants,
//! and always fails with a summary so the counts reach the job log.
#![cfg(windows)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use giong::net::UnixListener;
use socket2::{Domain, SockAddr, Socket, Type};

const REQUEST: &str = "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: 40\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}";

fn dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("giong-stress-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A stale socket file at `path`, then the stale check and removal that
/// giong-mcp's `bind_unix` does.
fn stale(path: &Path) {
    let sock = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
    sock.bind(&SockAddr::unix(path).unwrap()).unwrap();
    sock.listen(8).unwrap();
    drop(sock);
    let probe = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
    let r = probe.connect(&SockAddr::unix(path).unwrap());
    assert!(r.is_err(), "the stale socket accepted a connection");
    std::fs::remove_file(path).unwrap();
}

/// One request to `path` from a blocking client; `split` writes it in
/// pieces as `write!` does. The answer, or the error and how long it took.
fn client(path: &Path, split: bool) -> Result<String, String> {
    let start = Instant::now();
    let s = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
    s.connect(&SockAddr::unix(path).unwrap())
        .map_err(|e| format!("connect: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut w = &s;
    if split {
        for piece in REQUEST.split_inclusive("\r\n") {
            w.write_all(piece.as_bytes())
                .map_err(|e| format!("write: {e}"))?;
        }
    } else {
        w.write_all(REQUEST.as_bytes())
            .map_err(|e| format!("write: {e}"))?;
    }
    let mut out = String::new();
    let mut r = &s;
    r.read_to_string(&mut out)
        .map_err(|e| format!("read after {:?}: {e} (got {out:?})", start.elapsed()))?;
    Ok(out)
}

/// A bare giong server on its own thread: accept one connection, read the
/// head, answer, close. `stage` says how far it got: 1 bound, 2 accepted,
/// 3 read the head, 4 answered.
fn bare_server(path: PathBuf, stage: Arc<AtomicU8>) -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = giong::Builder::new().block_on(async move {
            let l = UnixListener::bind(&path).unwrap();
            stage.store(1, Ordering::SeqCst);
            let _ = tx.send(());
            let s = l.accept().await.unwrap();
            stage.store(2, Ordering::SeqCst);
            let mut head = Vec::new();
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let buf = s.recv().await.unwrap();
                if buf.is_empty() {
                    return;
                }
                head.extend_from_slice(&buf);
            }
            stage.store(3, Ordering::SeqCst);
            let (r, _) = s
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec(),
                )
                .await;
            r.unwrap();
            stage.store(4, Ordering::SeqCst);
        });
    });
    rx
}

fn bare(runs: usize, with_stale: bool, split: bool) -> String {
    let dir = dir();
    let mut failures = Vec::new();
    for i in 0..runs {
        let path = dir.join(format!("b{}{}-{i}.sock", with_stale as u8, split as u8));
        if with_stale {
            stale(&path);
        }
        let stage = Arc::new(AtomicU8::new(0));
        let ready = bare_server(path.clone(), stage.clone());
        ready.recv_timeout(Duration::from_secs(10)).unwrap();
        if let Err(e) = client(&path, split) {
            failures.push(format!(
                "#{i}: {e}, server stage {}",
                stage.load(Ordering::SeqCst)
            ));
        }
        let _ = std::fs::remove_file(&path);
    }
    format!(
        "bare stale={with_stale} split={split}: {} of {runs} failed {:?}",
        failures.len(),
        failures.iter().take(5).collect::<Vec<_>>()
    )
}

fn mcp(runs: usize, with_stale: bool, split: bool) -> String {
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    let dir = dir();
    let mut failures = Vec::new();
    for i in 0..runs {
        let path = dir.join(format!("m{}{}-{i}.sock", with_stale as u8, split as u8));
        if with_stale {
            let sock = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
            sock.bind(&SockAddr::unix(&path).unwrap()).unwrap();
            sock.listen(8).unwrap();
            drop(sock);
        }
        let server = giong_mcp::Config::unix(&path)
            .allow_unauthenticated()
            .start(&handle)
            .unwrap();
        match client(&path, split) {
            Ok(out) if out.starts_with("HTTP/1.1 200") => {}
            Ok(out) => failures.push(format!("#{i}: answered {out:?}")),
            Err(e) => failures.push(format!("#{i}: {e}")),
        }
        // A stuck server would hold the loop: leave it behind.
        thread::spawn(move || server.stop());
    }
    format!(
        "mcp stale={with_stale} split={split}: {} of {runs} failed {:?}",
        failures.len(),
        failures.iter().take(5).collect::<Vec<_>>()
    )
}

#[test]
fn diagnose_597() {
    let mut lines = Vec::new();
    for (stale, split) in [(false, false), (false, true), (true, false), (true, true)] {
        lines.push(bare(60, stale, split));
    }
    for (stale, split) in [(false, true), (true, true), (true, false)] {
        lines.push(mcp(60, stale, split));
    }
    panic!("DIAGNOSTIC #597\n{}", lines.join("\n"));
}
