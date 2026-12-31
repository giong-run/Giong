//! `giong`: start, run, check and ship services on the Gióng async runtime.
//!
//! One binary, one command per job. Every command prints text for people or,
//! with `--json`, one JSON document for agents (see [`report`]). Commands are
//! registered in [`cmd::COMMANDS`].

mod args;
mod build;
mod buildbox;
mod cmd;
mod code;
mod dashboard;
#[cfg(unix)]
mod devsock;
mod dotenv;
mod format;
// Elsewhere for the tests of what its flags mean.
#[cfg(any(target_os = "macos", test))]
mod fsevents;
mod grant_rules;
mod hist;
mod host;
#[cfg(target_os = "linux")]
mod inotify;
mod keys;
mod leash;
mod lint;
mod lockfile;
mod manifest;
#[cfg(windows)]
mod noinherit;
#[rustfmt::skip] // generated (see src/pages.rs)
mod pages;
mod loadgen;
mod order;
mod procs;
mod project;
mod record;
#[cfg(test)]
mod refused;
mod report;
mod scaffold;
mod selfupdate;
mod service;
mod sha256;
mod state;
mod store;
mod template;
mod term;
mod tmp;
mod toml;
#[cfg(unix)]
mod unixproc;
mod versions;
mod watch;
mod web_client;
#[cfg(windows)]
mod winproc;

use std::process::ExitCode;

use crate::report::fail;

fn main() -> ExitCode {
    // Nothing giong starts may hold the caller's pipe open (#378, #382).
    #[cfg(windows)]
    noinherit::keep_std_handles();
    // Started by a cargo that giong sandboxes, not by a person.
    #[cfg(target_os = "linux")]
    if let Some(code) = buildbox::role() {
        return code;
    }
    let mut argv = Vec::new();
    for (i, a) in std::env::args_os().skip(1).enumerate() {
        match a.into_string() {
            Ok(a) => argv.push(a),
            Err(a) => {
                let failure = report::Failure::new(
                    code::Code::USAGE,
                    format!("argument {} ({a:?}) is not valid UTF-8", i + 1),
                    "giong takes names and paths in UTF-8; rename the file or directory",
                );
                let json = std::env::args_os().any(|a| a == "--json");
                return fail("giong", &failure, json);
            }
        }
    }
    run(&argv)
}

fn run(argv: &[String]) -> ExitCode {
    let json = argv
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--json");
    let name = match args::command_of(argv) {
        Some(name) => name.to_string(),
        None => {
            // `giong`, `giong --help`, `giong --version`, and their short forms.
            const KNOWN: [&str; 5] = ["--help", "-h", "--version", "-V", "--json"];
            if let Some(bad) = argv
                .iter()
                .take_while(|a| *a != "--")
                .find(|a| !KNOWN.contains(&a.as_str()))
            {
                let failure = report::Failure::new(
                    code::Code::USAGE,
                    format!("giong has no option {bad:?}"),
                    "giong --help lists the commands; options go after the command",
                );
                return fail("giong", &failure, json);
            }
            if argv.iter().any(|a| a == "--version" || a == "-V") {
                return cmd::version::print(json);
            }
            return cmd::help::print_overview(json);
        }
    };
    let Some(command) = cmd::find(&name) else {
        return fail(&name, &cmd::unknown(&name), json);
    };
    let parsed = match args::parse(argv, command.flags, command.max_words) {
        Ok(a) => a,
        Err(f) => return fail(command.name, &f, json),
    };
    if parsed.has("help") {
        return cmd::help::print_command(command, json);
    }
    match (command.run)(&parsed) {
        Ok(report) => report.finish(json),
        Err(f) => fail(command.name, &f, json),
    }
}
