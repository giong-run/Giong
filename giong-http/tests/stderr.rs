//! What a server has to say goes to stderr, and is lost when nobody reads
//! that any more. `eprintln!` panics then, and took the task that accepts
//! connections down with it.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Command, Stdio};
use std::time::Duration;

use giong::net::TcpListener;
use giong_http::{Request, Response, Server};

const CHILD: &str = "GIONG_HTTP_STDERR_CHILD";

/// The child: a server that takes one connection from an address, and says so
/// on a stderr that nobody reads when there is a second.
#[test]
fn child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    std::io::read_to_string(std::io::stdin()).unwrap();
    // As nobody reads it, this fails.
    let said = std::io::stderr().write_all(b"anybody there?\n");
    assert_eq!(said.unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
    giong::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        let answer = |_: Request| async { Response::text("here") };
        let server = Server::new().max_connections_per_ip(1);
        let serving = giong::spawn(async move { server.serve(listener, answer).await });
        giong::spawn_blocking(move || {
            let first = asked(at).expect("the first connection is answered");
            assert!(asked(at).is_none(), "the second is one too many");
            drop(first);
            // The server learns of the end of the first a moment later.
            let again = (0..200).find_map(|_| {
                std::thread::sleep(Duration::from_millis(50));
                asked(at)
            });
            again.expect("the server goes on accepting");
        })
        .await
        .unwrap();
        serving.abort();
    });
}

/// A connection to `at`, still open, if a request on it was answered.
fn asked(at: SocketAddr) -> Option<TcpStream> {
    let mut conn = TcpStream::connect(at).ok()?;
    conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    conn.write_all(b"GET / HTTP/1.1\r\nHost: t\r\n\r\n").ok()?;
    let mut answer = [0; 1024];
    let n = conn.read(&mut answer).ok()?;
    answer[..n].ends_with(b"here").then_some(conn)
}

#[test]
fn a_refusal_that_nobody_reads_ends_no_accept_loop() {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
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
        "{}\n{stdout}",
        out.status
    );
}
