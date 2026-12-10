//! The `routes` tool in a service that has giong-mcp but no giong-web: this
//! test binary never names giong-web, so it is not linked in and nothing
//! registers route lists. The answer is the empty list with its note, as
//! when giong-mcp depended on giong-web and no app was built.
#![cfg(feature = "web")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use giong_json::{json, Value};
use giong_mcp::Config;

/// One JSON-RPC call over HTTP/1.1; returns the parsed answer.
fn rpc(addr: SocketAddr, method: &str, params: Value) -> Value {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string();
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    let (_, body) = out.split_once("\r\n\r\n").unwrap();
    giong_json::parse(body).unwrap()
}

#[test]
fn routes_without_giong_web_answers_the_empty_list_and_why() {
    let rt = giong::Builder::new().workers(2).build().unwrap();
    let handle = rt.handle();
    let server = Config::tcp("127.0.0.1:0")
        .allow_unauthenticated()
        .start(&handle)
        .unwrap();
    let addr = server.local_addr().unwrap();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let h = handle.clone();
    let test = thread::spawn(move || {
        let outcome = std::panic::catch_unwind(|| {
            let tools = rpc(addr, "tools/list", json!({}));
            assert!(
                tools["result"]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["name"] == "routes"),
                "{tools}"
            );
            let reply = rpc(
                addr,
                "tools/call",
                json!({ "name": "routes", "arguments": {} }),
            );
            assert_eq!(reply["result"]["isError"], false, "{reply}");
            assert_eq!(
                reply["result"]["content"][0]["text"].as_str().unwrap(),
                "{\"apps\":[],\"unanswered\":[],\"note\":\"no giong-web app is alive on any \
                 worker: the service builds none, builds it after this call, or serves HTTP \
                 without giong-web\"}"
            );
        });
        h.shutdown();
        let _ = done_tx.send(());
        if let Err(panic) = outcome {
            std::panic::resume_unwind(panic);
        }
    });
    rt.run(|_| giong::shutdown_signal()).unwrap();
    done_rx.recv().unwrap();
    test.join().unwrap();
    server.stop();
}
