//! A forecast for AI agents: over HTTP at http://127.0.0.1:8080/mcp, or over
//! standard input and output for the client that starts it with `--stdio`.
//!
//! ```sh
//! cargo run -p giong-mcp-server --example weather
//! ```

use std::sync::{Arc, Mutex, PoisonError};

use giong_mcp_server::{App, Call, Contents, Error, Mcp, Output, Resource, Tool, Updates};
use giong_web::{Req, Router};
use serde::{Deserialize, Serialize};

/// The one resource: the cities that have a station.
const STATIONS: &str = "weather://stations";

/// What all workers share.
#[derive(Clone, Default)]
struct State {
    cities: Arc<Mutex<Vec<String>>>,
    updates: Updates,
}

impl State {
    fn cities(&self) -> Vec<String> {
        let cities = self.cities.lock();
        cities.unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn add(&self, city: String) {
        let cities = self.cities.lock();
        cities.unwrap_or_else(PoisonError::into_inner).push(city);
        self.updates.resource(STATIONS);
    }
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
    let cities = call.state().cities();
    if !cities.contains(&ask.city) {
        let known = cities.join(", ");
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

#[derive(Deserialize)]
struct Station {
    city: String,
}

/// The user agrees first; the handler starts again when they have answered.
async fn add_station(call: Call<State>, station: Station) -> Result<Output, Error> {
    if call.state().cities().contains(&station.city) {
        return Err(Error::new("exists", format!("{} has one", station.city)));
    }
    call.ask::<()>("sure", &format!("Put a station in {}?", station.city))?;
    let done = Output::text(format!("{} has a station now", station.city));
    call.state().add(station.city);
    Ok(done)
}

async fn stations(call: Call<State>) -> Result<Contents, Error> {
    Ok(Contents::text(call.state().cities().join("\n")))
}

fn app(state: State) -> App<State> {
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
        .tool(
            Tool::new("add_station", "Puts a weather station in a city").destructive(false),
            add_station,
        )
        .resource(
            Resource::new(STATIONS, "stations")
                .description("The cities that have a weather station, one on each line")
                .mime("text/plain"),
            stations,
        )
        .updates(&state.updates)
        .build(state)
}

fn main() -> std::io::Result<()> {
    let state = State::default();
    state.add("Hanoi".into());
    state.add("Hue".into());
    if std::env::args().any(|arg| arg == "--stdio") {
        return giong::block_on(async { app(state).serve_stdio().await });
    }
    giong::Builder::new().build()?.run(move |_worker| {
        let mcp = app(state.clone());
        async move {
            let web = Router::new()
                .post("/mcp", move |req: Req| {
                    let mcp = mcp.clone();
                    async move { Ok(mcp.handle(req.into_http()).await) }
                })
                .build(());
            let listener =
                giong::net::TcpListener::bind("127.0.0.1:8080").expect("port 8080 is free");
            giong_web::Server::new().serve(listener, web).await;
        }
    })
}
