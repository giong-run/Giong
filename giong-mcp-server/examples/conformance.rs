//! The server that MCP's conformance suite asks its questions
//! (`scripts/mcp-conformance.sh`): the tools, prompts and resources it asks for
//! by name. Listens on the port given, on 127.0.0.1.

use std::time::Duration;

use giong_json::{json, Value};
use giong_mcp_server::{
    App, Call, Contents, Error, Mcp, Messages, Output, Prompt, Resource, Template, Tool,
};
use serde::Deserialize;

/// The first bytes of any PNG.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Deserialize)]
struct Query {
    region: String,
    query: String,
    limit: Option<u32>,
}

#[derive(Deserialize)]
struct Two {
    arg1: String,
    arg2: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Embed {
    resource_uri: String,
}

#[derive(Deserialize)]
struct Id {
    id: String,
}

#[derive(Deserialize)]
struct Name {
    name: String,
}

#[derive(Deserialize)]
struct Confirm {
    ok: bool,
}

#[derive(Deserialize)]
struct Colour {
    color: String,
}

#[derive(Deserialize)]
struct About {
    context: String,
}

async fn greet(call: Call<()>, _: ()) -> Result<Output, Error> {
    let Name { name } = call.ask("user_name", "What is your name?")?;
    Ok(Output::text(format!("Hello, {name}!")))
}

async fn confirm(call: Call<()>, _: ()) -> Result<Output, Error> {
    let Confirm { ok } = call.ask("confirm", "Please confirm")?;
    Ok(Output::text(format!("state-ok {ok}")))
}

async fn two_rounds(call: Call<()>, _: ()) -> Result<Output, Error> {
    let Name { name } = call.ask("step1", "Step 1: What is your name?")?;
    let Colour { color } = call.ask("step2", "Step 2: What is your favorite color?")?;
    Ok(Output::text(format!("{name} likes {color}")))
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
        .tool(
            Tool::new("test_embedded_resource", "Answers with a resource"),
            |_, _: ()| async {
                let text = Contents::text("This is an embedded resource content.");
                Ok(Output::embed(
                    "test://embedded-resource",
                    text.mime("text/plain"),
                ))
            },
        )
        .tool(
            Tool::new("test_multiple_content_types", "Answers with three things"),
            |_, _: ()| async {
                let data = Contents::text(r#"{"test":"data","value":123}"#);
                Ok(Output::text("Multiple content types test:")
                    .and(Output::image(PNG, "image/png"))
                    .and(Output::embed(
                        "test://mixed-content-resource",
                        data.mime("application/json"),
                    )))
            },
        )
        .tool(
            Tool::new("test_input_required_result_elicitation", "Asks for a name"),
            greet,
        )
        .tool(
            Tool::new("test_input_required_result_capabilities", "Asks for a name"),
            greet,
        )
        .tool(
            Tool::new("test_missing_capability", "Asks for a name"),
            greet,
        )
        .tool(
            Tool::new("test_streaming_elicitation", "Asks for a name"),
            greet,
        )
        .tool(
            Tool::new("test_input_required_result_request_state", "Asks for a yes"),
            confirm,
        )
        .tool(
            Tool::new(
                "test_input_required_result_tampered_state",
                "Asks for a yes",
            ),
            confirm,
        )
        .tool(
            Tool::new("test_input_required_result_multi_round", "Asks twice"),
            two_rounds,
        )
        .prompt(
            Prompt::new("test_input_required_result_prompt", "Asks first"),
            |call: Call<()>, _: ()| async move {
                let question = "What context should the prompt use?";
                let About { context } = call.ask("user_context", question)?;
                Ok(Messages::user(Output::text(context)))
            },
        )
        .prompt(
            Prompt::new("test_simple_prompt", "A prompt"),
            |_, _: ()| async {
                let text = "This is a simple prompt for testing.";
                Ok(Messages::user(Output::text(text)))
            },
        )
        .prompt(
            Prompt::new("test_prompt_with_arguments", "A prompt with arguments")
                .arg("arg1", "First test argument")
                .arg("arg2", "Second test argument"),
            |_, Two { arg1, arg2 }| async move {
                let text = format!("Prompt with arguments: arg1='{arg1}', arg2='{arg2}'");
                Ok(Messages::user(Output::text(text)))
            },
        )
        .prompt(
            Prompt::new(
                "test_prompt_with_embedded_resource",
                "A prompt and a resource",
            )
            .arg("resourceUri", "What to embed"),
            |_, Embed { resource_uri }| async move {
                let text = Contents::text("Embedded resource content for testing.");
                Ok(
                    Messages::user(Output::embed(&resource_uri, text.mime("text/plain")))
                        .and_user(Output::text("Please process the embedded resource above.")),
                )
            },
        )
        .prompt(
            Prompt::new("test_prompt_with_image", "A prompt with a picture"),
            |_, _: ()| async {
                Ok(Messages::user(Output::image(PNG, "image/png"))
                    .and_user(Output::text("Please analyze the image above.")))
            },
        )
        .resource(
            Resource::new("test://static-text", "text")
                .description("A text")
                .mime("text/plain"),
            |_| async {
                let text = "This is the content of the static text resource.";
                Ok(Contents::text(text))
            },
        )
        .resource(
            Resource::new("test://static-binary", "binary")
                .description("A picture")
                .mime("image/png"),
            |_| async { Ok(Contents::bytes(PNG)) },
        )
        .template(
            Template::new("test://template/{id}/data", "data")
                .description("The data with an id")
                .mime("application/json"),
            |_, Id { id }| async move {
                let data = format!("Data for ID: {id}");
                let data = json!({ "id": id, "templateTest": true, "data": data });
                Ok(Contents::text(data.to_string()))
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
