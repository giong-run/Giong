//! `mcp-giong <port> <workers>`

use giong_mcp_server::{Call, Error, Mcp, Output, Tool};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct Add {
    a: i64,
    b: i64,
}

#[derive(Deserialize, Serialize)]
struct Sum {
    sum: i64,
}

async fn add(_: Call<()>, Add { a, b }: Add) -> Result<Output, Error> {
    Output::json(&Sum {
        sum: a.wrapping_add(b),
    })
}

fn main() -> std::io::Result<()> {
    let args: Vec<u16> = std::env::args().skip(1).flat_map(|a| a.parse()).collect();
    let (port, workers) = (args[0], args[1]);
    let runtime = giong::Builder::new().workers(workers.into()).build()?;
    runtime.run(move |_| async move {
        let app = Mcp::new("bench", "1.0.0")
            .tool(
                Tool::new("add", "Adds two whole numbers").returns::<Sum>(),
                add,
            )
            .build(());
        let listener = giong::net::TcpListener::bind(("127.0.0.1", port)).expect("bind");
        giong_http::Server::new().serve(listener, app).await;
    })
}
