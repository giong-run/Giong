//! End-to-end tests of the `giong` command: the real binary, run in
//! directories of its own, the way people and agents run it.
//!
//! - `contract`: what every command promises (usage, coded errors, the JSON
//!   document, exit status, no hangs, no writes when it fails), for every
//!   command `giong help --json` lists, so new commands are covered at once.
//! - one file per command with its scenarios (`dev_ctl`: giong dev --background, status, logs, stop;
//!   `dev_layouts`: giong dev with path dependencies and in workspaces; `dev_restart`: giong dev
//!   restart; `dev_term`: giong dev in a terminal; `dev_warm`: giong dev --warm;
//!   `sandbox_layouts`: what the build sandbox knows of a project; `sandbox_honest`: what honest
//!   projects ask of it).
//! - `scenarios`: whole workflows across commands (new, dev, edit, reload).
//!
//! `GIONG_E2E_SLOW=1` also runs the scenarios that build generated projects;
//! `GIONG_E2E_SANDBOX=1` fails where the build sandbox cannot work, instead of
//! skipping its tests; `GIONG_E2E_KEEP=1` keeps the temporary directories.
//! Owned by the dev kit's test thread; builders add unit tests next to their
//! code instead.

// Helpers for every command's scenarios; not each is used by every build.
#[allow(dead_code)]
mod harness;
mod schema;

mod add;
mod bench;
// The sandbox is Linux only (src/buildbox).
#[cfg(target_os = "linux")]
mod build_sandbox;
mod cache;
mod check;
mod clean;
mod contract;
mod dashboard;
mod dev_ctl;
mod dev_layouts;
mod dev_restart;
// Unix only: they run giong dev in a pseudo terminal.
#[cfg(unix)]
mod dev_term;
// Unix only: the cancel test stands a shell script in for cargo.
#[cfg(unix)]
mod dev_warm;
mod doctor;
mod env;
mod explain;
mod mcp;
mod new_ai;
mod record;
#[cfg(target_os = "linux")]
mod sandbox_honest;
#[cfg(target_os = "linux")]
mod sandbox_layouts;
mod scenarios;
mod upgrade;
