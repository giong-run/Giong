//! The middleware giong-web comes with.
//!
//! Add them with [`Router::layer`](crate::Router::layer), in this order when
//! you use several: [`RequestId`] first, so that everything after it knows
//! the id; [`Logger`] next (or `Trace`, with the `tracing` feature), so that
//! it sees every response, including those the others make, and
//! [`Metrics`] beside it for the same reason; then [`Cors`], [`RateLimit`],
//! [`Compression`] and [`Timeout`]. [`Record`], for development only, writes
//! whole requests and responses so that they can become tests.
//!
//! ```no_run
//! use std::time::Duration;
//! use giong_web::middleware::{Compression, Cors, Logger, RequestId, Timeout};
//! use giong_web::{Router, Sink};
//!
//! # async fn handler(_: giong_web::Req) -> Result<giong_web::Response, giong_web::Error> { todo!() }
//! let app = Router::new()
//!     .get("/", handler)
//!     .layer(RequestId::new())
//!     .layer(Logger::new(Sink::Stdout))
//!     .layer(Cors::new().allow_origin("https://app.example.com"))
//!     .layer(Compression::new())
//!     .layer(Timeout::new(Duration::from_secs(10)))
//!     .build(());
//! ```

mod compression;
mod cors;
#[cfg(feature = "jwt")]
mod jwt;
mod logger;
mod metrics;
#[cfg(feature = "otlp")]
mod otlp;
mod ratelimit;
// Recording is for development: a release build without the `dev` feature
// has a `Record` that refuses to be made (record_off.rs), and none of the
// recording code.
#[cfg(any(debug_assertions, feature = "dev"))]
mod record;
#[cfg(not(any(debug_assertions, feature = "dev")))]
#[path = "record_off.rs"]
mod record;
mod request_id;
mod timeout;
#[cfg(feature = "tracing")]
mod trace;

pub(crate) use compression::compressible;
pub use compression::Compression;
#[cfg(any(test, fuzzing))]
pub(crate) use compression::{check_round_trip, gunzip};
pub use cors::Cors;
#[cfg(feature = "jwt")]
pub use jwt::Jwt;
pub use logger::Logger;
pub use metrics::Metrics;
#[cfg(feature = "otlp")]
pub use otlp::Otlp;
pub use ratelimit::RateLimit;
pub use record::Record;
pub use request_id::RequestId;
pub use timeout::Timeout;
#[cfg(feature = "tracing")]
pub use trace::Trace;

/// Panics with `GIONG-E1213` for a middleware setting that cannot work.
#[track_caller]
pub(crate) fn invalid_config(message: String, fix: &'static str) -> ! {
    let err = giong::error::Error::new(giong::error::Code::WebConfig, message, fix);
    panic!("{err}");
}
