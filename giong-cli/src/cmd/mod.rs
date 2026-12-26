//! The commands. Each module exports a `COMMAND`; add it to [`COMMANDS`].
//!
//! A command takes the parsed [`Args`] and returns a [`Report`] (findings and
//! data, printed by `main` as text or JSON) or a [`Failure`] (it could not do
//! its job: exit status 2). A long-running command (`dev`) prints as it goes
//! and returns its report when it stops.

use crate::args::{closest, Args, Flag};
use crate::code::Code;
use crate::report::{Failure, Report};

pub mod ai;
pub mod bench;
pub mod cache;
pub mod check;
pub mod clean;
pub mod dashboard;
pub mod db;
pub mod dev;
pub mod devctl;
pub mod doctor;
pub mod env;
pub mod explain;
pub mod fix;
pub mod gateway;
pub mod help;
pub mod image;
pub mod mcp;
pub mod new;
pub mod openapi;
pub mod record;
pub mod routes;
pub mod sandbox;
pub mod test;
pub mod top;
pub mod upgrade;
pub mod version;
pub mod warm;
pub mod why;

/// A command of `giong`.
pub struct Command {
    /// What is typed: `giong <name>`.
    pub name: &'static str,
    /// One line for `giong --help`.
    pub summary: &'static str,
    /// The usage line(s) and a paragraph, for `giong <name> --help`.
    pub usage: &'static str,
    /// Flags besides `--json` and `--help`.
    pub flags: &'static [Flag],
    /// How many words may follow the command.
    pub max_words: usize,
    pub run: fn(&Args) -> Result<Report, Failure>,
}

/// Every command, in the order `giong --help` lists them.
pub const COMMANDS: &[&Command] = &[
    // Thread B adds `new`, `ai`, `fix` here; thread C `db`, `top`, `bench`,
    // `image`, `openapi`, `record`.
    &dev::COMMAND,
    &check::COMMAND,
    &doctor::COMMAND,
    &bench::COMMAND,
    &db::COMMAND,
    &env::COMMAND,
    &new::COMMAND,
    &ai::COMMAND,
    &fix::COMMAND,
    &test::COMMAND,
    &explain::COMMAND,
    &image::COMMAND,
    &routes::COMMAND,
    &openapi::COMMAND,
    &record::COMMAND,
    &sandbox::COMMAND,
    &dashboard::COMMAND,
    &top::COMMAND,
    &clean::COMMAND,
    &cache::COMMAND,
    &mcp::COMMAND,
    &gateway::SERVE,
    &gateway::GATEWAY,
    &upgrade::COMMAND,
    &version::COMMAND,
    &help::COMMAND,
];

pub fn find(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().copied().find(|c| c.name == name)
}

/// Words people type out of habit from npm, cargo, docker compose and Rails,
/// with the command that does the job here. They are only said, never run: a
/// word that ran something would be one more way to write each command.
const HABITS: &[(&[&str], &str)] = &[
    (
        &["run", "start", "server", "watch", "develop"],
        "giong dev runs the service and restarts it on every save (giong dev --background \
         returns once it serves)",
    ),
    (
        &["stop", "kill", "quit"],
        "giong dev stop stops the service that giong dev runs",
    ),
    (
        &["restart", "reload"],
        "giong dev restarts the service on every save; to start it over, giong dev stop, then \
         giong dev --background",
    ),
    (
        &["status", "ps"],
        "giong dev status says what runs here, and giong db status the same of the database",
    ),
    (
        &["logs", "log", "tail"],
        "giong dev logs prints what the service wrote (--follow keeps printing)",
    ),
    (
        &["build", "compile"],
        "cargo build builds it, giong dev builds and runs it on every save, and giong image \
         builds a container image",
    ),
    (
        &["lint", "clippy", "vet"],
        "giong check runs clippy and giong's own checks",
    ),
    (
        &["format", "fmt", "prettier"],
        "cargo fmt formats the code; giong fix does too, with the other fixes that need no \
         judgement",
    ),
    (
        &["up"],
        "giong db up starts the database, and giong dev --background the service",
    ),
    (
        &["down"],
        "giong dev stop stops the service and its database, and giong db down removes the \
         database's container",
    ),
    (
        &["migrate", "migration", "db:migrate"],
        "giong db migrate applies the migrations, and giong db new <name> writes the next one",
    ),
    (
        &["db:reset", "db:setup", "db:drop"],
        "giong db reset --yes starts the development database over",
    ),
    (&["db:create"], "giong db up makes the development database"),
    (
        &["init", "create", "generate", "scaffold"],
        "giong new <name> starts a project, and giong ai init writes the agent files into this \
         one",
    ),
    (&["install", "add"], "cargo add <crate> adds a dependency"),
    (
        &["uninstall", "remove"],
        "cargo remove <crate> removes a dependency",
    ),
    (
        &["update", "outdated"],
        "giong upgrade moves the project to the newest giong, and cargo update the other crates \
         within their versions",
    ),
    (
        &["publish", "deploy", "push"],
        "giong image --push <name> builds a container image and sends it to a registry",
    ),
    (
        &["config", "settings"],
        "giong env shows the service's configuration and where each value comes from",
    ),
    (
        &["info"],
        "giong doctor checks this machine and project, and giong version prints the version",
    ),
    (
        &["doc", "docs"],
        "cargo doc --open shows the documentation of the crates, and giong explain <code> an \
         error code's",
    ),
];

