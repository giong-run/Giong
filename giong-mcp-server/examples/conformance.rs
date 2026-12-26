//! The server that MCP's conformance suite asks its questions
//! (`scripts/mcp-conformance.sh`): the tools it calls by name. Listens on the
//! port given, on 127.0.0.1.

use std::time::Duration;

use giong_json::{json, Value};
use giong_mcp_server::{App, Call, Error, Mcp, Output, Tool};
use serde::Deserialize;

/// The first bytes of any PNG.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Deserialize)]
struct Query {
    region: String,
    query: String,
    limit: Option<u32>,
}

async fn progress(call: Call<()>, _: ()) -> Result<Output, Error> {
    for done in [0.0, 50.0, 100.0] {
        call.progress(done, Some(100.0), "working").await;
        giong::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(Output::text("done"))
}

fn app() -> App<()> {
    // Every keyword of JSON Schema 2020-12 the suite looks for must reach
    // the client as it was written.
    let schema = giong_json::parse(include_str!("conformance-schema.json")).expect("it is JSON");
    Mcp::new("conformance", "0")
        .tool(
            Tool::new("test_simple_text", "Answers with a text"),
            |_, _: ()| async { Ok(Output::text("This is a simple text response for testing.")) },
        )
        .tool(
            Tool::new("test_image_content", "Answers with a picture"),
            |_, _: ()| async { Ok(Output::image(PNG, "image/png")) },
        )
        .tool(
            Tool::new("test_audio_content", "Answers with a sound"),
            |_, _: ()| async { Ok(Output::audio(b"RIFF", "audio/wav")) },
        )
        .tool(
            Tool::new("test_error_handling", "Fails"),
            |_, _: ()| async {
                Err(Error::new(
                    "on_purpose",
                    "This tool intentionally returns an error for testing",
                ))
            },
        )
        .tool(
            Tool::new("test_logging_tool", "Sends no log to the client"),
            |_, _: ()| async { Ok(Output::text("done")) },
        )
        .tool(
            Tool::new("test_tool_with_progress", "Says how far it is"),
            progress,
        )
        .tool(
            Tool::new(
                "json_schema_2020_12_tool",
                "Tool with JSON Schema 2020-12 features",
            )
            .input_schema(schema),
            |_, args: Value| async move { Ok(Output::text(args.to_string())) },
        )
        .tool(
            Tool::new("query", "Asks a region")
                .arg_header("region", "Region")
                .arg_header("limit", "Limit"),
            |_, q: Query| async move {
                Output::json(&json!({ "region": q.region, "query": q.query, "limit": q.limit }))
            },
        )
        .build(())
}

fn main() -> std::io::Result<()> {
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|port| port.parse().ok())
        .expect("usage: conformance <port>");
    giong::Builder::new().build()?.run(move |_| async move {
        let listener =
            giong::net::TcpListener::bind(("127.0.0.1", port)).expect("the port is free");
        giong_http::Server::new().serve(listener, app()).await;
    })
}
