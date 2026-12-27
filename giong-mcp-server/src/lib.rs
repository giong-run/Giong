//! # giong-mcp-server
//!
//! Write [MCP](https://modelcontextprotocol.io) servers on the [giong]
//! runtime: a tool that AI agents call is one `async fn`, and so is a prompt
//! ([`Mcp::prompt`]) or a resource ([`Mcp::resource`], [`Mcp::template`]).
//!
//! ```
//! use giong_mcp_server::{App, Call, Error, Mcp, Output, Tool};
//! use serde::{Deserialize, Serialize};
//!
//! /// What the handlers share: here, the cities there is a forecast for.
//! struct State {
//!     cities: Vec<&'static str>,
//! }
//!
//! #[derive(Deserialize)]
//! struct Ask {
//!     city: String,
//!     #[serde(default)]
//!     unit: Unit,
//!     days: Option<u8>,
//! }
//!
//! #[derive(Default, Deserialize, Serialize)]
//! #[serde(rename_all = "lowercase")]
//! enum Unit {
//!     #[default]
//!     Celsius,
//!     Fahrenheit,
//! }
//!
//! #[derive(Deserialize, Serialize)]
//! struct Forecast {
//!     city: String,
//!     unit: Unit,
//!     highs: Vec<f64>,
//! }
//!
//! async fn forecast(call: Call<State>, ask: Ask) -> Result<Output, Error> {
//!     if !call.state().cities.contains(&ask.city.as_str()) {
//!         return Err(Error::new("unknown_city", format!("no station in {}", ask.city)));
//!     }
//!     let highs = vec![31.5; ask.days.unwrap_or(1).into()];
//!     Output::json(&Forecast { city: ask.city, unit: ask.unit, highs })
//! }
//!
//! fn app() -> App<State> {
//!     Mcp::new("weather", "1.0.0")
//!         .tool(
//!             Tool::new("forecast", "The highest temperature of the coming days in a city")
//!                 .arg("city", "City name, such as Hanoi")
//!                 .arg("days", "How many days, 1 if left out")
//!                 .returns::<Forecast>()
//!                 .read_only(),
//!             forecast,
//!         )
//!         .build(State { cities: vec!["Hanoi", "Hue"] })
//! }
//!
//! // To a client that starts this program: `app().serve_stdio().await`. Over HTTP:
//! fn main() -> std::io::Result<()> {
//! #   if true { app(); return Ok(()) }
//!     giong::Builder::new().build()?.run(|_worker| async {
//!         let listener = giong::net::TcpListener::bind("127.0.0.1:8080").unwrap();
//!         giong_http::Server::new().serve(listener, app()).await;
//!     })
//! }
//! ```
//!
//! There are no macros. The JSON Schema that tells a model what to send is
//! asked of the argument type's own `Deserialize` when the server is built,
//! so it describes what the code reads. What it cannot tell is listed under
//! [`Mcp::tool`].
//!
//! A model that calls wrongly is told how to call rightly: `unknown argument
//! `dya`: did you mean `days`?`. What goes wrong inside a handler is told to
//! the log, and to the client only when the handler says so ([`Error`]).
//!
//! # Asking the user
//!
//! [`Call::ask`] puts a question to the user in the middle of a call, and
//! [`Call::once`] keeps work before it from being done twice.
//!
//! # Versions of MCP
//!
//! 2026-07-28, which keeps nothing between two requests, so any worker or
//! machine may answer any of them; and 2025-11-25, 2025-06-18 and
//! 2025-03-26, whose clients still begin with a handshake. Handlers
//! behave the same for all of them; only [`Call::ask`] and [`Updates`] need
//! the newest.
//!
//! # Tests
//!
//! [`App::handle`] answers a [`Request`](giong_http::Request) without a
//! socket:
//!
//! ```
//! use giong_http::Request;
//! # use giong_mcp_server::{Mcp, Output, Tool};
//! # let app = Mcp::new("greeter", "1.0.0")
//! #     .tool(Tool::new("hello", "Says hello"), |_, _: ()| async { Ok(Output::text("hello")) })
//! #     .build(());
//! let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"hello"}}"#;
//! let request = format!(
//!     "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
//!     body.len()
//! );
//! let request = Request::from_bytes(request.as_bytes()).unwrap();
//! let response = giong::block_on(async move { app.handle(request).await });
//! assert_eq!(response.status(), 200);
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]
// `eprintln!` panics when nobody reads stderr any more.
#![cfg_attr(not(test), warn(clippy::print_stderr))]

mod ask;
mod de;
mod error;
/// The entry point for the fuzz target in `giong-mcp-server/fuzz`, built only
/// for it (`cargo fuzz` sets `--cfg fuzzing`) and the tests. Not part of the
/// API.
#[cfg(any(test, fuzzing))]
#[doc(hidden)]
pub mod fuzzing;
mod http;
mod log;
mod prompt;
mod protocol;
mod resource;
mod schema;
mod seal;
mod server;
mod sha256;
mod stdio;
mod text;
mod tool;
mod updates;

pub use ask::Answer;
pub use error::Error;
pub use prompt::{Messages, Prompt};
pub use resource::{Contents, Resource, Template};
pub use server::{App, Call, Caller, Mcp};
pub use tool::{Output, Tool};
pub use updates::Updates;
