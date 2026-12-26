//! A forecast for AI agents: over HTTP at http://127.0.0.1:8080/mcp, or over
//! standard input and output for the client that starts it with `--stdio`.
//!
//! ```sh
//! cargo run -p giong-mcp-server --example weather
//! ```

use giong_mcp_server::{App, Call, Error, Mcp, Output, Tool};
use giong_web::{Req, Router};
use serde::{Deserialize, Serialize};

struct State {
    cities: Vec<&'static str>,
}

#[derive(Deserialize)]
struct Ask {
    city: String,
    #[serde(default)]
    unit: Unit,
    days: Option<u8>,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Unit {
    #[default]
    Celsius,
    Fahrenheit,
}

#[derive(Deserialize, Serialize)]
struct Forecast {
    city: String,
    unit: Unit,
    highs: Vec<f64>,
}

async fn forecast(call: Call<State>, ask: Ask) -> Result<Output, Error> {
    if !call.state().cities.contains(&ask.city.as_str()) {
        let known = call.state().cities.join(", ");
        return Err(Error::new(
            "unknown_city",
            format!("no station in {}; there is one in {known}", ask.city),
        ));
    }
    let high = match ask.unit {
        Unit::Celsius => 31.5,
        Unit::Fahrenheit => 88.7,
    };
    Output::json(&Forecast {
        city: ask.city,
        unit: ask.unit,
        highs: vec![high; ask.days.unwrap_or(1).into()],
    })
}

fn app() -> App<State> {
    Mcp::new("weather", env!("CARGO_PKG_VERSION"))
        .tool(
            Tool::new(
                "forecast",
                "The highest temperature of the coming days in a city",
            )
            .arg("city", "City name, such as Hanoi")
            .arg("days", "How many days, 1 if left out")
            .returns::<Forecast>()
            .read_only(),
            forecast,
        )
        .build(State {
            cities: vec!["Hanoi", "Hue"],
        })
}

fn main() -> std::io::Result<()> {
    if std::env::args().any(|arg| arg == "--stdio") {
        return giong::block_on(async { app().serve_stdio().await });
    }
    giong::Builder::new().build()?.run(|_worker| async {
        let mcp = app();
        let web = Router::new()
            .post("/mcp", move |req: Req| {
                let mcp = mcp.clone();
                async move { Ok(mcp.handle(req.into_http()).await) }
            })
            .build(());
        let listener = giong::net::TcpListener::bind("127.0.0.1:8080").expect("port 8080 is free");
        giong_web::Server::new().serve(listener, web).await;
    })
}
