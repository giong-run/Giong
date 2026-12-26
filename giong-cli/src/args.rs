//! The command line: `giong [global flags] <command> [words] [--flag [value]]`.
//!
//! Hand-written instead of a parser crate: the command builds in a second,
//! and every mistake is answered the same way, with `GIONG-E5000` and the
//! usage of the command.

use std::collections::BTreeMap;

use crate::code::Code;
use crate::report::Failure;

/// What a flag takes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// `--json`: present or not.
    Switch,
    /// `--template web`: one value, the next word or after `=`.
    Value,
}

/// A flag a command accepts.
#[derive(Clone, Copy, Debug)]
pub struct Flag {
    pub name: &'static str,
    pub kind: Kind,
    pub help: &'static str,
}

/// Flags every command accepts.
pub const GLOBAL: &[Flag] = &[
    Flag {
        name: "json",
        kind: Kind::Switch,
        help: "print one JSON document instead of text (for agents and scripts)",
    },
    Flag {
        name: "help",
        kind: Kind::Switch,
        help: "print the usage of the command",
    },
];

/// One-letter forms of flags, for the commands that have the flag: `-h` is
/// `--help` of any, `-f` is `--follow` (`giong dev logs -f`, as `tail -f`).
const SHORT: &[(&str, &str)] = &[("-h", "help"), ("-f", "follow")];

/// A parsed command line.
#[derive(Debug, Default, Clone)]
pub struct Args {
    /// The command, such as `doctor`; empty for plain `giong`.
    pub command: String,
    /// Words after the command that are not flags.
    pub words: Vec<String>,
    switches: Vec<&'static str>,
    values: BTreeMap<&'static str, String>,
    /// Everything after a lone `--`, passed on untouched (to cargo or the service).
    pub rest: Vec<String>,
}

impl Args {
    /// Whether a switch was given.
    pub fn has(&self, name: &str) -> bool {
        self.switches.contains(&name)
    }

    /// The value of a flag, if it was given.
    pub fn value(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    /// The value of a flag parsed as a number, if it was given.
    pub fn number<T: std::str::FromStr>(&self, name: &str) -> Result<Option<T>, Failure> {
        match self.value(name) {
            None => Ok(None),
            Some(v) => v.parse().map(Some).map_err(|_| {
                Failure::new(
                    Code::USAGE,
                    format!("--{name} {v:?} is not a number"),
                    format!("give --{name} a whole number"),
                )
            }),
        }
    }

    /// `--json`.
    pub fn json(&self) -> bool {
        self.has("json")
    }
}

/// Finds the command: the first word that is not a flag.
pub fn command_of(argv: &[String]) -> Option<&str> {
    argv.iter()
        .map(String::as_str)
        .take_while(|a| *a != "--")
        .find(|a| !a.starts_with('-') || *a == "-")
}

/// Parses `argv` (without the program name) for a command that accepts
/// `flags` (besides the global ones) and at most `max_words` words.
pub fn parse(argv: &[String], flags: &[Flag], max_words: usize) -> Result<Args, Failure> {
    let mut args = Args::default();
    let mut iter = argv.iter();
    let mut command_seen = false;
    while let Some(arg) = iter.next() {
        let long;
        let has = |name: &str| GLOBAL.iter().chain(flags).any(|f| f.name == name);
        let arg = match SHORT.iter().find(|(short, name)| arg == short && has(name)) {
            Some((_, name)) => {
                long = format!("--{name}");
                &long
            }
            None => arg,
        };
        if arg == "--" {
            args.rest = iter.cloned().collect();
            break;
        }
        if let Some(body) = arg.strip_prefix("--") {
            let (name, inline) = match body.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (body, None),
            };
            let flag = GLOBAL
                .iter()
                .chain(flags)
                .find(|f| f.name == name)
                .ok_or_else(|| unknown_flag(name, flags))?;
            match flag.kind {
                Kind::Switch => {
                    if inline.is_some() {
                        return Err(Failure::new(
                            Code::USAGE,
                            format!("--{name} takes no value"),
                            format!("write --{name} on its own"),
                        ));
                    }
                    if !args.switches.contains(&flag.name) {
                        args.switches.push(flag.name);
                    }
                }
                Kind::Value => {
                    let value = match inline {
                        Some(v) => v,
                        None => match iter.next() {
                            Some(v) if !v.starts_with("--") => v.clone(),
                            _ => {
                                return Err(Failure::new(
                                    Code::USAGE,
                                    format!("--{name} needs a value"),
                                    format!("write --{name} <value> or --{name}=<value>"),
                                ))
                            }
                        },
                    };
                    if args.values.insert(flag.name, value).is_some() {
                        return Err(Failure::new(
                            Code::USAGE,
                            format!("--{name} was given twice"),
                            format!("give --{name} once"),
                        ));
                    }
                }
            }
        } else if arg.starts_with('-') && arg.len() > 1 {
            let fix = match arg.as_str() {
                "-V" | "-v" => "write giong --version, or giong version".to_string(),
                _ => "flags are written in full with two dashes, such as --json".to_string(),
            };
            return Err(Failure::new(
                Code::USAGE,
                format!("unknown flag {arg}"),
                fix,
            ));
        } else if !command_seen {
            args.command = arg.clone();
            command_seen = true;
        } else {
            args.words.push(arg.clone());
        }
    }
    if args.words.len() > max_words && !args.has("help") {
        let extra = &args.words[max_words];
        return Err(Failure::new(
            Code::USAGE,
            format!("giong {} does not take {extra:?}", args.command),
            format!(
                "see giong {} --help; to pass words on to another program, put them after --",
                args.command
            ),
        ));
    }
    Ok(args)
}

