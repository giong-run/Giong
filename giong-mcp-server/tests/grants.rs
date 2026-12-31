//! A server whose work is under a capability grant (giong's
//! `unstable-grants`; this crate has no feature for it).

use giong::grant::{is_refusal, Grant};
use giong::net::{TcpListener, TcpStream};
use giong_http::client::Client;
use giong_http::Server;
use giong_json::json;
use giong_mcp_server::{App, Mcp, Output, Tool};

/// One tool, which connects to `port` of this machine and says how that went.
fn app(port: u16) -> App<()> {
    let connect = move |_, _: ()| async move {
        Ok(Output::text(
            match TcpStream::connect(("127.0.0.1", port)).await {
                Ok(_) => "connected",
                Err(e) if is_refusal(&e) => "refused",
                Err(_) => "failed",
            },
        ))
    };
    let tool = Tool::new("connect", "Connects");
    Mcp::new("t", "0").tool(tool, connect).build(())
}

/// A tool has the grants of the server that calls it, whether its answer is
/// one piece or a stream, which a task of its own writes.
#[test]
fn a_tool_has_the_grants_of_its_server() {
    giong::block_on(async {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = target.local_addr().unwrap().port();
        let to_target = Grant::builder("target").connect(&format!("127.0.0.1:{port}"));
        for (grant, fares) in [
            (None, "connected"),
            (Some(Grant::builder("nothing")), "refused"),
            (Some(to_target), "connected"),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/mcp", listener.local_addr().unwrap());
            let serve = async move { Server::new().serve(listener, app(port)).await };
            let server = giong::spawn(async move {
                match grant {
                    Some(grant) => grant.build().unwrap().scope(|| serve).await,
                    None => serve.await,
                }
            });
            for accept in ["application/json", "application/json, text/event-stream"] {
                let params = json!({ "name": "connect", "_meta": { "progressToken": 7 } });
                let call =
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
                let response = Client::new()
                    .post(&url)
                    .json(call.to_string())
                    .header("MCP-Protocol-Version", "2025-11-25")
                    .header("Accept", accept)
                    .send()
                    .await
                    .unwrap();
                let kind = response.header("content-type").unwrap();
                assert!(accept.ends_with(kind), "{kind}");
                let answer = String::from_utf8_lossy(response.body());
                assert!(answer.contains(&format!("\"{fares}\"")), "{answer}");
            }
            server.abort();
        }
    });
}