/// The fix for a command `giong` does not have: what does the job of a word
/// from another tool, else the closest name, misspelled words of other tools
/// included (`stauts`).
pub fn unknown(name: &str) -> Failure {
    let habit = |word: &str| {
        HABITS
            .iter()
            .find(|(words, _)| words.contains(&word))
            .map(|(_, fix)| fix.to_string())
    };
    let fix = habit(name).unwrap_or_else(|| {
        // The commands first: of two words as close, the one that exists.
        let words: Vec<&str> = COMMANDS
            .iter()
            .map(|c| c.name)
            .chain(HABITS.iter().flat_map(|(words, _)| words.iter().copied()))
            .collect();
        match closest(name, &words) {
            Some(c) if find(c).is_some() => format!("did you mean giong {c}?"),
            Some(word) => habit(word).unwrap_or_default(),
            None => "giong --help lists the commands".to_string(),
        }
    });
    Failure::new(Code::USAGE, format!("giong has no command {name:?}"), fix)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A word from npm, cargo, docker compose or Rails is answered with the
    /// command that does it here: `giong stop` once suggested `giong top`.
    #[test]
    fn words_of_other_tools_name_the_command_that_does_it() {
        for (word, names) in [
            ("stop", "giong dev stop"),
            ("log", "giong dev logs"),
            ("logs", "giong dev logs"),
            ("status", "giong dev status"),
            ("ps", "giong dev status"),
            ("run", "giong dev"),
            ("start", "giong dev --background"),
            ("build", "cargo build"),
            ("lint", "giong check"),
            ("fmt", "cargo fmt"),
            ("format", "giong fix"),
            ("up", "giong db up"),
            ("db:migrate", "giong db migrate"),
            ("install", "cargo add"),
            // A misspelled one as well.
            ("stauts", "giong dev status"),
            ("biuld", "cargo build"),
            ("stopp", "giong dev stop"),
        ] {
            let f = unknown(word);
            assert!(f.fix.contains(names), "{word}: {}", f.fix);
            assert!(!f.fix.contains("did you mean"), "{word}: {}", f.fix);
        }
        // The command's own names come first, and a word like none of them
        // gets the list.
        assert_eq!(unknown("chek").fix, "did you mean giong check?");
        assert_eq!(unknown("docter").fix, "did you mean giong doctor?");
        assert_eq!(unknown("evn").fix, "did you mean giong env?");
        assert_eq!(unknown("frobnicate").fix, "giong --help lists the commands");
    }

    /// Every hint names a command of this `giong` or of cargo, and no word
    /// that is a command already.
    #[test]
    fn hints_name_commands_that_exist() {
        for (words, fix) in HABITS {
            for word in *words {
                assert!(find(word).is_none(), "{word} is a command");
                let twice = HABITS.iter().filter(|(w, _)| w.contains(word)).count();
                assert_eq!(twice, 1, "{word} is listed twice");
            }
            let mut named = 0;
            for (i, _) in fix.match_indices("giong ") {
                let next = fix[i + 6..].split([' ', ',', ';']).next().unwrap_or("");
                // "the newest giong, and" and "than giong" are no commands.
                if fix[..i].ends_with("newest ") {
                    continue;
                }
                assert!(find(next).is_some(), "{fix:?} names giong {next}");
                named += 1;
            }
            assert!(named > 0 || fix.contains("cargo "), "{fix:?}");
        }
    }
}
