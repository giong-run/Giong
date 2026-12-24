//! The memory of idle connections, on one giong worker and on Tokio's
//! current-thread runtime, in this process with its clients. Prints
//! `<connections>,<bytes>,<runtime>,<just after>,<idle>,<committed>`: each
//! connection sent `bytes` three times and got an answer each time, then
//! fell silent; the first number is the process's working set for each
//! connection right after the last answer, the second 4 seconds later, the
//! third its committed memory then.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc;
use std::time::Duration;

use windows_sys::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// The working set and the private committed memory.
fn used() -> (i64, i64) {
    // SAFETY: plain data, valid as zeros; filled by the call, which knows
    // its size.
    let info = unsafe {
        let mut info: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        info.cb = std::mem::size_of_val(&info) as u32;
        let ptr = (&mut info as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>();
        assert!(GetProcessMemoryInfo(GetCurrentProcess(), ptr, info.cb) != 0);
        info
    };
    (info.WorkingSetSize as i64, info.PrivateUsage as i64)
}

fn clients(to: SocketAddr, connections: usize, bytes: usize) -> [i64; 3] {
    let request = vec![1u8; bytes];
    // What the first connection sets up is not a connection's cost.
    let ask = |stream: &mut TcpStream| {
        stream.write_all(&request).unwrap();
        stream.read_exact(&mut [0]).unwrap();
    };
    let mut first = TcpStream::connect(to).unwrap();
    ask(&mut first);
    std::thread::sleep(Duration::from_millis(100));
    let mut streams = Vec::with_capacity(connections);
    let before = used();
    for _ in 0..connections {
        streams.push(TcpStream::connect(to).unwrap());
    }
    for _ in 0..3 {
        for stream in &mut streams {
            ask(stream);
        }
    }
    let after = used();
    std::thread::sleep(Duration::from_secs(4));
    let idle = used();
    [after.0 - before.0, idle.0 - before.0, idle.1 - before.1].map(|n| n / connections as i64)
}

pub fn main(args: &[String]) {
    let [runtime, connections, bytes] = args else {
        panic!("too few arguments")
    };
    let connections: usize = connections.parse().expect("connections");
    let bytes: usize = bytes.parse().expect("bytes");
    let (done, result) = mpsc::channel();
    let start = move |to: SocketAddr| {
        std::thread::spawn(move || {
            done.send(clients(to, connections, bytes)).unwrap();
        });
    };
    let server = move || match runtime.as_str() {
        "giong" => giong::Builder::new()
            .workers(1)
            .block_on(async move {
                let listener = giong::net::TcpListener::bind("127.0.0.1:0").unwrap();
                start(listener.local_addr().unwrap());
                loop {
                    let stream = listener.accept().await.unwrap();
                    giong::spawn(async move {
                        let mut got = 0;
                        while let Ok(data) = stream.recv().await {
                            if data.is_empty() {
                                break;
                            }
                            got += data.len();
                            if got >= bytes {
                                got -= bytes;
                                stream.write_all("x").await.0.unwrap();
                            }
                        }
                    });
                }
            })
            .unwrap(),
        _ => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                start(listener.local_addr().unwrap());
                loop {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 4096];
                        let mut got = 0;
                        while let Ok(n) = stream.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            got += n;
                            if got >= bytes {
                                got -= bytes;
                                stream.write_all(b"x").await.unwrap();
                            }
                        }
                    });
                }
            }),
    };
    let name = std::env::var("NAME").unwrap_or(runtime.clone());
    std::thread::scope(|s| {
        s.spawn(|| -> () { server() });
        let [after, idle, committed] = result.recv().expect("the clients");
        println!("{connections},{bytes},{name},{after},{idle},{committed}");
        // The server never ends.
        std::process::exit(0);
    });
}
