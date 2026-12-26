//! `mcp-rmcp <port> <worker threads>`

use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, JsonSchema)]
struct Add {
    a: i64,
    b: i64,
}

#[derive(Serialize, JsonSchema)]
struct Sum {
    sum: i64,
}

#[derive(Clone)]
struct Server;

#[tool_router(server_handler)]
impl Server {
    #[tool(description = "Adds two whole numbers")]
    async fn add(&self, Parameters(Add { a, b }): Parameters<Add>) -> Json<Sum> {
        Json(Sum {
            sum: a.wrapping_add(b),
        })
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<u16> = std::env::args().skip(1).flat_map(|a| a.parse()).collect();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(args[1].into())
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        // Its fastest way for a call like this one: no session for the older
        // versions of MCP, and a JSON body in place of an event stream.
        let mut config = StreamableHttpServerConfig::default();
        config.legacy_session_mode = false;
        config.json_response = true;
        let sessions = LocalSessionManager::default().into();
        let service = StreamableHttpService::new(|| Ok(Server), sessions, config);
        let app = axum::Router::new().route_service("/mcp", service);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", args[0])).await?;
        axum::serve(listener, app).await
    })
}
