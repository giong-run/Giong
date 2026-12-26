# giong-mcp-server

Write [MCP](https://modelcontextprotocol.io) servers on the [giong](../README.md) runtime: a tool that AI agents call is one `async fn`.

> Not on crates.io yet. Tools work, over HTTP and stdio; prompts, resources and questions to the user are to come, and the crate is published once with all of them. [`giong-mcp`](../giong-mcp/README.md) is another crate: a ready server that shows an agent what a running giong service is doing.

```rust,no_run
use giong_mcp_server::{App, Call, Error, Mcp, Output, Tool};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct Ask {
    city: String,
    days: Option<u8>,
}

#[derive(Deserialize, Serialize)]
struct Forecast {
    city: String,
    highs: Vec<f64>,
}

async fn forecast(_: Call<()>, ask: Ask) -> Result<Output, Error> {
    if ask.city != "Hanoi" {
        return Err(Error::new("unknown_city", format!("no station in {}", ask.city)));
    }
    let highs = vec![31.5; ask.days.unwrap_or(1).into()];
    Output::json(&Forecast { city: ask.city, highs })
}

fn app() -> App<()> {
    Mcp::new("weather", "1.0.0")
        .tool(
            Tool::new("forecast", "The highest temperature of the coming days in a city")
                .arg("city", "City name, such as Hanoi")
                .arg("days", "How many days, 1 if left out")
                .returns::<Forecast>()
                .read_only(),
            forecast,
        )
        .build(())
}

fn main() -> std::io::Result<()> {
    giong::Builder::new().build()?.run(|_worker| async {
        let listener = giong::net::TcpListener::bind("127.0.0.1:8080").expect("port 8080 is free");
        giong_http::Server::new().serve(listener, app()).await;
    })
}
```

For a client that starts the program itself, `main` is `giong::block_on(async { app().serve_stdio().await })`. In a service with routes of its own, `app.handle(request)` answers one request; [examples/weather.rs](examples/weather.rs) does both.

## What a model reads

There are no macros. The JSON Schema of a tool's arguments is asked of the argument type's own `Deserialize` when the server is built, so it describes what the code reads. The type above becomes:

```json
{
  "type": "object",
  "properties": {
    "city": { "type": "string", "description": "City name, such as Hanoi" },
    "days": { "type": "integer", "minimum": 0, "maximum": 255, "description": "How many days, 1 if left out" }
  },
  "required": ["city"],
  "additionalProperties": false
}
```

| In Rust | In the schema |
|---|---|
| `Option<T>`, `#[serde(default)]` | not `required` |
| `u8` to `u32`, `i8` to `i32` | `integer` with its limits; of the 64-bit types, `u64` is listed as 0 or more and `i64` without limits |
| an enum of names | `enum`, after `#[serde(rename_all)]` |
| an enum whose variants hold something | `anyOf` |
| a list, a map, a tuple, a struct | what it holds, to any depth; a type that holds itself through `$ref` |
| `#[serde(rename)]`, `#[serde(alias)]` | the name; aliases are read and not listed |

serde does not pass on doc comments, so `Tool::arg` says what an argument means; a name the type does not have stops the server from being built. For an enum with a tag inside or a flattened struct, whose fields serde does not name, `Tool::input_schema` takes a schema written by hand.

A model that calls wrongly is told what to change, and the handler does not run:

```text
GIONG-E4501: unknown argument `dya`: did you mean `days`?
```

## Errors

| In the handler | The model reads | The log has |
|---|---|---|
| `Err(Error::new("unknown_city", "no station in Oz"))` | `unknown_city: no station in Oz` | nothing |
| any other error through `?` | that the call failed (`GIONG-E4502`) | the error and its causes |
| a panic | the same | what it said |
| an answer that is not the type of `Tool::returns` | that it is not what the tool declares (`GIONG-E4503`) | what is wrong with it |

The log is one JSON line on standard error. A database's error may name hosts, files or queries, so it does not go to the client by itself.

## Versions of MCP

| | |
|---|---|
| 2026-07-28 | each request stands alone: any worker, process or machine may answer it |
| 2025-11-25, 2025-06-18, 2025-03-26 | clients that begin with `initialize`; no session is kept for them either |

Both are answered on the same address, and tools do not see which one a client speaks. `scripts/mcp-conformance.sh` runs MCP's official conformance suite against [an example](examples/conformance.rs): every scenario about tools passes for 2026-07-28 and 2025-11-25, and [conformance/](conformance/) lists the ones that ask for what this crate does not have.

## Who may call

- A request from the same machine must name it by a loopback address in its `Host` header, and one from a web page that is not on it is refused, so that no page can reach the server through its user's browser. `Mcp::allow_host` and `Mcp::allow_origin` add names, for a proxy or a web client.
- The crate checks no logins. Check them in the service, and hand the caller over with `App::handle_for`; tools read it with `Call::caller`.
- For 2026-07-28 the `Mcp-*` headers must say what the body says, as MCP asks: a proxy that decides by the headers and a server that acts on the body would otherwise see two different calls.

## Limits

An answer is at most 4 MiB. A batch (2025-03-26 only) has at most 32 messages. Over stdio, a line is at most 4 MiB and 256 calls run at once. The size of an HTTP request is the server's to limit (`giong_http::Server::max_body_size`).

A call is dropped when its client leaves. HTTP/2 and `notifications/cancelled` over stdio tell at once. HTTP/1.1 tells only when something is written: a call that asked for progress ends within some ten seconds, and one that did not runs to its end.

Not here: OAuth (put the service's own check in front), the Tasks extension, and `sampling`, `roots` and `logging`, which MCP 2026-07-28 deprecates.

## License

MIT or Apache-2.0, at your option.
