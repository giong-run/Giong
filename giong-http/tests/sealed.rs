//! A server started in a process whose sandbox was sealed before
//! (`giong::sandbox::seal`, then `Server::serve`: the order of the example
//! in the documentation of `seal`) still sees how much memory is left. A
//! sealed process stays sealed, so the test runs itself again in a child.

#![cfg(target_os = "linux")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::Command;
use std::time::Duration;

use giong::net::TcpListener;
use giong::sandbox::{Layer, LayerState, Sandbox};
use giong_http::{Request, Response, Server};

const CHILD: &str = "GIONG_HTTP_TEST_SEALED_CHILD";

/// A tebibyte: more than any machine that runs this has left.
const RESERVE: usize = 1 << 40;

#[test]
fn a_server_started_after_the_seal_sees_the_memory_left() {
    if std::env::var_os(CHILD).is_some() {
        return child();
    }
    // LeakSanitizer attaches to the process with ptrace, which a sealed
    // process refuses (scripts/check.sh asan).
    let asan = std::env::var("ASAN_OPTIONS").unwrap_or_default();
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_server_started_after_the_seal_sees_the_memory_left",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("ASAN_OPTIONS", format!("{asan} detect_leaks=0"))
        .env_remove("GIONG_SANDBOX")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    let passed = out.status.success() && text.contains("1 passed");
    assert!(passed, "{text}\n{err}");
}

fn child() {
    giong::Builder::new()
        .workers(2)
        .sandbox(Sandbox::best_effort())
        .build()
        .unwrap()
        .run(|worker| async move {
            if worker != 0 {
                return giong::shutdown_signal().await;
            }
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let report = giong::sandbox::seal().await.unwrap();
            let seccomp = report.layer(Layer::Seccomp).unwrap();
            assert_eq!(seccomp.state, LayerState::Applied, "{report:?}");
            std::fs::read("/proc/meminfo").expect_err("the seal refuses new opens");

            // Refused for low memory, so the server knows what is left. A
            // worker that starts to serve later does too.
            let answer = ask(Server::new().min_free_memory(RESERVE), listener).await;
            assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
            let answer = giong::handle()
                .spawn_on(1, || async {
                    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                    ask(Server::new().min_free_memory(RESERVE), listener).await
                })
                .await
                .unwrap();
            assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
            // And no more is refused than has to be.
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let answer = ask(Server::new(), listener).await;
            assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
            giong::handle().shutdown();
        })
        .unwrap();
}

/// What `server`, started on this worker, answers a client.
async fn ask(server: Server, listener: TcpListener) -> String {
    let addr = listener.local_addr().unwrap();
    let serving = giong::spawn(async move {
        let answer = |_: Request| async { Response::text("ok") };
        let _ = server.serve(listener, answer).await;
    });
    let answer = giong::spawn_blocking(move || get(addr)).await.unwrap();
    serving.abort();
    answer
}

fn get(addr: SocketAddr) -> String {
    let mut client = TcpStream::connect(addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    // A server that refuses the connection may have answered and closed it
    // before the request arrives.
    let _ = client.write_all(b"GET / HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n");
    let mut answer = Vec::new();
    let _ = client.read_to_end(&mut answer);
    String::from_utf8_lossy(&answer).into_owned()
}
