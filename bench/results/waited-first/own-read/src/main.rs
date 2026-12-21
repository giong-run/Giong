//! One worker that answers every request it reads with `<bytes>` bytes, the
//! request read with `TcpStream::read` into a buffer of the connection's own
//! (a single operation of the driver) where `bench/giong-http` receives from
//! the runtime's pool. Just enough HTTP for `bench/lab/loadgen`, which sends
//! one request at a time on a connection.
//!
//! `bench-own-read [bytes]` listens on 127.0.0.1:3009.
use giong::net::{TcpListener, TcpStream};

async fn serve(stream: TcpStream, bytes: usize) {
    let _ = stream.set_nodelay(true);
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {bytes}\r\ncontent-type: application/octet-stream\r\n\r\n"
    );
    let mut request = Vec::with_capacity(4096);
    loop {
        request.clear();
        let (read, buf) = stream.read(request).await;
        request = buf;
        match read {
            Ok(n) if n > 0 => {}
            _ => return,
        }
        if !request.ends_with(b"\r\n\r\n") {
            return;
        }
        // A new answer each time, as `/owned` of bench/giong-http makes one.
        let mut answer = Vec::with_capacity(head.len() + bytes);
        answer.extend_from_slice(head.as_bytes());
        answer.resize(head.len() + bytes, b'x');
        if stream.write_all(answer).await.0.is_err() {
            return;
        }
    }
}

fn main() -> std::io::Result<()> {
    let bytes = std::env::args()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(65536);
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
                giong::spawn(serve(stream, bytes));
            }
        }
    })?;
    Ok(())
}
