# giong-mcp-server

Write [MCP](https://modelcontextprotocol.io) servers on the [giong](../README.md) runtime: a tool that AI agents call is one `async fn`, and so is a prompt or a resource.

> [`giong-mcp`](../giong-mcp/README.md) is another crate: a ready server that shows an agent what a running giong service is doing.

```toml
[dependencies]
giong = "1.6.46"
giong-http = "1.6.46"
giong-mcp-server = "1.6.46"
serde = { version = "1", features = ["derive"] }
```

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
| `#[serde(rename)]`, `#[serde(alias)]` | the name; a field's aliases are read and not listed |

serde does not pass on doc comments, so `Tool::arg` says what an argument means; a name the type does not have stops the server from being built. For an enum with a tag inside or a flattened struct, whose fields serde does not name, `Tool::input_schema` takes a schema written by hand, and `Tool::output_schema` one of the answers.

A model that calls wrongly is told what to change, and the handler does not run:

```text
GIONG-E4501: unknown argument `dya`: did you mean `days`?
```

## Prompts and resources

```rust,no_run
use std::time::Duration;
use giong_mcp_server::{Call, Contents, Error, Mcp, Messages, Output, Prompt, Resource, Template, Updates};
use serde::Deserialize;

#[derive(Deserialize)]
struct Order {
    id: u64,
}

async fn order(_: Call<()>, Order { id }: Order) -> Result<Contents, Error> {
    match id {
        7 => Ok(Contents::text(r#"{"id":7,"total":120}"#)),
        _ => Err(Error::not_found(format!("no order {id}"))),
    }
}

async fn refund(_: Call<()>, Order { id }: Order) -> Result<Messages, Error> {
    Ok(Messages::user(Output::text("Write a kind refund note for this order."))
        .and_user(Output::link(&format!("shop://orders/{id}"), "order")))
}

fn shop(updates: &Updates) -> Mcp<()> {
    Mcp::new("shop", "1.0.0")
        .prompt(Prompt::new("refund", "A note for a refund").arg("id", "The order"), refund)
        .template(Template::new("shop://orders/{id}", "order").mime("application/json"), order)
        .resource(
            Resource::new("shop://terms", "terms")
                .mime("text/markdown")
                .cache_public(Duration::from_secs(3600)),
            |_| async { Ok(Contents::text("# Terms of sale")) },
        )
        .updates(updates)
}
```

- Prompt arguments and the parts of a URI arrive as texts and are read into the fields' types. Clients can ask for the names of an enum while a person types (`completion/complete`).
- `{id}` is one segment of the URI, `{+path}` at the end is the rest of it. Values are percent-decoded, and a URI with a `.` or `..` segment, a NUL, or an encoded `/` in an `{id}` names nothing, so a handler that joins a path to a directory stays in it. Symbolic links are the handler's to think of.
- A client may keep what it read only for the time `cache_public` or `cache_private` gives.
- `updates.resource("shop://orders/7")`, from any thread, tells the clients that listen to read it again. That needs MCP 2026-07-28; the versions before it would need a session. It reaches the clients of this process: with several, pass the news on through PostgreSQL's `NOTIFY` or Redis' `PUBLISH`.

## Asking the user

```rust,no_run
use giong_mcp_server::{Call, Error, Output};
use serde::Deserialize;

#[derive(Deserialize)]
struct Order {
    item: String,
}

#[derive(Deserialize)]
struct Confirm {
    ok: bool,
}

async fn order(call: Call<()>, order: Order) -> Result<Output, Error> {
    let price = call.once("price", async { Ok(120) }).await?;
    let question = format!("Order {} for {price} USD?", order.item);
    let answer: Confirm = call.ask("confirm", &question)?;
    Ok(Output::text(if answer.ok { "ordered" } else { "not ordered" }))
}
```

MCP 2026-07-28 keeps no session, so a question ends the request, and the client sends the call again with the answer. `ask` hides that, except for one thing: **the handler starts again from the top**. What stands before the question runs again; `once` keeps the value of work that must not.

- The answers and the values of `once` are with the client in between, signed (HMAC-SHA256) for this tool, these arguments and this caller, for ten minutes from the last question. The client can read them, so nothing secret belongs in `once`.
- An answer counts only for the question that was asked, in the same words. An answer that does not fit the type is asked for again, with what is wrong.
- Within the ten minutes a client can send an answer twice, and work that comes after it, in `once` or not, is done twice. What must happen exactly once, such as a payment, needs the service's own check for a repetition.
- A client that lets a question be asked again gets ten minutes more, as often as it likes. A value of `once` that must not grow old, such as a price, needs a time in it.
- Several processes or machines need one key: `Mcp::state_key`. Otherwise a call that comes back to another one is refused with `GIONG-E4505`, as is one that waits for its answer while the key is changed.
- `try_ask` tells a no from a closed question, and `ask::<()>` asks for a yes alone. Clients of the older versions cannot be asked: the model reads why.

## Errors

| In the handler | The model reads | The log has |
|---|---|---|
| `Err(Error::new("unknown_city", "no station in Oz"))` | `unknown_city: no station in Oz` | nothing |
| `Err(Error::not_found("no order 5"))` | `not_found: no order 5`; for a resource, MCP's error for one that is not there | nothing |
| any other error through `?` | that the call failed (`GIONG-E4502`) | the error and its causes |
| a panic | the same | what it said |
| an answer that is not what `Tool::returns` or `Tool::output_schema` declares | that it is not what the tool declares (`GIONG-E4503`) | what is wrong with it |

The log is one JSON line on standard error. A database's error may name hosts, files or queries, so it does not go to the client by itself.

## Versions of MCP

| | |
|---|---|
| 2026-07-28 | each request stands alone: any worker, process or machine may answer it |
| 2025-11-25, 2025-06-18, 2025-03-26 | clients that begin with `initialize`; no session is kept for them either |

Both are answered on the same address, and handlers do not see which one a client speaks. `scripts/mcp-conformance.sh` runs MCP's official conformance suite against [an example](examples/conformance.rs): every scenario about tools, prompts, resources and questions to the user passes for 2026-07-28 unless it also asks for `sampling` or `roots`, and for 2025-11-25 those about tools, prompts and resources but the two that need a session, and [conformance/](conformance/) lists the ones that ask for what this crate does not have.

## Who may call

- A request from the same machine must name it by a loopback address in its `Host` header, and one from a web page that is not on it is refused, so that no page can reach the server through its user's browser. `Mcp::allow_host` and `Mcp::allow_origin` add names, for a proxy or a web client.
- The crate checks no logins. Check them in the service, and hand the caller over with `App::handle_for`; handlers read it with `Call::caller`.
- For 2026-07-28 the `Mcp-*` headers must say what the body says, as MCP asks: a proxy that decides by the headers and a server that acts on the body would otherwise see two different calls.

## Speed

One small tool called over HTTP, against rmcp 3.17.0 (the official Rust library, on axum), median of four rounds, server on 2 CPUs of a cloud VM:

| MCP | Calls/s | CPU time for a call | Peak memory |
|---|---|---|---|
| 2026-07-28 | 217,647 vs 35,926 | 9.2 vs 52.3 µs | 6.9 vs 14.3 MB |
| 2025-11-25 | 276,446 vs 44,386 | 7.2 vs 42.3 µs | 6.9 vs 14.0 MB |

The tool only adds two numbers: work that a real tool does costs the same on both, so the whole gains less. Method, raw data and caveats: [bench/results/mcp](../bench/results/mcp/README.md).

## Limits

An answer is at most 4 MiB. A batch (2025-03-26 only) has at most 32 messages. Over stdio, a line is at most 4 MiB and 256 calls run at once. One request listens for at most 1,024 resources. The size of an HTTP request is the server's to limit (`giong_http::Server::max_body_size`).

A call is dropped when its client leaves. HTTP/2 and `notifications/cancelled` over stdio tell at once. HTTP/1.1 tells only when something is written: a call that asked for progress ends within some ten seconds, and one that did not runs to its end.

Not here: OAuth (put the service's own check in front), the Tasks extension, and `sampling`, `roots` and `logging`, which MCP 2026-07-28 deprecates.

## License

MIT or Apache-2.0, at your option.
