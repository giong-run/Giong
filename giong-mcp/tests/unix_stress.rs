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

/// A number for a socket path no other run in this process uses.
fn next() -> usize {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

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
    if let Err(e) = r.read_to_string(&mut out) {
        // Did the end of the stream come and the blocked read miss it, or
        // has it not come at all? Ask again, and once more without blocking.
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut more = [0u8; 64];
        let again = r.read(&mut more).map_err(|e| e.raw_os_error());
        s.set_nonblocking(true).unwrap();
        let nonblocking = r.read(&mut more).map_err(|e| e.raw_os_error());
        return Err(format!(
            "read after {:?}: {e}, then {again:?}, then without blocking {nonblocking:?} \
             (got {} bytes, whole answer {})",
            start.elapsed(),
            out.len(),
            out.ends_with("ok") || out.ends_with('}'),
        ));
    }
    Ok(out)
}

/// A bare giong server on its own thread: accept one connection, read the
/// head, answer, close. `stage` says how far it got: 1 bound, 2 accepted,
/// 3 read the head, 4 answered.
/// 5 dropped the stream. `keep`: the runtime keeps running 8 s after the
/// drop; `shut`: shut the write side down before dropping.
fn bare_server(path: PathBuf, stage: Arc<AtomicU8>, keep: bool, shut: bool) -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = giong::Builder::new().block_on(async move {
            let l = UnixListener::bind(&path).unwrap();
            stage.store(1, Ordering::SeqCst);
            let _ = tx.send(());
            let s = l.accept().await.unwrap();
            stage.store(2, Ordering::SeqCst);
            let mut head = Vec::new();
            // The whole request, body too: closing with unread input resets
            // the connection, which drops the answer in flight.
            while head.len() < REQUEST.len() {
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
            if shut {
                s.shutdown(std::net::Shutdown::Write).unwrap();
            }
            drop(s);
            stage.store(5, Ordering::SeqCst);
            if keep {
                giong::time::sleep(Duration::from_secs(8)).await;
            }
        });
    });
    rx
}

fn bare(runs: usize, with_stale: bool, split: bool, keep: bool, shut: bool) -> String {
    let dir = dir();
    let mut failures = Vec::new();
    for i in 0..runs {
        let path = dir.join(format!(
            "b{}{}-{}.sock",
            with_stale as u8,
            split as u8,
            next()
        ));
        if with_stale {
            stale(&path);
        }
        let stage = Arc::new(AtomicU8::new(0));
        let ready = bare_server(path.clone(), stage.clone(), keep, shut);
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
        "bare stale={with_stale} split={split} keep={keep} shut={shut}: {} of {runs} failed {:?}",
        failures.len(),
        failures.iter().take(5).collect::<Vec<_>>()
    )
}

#[allow(dead_code)]
fn mcp(runs: usize, with_stale: bool, split: bool) -> String {
    let rt = giong::Builder::new().workers(1).build().unwrap();
    let handle = rt.handle();
    let dir = dir();
    let mut failures = Vec::new();
    for i in 0..runs {
        let path = dir.join(format!(
            "m{}{}-{}.sock",
            with_stale as u8,
            split as u8,
            next()
        ));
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

/// The same request from a giong client on a runtime of its own: does
/// giong's receive see the end of the stream, or miss it as a blocked
/// Winsock read does?
fn giong_client(path: &Path) -> Result<(), String> {
    let path = path.to_path_buf();
    giong::Builder::new()
        .block_on(async move {
            let s = giong::net::UnixStream::connect(&path)
                .await
                .map_err(|e| format!("connect: {e}"))?;
            let (r, _) = s.write_all(REQUEST.as_bytes().to_vec()).await;
            r.map_err(|e| format!("write: {e}"))?;
            let mut got = 0;
            let read_all = async {
                loop {
                    let buf = s.recv().await.map_err(|e| e.to_string())?;
                    if buf.is_empty() {
                        return Ok::<_, String>(());
                    }
                    got += buf.len();
                }
            };
            match giong::time::timeout(Duration::from_secs(5), read_all).await {
                Ok(r) => r,
                Err(_) => {
                    let again = giong::time::timeout(Duration::from_secs(2), s.recv())
                        .await
                        .map(|r| r.map(|b| b.len()).map_err(|e| e.to_string()));
                    Err(format!(
                        "giong read timed out after {got} bytes; asked again: {again:?}"
                    ))
                }
            }
        })
        .unwrap()
}

fn bare_giong_client(runs: usize) -> String {
    let dir = dir();
    let mut failures = Vec::new();
    for i in 0..runs {
        let path = dir.join(format!("g-{}.sock", next()));
        let stage = Arc::new(AtomicU8::new(0));
        let ready = bare_server(path.clone(), stage.clone(), false, false);
        ready.recv_timeout(Duration::from_secs(10)).unwrap();
        if let Err(e) = giong_client(&path) {
            failures.push(format!(
                "#{i}: {e}, server stage {}",
                stage.load(Ordering::SeqCst)
            ));
        }
        let _ = std::fs::remove_file(&path);
    }
    format!(
        "bare server, giong client: {} of {runs} failed {:?}",
        failures.len(),
        failures.iter().take(5).collect::<Vec<_>>()
    )
}

/// `f` on `threads` threads at once, as the test meets other tests' load.
fn parallel(threads: usize, f: fn() -> String) -> String {
    let hs: Vec<_> = (0..threads).map(|_| thread::spawn(f)).collect();
    hs.into_iter()
        .map(|h| h.join().unwrap())
        .collect::<Vec<_>>()
        .join("\n  ")
}

#[test]
fn diagnose_597() {
    let lines = [
        format!(
            "parallel bare, blocking client:\n  {}",
            parallel(8, || bare(25, false, false, false, false))
        ),
        format!(
            "parallel bare, giong client:\n  {}",
            parallel(8, || bare_giong_client(25))
        ),
        format!(
            "parallel bare, giong client (second round):\n  {}",
            parallel(8, || bare_giong_client(25))
        ),
    ];
    panic!("DIAGNOSTIC #597\n{}", lines.join("\n"));
}
