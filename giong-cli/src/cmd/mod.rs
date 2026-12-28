//! The commands. Each module exports a `COMMAND`; add it to [`COMMANDS`].
//!
//! A command takes the parsed [`Args`] and returns a [`Report`] (findings and
//! data, printed by `main` as text or JSON) or a [`Failure`] (it could not do
//! its job: exit status 2). A long-running command (`dev`) prints as it goes
//! and returns its report when it stops.

use crate::args::{closest, edits, Args, Flag};
use crate::code::Code;
use crate::report::{Failure, Report};

pub mod add;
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
mod echo;
pub mod env;
pub mod explain;
pub mod fix;
pub mod gateway;
pub mod help;
pub mod image;
pub mod mcp;
pub mod new;
pub mod openapi;
mod own;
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
    &add::COMMAND,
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

/// Words people type out of habit from npm, bun, deno, cargo, docker, Rails,
/// Django, Laravel and dotnet, with the command that does the job here. They
/// are only said, never run: a word that ran something would be one more way
/// to write each command.
const HABITS: &[(&[&str], &str)] = &[
    (
        &[
            "run",
            "start",
            "server",
            "s",
            "runserver",
            "watch",
            "develop",
        ],
        "giong dev runs the service and restarts it on every save (giong dev --background \
         returns once it serves)",
    ),
    (
        &["stop", "kill", "quit"],
        "giong dev stop stops the service that giong dev runs",
    ),
    (
        &["restart", "reload"],
        "giong dev restart starts the service again without a build; giong dev does it by itself \
         on every save",
    ),
    (
        &["status", "ps", "ls", "list"],
        "giong dev status says what runs here, and giong db status the same of the database",
    ),
    (
        &["logs", "log", "tail"],
        "giong dev logs prints what the service wrote (--follow keeps printing)",
    ),
    (
        &["stats", "monitor", "metrics", "profile", "trace"],
        "giong top shows what the running service does (--profile <ms>: where its time goes)",
    ),
    (
        &["ui", "open", "studio"],
        "giong dashboard opens a local page about the running service",
    ),
    (
        &["build", "compile"],
        "cargo build builds it, giong dev builds and runs it on every save, and giong image \
         builds a container image",
    ),
    (
        &["docker", "container", "pack", "package", "bundle"],
        "giong image builds a container image of the service, without Docker",
    ),
    (
        &["lint", "clippy", "vet", "typecheck", "tsc"],
        "giong check runs the compiler, clippy and giong's own checks",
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
        &["makemigrations", "make:migration"],
        "giong db new <name> writes the next migration, and giong db migrate applies it",
    ),
    (
        &[
            "migrations",
            "showmigrations",
            "migrate:status",
            "db:status",
        ],
        "giong db status lists the migrations, applied and pending",
    ),
    (
        &["rollback", "db:rollback", "migrate:rollback"],
        "migrations only go forward: giong db new <name> writes one that undoes the last, and \
         giong db reset --yes starts the development database over",
    ),
    (
        &["db:reset", "db:setup", "db:drop", "migrate:fresh"],
        "giong db reset --yes starts the development database over",
    ),
    (&["db:create"], "giong db up makes the development database"),
    (
        &["init", "create", "generate", "scaffold", "startproject"],
        "giong new <name> starts a project, and giong ai init writes the agent files into this \
         one",
    ),
    (
        &["install", "i"],
        "giong add postgres, mysql or redis puts a store into the project, and cargo add <crate> \
         any other dependency",
    ),
    (
        &["ci", "restore"],
        "every build fetches what Cargo.lock names, and cargo add <crate> adds a dependency",
    ),
    (
        &["uninstall", "remove", "rm"],
        "cargo remove <crate> removes a dependency",
    ),
    (
        &["audit"],
        "cargo audit checks the dependencies for known advisories (cargo install cargo-audit)",
    ),
    (&["tree"], "cargo tree shows the dependencies"),
    (
        &["update", "outdated"],
        "giong upgrade moves the project to the newest giong, and cargo update the other crates \
         within their versions",
    ),
    (
        &["self", "self-update", "selfupdate"],
        "giong upgrade --self updates this command",
    ),
    (
        &["prune"],
        "giong clean frees the disk that old builds of this project use, and giong cache gc that \
         of the build store",
    ),
    (
        &["publish", "deploy", "push"],
        "giong image --push <name> builds a container image and sends it to a registry",
    ),
    (
        &["config", "settings", "get", "set", "secrets"],
        "giong env shows the service's configuration and where each value comes from; .env sets it",
    ),
    (
        &["info"],
        "giong doctor checks this machine and project, and giong version prints the version",
    ),
    (
        &["route:list", "endpoints"],
        "giong routes lists the routes of the running service",
    ),
    (
        &["swagger"],
        "giong openapi writes the OpenAPI document of the running service",
    ),
    (
        &["doc", "docs"],
        "cargo doc --open shows the documentation of the crates, and giong explain <code> an \
         error code's",
    ),
];

/// The fix for a command `giong` does not have: what does the job of a word
/// from another tool, else the closest name, else the word of another tool
/// with one slip in it (`stauts`). Two would find a wrong one too easily:
/// `audit` once got the answer for `quit`.
pub fn unknown(name: &str) -> Failure {
    let habit = |fits: &dyn Fn(&str) -> bool| {
        HABITS
            .iter()
            .find(|(words, _)| words.iter().any(|w| fits(w)))
            .map(|(_, fix)| fix.to_string())
    };
    let commands: Vec<&str> = COMMANDS.iter().map(|c| c.name).collect();
    let fix = habit(&|w| w == name)
        .or_else(|| closest(name, &commands).map(|c| format!("did you mean giong {c}?")))
        .or_else(|| habit(&|w| w.len() > 2 && edits(w, name) == 1))
        .unwrap_or_else(|| "giong --help lists the commands".to_string());
    Failure::new(Code::USAGE, format!("giong has no command {name:?}"), fix)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A word of another tool is answered with the command that does it
    /// here: `giong stop` once suggested `giong top`.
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
            ("restart", "giong dev restart"),
            ("build", "cargo build"),
            ("lint", "giong check"),
            ("fmt", "cargo fmt"),
            ("format", "giong fix"),
            ("up", "giong db up"),
            ("db:migrate", "giong db migrate"),
            ("install", "cargo add"),
            // Close to a word that says something else: these got the
            // answers of quit, lint, vet, restart, doctor and ai.
            ("audit", "cargo audit"),
            ("list", "giong dev status"),
            ("set", "giong env"),
            ("restore", "cargo add"),
            ("docker", "giong image"),
            ("ci", "cargo add"),
            ("ui", "giong dashboard"),
            ("s", "giong dev runs"),
            // Django's, Laravel's and dotnet's.
            ("runserver", "giong dev"),
            ("makemigrations", "giong db new"),
            ("migrate:rollback", "giong db reset"),
            ("route:list", "giong routes"),
            ("i", "giong add postgres"),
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
        for word in ["frobnicate", "login", "pull", "http", "shell", "task", "d"] {
            let f = unknown(word);
            assert_eq!(f.fix, "giong --help lists the commands", "{word}");
        }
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
