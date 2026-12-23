//! One worker that answers every request on 127.0.0.1:3011, on a plain
//! `giong::net::TcpStream` read with `recv` and nothing else: no timer, and
//! nobody who says that a connection is idle. Just enough HTTP for
//! bench/hold and the clients of bench/results/idle-rest.
use giong::net::{TcpListener, TcpStream};

const ANSWER: &[u8] =
    b"HTTP/1.1 200 OK\r\ncontent-length: 27\r\ncontent-type: application/json\r\n\r\n{\"message\":\"Hello, World!\"}";

async fn serve(stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    loop {
        // A request can come in two pieces, at the end of a pool buffer.
        let mut last = [0; 4];
        while last != *b"\r\n\r\n" {
            match stream.recv().await {
                Ok(data) if !data.is_empty() => {
                    for &byte in data.iter() {
                        last.rotate_left(1);
                        last[3] = byte;
                    }
                }
                _ => return,
            }
        }
        if stream.write_all(ANSWER).await.0.is_err() {
            return;
        }
    }
}

fn main() -> std::io::Result<()> {
    let runtime = giong::Builder::new().workers(1).build()?;
    runtime.run(|_| async {
        let listener = TcpListener::bind("127.0.0.1:3011").unwrap();
        loop {
            if let Ok(stream) = listener.accept().await {
                giong::spawn(serve(stream));
            }
        }
    })?;
    Ok(())
}
