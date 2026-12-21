//! One worker that answers every request it reads with `<bytes>` bytes, the
//! request read with `TcpStream::read` into a buffer of the connection's own
//! (a single operation of the driver) where `bench/giong-http` receives from
//! the runtime's pool. Just enough HTTP for `bench/lab/loadgen`, which sends
//! one request at a time on a connection.
//!
//! `bench-own-read [bytes]` listens on 127.0.0.1:3009. With
//! `OWN_READ_DEADLINE=<seconds>` every request and its answer run in a
//! `Scope` with that deadline, so that the read and the write go to the
//! kernel with a timeout linked to them where the ring can do that.
use giong::net::{TcpListener, TcpStream};
use giong::task::Scope;
use std::time::Duration;

/// One request and its answer; `Ok(false)` once the connection is over.
async fn exchange(
    stream: &TcpStream,
    request: &mut Vec<u8>,
    head: &str,
    bytes: usize,
) -> std::io::Result<bool> {
    let mut buf = std::mem::take(request);
    buf.clear();
    let (read, buf) = stream.read(buf).await;
    *request = buf;
    if read? == 0 || !request.ends_with(b"\r\n\r\n") {
        return Ok(false);
    }
    // A new answer each time, as `/owned` of bench/giong-http makes one.
    let mut answer = Vec::with_capacity(head.len() + bytes);
    answer.extend_from_slice(head.as_bytes());
    answer.resize(head.len() + bytes, b'x');
    stream.write_all(answer).await.0?;
    Ok(true)
}

async fn serve(stream: TcpStream, bytes: usize, deadline: Option<Duration>) {
    let _ = stream.set_nodelay(true);
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {bytes}\r\ncontent-type: application/octet-stream\r\n\r\n"
    );
    let mut request = Vec::with_capacity(4096);
    loop {
        let one = exchange(&stream, &mut request, &head, bytes);
        let more = match deadline {
            Some(within) => Scope::with_timeout(within).run(one).await,
            None => one.await,
        };
        if !matches!(more, Ok(true)) {
            return;
        }
    }
}

fn main() -> std::io::Result<()> {
    let bytes = std::env::args()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(65536);
    let deadline = std::env::var("OWN_READ_DEADLINE")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Duration::from_secs);
    let runtime = giong::Builder::new().workers(1).build()?;
    runtime.run(move |_| async move {
        // The port of the run before may still be closing.
        let listener = loop {
            match TcpListener::bind("127.0.0.1:3009") {
                Ok(listener) => break listener,
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        };
        loop {
            if let Ok(stream) = listener.accept().await {
                giong::spawn(serve(stream, bytes, deadline));
            }
        }
    })?;
    Ok(())
}
