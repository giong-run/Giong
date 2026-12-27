//! The parsers of the `giong` command, built here from its own source files:
//! giong-cli is a binary crate, so the fuzz targets include the modules that
//! need nothing else of it. (A module that needs more of the command, such as
//! doctor's Cargo.toml edit, joins once it is self-contained.)

#![allow(dead_code)]

#[path = "../../src/code.rs"]
pub mod code;
#[path = "../../src/order.rs"]
pub mod order;
#[path = "../../src/report.rs"]
pub mod report;
#[path = "../../src/args.rs"]
pub mod args;
#[path = "../../src/dotenv.rs"]
pub mod dotenv;
#[path = "../../src/host.rs"]
pub mod host;
#[cfg(any(target_os = "macos", test))]
#[path = "../../src/fsevents.rs"]
pub mod fsevents;
#[cfg(target_os = "linux")]
#[path = "../../src/inotify.rs"]
pub mod inotify;
#[path = "../../src/watch.rs"]
pub mod watch;
#[path = "../../src/lint.rs"]
pub mod lint;
pub mod record;
#[path = "../../src/dashboard/http.rs"]
pub mod dashboard_http;
#[path = "../../src/manifest.rs"]
pub mod manifest;
#[path = "../../src/cmd/add/deps.rs"]
pub mod deps;
#[path = "../../src/lockfile.rs"]
pub mod lockfile;