fn unknown_flag(name: &str, flags: &[Flag]) -> Failure {
    let known: Vec<&str> = GLOBAL.iter().chain(flags).map(|f| f.name).collect();
    let close = known
        .iter()
        .copied()
        .filter(|k| distance(k, name) <= 2)
        .min_by_key(|k| distance(k, name));
    let fix = match close {
        Some(k) => format!("did you mean --{k}?"),
        None => format!(
            "the flags are: {}",
            known
                .iter()
                .map(|k| format!("--{k}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    Failure::new(Code::USAGE, format!("unknown flag --{name}"), fix)
}

/// The word of `choices` that `word` most likely misspells: within two
/// edits, or one where a word has five letters or fewer (two would take
/// `http` for `help`), and never for a single letter, which is a word of its
/// own (`rails s`).
pub fn closest<'a>(word: &str, choices: &[&'a str]) -> Option<&'a str> {
    let letters = |w: &str| w.chars().count();
    choices
        .iter()
        .copied()
        .filter(|_| letters(word) > 1)
        .map(|c| (c, edits(c, word)))
        .filter(|(c, d)| {
            let short = letters(c).min(letters(word)) <= 5;
            *d <= if short { 1 } else { 2 }
        })
        .min_by_key(|(_, d)| *d)
        .map(|(c, _)| c)
}

/// [`distance`], where two neighbouring letters swapped (`stauts`), the
/// commonest slip of all, are one edit.
pub fn edits(a: &str, b: &str) -> usize {
    if swapped(a, b) {
        1
    } else {
        distance(a, b)
    }
}

/// Whether the two words differ only in two neighbouring letters that
/// changed places.
fn swapped(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut differ = (0..a.len().min(b.len())).filter(|i| a[*i] != b[*i]);
    match (differ.next(), differ.next(), differ.next()) {
        (Some(i), Some(j), None) => {
            a.len() == b.len() && j == i + 1 && a[i] == b[j] && a[j] == b[i]
        }
        _ => false,
    }
}

/// The fix for a word `giong <command>` does not have: a did-you-mean
/// before `fix` when one of `choices` is close (and not the word itself,
/// which is then right, and something else is wrong).
pub fn guess(command: &str, word: &str, choices: &[&str], fix: &str) -> String {
    match closest(word, choices).filter(|c| *c != word) {
        Some(c) => format!("did you mean giong {command} {c}? ({fix})"),
        None => fix.to_string(),
    }
}

/// Edit distance, for "did you mean".
pub fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = if ca == *cb {
                prev
            } else {
                1 + prev.min(row[j]).min(row[j + 1])
            };
            prev = cur;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A word close to one of a command's words gets a did-you-mean; a
    /// short word only with one letter off, so `ls` is not taken for `up`.
    #[test]
    fn subcommand_typos_get_a_guess() {
        let db = ["up", "down", "status", "new", "migrate", "reset"];
        assert_eq!(closest("stats", &db), Some("status"));
        assert_eq!(closest("migrat", &db), Some("migrate"));
        assert_eq!(closest("dwn", &db), Some("down"));
        assert_eq!(closest("ls", &db), None);
        assert_eq!(closest("frobnicate", &db), None);
        assert_eq!(closest("log", &["status", "logs", "stop"]), Some("logs"));
        // Two letters swapped are one slip, in a short word too.
        assert_eq!(closest("stauts", &["start", "status"]), Some("status"));
        assert_eq!(closest("pu", &db), Some("up"));
        assert_eq!(closest("nda", &["and", "dna"]), Some("dna"));
        assert_eq!(
            guess("db", "stats", &db, "write giong db up or down"),
            "did you mean giong db status? (write giong db up or down)"
        );
        assert_eq!(
            guess("db", "ls", &db, "write giong db up"),
            "write giong db up"
        );
        // The word is right and something else is wrong: no guess.
        assert_eq!(
            guess("db", "up", &db, "write giong db up"),
            "write giong db up"
        );
    }

    const FLAGS: &[Flag] = &[
        Flag {
            name: "template",
            kind: Kind::Value,
            help: "",
        },
        Flag {
            name: "dry-run",
            kind: Kind::Switch,
            help: "",
        },
    ];

    fn argv(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn words_flags_and_rest() {
        let a = parse(&argv("new api --template web --json -- --x y"), FLAGS, 1).unwrap();
        assert_eq!(a.command, "new");
        assert_eq!(a.words, ["api"]);
        assert_eq!(a.value("template"), Some("web"));
        assert!(a.json());
        assert_eq!(a.rest, ["--x", "y"]);
        let a = parse(&argv("new --template=grpc"), FLAGS, 1).unwrap();
        assert_eq!(a.value("template"), Some("grpc"));
    }

    #[test]
    fn mistakes_are_coded_and_say_what_to_do() {
        let e = parse(&argv("new --templat web"), FLAGS, 1).unwrap_err();
        assert_eq!(e.code, Code::USAGE);
        assert!(e.fix.contains("--template"), "{}", e.fix);
        let e = parse(&argv("new --template"), FLAGS, 1).unwrap_err();
        assert!(e.what.contains("needs a value"));
        let e = parse(&argv("new --template a --template b"), FLAGS, 1).unwrap_err();
        assert!(e.what.contains("twice"));
        let e = parse(&argv("new a b"), FLAGS, 1).unwrap_err();
        assert!(e.what.contains("\"b\""));
        let e = parse(&argv("new --dry-run=yes"), FLAGS, 1).unwrap_err();
        assert!(e.what.contains("takes no value"));
        let e = parse(&argv("new -V"), FLAGS, 1).unwrap_err();
        assert!(e.fix.contains("giong --version"), "{}", e.fix);
    }

    #[test]
    fn a_short_form_stands_for_its_flag_where_the_command_has_it() {
        let follow = &[Flag {
            name: "follow",
            kind: Kind::Switch,
            help: "",
        }];
        let a = parse(&argv("dev logs -f"), follow, 1).unwrap();
        assert!(a.has("follow"));
        assert_eq!(a.words, ["logs"]);
        // A command without the flag refuses it as before.
        let e = parse(&argv("new -f"), FLAGS, 1).unwrap_err();
        assert!(e.what.contains("-f"), "{}", e.what);
        // Every command has --help, with whatever words stand beside it.
        for line in ["new -h", "-h new", "new a b -h"] {
            assert!(parse(&argv(line), FLAGS, 1).unwrap().has("help"), "{line}");
        }
        // After --, it is the service's.
        let a = parse(&argv("dev -- -f"), follow, 1).unwrap();
        assert!(!a.has("follow"));
        assert_eq!(a.rest, ["-f"]);
    }

    #[test]
    fn command_is_the_first_word() {
        assert_eq!(command_of(&argv("--json doctor")), Some("doctor"));
        assert_eq!(command_of(&argv("--json")), None);
        assert_eq!(command_of(&argv("-- doctor")), None);
    }

    #[test]
    fn edit_distance() {
        assert_eq!(distance("json", "jsno"), 2);
        assert_eq!(distance("", "ab"), 2);
        assert_eq!(distance("dev", "dev"), 0);
    }
}
