//! A sandbox around what cargo runs while it builds: build scripts,
//! procedural macros (code inside the compiler) and the compilers and
//! linkers they start. Off unless a flag, `GIONG_BUILD_SANDBOX` or a line of
//! the project's `Cargo.toml` switches it on ([`switch`]);
//! docs/design/build-sandbox.md has the threat model, the design and the
//! numbers.
//!
//! In a build that giong starts with it on:
//!
//! 1. `cargo metadata` runs as ever: it downloads what is missing and runs
//!    no code of any crate.
//! 2. cargo builds offline inside the *outer* layer ([`shim`], `kernel`): it
//!    can write to the build directory and its own two lock files and
//!    nowhere else, reads nothing of the home directory but what cargo
//!    needs, and has no network.
//! 3. Each compiler run and each build script gets an *inner* layer of its
//!    own, from giong as cargo's `RUSTC_WRAPPER` and as the launcher that
//!    stands in for the compiled build script: it writes only its own
//!    output, a dependency does not see the project, and giong sees what is
//!    refused and to which crate.
//!
//! A refusal that no honest build causes (a connection, a read of a
//! credential, a write into another crate's output) fails the build with
//! `GIONG-E5089` whatever the program made of it.
//!
//! What such a build *says* is still a claim of whatever code was in it: the
//! commands that start, copy or edit something afterwards, outside the
//! sandbox, take it through [`output`].

#[cfg(target_os = "linux")]
mod calls;
#[cfg(target_os = "linux")]
mod kernel;
mod output;
#[cfg(target_os = "linux")]
mod policy;
#[cfg(unix)]
pub(crate) mod secrets;
#[cfg(target_os = "linux")]
mod settings;
#[cfg(target_os = "linux")]
mod shim;
mod switch;

#[cfg(target_os = "linux")]
pub use shim::role;
pub use switch::{Switch, NO_SANDBOX, SANDBOX};

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Instant, SystemTime};

use giong_json::Value;

use crate::code::Code;
use crate::project::{cargo, first_error};
use crate::report::{Edit, Failure, Finding};
use output::Known;

/// Puts a refusal to those of earlier builds `found`. One of the same title is
/// the same crate, whose code ran once more: it gets the calls that it does not
/// have, or, when it has very many, some of each kind.
pub fn add_refusal(found: &mut Vec<Finding>, f: Finding) {
    const MOST: usize = 1000;
    let had = found
        .iter_mut()
        .find(|h| (h.code, &h.title) == (f.code, &f.title));
    let Some(had) = had else {
        found.push(f);
        return;
    };
    let mut calls = calls_of(&had.detail);
    add_calls(&mut calls, calls_of(&f.detail), MOST);
    had.detail = as_detail(&calls);
}

/// The refused calls `what` as the detail of a finding, one a line.
fn as_detail(what: &[String]) -> String {
    format!("refused: {}", what.join("\n  refused: "))
}

fn calls_of(detail: &str) -> Vec<String> {
    let calls = detail.lines().map(str::trim);
    let calls = calls.map(|l| l.strip_prefix("refused: ").unwrap_or(l));
    calls.map(str::to_string).collect()
}

/// What the end of a list says of the `n` calls that are not in it.
fn unlisted(n: usize) -> Option<String> {
    match n {
        0 => None,
        1 => Some("one more call, which is not listed".to_string()),
        n => Some(format!("{n} more calls, which are not listed")),
    }
}

/// How many `call` says are not listed, if it is that line and no call. (No
/// call begins with a number.)
fn unlisted_by(call: &str) -> Option<usize> {
    let n = call.split(' ').next()?;
    let n = if n == "one" { 1 } else { n.parse().ok()? };
    (unlisted(n)? == call).then_some(n)
}

/// Whether the refusal `f` has all the calls that `other` lists.
pub fn has_all_calls(f: &Finding, other: &Finding) -> bool {
    let known = calls_of(&f.detail);
    let known: HashSet<String> = known.iter().map(|c| same_call(c)).collect();
    let has = |c: &String| unlisted_by(c).is_some() || known.contains(&same_call(c));
    calls_of(&other.detail).iter().all(has)
}

/// Puts those of the calls `more` to `had` that are not among them; when it has
/// `most`, only the first few of a kind. How many are left out is said last.
fn add_calls(had: &mut Vec<String>, more: Vec<String>, most: usize) {
    const OF_A_KIND: usize = 5;
    let mut left_out: usize = had.iter().filter_map(|c| unlisted_by(c)).sum();
    had.retain(|c| unlisted_by(c).is_none());
    let mut known: HashSet<String> = had.iter().map(|c| same_call(c)).collect();
    for call in more {
        if let Some(n) = unlisted_by(&call) {
            left_out += n;
            continue;
        }
        let same = same_call(&call);
        if known.contains(&same) {
            continue;
        }
        let alike = |had: &[String]| had.iter().filter(|h| kind(h) == kind(&call)).count();
        if had.len() >= most && alike(had) >= OF_A_KIND {
            left_out += 1;
            continue;
        }
        known.insert(same);
        had.push(call);
    }
    had.extend(unlisted(left_out));
}

/// What a refused call does, by its first word: `reading`, `connecting`.
pub fn kind(call: &str) -> &str {
    let call = call.trim_start();
    let call = call.strip_prefix("refused: ").unwrap_or(call);
    call.split(' ').next().unwrap_or("")
}

/// The line of a call without what is another one each time: the number of a
/// process, cargo's hash in the name of a directory, a port of this machine
/// that nobody chose.
fn same_call(line: &str) -> String {
    let is_hash = |s: &str| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let is_number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let part = |s: &str| match s.rsplit_once('-') {
        Some((name, hash)) if is_hash(hash) => name.to_string(),
        _ if is_hash(s) || is_number(s) => "#".to_string(),
        _ => s.to_string(),
    };
    let parts: Vec<String> = line.trim().split('/').map(part).collect();
    let line = parts.join("/");
    let mut words: Vec<&str> = line.split(' ').collect();
    for i in 0..words.len() {
        // Of those that the kernel gives.
        let given = |port: &str| port.parse::<u16>().is_ok_and(|p| p >= 32768);
        let port = |at: &str| words[i].strip_prefix(at).is_some_and(given);
        if i > 0 && words[i - 1] == "process" && is_number(words[i].trim_end_matches(',')) {
            words[i] = "#";
        } else if port("127.0.0.1:") || port("[::1]:") {
            words[i] = "localhost";
        }
    }
    words.join(" ")
}

#[test]
fn a_crate_that_ran_twice_is_told_once_with_all_it_asked_for() {
    let refusal = |calls: &[&str]| {
        let title = "the build script of x 1.0.0 asked";
        Finding::new(Code::BUILD_REFUSED, crate::report::Severity::Error, title)
            .detail(format!("refused: {}", calls.join("\n  refused: ")))
    };
    let mut found = Vec::new();
    let first = ["reading /proc/12/environ", "making /t/x-0123456789abcdef/a"];
    add_refusal(&mut found, refusal(&first));
    let again = ["reading /proc/13/environ", "making /t/x-1123456789abcdef/a"];
    add_refusal(&mut found, refusal(&again));
    assert_eq!(found, [refusal(&first)]);
    add_refusal(&mut found, refusal(&["connecting to 1.2.3.4:5", first[0]]));
    let all = [first[0], first[1], "connecting to 1.2.3.4:5"];
    assert_eq!(found, [refusal(&all)]);
    assert!(has_all_calls(&found[0], &refusal(&again)));
    assert!(!has_all_calls(&refusal(&again), &found[0]));
    // Not a line for each build.
    for (port, pid) in [(40000, 77), (41000, 78)] {
        let connects = format!("connecting to 127.0.0.1:{port}");
        let limits = format!("changing the limits of process {pid}, which is not of this build");
        add_refusal(&mut found, refusal(&[&connects, &limits]));
        assert_eq!(found[0].detail.lines().count(), 5);
    }
    // But a port that somebody chose tells what was asked for.
    let mut ports = vec![refusal(&["connecting to 127.0.0.1:9"])];
    add_refusal(&mut ports, refusal(&["connecting to 127.0.0.1:2375"]));
    assert_eq!(ports[0].detail.lines().count(), 2);
    // And a crowd hides nothing: some of each kind come in, and it is said
    // that others did not.
    let more = "3 more calls, which are not listed";
    for i in 0..1100 {
        let calls = [&*format!("writing to /a{i}"), more];
        add_refusal(
            &mut found,
            refusal(if i < 2 { &calls } else { &calls[..1] }),
        );
    }
    let lines = |found: &[Finding]| -> Vec<String> {
        found[0].detail.lines().map(|l| l.trim().into()).collect()
    };
    assert_eq!(lines(&found).len(), 1001);
    let last = "refused: 111 more calls, which are not listed";
    assert_eq!(lines(&found)[1000], last);
    add_refusal(&mut found, refusal(&["asking for the key"]));
    assert_eq!(lines(&found)[1000..], ["refused: asking for the key", last]);
    assert_eq!(found.len(), 1);
}

/// Where `p` really is, or `p` when nobody can say.
fn real(p: impl AsRef<Path>) -> PathBuf {
    std::fs::canonicalize(p.as_ref()).unwrap_or_else(|_| p.as_ref().to_path_buf())
}

/// The value of `flag` among cargo's arguments: `--flag value` or
/// `--flag=value`.
fn cargo_flag<'a>(args: &'a [String], flag: &'a str) -> Option<&'a str> {
    cargo_flags(args, flag).next()
}

/// The values of `flag`, which may be there more than once.
fn cargo_flags<'a>(args: &'a [String], flag: &'a str) -> impl Iterator<Item = &'a str> {
    let own = args.split(|a| a == "--").next().unwrap_or_default();
    own.iter().enumerate().filter_map(move |(i, a)| {
        let (_, value) = flags_of(a).into_iter().find(|(name, _)| name == flag)?;
        value.or_else(|| own.get(i + 1).map(|next| &**next))
    })
}

/// Those of a build's arguments that decide which packages it needs, in which
/// versions, and where they are, for `cargo metadata`, which has most of them
/// too.
fn about_the_project(args: &[String]) -> Vec<String> {
    const ALONE: [&str; 5] = [
        "--locked",
        "--offline",
        "--frozen",
        "--all-features",
        "--no-default-features",
    ];
    const WITH_A_VALUE: [&str; 6] = [
        "--features",
        "-F",
        "--config",
        "--manifest-path",
        "--lockfile-path",
        "-Z",
    ];
    let mut args = args.iter().take_while(|a| *a != "--");
    let mut out = Vec::new();
    let mut any_rust = false;
    while let Some(word) = args.next() {
        for (name, value) in flags_of(word) {
            if WITH_A_VALUE.contains(&&*name) {
                out.push(name);
                out.extend(value.map(String::from).or_else(|| args.next().cloned()));
            } else if ALONE.contains(&&*name) {
                out.push(name);
            }
            any_rust |= word == "--ignore-rust-version";
        }
    }
    // What it asks for is a setting too, and the last `--config` holds.
    if any_rust {
        out.push("--config".into());
        out.push("resolver.incompatible-rust-versions=\"allow\"".into());
    }
    out
}

/// The flags in one word of cargo's or nextest's arguments, each with the
/// value that the word has for it: `--jobs=2`, `-j2`, and `-qFp`, which is
/// `-q -F p`. Any other word is itself. `-m`, which newer cargos have, is
/// `--manifest-path`.
pub fn flags_of(word: &str) -> Vec<(String, Option<&str>)> {
    let shorts = word.strip_prefix('-').filter(|s| !s.starts_with('-'));
    let Some(shorts) = shorts.filter(|s| !s.is_empty()) else {
        return match word.split_once('=') {
            Some((name, value)) if name.starts_with("--") => vec![(name.into(), Some(value))],
            _ => vec![(word.into(), None)],
        };
    };
    let mut flags = Vec::new();
    for (i, c) in shorts.char_indices() {
        let rest = &shorts[i + c.len_utf8()..];
        if "pjFCZPEm".contains(c) {
            // `-F=` has one, which is empty.
            let value = match rest.strip_prefix('=') {
                None if rest.is_empty() => None,
                given => Some(given.unwrap_or(rest)),
            };
            let name = match c {
                'm' => "--manifest-path".into(),
                c => format!("-{c}"),
            };
            flags.push((name, value));
            break;
        }
        flags.push((format!("-{c}"), None));
    }
    flags
}

#[test]
fn a_word_is_taken_apart_as_cargo_does() {
    for (word, flags) in [
        ("--jobs=2", "--jobs 2"),
        ("--features=a=b", "--features a=b"),
        ("--release", "--release"),
        ("-qmapi/Cargo.toml", "-q --manifest-path api/Cargo.toml"),
        ("-r", "-r"),
        ("-qrv", "-q -r -v"),
        ("-F", "-F"),
        ("-qFp,q/r", "-q -F p,q/r"),
        ("-vF=p", "-v -F p"),
        ("-F=", "-F "),
        ("-prest", "-p rest"),
        ("users=x", "users=x"),
        ("-", "-"),
        ("--", "--"),
    ] {
        let found = flags_of(word);
        let words = found.iter().flat_map(|(n, v)| [Some(&**n), *v]);
        assert_eq!(words.flatten().collect::<Vec<_>>().join(" "), flags);
    }
}

#[test]
fn a_flag_is_read_from_cargos_arguments() {
    let of = |line: &str| {
        let args: Vec<String> = line.split(' ').map(String::from).collect();
        cargo_flag(&args, "--target-dir").map(String::from)
    };
    assert_eq!(of("--locked --target-dir /t -v").as_deref(), Some("/t"));
    assert_eq!(of("--target-dir=t").as_deref(), Some("t"));
    assert_eq!(of("--locked -- --target-dir /t"), None);
    assert_eq!(of("--target-dir"), None);
    assert_eq!(of("--target-directory /t"), None);
    let args = ["--target=a", "-q", "--target", "b", "--", "--target=c"].map(String::from);
    assert_eq!(
        cargo_flags(&args, "--target").collect::<Vec<_>>(),
        ["a", "b"]
    );
}

#[test]
fn cargo_metadata_gets_what_is_about_the_project() {
    let of = |line: &str| {
        let args: Vec<String> = line.split(' ').map(String::from).collect();
        about_the_project(&args).join(" ")
    };
    assert_eq!(of("--workspace --offline -p x --release"), "--offline");
    let all = "--features a,b -F c --all-features --no-default-features --config x.y=1 \
               --manifest-path ../Cargo.toml --locked --frozen";
    assert_eq!(of(all), all);
    assert_eq!(
        of("--config=z.toml -Fd --features=e"),
        "--config z.toml -F d --features e"
    );
    assert_eq!(of("-qFp -vF q -prest -rFx"), "-F p -F q -F x");
    assert_eq!(of("--features-of x -- --features a"), "");
    assert_eq!(of("--features"), "--features");
    // They decide which versions it takes.
    let lock = "-Z minimal-versions --lockfile-path a/Cargo.lock";
    assert_eq!(of(lock), lock);
    assert_eq!(
        of("-Zdirect-minimal-versions -q"),
        "-Z direct-minimal-versions"
    );
    assert_eq!(
        of("--ignore-rust-version --config x.y=1"),
        "--config x.y=1 --config resolver.incompatible-rust-versions=\"allow\""
    );
    assert_eq!(of("-qm a/Cargo.toml"), "--manifest-path a/Cargo.toml");
    assert_eq!(of("-F= --locked"), "-F  --locked");
}

/// Paths, and what the file system said of each: whether something there is
/// new since. A file's length tells two saves within one tick of the clock.
#[derive(Clone, Debug, Default)]
pub struct Stamps(Vec<(PathBuf, Option<(SystemTime, u64)>)>);

impl Stamps {
    pub fn of(paths: Vec<PathBuf>) -> Stamps {
        let mut stamps = Stamps::default();
        stamps.add(paths);
        stamps
    }

    /// The paths that are not in it yet, as they are now.
    pub fn add(&mut self, paths: Vec<PathBuf>) {
        for p in paths {
            if self.0.iter().all(|(known, _)| *known != p) {
                let now = Stamps::now(&p);
                self.0.push((p, now));
            }
        }
    }

    /// `None`: nothing is there.
    fn now(path: &Path) -> Option<(SystemTime, u64)> {
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.modified().ok()?, meta.len()))
    }

    pub fn changed(&self) -> bool {
        self.0.iter().any(|(p, was)| Stamps::now(p) != *was)
    }

    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.0.iter().map(|(p, _)| &**p)
    }
}

#[test]
fn a_save_is_seen_by_its_time_or_its_length() {
    let dir = std::env::temp_dir().join(format!("giong-cli-stamps-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (a, b) = (dir.join("a"), dir.join("b"));
    std::fs::write(&a, "one").unwrap();
    let time = std::fs::metadata(&a).unwrap().modified().unwrap();
    let mut stamps = Stamps::of(vec![a.clone(), b.clone()]);
    assert!(!stamps.changed());
    std::fs::write(&a, "three").unwrap();
    let file = std::fs::File::options().write(true).open(&a).unwrap();
    file.set_modified(time).unwrap();
    assert!(stamps.changed());
    // What it was first is what counts.
    stamps.add(vec![a.clone()]);
    assert!(stamps.changed());
    let stamps = Stamps::of(vec![a, b.clone()]);
    std::fs::write(b, "").unwrap();
    assert!(stamps.changed());
    let _ = std::fs::remove_dir_all(&dir);
}

/// One build: how to start its cargo, what the sandbox refused in it, and
/// what its output is good for.
#[derive(Default)]
pub struct Build {
    #[cfg(target_os = "linux")]
    layout: Option<policy::Layout>,
    /// The project, when the sandbox is on.
    known: Option<Known>,
}

#[cfg(target_os = "linux")]
pub use linux::works;

/// Why a build of the project in `dir` (or of any, without one) cannot be in
/// the sandbox here.
#[cfg(not(target_os = "linux"))]
pub fn works(_dir: Option<&Path>) -> Result<(), String> {
    Err("giong has a build sandbox on Linux only".into())
}

/// How [`Build::prepare_with`] runs the cargo that it asks about the project,
/// which fetches what is missing and may ask for a password to it. There is no
/// output when that one was ended before it was done.
pub type Ask<'a> = &'a mut dyn FnMut(Command) -> Result<Option<Output>, Failure>;

#[cfg(not(target_os = "linux"))]
impl Build {
    pub fn prepare(
        dir: &Path,
        subcommand: &str,
        args: &[String],
        switch: &Switch,
    ) -> Result<Build, Unready> {
        Build::prepare_with(dir, subcommand, args, switch, &mut |_| Ok(None))
    }

    pub fn prepare_with(
        _dir: &Path,
        _subcommand: &str,
        _args: &[String],
        switch: &Switch,
        _ask: Ask<'_>,
    ) -> Result<Build, Unready> {
        if switch.is_on() {
            return Err(Unready::Failure(Failure::new(
                Code::BUILD_SANDBOX,
                format!("the build sandbox ({}) works on Linux only", switch.who()),
                format!("build in a Linux VM or container, or {}", switch.off()),
            )));
        }
        Ok(Build::default())
    }

    pub fn prepare_until(
        dir: &Path,
        subcommand: &str,
        args: &[String],
        switch: &Switch,
        _until: Option<Instant>,
        _show: &mut dyn FnMut(&str),
    ) -> Result<Build, Unready> {
        Build::prepare(dir, subcommand, args, switch)
    }

    pub fn with_dotenv(self, _names: &[String]) -> Build {
        self
    }

    /// Another build of the same project, for when this one is done.
    pub fn again(&self, _switch: &Switch) -> impl FnOnce() -> Result<Build, Failure> {
        || Ok(Build::default())
    }

    /// cargo, in the sandbox when it is on.
    pub fn cargo(&self) -> Command {
        cargo()
    }

    /// cargo in `dir`, with the variables `env`, for a step that runs the
    /// project's own programs too (its tests): only what it compiles is in the
    /// sandbox.
    pub fn cargo_that_runs(&self, dir: &Path, env: &[(String, String)]) -> Command {
        let mut cmd = cargo();
        cmd.current_dir(dir).envs(env.iter().map(|(k, v)| (k, v)));
        cmd
    }

    pub fn refused(&self) -> Vec<Finding> {
        Vec::new()
    }

    pub fn alarms(&self) -> Vec<Finding> {
        Vec::new()
    }
}

/// Whether the variable `name` is for the loader and the C library of whatever
/// program starts: it has them load code, or read other files and ask other
/// servers than theirs. glibc itself ignores each in a program with more rights
/// than its caller. giong's wrapper calls nothing that reads those of
/// `C_LIBRARY`, but no build needs one either.
pub fn is_for_the_loader(name: &str) -> bool {
    const C_LIBRARY: [&str; 10] = [
        "GETCONF_DIR",
        "HOSTALIASES",
        "LOCALDOMAIN",
        "LOCPATH",
        "MALLOC_TRACE",
        "NIS_PATH",
        "NLSPATH",
        "RESOLV_HOST_CONF",
        "RES_OPTIONS",
        "TZDIR",
    ];
    let of_theirs = |p: &&str| name.starts_with(*p);
    ["LD_", "DYLD_", "GCONV_", "GLIBC_"].iter().any(of_theirs) || C_LIBRARY.contains(&name)
}

/// What cargo says of a crate that it has not got and cannot get.
pub const NO_DOWNLOAD: &str = "failed to download";

/// Why [`Build::prepare`] gives no build.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub enum Unready {
    /// cargo does not come as far as a build: it cannot read a manifest, or
    /// get a dependency. All that it wrote to its standard error. A cargo
    /// started for the build would end the same way.
    Cargo(Vec<u8>),
    /// cargo did not come to an end in the time that it had.
    Late,
    Failure(Failure),
}

impl From<Failure> for Unready {
    fn from(f: Failure) -> Unready {
        Unready::Failure(f)
    }
}

/// For a command that stops at the first thing wrong.
impl From<Unready> for Failure {
    fn from(why: Unready) -> Failure {
        match why {
            Unready::Failure(f) => f,
            Unready::Late => Failure::new(
                Code::CARGO_FAILED,
                "cargo metadata did not end in time",
                "see whether another cargo runs, or downloads",
            ),
            Unready::Cargo(said) => Failure::new(
                Code::CARGO_FAILED,
                format!(
                    "cargo could not get the project's dependencies: {}",
                    first_error(&String::from_utf8_lossy(&said))
                ),
                "fix what cargo reports (cargo fetch says all of it)",
            ),
        }
    }
}

/// The sandbox that `switch` asks for cannot be had.
fn unusable(switch: &Switch, why: impl std::fmt::Display, fix: impl Into<String>) -> Failure {
    let who = switch.who();
    let why = format!("the build sandbox ({who}) cannot be set up: {why}");
    Failure::new(Code::BUILD_SANDBOX, why, fix)
}

/// For `giong doctor`: fails as each build of the project in `dir` (or of
/// any, without one) would, where the sandbox that `switch` asks for cannot
/// be had.
pub fn can(dir: Option<&Path>, switch: &Switch) -> Result<(), Failure> {
    if !switch.is_on() {
        return Ok(());
    }
    works(dir).map_err(|why| unusable(switch, why, switch.off()))
}

impl Build {
    /// [`Build::refused`] for a command that stops at the first thing wrong.
    pub fn refusal(&self) -> Result<(), Failure> {
        match self.refused().first() {
            None => Ok(()),
            Some(f) => Err(Failure::new(
                f.code,
                format!("{}\n  {}", f.title, f.detail).trim_end(),
                f.fix.clone(),
            )),
        }
    }

    /// Whether this build is in the sandbox.
    pub fn is_boxed(&self) -> bool {
        self.known.is_some()
    }

    /// The programs that a finished build made, of those that its output
    /// names (`said`: path and name): in the sandbox only what is at the
    /// place where cargo puts a program of this project. `profile` is the
    /// profile's directory.
    pub fn programs(
        &self,
        profile: &str,
        said: Vec<(PathBuf, String)>,
    ) -> Result<Vec<(PathBuf, String)>, Failure> {
        let Some(known) = &self.known else {
            return Ok(said);
        };
        known.programs(profile, said).map_err(|why| {
            Failure::new(
                Code::BUILD_REFUSED,
                format!("{why}, so giong ran and copied nothing"),
                "a build script or a procedural macro may have written that: read those of the \
                 crates that were added or updated last, and build with the versions before",
            )
        })
    }

    /// The procedural macros of others in a build, from cargo's messages:
    /// with any there, what a compiler suggests may be the macro's word.
    /// None without the sandbox, where a macro needs no such way.
    pub fn strangers<'a>(&self, messages: impl Iterator<Item = &'a Value>) -> Vec<String> {
        self.known
            .as_ref()
            .map_or_else(Vec::new, |k| k.strangers(messages))
    }

    /// Whether `dir`, which cargo's output names as the directory of a package
    /// read from disk, is one: `giong dev` watches it. In the sandbox a macro
    /// may have written that line.
    pub fn is_read_from_disk(&self, dir: &Path) -> bool {
        self.known.as_ref().map_or(true, |k| k.is_own(dir))
    }

    /// Whether a suggestion in `message`, one of cargo's, may be applied as
    /// `edit`, whose file is relative to `root` or absolute.
    pub fn may_edit(&self, message: &Value, root: &Path, edit: &Edit) -> bool {
        self.known
            .as_ref()
            .map_or(true, |k| k.may_edit(message, root, edit))
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::OsStr;
    use std::fs;
    use std::io::{Read, Write};
    use std::process::Stdio;
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;

    use super::policy::{self, Layout};
    use super::settings::Settings;
    use super::*;
    use crate::cmd::test::{next_look, LEFT_OPEN};
    use crate::project::{cargo_missing, declared_packages, workspace_named};
    use crate::report::Severity;

    impl Build {
        /// Looks at the project in `dir` and gets what the build needs from
        /// the network, when the sandbox is on. `subcommand` is what cargo is
        /// started for next, and `args` are the build's, for those that decide
        /// what it builds from and where it puts that.
        ///
        /// Nothing is kept from the build before, `giong dev`'s neither: what a
        /// project is made of is in more places than anybody can list (the
        /// manifests above it, cargo's configuration, whatever a workspace's
        /// patterns match), and a file that a build may read today may have a
        /// token in it tomorrow. docs/design/build-sandbox.md has the price.
        pub fn prepare(
            dir: &Path,
            subcommand: &str,
            args: &[String],
            switch: &Switch,
        ) -> Result<Build, Unready> {
            Build::prepare_until(dir, subcommand, args, switch, None, &mut |_| {})
        }

        /// [`Build::prepare`], given up at `until`, with each line that cargo
        /// writes meanwhile given to `show`: it may download, or wait for
        /// another cargo.
        pub fn prepare_until(
            dir: &Path,
            subcommand: &str,
            args: &[String],
            switch: &Switch,
            until: Option<Instant>,
            show: &mut dyn FnMut(&str),
        ) -> Result<Build, Unready> {
            let mut ask = |mut cmd| output(&mut cmd, until, show);
            Build::prepare_with(dir, subcommand, args, switch, &mut ask)
        }

        /// [`Build::prepare`], with its cargo run by `ask`.
        pub fn prepare_with(
            dir: &Path,
            subcommand: &str,
            args: &[String],
            switch: &Switch,
            ask: Ask<'_>,
        ) -> Result<Build, Unready> {
            if !switch.is_on() {
                return Ok(Build::default());
            }
            available().map_err(|why| unusable(switch, why, switch.off()))?;
            let giong = this_giong(switch)?;
            let mut out = ask(asks_cargo(dir, subcommand, args, &giong))?.ok_or(Unready::Late)?;
            // It wants the crates of all platforms, and a build only those of
            // its own: one that is built offline has no others.
            let lacks_a_crate = |o: &Output| {
                !o.status.success() && String::from_utf8_lossy(&o.stderr).contains(NO_DOWNLOAD)
            };
            if lacks_a_crate(&out) {
                let home = home().map_err(|why| unusable(switch, why, switch.off()))?;
                let settings = Settings::of(dir, args, &cargo_home(&home));
                let mut platforms = settings.platforms(args);
                // Build scripts and macros are for this machine.
                let own = crate::host::run(cargo().arg("-vV").current_dir(dir));
                let own = own.unwrap_or_default();
                let own = own.lines().find_map(|l| l.strip_prefix("host: "));
                platforms.extend(own.map(String::from));
                let mut cmd = asks_cargo(dir, subcommand, args, &giong);
                cmd.args(platforms.iter().flat_map(|p| ["--filter-platform", p]));
                out = ask(cmd)?.ok_or(Unready::Late)?;
            }
            if !out.status.success() {
                return Err(Unready::Cargo(out.stderr));
            }
            let (layout, known) = look(dir, args, &out.stdout, giong, switch)?;
            Ok(Build::of(layout, known, switch)?)
        }

        /// Of variables that cargo gets, those that giong took from the
        /// project's `.env` ([`Layout::dotenv`]).
        pub fn with_dotenv(mut self, names: &[String]) -> Build {
            if let Some(l) = &mut self.layout {
                l.dotenv = names.to_vec();
            }
            self
        }

        /// Another build of the same project, for when this one is done: what
        /// was found out for this one holds for it. But not what is in the
        /// build directory by then: another cargo may have been there.
        pub fn again(&self, switch: &Switch) -> impl FnOnce() -> Result<Build, Failure> {
            let found = self.layout.clone().zip(self.known.clone());
            let switch = switch.clone();
            move || match found {
                Some((l, k)) => Build::of(l, k, &switch),
                None => Ok(Build::default()),
            }
        }

        fn of(mut layout: Layout, known: Known, switch: &Switch) -> Result<Build, Failure> {
            ready(&mut layout).map_err(|e| {
                unusable(
                    switch,
                    format!("{} cannot be made: {e}", layout.run.display()),
                    "check that the target directory can be written",
                )
            })?;
            Ok(Build {
                layout: Some(layout),
                known: Some(known),
            })
        }

        /// cargo, in the sandbox when it is on. Then what this starts, from
        /// this process, is one that ends when nothing of the build is left,
        /// and that ends all of it when it gets a `SIGTERM` or this process is
        /// gone.
        pub fn cargo(&self) -> Command {
            let Some(l) = &self.layout else {
                return cargo();
            };
            let mut cmd = Command::new(&l.giong);
            cmd.arg(shim::CARGO)
                .arg(std::process::id().to_string())
                .arg(cargo().get_program())
                .env("CARGO_NET_OFFLINE", "true");
            wrap(&mut cmd, l);
            cmd
        }

        /// cargo in `dir`, with the variables `env`, for a step that runs the
        /// project's own programs too (its tests): only what it compiles is in
        /// the sandbox.
        pub fn cargo_that_runs(&self, dir: &Path, env: &[(String, String)]) -> Command {
            let mut cmd = cargo();
            cmd.current_dir(dir).envs(env.iter().map(|(k, v)| (k, v)));
            if let Some(l) = &self.layout {
                wrap(&mut cmd, l);
            }
            cmd
        }

        /// What the sandbox refused in the builds started since
        /// [`Build::prepare`], one finding per crate and what it did, and why it
        /// could not run one, each reason once. First what no build needs: its fix is
        /// not to build that crate outside either, and the others' may be to
        /// build without the sandbox.
        pub fn refused(&self) -> Vec<Finding> {
            let Some(l) = &self.layout else {
                return Vec::new();
            };
            let log = match fs::read_to_string(&l.log) {
                Ok(log) => log,
                // Not "nothing was refused": nobody knows.
                Err(e) => {
                    let title = format!(
                        "what the build sandbox refused in this build cannot be read: {}: {e}",
                        l.log.display()
                    );
                    return vec![Finding::new(Code::BUILD_SANDBOX, Severity::Error, title)
                        .fix("build again, and leave the target directory alone meanwhile")];
                }
            };
            findings(&log, &l.off, |_| true)
        }

        /// Those of [`Build::refused`] that no build needs, so far.
        pub fn alarms(&self) -> Vec<Finding> {
            let Some(l) = &self.layout else {
                return Vec::new();
            };
            let log = fs::read_to_string(&l.log).unwrap_or_default();
            findings(&log, &l.off, |v| v["fails"] == true)
        }
    }

    impl Drop for Build {
        fn drop(&mut self) {
            if let Some(l) = &self.layout {
                let _ = fs::remove_file(&l.log);
            }
        }
    }

    /// The lines of the wrappers' log that are `wanted` as findings, those of
    /// one crate whose code ran more than once as one. First what no build
    /// needs, and of that what the crates of others asked for.
    fn findings(log: &str, off: &str, wanted: fn(&Value) -> bool) -> Vec<Finding> {
        let records = log.lines().filter_map(|l| giong_json::parse(l).ok());
        let records: Vec<Value> = records.collect();
        // Of a run's records the last one: it has what the others have.
        let mut later = HashSet::new();
        let last = records.into_iter().rev().filter(|v| {
            let run = v["run"].as_str();
            run.map_or(true, |run| later.insert(run.to_string()))
        });
        let mut records: Vec<Value> = last.collect();
        records.reverse();
        let mut found: Vec<(Value, Vec<String>)> = Vec::new();
        for v in records.into_iter().filter(wanted) {
            let calls = v["refused"].as_array().into_iter().flatten();
            let calls = calls.filter_map(|c| c.as_str().map(str::to_string));
            let calls: Vec<String> = calls.collect();
            let same = |(h, _): &&mut (Value, Vec<String>)| {
                (&h["title"], &h["cannot"]) == (&v["title"], &v["cannot"])
            };
            match found.iter_mut().find(same) {
                Some((_, had)) => add_calls(had, calls, usize::MAX),
                None => found.push((v, calls)),
            }
        }
        found.sort_by_key(|(v, _)| (v["fails"] != true, v["own"] == true));
        found.iter().map(|(v, c)| finding(v, c, off)).collect()
    }

    /// The program that cargo is to start as its wrapper: this one.
    fn this_giong(switch: &Switch) -> Result<PathBuf, Failure> {
        let giong = std::env::current_exe().map(real).map_err(|e| {
            let why = format!("giong does not know its own path: {e}");
            unusable(switch, why, switch.off())
        })?;
        if is_this_giong(&giong) {
            return Ok(giong);
        }
        let why = "the giong that runs was replaced or removed since it started, and \
                   cargo would start another one as its wrapper";
        let fix = "start giong again (giong dev stop, then giong dev, where that runs)";
        Err(unusable(switch, why, fix))
    }

    /// Whether `giong` is the program that runs: an update puts another one
    /// there, or none.
    fn is_this_giong(giong: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let (Ok(runs), Ok(there)) = (fs::metadata("/proc/self/exe"), fs::metadata(giong)) else {
            return false;
        };
        let file = |m: &fs::Metadata| (m.dev(), m.ino());
        // A container's file system may give one file two numbers.
        let look = |m: &fs::Metadata| (m.len(), m.mtime(), m.mtime_nsec());
        file(&runs) == file(&there) || look(&runs) == look(&there)
    }

    /// A line of the wrappers' log, and the calls it is about, as a finding.
    fn finding(v: &Value, what: &[String], off: &str) -> Finding {
        if let Some(why) = v["cannot"].as_str() {
            let title = format!("the build sandbox could not run a part of this build: {why}");
            return Finding::new(Code::BUILD_SANDBOX, Severity::Error, title).fix(format!(
                "giong explain {} has more on it; or {off}",
                Code::BUILD_SANDBOX
            ));
        }
        let krate = v["crate"].as_str().unwrap_or("");
        Finding::new(
            Code::BUILD_REFUSED,
            Severity::Error,
            v["title"].as_str().unwrap_or("").to_string(),
        )
        .detail(as_detail(what))
        .fix(shim::fix(
            krate,
            v["fails"] == true,
            v["own"] == true,
            what,
            off,
        ))
    }

    fn wrap(cmd: &mut Command, l: &Layout) {
        cmd.env(policy::VAR, l.to_json().to_string())
            .env(policy::GIONG, &l.giong)
            .env("RUSTC_WRAPPER", &l.giong)
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
            .env("RUSTDOC", l.run.join(shim::RUSTDOC));
        if let Some(rustc) = &l.compiler {
            cmd.env("RUSTC", rustc);
        }
        // As cargo looks for it, but for its configuration files.
        let users = ["RUSTDOC", "CARGO_BUILD_RUSTDOC"].iter();
        match users.filter_map(std::env::var_os).find(|v| !v.is_empty()) {
            Some(rustdoc) => cmd.env(policy::RUSTDOC, rustdoc),
            None => cmd.env_remove(policy::RUSTDOC),
        };
        // The user's, from the shell or `.env`. They count for giong too, when
        // cargo starts it in a dependency's source.
        let here = std::env::current_dir().unwrap_or_default();
        let dir = here.join(cmd.get_current_dir().unwrap_or(Path::new("")));
        for name in policy::LOADERS {
            let set = cmd.get_envs().find(|(k, _)| *k == name);
            let given = match set {
                Some((_, value)) => value.map(OsStr::to_owned),
                None => std::env::var_os(name),
            };
            match policy::for_loader(name, &given.unwrap_or_default(), &dir, l) {
                Some(value) => cmd.env(name, value),
                None => cmd.env_remove(name),
            };
        }
    }

    #[test]
    fn a_path_for_the_loader_starts_where_cargo_does() {
        let l = Layout {
            target_dir: "/w/target".into(),
            build_dir: "/w/target".into(),
            ..Layout::default()
        };
        let names = ["LD_LIBRARY_PATH", "LD_PRELOAD", "GCONV_PATH", "LOCPATH"];
        let mut cmd = Command::new("cargo");
        cmd.current_dir("/w").envs(names.map(|n| (n, "./x")));
        wrap(&mut cmd, &l);
        for name in names {
            let (_, set) = cmd.get_envs().find(|(k, _)| *k == name).unwrap();
            assert_eq!(set.unwrap(), "/w/./x", "{name}");
        }
    }

    #[test]
    fn another_giong_in_its_place_is_seen() {
        assert!(is_this_giong(&std::env::current_exe().unwrap()));
        assert!(!is_this_giong(Path::new("/bin/sh")));
        assert!(!is_this_giong(Path::new("/usr/bin/giong (deleted)")));
    }

    /// Makes giong's directory in the build directory, and in it the log of
    /// one build ([`Layout::log`]). Others may be at work there: cargo lets one
    /// build wait for another, and is not started yet.
    fn ready(l: &mut Layout) -> std::io::Result<()> {
        use std::os::unix::fs::{symlink, DirBuilderExt};
        if fs::symlink_metadata(&l.run).is_ok_and(|m| !m.is_dir()) {
            fs::remove_file(&l.run)?;
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&l.run)?;
        sweep(&l.run);
        l.log = new_log(&l.run)?;
        let doc = l.run.join(shim::RUSTDOC);
        if fs::read_link(&doc).ok().as_ref() != Some(&l.giong) {
            let _ = fs::remove_file(&doc);
            symlink(&l.giong, &doc)?;
        }
        shim::launch_others(l)
    }

    /// An empty log that no other build has, of this process or another.
    fn new_log(run: &Path) -> std::io::Result<PathBuf> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut new = fs::OpenOptions::new();
        new.append(true).create_new(true).mode(0o600);
        let me = std::process::id();
        let mut n = 0;
        loop {
            let log = run.join(format!("refused-{me}-{n}.jsonl"));
            match new.open(&log) {
                Ok(_) => return Ok(log),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
                Err(e) => return Err(e),
            }
        }
    }

    /// Removes what interrupted builds left in `run`, giong's directory: logs,
    /// and private directories of programs. By their age: whether a process is
    /// there cannot be seen from another container.
    fn sweep(run: &Path) {
        const DAY: Duration = Duration::from_secs(24 * 60 * 60);
        for e in fs::read_dir(run).into_iter().flatten().flatten() {
            let Ok(m) = e.metadata() else { continue };
            let age = m.modified().ok().and_then(|t| t.elapsed().ok());
            if e.file_name() == shim::RUSTDOC || !age.is_some_and(|a| a > DAY) {
                continue;
            }
            let _ = if m.is_dir() {
                kernel::remove_tree(&e.path())
            } else {
                fs::remove_file(e.path())
            };
        }
    }

    /// Two commands can build in one directory at once (`giong check` beside
    /// `giong dev`): neither takes what the other's wrappers wrote down, for
    /// nothing or for its own.
    #[test]
    fn a_build_keeps_what_was_refused_in_it() {
        let dir = std::env::temp_dir().join(format!("giong-cli-logs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let build = || {
            let mut l = Layout {
                run: dir.join("run"),
                build_dir: dir.clone(),
                giong: "/giong".into(),
                ..Layout::default()
            };
            ready(&mut l).unwrap();
            Build {
                layout: Some(l),
                known: None,
            }
        };
        let write = |b: &Build, title: &str| {
            let line = giong_json::json!({"title": title, "refused": ["x"], "fails": true});
            fs::write(&b.layout.as_ref().unwrap().log, format!("{line}\n")).unwrap();
        };
        let titles =
            |b: &Build| -> Vec<String> { b.refused().into_iter().map(|f| f.title).collect() };
        let first = build();
        write(&first, "the first");
        let second = build();
        assert_eq!(
            (titles(&first), titles(&second)),
            (vec!["the first".into()], vec![])
        );
        write(&second, "the second");
        assert_eq!(titles(&first), ["the first"]);
        assert_eq!(titles(&second), ["the second"]);

        // What no build needs is told first, with its fix, however late.
        let small = giong_json::json!({"title": "small", "refused": ["y"], "fails": false});
        let log = |b: &Build| b.layout.as_ref().unwrap().log.clone();
        let late = fs::read_to_string(log(&second)).unwrap();
        fs::write(log(&second), format!("{small}\n{late}")).unwrap();
        assert_eq!(titles(&second), ["the second", "small"]);
        assert_eq!(second.alarms().len(), 1);

        // A run writes down what it was refused as that comes, all of it again
        // each time: the last word holds, also of whether a build needs it.
        let of = |run: &str, title: &str, refused: &[&str], fails: bool| {
            let line = giong_json::json!({"title": title, "crate": "x 1.0.0", "run": run,
                "fails": fails, "refused": refused});
            format!("{line}\n")
        };
        let lines = [
            of("1-1", "a", &["one"], true),
            of("2-1", "b", &["three"], true),
            of("1-1", "a", &["one", "two"], true),
            of("2-1", "b", &["three"], false),
        ];
        fs::write(log(&second), lines.concat()).unwrap();
        let told = second.refused();
        let texts: Vec<String> = told.iter().map(|f| format!("{f:?}")).collect();
        assert_eq!(titles(&second), ["a", "b"]);
        assert_eq!(texts[0].matches("refused: one").count(), 1, "{texts:?}");
        assert!(texts[0].contains("two"), "{texts:?}");
        assert_eq!(second.alarms().len(), 1);

        // One crate whose code ran often is told once, with all that it asked
        // for and what to do about all of it, and one's own crate after others'.
        let line = |title: &str, own: bool, fails: bool, refused: &[String]| {
            let of = giong_json::json!({"title": title, "crate": "x 1.0.0", "own": own,
                "fails": fails, "refused": refused});
            format!("{of}\n")
        };
        let shy = |call: &str| line("shy", false, false, &[call.to_string()]);
        let mut lines = line("own", true, true, &["connecting to 192.0.2.1:5432".into()]);
        lines += &(shy("writing to /var/lib/x") + &shy("opening an IPv4 socket"));
        for run in 0..6 {
            let noise: Vec<String> = (0..40).map(|i| format!("writing to /{run}-{i}")).collect();
            lines += &line("loud", false, true, &noise);
        }
        lines += &line("loud", false, true, &["reading /home/u/.ssh/key".into()]);
        fs::write(log(&second), lines).unwrap();
        assert_eq!(titles(&second), ["loud", "own", "shy"]);
        let [loud, _, shy] = &second.refused()[..] else {
            panic!("three are told")
        };
        assert_eq!(loud.detail.lines().count(), 241);
        assert!(loud.detail.ends_with("refused: reading /home/u/.ssh/key"));
        assert!(shy.fix.contains("has no network"), "{}", shy.fix);

        // A log that is gone is not one with nothing in it.
        fs::remove_file(log(&first)).unwrap();
        let [lost] = &first.refused()[..] else {
            panic!("{:?}", first.refused())
        };
        assert_eq!(lost.code, Code::BUILD_SANDBOX);
        assert!(first.refusal().is_err());

        // What stays is what is in use, and what is no day old.
        let run = dir.join("run");
        let old = SystemTime::now() - Duration::from_secs(25 * 60 * 60);
        for (name, time) in [
            ("p1", Some(old)),
            ("a-0123456789abcdef", Some(old)),
            ("p256", None),
        ] {
            fs::create_dir_all(run.join(name).join("tmp")).unwrap();
            if let Some(t) = time {
                let d = fs::File::open(run.join(name)).unwrap();
                d.set_modified(t).unwrap();
            }
        }
        let left = fs::File::create(run.join("refused-1-0.jsonl")).unwrap();
        left.set_modified(old).unwrap();
        drop(first);
        let third = build();
        let mut names: Vec<_> = fs::read_dir(&run)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        names.sort();
        let mut want = vec![
            run.join("p256"),
            run.join("rustdoc"),
            log(&second),
            log(&third),
        ];
        want.sort();
        assert_eq!(names, want);
        drop((second, third));
        assert_eq!(fs::read_dir(&run).unwrap().count(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Runs `cmd` to its end, or until `until`: then it is stopped, and there
    /// is no output. Each line of its standard error goes to `show` as it
    /// comes.
    fn output(
        cmd: &mut Command,
        until: Option<Instant>,
        show: &mut dyn FnMut(&str),
    ) -> Result<Option<Output>, Failure> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(cargo_missing)?;
        let (said, says) = std::sync::mpsc::channel();
        // Nobody listens any more when the command was given up.
        let (mut out, err, tell) = (child.stdout.take(), child.stderr.take(), said.clone());
        std::thread::spawn(move || {
            let mut some = [0; 64 << 10];
            loop {
                let read = out.as_mut().map_or(Ok(0), |o| o.read(&mut some));
                match read {
                    Ok(0) => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    read => {
                        let last = read.is_err();
                        let _ = tell.send(read.map(|n| (true, some[..n].to_vec())));
                        if last {
                            break;
                        }
                    }
                }
            }
        });
        std::thread::spawn(move || {
            for line in err.into_iter().flat_map(crate::build::lossy_lines) {
                let _ = said.send(Ok((false, line.into_bytes())));
            }
        });
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut ended = None;
        loop {
            let left = until.map(|t| t.saturating_duration_since(Instant::now()));
            match says.recv_timeout(next_look(ended.map(|(at, _)| at), until)) {
                Ok(some) => match some.map_err(cargo_missing)? {
                    (true, some) => stdout.extend(some),
                    (false, line) => {
                        show(&String::from_utf8_lossy(&line));
                        stderr.extend(line);
                        stderr.push(b'\n');
                    }
                },
                Err(RecvTimeoutError::Disconnected) if ended.is_some() || until.is_none() => break,
                // It has closed its output, and has to end by then all the same.
                Err(RecvTimeoutError::Disconnected) => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            match ended {
                // What it wrote is here by now. Something that it started and
                // left behind has its output open.
                Some((at, _)) if Instant::now() - at >= LEFT_OPEN => break,
                Some(_) => {}
                None => {
                    if let Some(status) = child.try_wait().map_err(cargo_missing)? {
                        ended = Some((Instant::now(), status));
                    } else if left.is_some_and(|left| left.is_zero()) {
                        super::kernel::end_tree(child.id());
                        let _ = child.wait();
                        return Ok(None);
                    }
                }
            }
        }
        let status = match ended {
            Some((_, status)) => status,
            None => child.wait().map_err(cargo_missing)?,
        };
        Ok(Some(Output {
            status,
            stdout,
            stderr,
        }))
    }

    #[test]
    fn a_command_is_given_up_when_its_time_is_over() {
        let sh = |script: &str, time: Option<u64>| {
            let until = time.map(|ms| Instant::now() + Duration::from_millis(ms));
            let mut cmd = Command::new("sh");
            output(cmd.args(["-c", script]), until, &mut |_| {}).unwrap()
        };
        // With more in each pipe than it holds.
        let both = "head -c 200000 /dev/zero >&2; head -c 200000 /dev/zero; exit 3";
        for time in [None, Some(60_000)] {
            let out = sh(both, time).unwrap();
            assert_eq!((out.status.code(), out.stdout.len()), (Some(3), 200_000));
            assert_eq!(out.stderr.len(), 200_001);
        }
        // Also when somebody else holds the pipes, and that one ends as well.
        let began = Instant::now();
        // No other run of these tests has this number.
        let time = format!("20.{}", std::process::id());
        assert!(sh(&format!("(sleep {time}; :) & sleep 20"), Some(300)).is_none());
        assert!(began.elapsed() < Duration::from_secs(10));
        // One that was killed is there until it has had a processor once more.
        let its = format!("sleep\0{time}\0").into_bytes();
        let runs = || {
            let all = fs::read_dir("/proc").unwrap().flatten();
            let mut lines = all.filter_map(|p| fs::read(p.path().join("cmdline")).ok());
            lines.any(|l| l == its)
        };
        while runs() {
            assert!(began.elapsed() < Duration::from_secs(12), "it goes on");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(sh("exec >&- 2>&-; sleep 20", Some(300)).is_none());
        // But one that has ended was not given up, whoever has its pipes.
        for time in [None, Some(60_000)] {
            let out = sh("sleep 20 & echo out; echo err >&2; exit 3", time).unwrap();
            assert_eq!(out.status.code(), Some(3));
            assert_eq!((&*out.stdout, &*out.stderr), (&b"out\n"[..], &b"err\n"[..]));
        }
        assert!(began.elapsed() < Duration::from_secs(18));
    }

    /// `cargo metadata` for the project in `dir`.
    fn asks_cargo(dir: &Path, subcommand: &str, args: &[String], giong: &Path) -> Command {
        let mut cmd = cargo();
        cmd.args(["metadata", "--format-version", "1"])
            .args(about_the_project(args))
            .current_dir(dir);
        // What the compiler says of itself cargo keeps in the target directory,
        // for one wrapper only: this one would throw away what the build's
        // cargo keeps there, and that one this one's, every time. So it has
        // the same wrapper, which only passes the questions on. clippy adds a
        // wrapper of its own: then nothing is kept.
        cmd.env("RUSTC_WRAPPER", giong)
            .env(shim::ASKS, "1")
            .env_remove("CARGO_BUILD_RUSTC_WRAPPER");
        if subcommand == "clippy" {
            cmd.env("CARGO_CACHE_RUSTC_INFO", "0");
        }
        // `cargo metadata` has no such flag.
        if let Some(t) = cargo_flag(args, "--target-dir") {
            cmd.env("CARGO_TARGET_DIR", dir.join(t));
        }
        #[cfg(test)]
        crate::cmd::test::without_outer_build(&mut cmd);
        cmd
    }

    /// What cargo `said` of the project in `dir` ([`asks_cargo`]).
    fn look(
        dir: &Path,
        args: &[String],
        said: &[u8],
        giong: PathBuf,
        switch: &Switch,
    ) -> Result<(Layout, Known), Failure> {
        let meta = giong_json::parse_bytes(said).map_err(|e| {
            Failure::new(
                Code::CARGO_FAILED,
                format!("cargo metadata printed something that is not JSON: {e}"),
                "update cargo: rustup update stable",
            )
        })?;
        // `--config` takes a file as well as a setting, and there are others.
        let given = about_the_project(args)
            .iter()
            .map(|a| dir.join(a))
            .filter(|f| f.is_file())
            .collect();
        let layout = layout(&meta, dir, args, given, giong, switch)?;
        let known = Known::of(&meta, &layout.target_dir);
        Ok((layout, known))
    }

    fn var(name: &str) -> Option<PathBuf> {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }

    /// The directory whose contents are hidden.
    fn home() -> Result<PathBuf, &'static str> {
        var("HOME")
            .map(real)
            .ok_or("HOME is not set, so it does not know what to hide")
    }

    /// Fails when the home directory is in `dir`, a directory that a build
    /// may read: the project's, or one of vendored crates.
    fn holds_home(dir: &Path, home: &Path) -> Result<(), String> {
        if !home.starts_with(dir) {
            return Ok(());
        }
        Err(format!(
            "{} holds your home directory, so it cannot let the one be read and hide the other",
            dir.display()
        ))
    }

    #[test]
    fn a_build_reads_no_directory_that_the_home_is_in() {
        let home = Path::new("/home/u");
        for dir in ["/", "/home", "/home/u"] {
            assert!(holds_home(Path::new(dir), home).is_err(), "{dir}");
        }
        for dir in ["/home/u/app", "/home/uu", "/srv/vendor"] {
            assert_eq!(holds_home(Path::new(dir), home), Ok(()), "{dir}");
        }
    }

    /// Why no build at all can be in the sandbox on this machine.
    fn available() -> Result<(), String> {
        kernel::available().map_err(|why| format!("it needs Landlock and seccomp, and {why}"))
    }

    /// Why a build of the project in `dir` (or of any, without one) cannot
    /// be in the sandbox here: what [`Build::prepare`] asks, without cargo.
    pub fn works(dir: Option<&Path>) -> Result<(), String> {
        available()?;
        let home = home()?;
        dir.map_or(Ok(()), |d| holds_home(&real(d), &home))
    }

    /// The name of the library that cargo makes of a target.
    fn library(target: &str) -> String {
        target.replace('-', "_")
    }

    fn cargo_home(home: &Path) -> PathBuf {
        real(var("CARGO_HOME").unwrap_or_else(|| home.join(".cargo")))
    }

    /// The file of cargo's settings, for a cargo in `dir` with `args`, that has
    /// something at `path`.
    pub fn settings_with(dir: &Path, args: &[String], path: &[&str]) -> Option<PathBuf> {
        let settings = Settings::of(dir, args, &cargo_home(&home().ok()?));
        settings.file_with(path).map(Path::to_path_buf)
    }

    /// Of a build in `dir` with `args`. `given` are files that its cargo is
    /// told to read.
    fn layout(
        meta: &Value,
        dir: &Path,
        args: &[String],
        given: Vec<PathBuf>,
        giong: PathBuf,
        switch: &Switch,
    ) -> Result<Layout, Failure> {
        let home = home().map_err(|why| {
            let fix = format!("set HOME to your home directory, or {}", switch.off());
            unusable(switch, why, fix)
        })?;
        let cargo_home = cargo_home(&home);
        let rustup_home = real(var("RUSTUP_HOME").unwrap_or_else(|| home.join(".rustup")));
        let path = |k: &str| meta[k].as_str().map(PathBuf::from);
        let root = real(path("workspace_root").unwrap_or_default());
        let target_dir = path("target_directory").unwrap_or_else(|| root.join("target"));
        let build_dir = path("build_directory").unwrap_or_else(|| target_dir.clone());
        for d in [&target_dir, &build_dir] {
            as_cargo_makes(d).map_err(|e| {
                unusable(
                    switch,
                    format!("{} cannot be made: {e}", d.display()),
                    "check that the target directory can be written",
                )
            })?;
        }
        let (target_dir, build_dir) = (real(target_dir), real(build_dir));

        let mut packages = Vec::new();
        let (mut vendor, mut local_ways) = (Vec::new(), Vec::new());
        let (mut local_names, mut others) = (Vec::new(), Vec::new());
        let (mut foreign_macros, mut elsewhere) = (Vec::new(), Vec::new());
        for p in meta["packages"].as_array().into_iter().flatten() {
            let Some(way) = p["manifest_path"]
                .as_str()
                .and_then(|m| Path::new(m).parent())
            else {
                continue;
            };
            let dir = real(way);
            let name = p["name"].as_str().unwrap_or("").to_string();
            if p["source"].is_null() {
                local_names.push(name);
                if way != dir {
                    local_ways.push(policy::plain(way));
                }
                packages.push(dir);
                continue;
            }
            others.push(name);
            let targets = p["targets"].as_array().into_iter().flatten();
            let macros = targets.filter(|t| t["kind"][0] == "proc-macro");
            foreign_macros.extend(macros.filter_map(|t| t["name"].as_str().map(library)));
            if !dir.starts_with(&cargo_home) {
                elsewhere.push((p, way, dir));
            }
        }
        // Every crate reads all of them.
        for d in [&target_dir, &build_dir] {
            let whole = [&root, &home, &cargo_home];
            if let Some(inside) = whole.into_iter().find(|w| w.starts_with(d)) {
                let why = format!(
                    "the target directory, {}, holds more than what a build makes: {}",
                    d.display(),
                    inside.display()
                );
                let fix = "give the build a target directory of its own";
                return Err(unusable(switch, why, format!("{fix}, or {}", switch.off())));
            }
        }
        local_names.retain(|n| !others.contains(n));
        // Only these can be taken for the user's.
        foreign_macros.retain(|m| local_names.iter().any(|n| library(n) == *m));
        // The project is the repository that it is a part of: a crate in it
        // includes the README or builds from the `.proto` files beside it.
        // So is a path dependency's: its files name others too.
        let whole = repository_of(&root, &home).unwrap_or_else(|| root.clone());
        let beside = packages.iter().filter(|p| !p.starts_with(&whole));
        let mut local = trees_of(&beside.collect::<Vec<_>>(), &home);
        local.push(whole.clone());
        let (mut cargo_reads, mut cargo_lists) = (Vec::new(), Vec::new());
        cargo_reads.extend(files_of_git(dir, &home, var("XDG_CONFIG_HOME")));
        let mut outside = vec![cargo_home.join("config.toml"), cargo_home.join("config")];
        for l in &local {
            for above in l.ancestors().skip(1) {
                cargo_reads.push(above.join("Cargo.toml"));
                // One above a path dependency's directory may have come with
                // it, and lead anywhere.
                let given = |f: &PathBuf| root.starts_with(above) || real(f) == *f;
                let settings = [".cargo/config.toml", ".cargo/config"].map(|f| above.join(f));
                outside.extend(settings.into_iter().filter(given));
            }
            let git = git_dirs(l, *l == whole);
            // cargo goes through the tree from the top, and by these files.
            if let Some(tree) = git.first().and_then(|g| g.parent()) {
                for dir in l.ancestors().skip(1).take_while(|d| d.starts_with(tree)) {
                    let is_file = |f: &PathBuf| fs::symlink_metadata(f).is_ok_and(|m| m.is_file());
                    let files = [".gitignore", ".gitattributes"].map(|f| dir.join(f));
                    cargo_reads.extend(files.into_iter().filter(is_file));
                    cargo_lists.push(dir.to_path_buf());
                }
            }
            cargo_reads.extend(git);
        }
        let settings = Settings::of(dir, args, &cargo_home);
        // cargo may have left out some of these: the ones for a platform that
        // it was not asked about.
        let vendored = settings.sources("directory");
        let vendored = vendored.into_iter().filter(|d| d.is_dir());
        vendor.extend(vendored.map(real));
        // A crate there may be a link to where it is.
        let is_vendored = |way: &Path, dir: &Path, vendor: &[PathBuf]| {
            let beside = way.parent().map(real);
            let at = [Some(dir.to_path_buf()), beside];
            let mut at = at.iter().flatten();
            at.any(|at| vendor.iter().any(|v| at.starts_with(v)))
        };
        for (p, way, dir) in elsewhere {
            if !is_vendored(way, &dir, &vendor) {
                let text = |k: &str| p[k].as_str().unwrap_or("");
                let why = format!(
                    "a crate that cargo downloaded names another by a path out of its own \
                     directory: {} in {} ({})",
                    text("name"),
                    dir.display(),
                    text("source"),
                );
                let fix = "leave that crate out (cargo tree -i shows what needs it)";
                return Err(unusable(switch, why, format!("{fix}, or {}", switch.off())));
            }
            vendor.push(dir);
        }
        for v in [&mut packages, &mut vendor, &mut local] {
            v.sort();
            v.dedup();
        }
        for v in [&mut vendor, &mut local] {
            let all = v.clone();
            v.retain(|v| !all.iter().any(|a| v != a && v.starts_with(a)));
        }
        for l in local.iter().chain(&vendor) {
            holds_home(l, &home).map_err(|why| {
                let fix = "move the project, or its vendored crates, into a directory of their own";
                unusable(switch, why, format!("{fix}, or {}", switch.off()))
            })?;
        }
        // Every crate may read all of it.
        if let Some(v) = vendor.iter().find(|v| root.starts_with(v)) {
            let why = format!(
                "the project is among its vendored crates, in {}",
                v.display()
            );
            let fix = "move them into a directory of their own";
            return Err(unusable(switch, why, format!("{fix}, or {}", switch.off())));
        }
        let roots = [root.clone()];
        let shut_in = |l: &PathBuf| shut_in_at_most(l, &roots, &packages, policy::LOOKED_AT);
        let secrets = local.iter().flat_map(shut_in).collect();
        let secrets = with_what_links_lead_to(secrets, &local);
        let mut reads = kept_by_git(&secrets, &local);
        let kept: HashSet<&PathBuf> = reads.iter().collect();
        let shut = secrets.iter().filter(|s| !kept.contains(s)).map(|p| {
            match p.ancestors().find(|a| a.to_str().is_some()) {
                // A path that cannot be passed on. The directory above the first
                // such name is then gone through as one with a secret in it, and
                // that name left out.
                Some(above) if above != p => above.join(".env"),
                _ => p.clone(),
            }
        });
        let mut shut: Vec<PathBuf> = shut.collect();
        shut.sort();
        shut.dedup();
        // Their build scripts ask git for a version, also in a worktree or a
        // submodule.
        for l in local.iter().filter(|l| l.join(".git").exists()) {
            let git = git_dirs(l, false).into_iter();
            reads.extend(git.filter(|d| !d.starts_with(l)));
        }
        let mut toolchains: Vec<PathBuf> = fs::read_dir(rustup_home.join("toolchains"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| real(e.path()))
            .filter(|p| !p.starts_with(&rustup_home))
            .collect();
        toolchains.extend(tools_of_path(dir));
        let own = own_toolchain(dir);
        let around_toolchain = own.as_ref().and_then(|t| Some(real(t.parent()?)));
        let holds = |d: &&PathBuf| local.iter().chain([&home]).any(|p| p.starts_with(d));
        let compiler = around_toolchain.as_ref().filter(holds).and(own.as_ref());
        let compiler = compiler
            .map(|t| real(t.clone()).join("bin/rustc"))
            .filter(|_| !settings.name_a_compiler());
        let tools = tools_named(&settings, own);
        let written = |t: &PathBuf| t.starts_with(&target_dir) || t.starts_with(&build_dir);
        toolchains.extend(tools.into_iter().filter(|t| !written(t)));
        // Every compiler reads the one that describes its platform.
        let platforms = settings.platforms(args).into_iter().map(PathBuf::from);
        toolchains.extend(platforms.filter(|p| p.is_file()));

        // A manifest that is a link: what it leads to may be anywhere. cargo has
        // read it by now. Of lock files it reads only the workspace's.
        let manifests = packages.iter().chain([&root]).map(|p| p.join("Cargo.toml"));
        for f in manifests.chain([root.join("Cargo.lock")]) {
            if fs::symlink_metadata(&f).is_ok_and(|m| m.is_symlink()) {
                reads.push(real(f));
            }
        }

        // A cargo that a build script of the project starts, or a macro that it
        // uses (sqlx's), ends when it may not read one of them.
        let own = || settings.files().map(Path::to_path_buf);
        let harmless =
            |f: &PathBuf| fs::read_to_string(f).is_ok_and(|text| !secrets::holds_a_secret(&text));
        let lockfile = settings.lockfile();
        let all = outside.into_iter().chain(own()).chain(lockfile.clone());
        reads.extend(all.filter(harmless));
        reads.sort();
        reads.dedup();
        // Path dependencies that no feature switches on, and patches that
        // nothing uses: `cargo metadata` leaves them out, and a cargo that
        // builds ends when it cannot read their manifests.
        let from = packages.iter().cloned().chain([root.clone()]);
        let left_out: HashSet<PathBuf> = declared_packages(from.chain(settings.paths()))
            .into_iter()
            .flat_map(|named| {
                let above = named.ancestors().map(Path::to_path_buf);
                above.chain(workspace_named(&named)).collect::<Vec<_>>()
            })
            .collect();
        // Those in the project may be read with it. A workspace has hundreds,
        // and a variable has to hold this list.
        cargo_reads.extend(left_out.iter().map(|d| d.join("Cargo.toml")).filter(|m| {
            let to = real(m);
            !local.iter().any(|l| to.starts_with(l)) || shut.iter().any(|s| to.starts_with(s))
        }));
        cargo_reads.extend(own().chain(lockfile));
        cargo_reads.extend(settings.sources("local-registry").into_iter().map(real));
        cargo_reads.extend(given);
        // A manifest that came with a checkout may be a link to any file.
        let a_manifest = |p: &PathBuf| {
            let named = Some(OsStr::new("Cargo.toml"));
            let of_the_project = p.parent().is_some_and(|d| root.starts_with(d));
            p.file_name() != named || of_the_project || real(p).file_name() == named
        };
        cargo_reads.retain(|p| p.exists() && a_manifest(p));
        cargo_reads.sort();
        cargo_reads.dedup();

        let pipes = kernel::strange_pipes(&shim::jobserver()).map_err(|e| {
            let why = format!("giong's own open files cannot be listed: {e}");
            unusable(switch, why, switch.off())
        })?;
        let l = Layout {
            home,
            cargo_home,
            rustup_home,
            toolchains,
            around_toolchain,
            compiler,
            local,
            local_ways,
            local_names,
            foreign_macros,
            shut,
            reads,
            vendor,
            cargo_reads,
            cargo_lists,
            dotenv: Vec::new(),
            env: settings.env(),
            set: Vec::new(),
            pipes,
            target_dir,
            run: build_dir.join("giong-sandbox"),
            // Each build has its own ([`ready`]).
            log: PathBuf::new(),
            build_dir,
            giong,
            off: switch.off(),
        };
        // It travels as JSON in a variable.
        let text = l.to_json().to_string();
        if Layout::from_json(&text).as_ref() != Some(&l) {
            let why = "a path of the project or of the toolchain is not UTF-8, which it cannot \
                       pass on";
            return Err(unusable(switch, why, switch.off()));
        }
        if text.len() > LONGEST {
            let why = format!(
                "the project has more files with secrets, or parts, than it can pass on by name: \
                 {} `.env` files and the like, {} other paths",
                l.shut.len(),
                l.reads.len() + l.cargo_reads.len() + l.local.len()
            );
            return Err(unusable(switch, why, switch.off()));
        }
        Ok(l)
    }

    /// The longest text of a [`Layout`]: the kernel gives a variable 128 KB with
    /// its name, and what is found out later ([`Layout::dotenv`]) goes in too.
    const LONGEST: usize = 120_000;

    /// What of the tree at `tree` nobody may read: the secrets in it. What it is
    /// there for, the workspaces at `roots` and the `packages`, is looked
    /// through whole: any crate can come with more files than a limit has room
    /// for. Where there are more than `left` names beside those, the
    /// directories beside them are closed. Nothing is open that was not looked
    /// at.
    fn shut_in_at_most(
        tree: &Path,
        roots: &[PathBuf],
        packages: &[PathBuf],
        mut left: usize,
    ) -> Vec<PathBuf> {
        let open = roots.iter().chain(packages).map(|p| &**p);
        let open: BTreeSet<&Path> = open.filter(|p| p.starts_with(tree)).collect();
        let is_in_one = |d: &Path| d.ancestors().any(|a| open.contains(a));
        let first = |p: &&Path| !p.parent().is_some_and(is_in_one);
        let parts: BTreeSet<&Path> = open.iter().copied().filter(first).collect();
        let (none, mut no_end) = (BTreeSet::new(), usize::MAX);
        let mut in_part = |p: &&Path| policy::secrets_in(p, &none, &mut no_end).0;
        let mut shut: Vec<PathBuf> = parts.iter().flat_map(&mut in_part).collect();
        let (beside, all) = policy::secrets_in(tree, &parts, &mut left);
        if all {
            shut.extend(beside);
            return shut;
        }
        let around = |p: &&Path| {
            p.ancestors()
                .skip(1)
                .map(Path::to_path_buf)
                .collect::<Vec<_>>()
        };
        let above: BTreeSet<PathBuf> = parts.iter().flat_map(around).collect();
        let above = || above.iter().filter(|d| d.starts_with(tree));
        for e in above().flat_map(fs::read_dir).flatten().flatten() {
            let (name, path) = (e.file_name(), e.path());
            let beside = name != ".git"
                && e.file_type().is_ok_and(|t| t.is_dir())
                && !parts.contains(&*path)
                && !above().any(|d| *d == path);
            if beside || policy::holds_secrets(&name) {
                shut.push(path);
            }
        }
        shut
    }

    /// What cargo says nothing of, or not of a crate for a platform that it was
    /// not asked about, is in its settings.
    #[test]
    fn a_layout_has_what_only_the_settings_name() {
        let dir = std::env::temp_dir().join(format!("giong-layout-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dir = real(dir);
        let write = |file: &str, text: &str| {
            let file = dir.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        write("app/Cargo.toml", "[package]\nname = \"app\"\n");
        write("app/vendor/arm/build.rs", "");
        write("locks/Cargo.lock", "");
        write("boards/one.json", "{}");
        write("registry/index/config.json", "");
        write(
            "app/.cargo/config.toml",
            "[source]\ncrates-io.replace-with = \"v\"\nv = { directory = \"vendor\" }\n\
             w = { local-registry = \"../registry\" }\nx.replace-with = \"w\"\n\
             [resolver]\nlockfile-path = \"../locks/Cargo.lock\"\n",
        );
        let app = dir.join("app");
        let meta = giong_json::json!({
            "workspace_root": app.to_str().unwrap(),
            "packages": [{"name": "app", "manifest_path": app.join("Cargo.toml").to_str().unwrap()}],
        });
        let args = ["--target", "../boards/one.json"].map(String::from);
        let switch = Switch::off_for_test();
        let l = layout(&meta, &app, &args, Vec::new(), "/giong".into(), &switch);
        let l = l.unwrap_or_else(|f| panic!("{}", f.what));
        fs::remove_dir_all(&dir).unwrap();
        let arm = app.join("vendor/arm");
        assert!(!l.is_local(&arm, &arm), "{:?}", l.vendor);
        assert!(l.is_local(&app, &app));
        assert!(l.toolchains.contains(&dir.join("boards/one.json")));
        for f in ["locks/Cargo.lock", "app/.cargo/config.toml", "registry"] {
            assert!(
                l.cargo_reads.contains(&dir.join(f)),
                "{f}: {:?}",
                l.cargo_reads
            );
        }
    }

    /// A project is the repository that it is in, and what its settings name:
    /// a crate in `repo/rust` builds from the files in `repo/proto`.
    #[test]
    fn a_layout_has_the_whole_repository() {
        let dir = std::env::temp_dir().join(format!("giong-whole-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dir = real(dir);
        let write = |file: &str, text: &str| {
            let file = dir.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        for f in ["HEAD", "objects/x", "refs/x"] {
            write(&format!("repo/.git/{f}"), "");
        }
        write("repo/rust/app/Cargo.toml", "[package]\nname = \"app\"\n");
        write("repo/rust/Cargo.toml", "[workspace]\nmembers = [\"app\"]\n");
        write("repo/.gitignore", "target\n");
        write("repo/proto/a.proto", "");
        write("repo/web/src/a.ts", "");
        write("repo/web/.env", "");
        write("repo/web/deep/down/.env.local", "");
        // Links: to a secret by another name, and to what shows one.
        write("repo/web/conf/production", "");
        write("repo/web/.env.example", "");
        for (link, to) in [
            (".env.production", "conf/production"),
            (".env.test", ".env.example"),
            (".env.dir", "src"),
            (".env.tools", "../../tools/other"),
        ] {
            std::os::unix::fs::symlink(to, dir.join("repo/web").join(link)).unwrap();
        }
        // A secret whose path cannot be passed on.
        let odd = std::os::unix::ffi::OsStrExt::from_bytes(b"repo/docs/caf\xe9/in");
        let odd = dir.join::<&OsStr>(odd);
        fs::create_dir_all(&odd).unwrap();
        fs::write(odd.join(".env"), "").unwrap();
        write("repo/docs/a.md", "");
        write("beside/Cargo.toml", "[package]\nname = \"beside\"\n");
        for f in [
            "own/bin/rustc",
            "own/lib/rustlib/x",
            "tools/ld",
            "tools/other",
        ] {
            write(f, "");
        }
        write(
            "repo/.cargo/config.toml",
            "[target.x86_64-unknown-linux-gnu]\nlinker = \"../tools/ld\"\n\
             [target.x86_64-unknown-linux-musl]\nlinker = \"../tools/none\"\n\
             [env]\nZ_NAME = \"1\"\n",
        );
        write(
            "repo/rust-toolchain.toml",
            "[toolchain]\npath = \"../own\"\n",
        );
        let of = |target: &str| {
            let app = dir.join("repo/rust/app");
            let manifest = app.join("Cargo.toml").display().to_string();
            let meta = giong_json::json!({
                "workspace_root": dir.join("repo/rust").to_str().unwrap(),
                "target_directory": dir.join(target).to_str().unwrap(),
                "packages": [{"name": "app", "manifest_path": manifest.as_str()}],
            });
            let switch = Switch::off_for_test();
            layout(&meta, &app, &[], Vec::new(), "/giong".into(), &switch)
                .map_err(|f| format!("{}\n{}", f.what, f.fix))
        };
        let whole = of("repo/rust/target");
        let rules = policy::project(whole.as_ref().unwrap());
        let around = ["repo/rust", "repo", ""].map(|t| of(t).unwrap_err());
        // As many files as there may be beside a secret.
        let long = "x".repeat(200);
        for i in 0..LONGEST / 200 {
            write(&format!("repo/web/{long}{i}"), "");
        }
        let beside = policy::project(&of("repo/rust/target").unwrap());
        for i in 0..LONGEST / 200 {
            write(&format!("repo/web/of/{long}{i}/.env"), "");
        }
        let many = of("repo/rust/target").unwrap_err();
        fs::remove_dir_all(&dir).unwrap();

        let l = whole.unwrap();
        let at = |p: &str| dir.join(p);
        assert_eq!(l.local, [at("repo")]);
        let read = |p: &str| {
            let (p, may) = (at(p), kernel::Access::Read);
            rules.iter().any(|(r, a)| *a == may && p.starts_with(r))
        };
        let of_odd = rules.iter().filter(|(p, _)| p.to_str().is_none());
        assert_eq!(of_odd.count(), 0, "{rules:?}");
        for p in [
            "repo/proto/a.proto",
            "repo/rust/app/x",
            "repo/web/src/a.ts",
            "repo/web/.env.example",
            "repo/docs/a.md",
            "repo/.git",
        ] {
            assert!(read(p), "{p}: {rules:?}");
        }
        for p in [
            "repo/web/.env",
            "repo/web/deep/down/.env.local",
            "repo/web/conf/production",
            "repo/docs",
            "beside/Cargo.toml",
            "tools",
        ] {
            assert!(!read(p), "{p}: {rules:?}");
        }
        assert_eq!(beside.len(), rules.len() + LONGEST / 200);
        // cargo goes from the top of the repository to the crate.
        assert!(
            l.cargo_reads.contains(&at("repo/.git")),
            "{:?}",
            l.cargo_reads
        );
        // The compilers and linkers that the project names are its tools.
        if std::env::var_os("RUSTUP_TOOLCHAIN").is_none() {
            for p in ["own", "own/bin/rustc"] {
                assert!(l.toolchains.contains(&at(p)), "{p}: {:?}", l.toolchains);
            }
            // rustup's proxies list the directory around it, and that one has
            // the project in it: only cargo's may.
            assert_eq!(l.around_toolchain, Some(dir.clone()));
            assert_eq!(l.compiler, Some(at("own/bin/rustc")));
            let lists = |rules: policy::Rules| rules.contains(&(dir.clone(), kernel::Access::List));
            assert!(lists(policy::outer(&l)) && !lists(policy::inner(&l, true, &[], &[])));
        }
        assert!(l.toolchains.contains(&at("tools/ld")), "{:?}", l.toolchains);
        for p in ["tools/none", "tools", "tools/other"] {
            assert!(!l.toolchains.contains(&at(p)), "{p}: {:?}", l.toolchains);
        }
        assert!(l.env.contains(&"Z_NAME".to_string()), "{:?}", l.env);
        for said in around {
            assert!(
                said.contains("holds more than what a build makes"),
                "{said}"
            );
            assert!(said.contains("a target directory of its own"), "{said}");
        }
        let what = format!(" {} `.env` files and the like", LONGEST / 200 + 8);
        assert!(many.contains(&what), "{many}");
    }

    /// Where a repository has too much in it to look for secrets, only what a
    /// package has is open: the rest is closed as a whole.
    #[test]
    fn a_repository_too_large_to_look_through_is_closed() {
        let dir = std::env::temp_dir().join(format!("giong-large-{}", std::process::id()));
        for f in [
            "web/a",
            ".git/HEAD",
            "rust/app/src/a",
            "rust/app/.env",
            "rust/other/a",
            "rust/.env",
            "rust/deep/down/.env",
            "far/proto/a",
            "far/two/part/a",
            "far/two/part/deep/.env",
            "deep/ws/a",
            "deep/beside/a",
            "deep/.env",
            "libs/one/a",
            "libs/two/.env",
        ] {
            let f = dir.join(f);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, "").unwrap();
        }
        let shut = |left: usize| {
            let packages = ["rust/app", "far/two/part", "libs/one"].map(|p| dir.join(p));
            let other = dir.with_file_name("other");
            let roots = ["rust", "far", "far/two", "deep/ws"].map(|p| dir.join(p));
            let roots: Vec<PathBuf> = roots.into_iter().chain([other]).collect();
            let mut shut = shut_in_at_most(&dir, &roots, &packages, left);
            shut.sort();
            let shut = shut.iter().map(|p| p.strip_prefix(&dir).unwrap());
            shut.map(|p| p.display().to_string()).collect::<Vec<_>>()
        };
        let (all, few, none) = (shut(100), shut(3), shut(0));
        fs::remove_dir_all(&dir).unwrap();
        let secrets = [
            "deep/.env",
            "far/two/part/deep/.env",
            "libs/two/.env",
            "rust/.env",
            "rust/app/.env",
            "rust/deep/down/.env",
        ];
        assert_eq!(all, secrets);
        let mut want = secrets
            .map(|s| s.replace("libs/two/.env", "libs/two"))
            .to_vec();
        want.extend(["deep/beside", "web"].map(String::from));
        want.sort();
        assert_eq!(few, want);
        assert_eq!(none, want);
    }

    /// There cargo gets the manifests that no feature needs all the same, and
    /// the build scripts of a part of another repository get what git keeps of
    /// that.
    #[test]
    fn what_cargo_and_git_need_is_there_in_a_large_repository() {
        let dir = std::env::temp_dir().join(format!("giong-many-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dir = real(dir);
        let write = |file: &str, text: &str| {
            let file = dir.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        for at in ["repo/.git", "other/.git", "other/.git/modules/part"] {
            for f in ["HEAD", "objects/x", "refs/x"] {
                write(&format!("{at}/{f}"), "");
            }
        }
        write("other/part/.git", "gitdir: ../.git/modules/part\n");
        let config = "[core]\n\tworktree = ../../../part\n";
        write("other/.git/modules/part/config", config);
        write("other/part/Cargo.toml", "[package]\nname = \"part\"\n");
        write(
            "repo/rust/Cargo.toml",
            "[package]\nname = \"app\"\n[dependencies]\npart = { path = \"../../other/part\" }\n\
             none = { path = \"../libs/none\", optional = true }\n",
        );
        write("repo/libs/none/Cargo.toml", "[package]\nname = \"none\"\n");
        write("repo/rust/deep/down/.env", "");
        for i in 0..=policy::LOOKED_AT {
            if i % 1000 == 0 {
                fs::create_dir_all(dir.join(format!("repo/data/{}", i / 1000))).unwrap();
            }
            fs::write(dir.join(format!("repo/data/{}/{i}", i / 1000)), "").unwrap();
        }
        let package = |name: &str, at: &str| {
            let manifest = dir.join(at).join("Cargo.toml");
            giong_json::json!({"name": name, "manifest_path": manifest.to_str().unwrap()})
        };
        let app = dir.join("repo/rust");
        let meta = giong_json::json!({
            "workspace_root": app.to_str().unwrap(),
            "packages": [package("app", "repo/rust"), package("part", "other/part")],
        });
        let switch = Switch::off_for_test();
        let l = layout(&meta, &app, &[], Vec::new(), "/giong".into(), &switch);
        let l = l.unwrap_or_else(|f| panic!("{}", f.what));
        fs::remove_dir_all(&dir).unwrap();
        let at = |p: &str| dir.join(p);
        let shut = ["repo/data", "repo/libs", "repo/rust/deep/down/.env"];
        assert_eq!(l.shut, shut.map(at));
        let manifest = at("repo/libs/none/Cargo.toml");
        assert!(l.cargo_reads.contains(&manifest), "{:?}", l.cargo_reads);
        let part = at("other/.git/modules/part");
        assert!(l.reads.contains(&part), "{:?}", l.reads);
        assert!(!l.reads.contains(&at("other/.git")), "{:?}", l.reads);
    }

    /// A package with more files than giong looks at does not use up what it
    /// looks at beside the packages: a link there says what is a secret in here.
    #[test]
    fn a_large_package_leaves_the_rest_to_be_looked_at() {
        let dir = std::env::temp_dir().join(format!("giong-room-{}", std::process::id()));
        let packages = ["app", "large"].map(|p| dir.join(p));
        for d in [&packages[0], &packages[1], &dir.join("deploy/prod")] {
            fs::create_dir_all(d).unwrap();
        }
        for i in 0..=policy::LOOKED_AT {
            fs::write(packages[1].join(i.to_string()), "").unwrap();
        }
        let secrets = ["deploy/prod/.env", "large/.env"].map(|f| dir.join(f));
        for f in &secrets {
            fs::write(f, "").unwrap();
        }
        let mut shut = shut_in_at_most(&dir, &packages[..1], &packages, policy::LOOKED_AT);
        shut.sort();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(shut, secrets);
    }

    /// Of secrets in a repository only what git keeps as it is is open, and no
    /// program that its settings name is run to find that out.
    #[test]
    fn what_git_keeps_is_no_secret() {
        let Ok(out) = Command::new("git").arg("--version").output() else {
            return eprintln!("skipped: no git");
        };
        assert!(out.status.success());
        let dir = std::env::temp_dir().join(format!("giong-kept-{}", std::process::id()));
        let tree = dir.join("tree");
        fs::create_dir_all(tree.join("web")).unwrap();
        let (dir, tree) = (real(dir), real(tree));
        let git = |args: &[&str]| {
            let mut git = git(&tree);
            let who = ["-c", "user.name=x", "-c", "user.email=x@example.org"];
            let out = git.args(who).args(args).output().unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        let names = [
            "web/.env.development",
            "web/.env changed",
            "web/.env link",
            "web/.env unknown",
            ".env crlf",
        ];
        for name in names {
            fs::write(tree.join(name), "A=1\n").unwrap();
        }
        fs::write(tree.join(names[4]), "A=1\r\n").unwrap();
        git(&["init", "-q"]);
        git(&["-c", "core.autocrlf=input", "add", "-A"]);
        git(&["rm", "-q", "--cached", names[3]]);
        git(&["commit", "-q", "--no-gpg-sign", "-m", "all"]);
        fs::write(tree.join(names[1]), "A=2\n").unwrap();
        let link = tree.join(names[2]);
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(".env.development", &link).unwrap();
        // What an archive with a repository in it may come with.
        let ran = dir.join("ran");
        let run = format!("touch '{}'; cat", ran.display());
        fs::write(tree.join(".gitattributes"), "* filter=x\n").unwrap();
        for (key, value) in [
            ("core.fsmonitor", &*run),
            ("filter.x.clean", &*run),
            ("filter.x.required", "true"),
            ("core.autocrlf", "input"),
        ] {
            git(&["config", key, value]);
        }
        let secrets = names.map(|n| tree.join(n));
        let kept = kept_by_git(&secrets, std::slice::from_ref(&tree));
        // A directory in it is not all of it.
        let within = kept_by_git(&secrets[..1], &[tree.join("web")]);
        let ran = ran.exists();
        fs::remove_dir_all(&dir).unwrap();
        // Of the last one git has the lines, with other ends.
        assert_eq!(kept, [tree.join(names[4]), tree.join(names[0])]);
        assert_eq!(within, [""; 0].map(PathBuf::from));
        assert!(!ran);
    }

    /// Runs git for a test, as somebody without settings.
    #[cfg(test)]
    fn git_in(tree: &Path, args: &[&str]) {
        let mut git = Command::new("git");
        let who = ["-c", "user.name=x", "-c", "user.email=x@example.org"];
        git.args(who).args(args).current_dir(tree);
        for of in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"] {
            git.env(of, "/dev/null");
        }
        let out = git.output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    #[cfg(test)]
    fn commit_all(tree: &Path) {
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &["commit", "-qm", "all", "--no-gpg-sign"],
        ] {
            git_in(tree, args);
        }
    }

    /// A secret is asked about in the repository that it is in, which may be one
    /// in another, or beside it. What that one knows is open to the crates only
    /// where the repository is.
    #[test]
    fn each_secret_has_its_own_repository() {
        if Command::new("git").arg("--version").output().is_err() {
            return eprintln!("skipped: no git");
        }
        let dir = std::env::temp_dir().join(format!("giong-nearest-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dir = real(dir);
        let write = |file: &str| {
            let file = dir.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "A=1\n").unwrap();
        };
        write("hidden/.env.test");
        commit_all(&dir.join("hidden"));
        write("beside/config/dev.env");
        commit_all(&dir.join("beside"));
        write("mine/part/.env.test");
        commit_all(&dir.join("mine/part"));
        write("mine/.env.test");
        write("mine/plain/.env.test");
        std::os::unix::fs::symlink("../beside/config/dev.env", dir.join("mine/.env")).unwrap();
        commit_all(&dir.join("mine"));
        let to = dir.join("mine/work");
        let add = ["worktree", "add", "-q", to.to_str().unwrap()];
        git_in(&dir.join("hidden"), &add);
        let local = ["mine", "beside"].map(|l| dir.join(l));
        let secrets = policy::secrets_in(&local[0], &BTreeSet::new(), &mut 100).0;
        let secrets = with_what_links_lead_to(secrets, &local);
        let kept = kept_by_git(&secrets, &local);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(secrets.len(), 6, "{secrets:?}");
        let want = [
            "beside/config/dev.env",
            "mine/.env.test",
            "mine/plain/.env.test",
            "mine/part/.env.test",
        ];
        assert_eq!(kept, want.map(|f| dir.join(f)));
    }

    /// What came with somebody else's checkout does not have git say what is in
    /// a repository of the user's.
    #[test]
    fn git_is_asked_about_no_other_repository() {
        use std::os::unix::ffi::OsStrExt;
        if Command::new("git").arg("--version").output().is_err() {
            return eprintln!("skipped: no git");
        }
        let dir = std::env::temp_dir().join(format!("giong-asked-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dir = real(dir);
        let write = |file: &str, text: &str| {
            let file = dir.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        // The user keeps one that git takes for none, with a secret in it.
        write("mine/theirs/.env", "A=1\n");
        commit_all(&dir.join("mine"));
        for d in ["mine/theirs", "guess"] {
            fs::create_dir_all(dir.join(d).join(".git/objects")).unwrap();
            fs::create_dir_all(dir.join(d).join(".git/refs")).unwrap();
        }
        write("mine/theirs/.git/HEAD", "nonsense\n");
        // Another has the user's list of files, to try what is in them.
        write("other/.env.a", "A=1\n");
        commit_all(&dir.join("other"));
        write("guess/.git/HEAD", "ref: refs/heads/main\n");
        write("guess/.env.a", "A=1\n");
        let index = dir.join("guess/.git/index");
        std::os::unix::fs::symlink("../../other/.git/index", index).unwrap();
        // A name that cannot be passed on.
        let odd = dir.join("odd").join(OsStr::from_bytes(b"caf\xe9"));
        fs::create_dir_all(&odd).unwrap();
        fs::write(odd.join(".env.a"), "A=1\n").unwrap();
        write("odd/.env.a", "A=1\n");
        commit_all(&dir.join("odd"));
        let kept = |tree: &str, file: &Path| {
            let tree = dir.join(tree);
            !kept_by_git(&[tree.join(file)], &[tree]).is_empty()
        };
        let a = Path::new(".env.a");
        let of_theirs = kept("mine/theirs", Path::new(".env"));
        let of_guess = kept("guess", a) || Repository::at(&dir.join("guess")).is_some();
        let of_odd = [odd.join(".env.a"), dir.join("odd/.env.a")].map(|f| kept("odd", &f));
        let of_other = kept("other", a);
        fs::remove_dir_all(&dir).unwrap();
        assert!(of_other);
        assert!(!of_theirs);
        assert!(!of_guess);
        assert_eq!(of_odd, [false, true]);
    }

    /// An archive can have a pipe in it, where git keeps a file. To open one
    /// waits for somebody to write.
    #[test]
    fn a_pipe_in_a_checkout_is_not_waited_for() {
        let dir = std::env::temp_dir().join(format!("giong-pipes-{}", std::process::id()));
        for (tree, pipe) in [
            ("one", ".git"),
            ("two", ".git/config"),
            ("three", ".git/index"),
        ] {
            let tree = dir.join(tree);
            fs::create_dir_all(&tree).unwrap();
            if pipe != ".git" {
                for d in ["objects", "refs"] {
                    fs::create_dir_all(tree.join(".git").join(d)).unwrap();
                }
                fs::write(tree.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
            }
            let made = Command::new("mkfifo").arg(tree.join(pipe)).status();
            assert!(made.unwrap().success());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let trees = ["one", "two", "three"].map(|t| real(dir.join(t)));
        std::thread::spawn(move || {
            let of = |tree: &PathBuf| {
                let is_one = !git_dirs(tree, false).is_empty();
                (is_one, Repository::at(tree).is_some())
            };
            tx.send(trees.each_ref().map(of))
        });
        let found = rx.recv_timeout(Duration::from_secs(60));
        fs::remove_dir_all(&dir).unwrap();
        let want = [(false, false), (true, true), (true, false)];
        assert_eq!(found, Ok(want));
    }

    #[test]
    fn a_question_without_an_answer_has_an_end() {
        let began = Instant::now();
        let mut never = Command::new("sleep");
        let said = answer_in(never.arg("600"), vec![], Duration::from_millis(50));
        assert_eq!(said, None);
        assert!(began.elapsed() < Duration::from_secs(300));
        let mut cat = Command::new("cat");
        assert_eq!(answer(&mut cat, b"x".to_vec()), Some(b"x".to_vec()));
    }

    /// An unpacked archive in a directory that the user has in git is not a part
    /// of what is in there, nor of a workspace that has it for a member.
    #[test]
    fn a_path_dependency_has_a_repository_that_knows_of_it() {
        if Command::new("git").arg("--version").output().is_err() {
            return eprintln!("skipped: no git");
        }
        let dir = std::env::temp_dir().join(format!("giong-known-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dir = real(dir);
        let write = |file: &str, text: &str| {
            let file = dir.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        let package = |at: &str| write(&format!("{at}/Cargo.toml"), "[package]\n");
        write("mine/Cargo.toml", "[workspace]\nmembers = [\"rust/*\"]\n");
        write("mine/.gitignore", "/own\n/rust/theirs*\n");
        package("mine/rust/lib");
        package("mine/own/lib");
        commit_all(&dir.join("mine/own"));
        commit_all(&dir.join("mine"));
        package("mine/rust/theirs");
        package("mine/rust/theirs/part");
        // In its directory there is one with a repository of its own.
        package("mine/rust/theirs/part/clone");
        commit_all(&dir.join("mine/rust/theirs/part/clone"));
        // One where nothing is in git yet, and one that git cannot read.
        package("mine/new/lib");
        git_in(&dir.join("mine/new"), &["init", "-q"]);
        package("mine/cut/lib");
        write("mine/cut/.git", "gitdir: /no/such\n");
        // A submodule, whose name git takes as it is.
        package("mine/odd/lib");
        commit_all(&dir.join("mine/odd"));
        fs::create_dir_all(dir.join("mine/kept/modules")).unwrap();
        fs::rename(
            dir.join("mine/odd/.git"),
            dir.join("mine/kept/modules/odd "),
        )
        .unwrap();
        write("mine/odd/.git", "gitdir: ../kept/modules/odd \n");
        let tree = dir.join("mine/odd");
        let tree = tree.to_str().unwrap();
        git_in(Path::new(tree), &["config", "core.worktree", tree]);
        package("plain/lib");
        let of = |packages: &[&str]| -> Vec<String> {
            let packages: Vec<PathBuf> = packages.iter().map(|p| dir.join(p)).collect();
            let trees = trees_of(&packages.iter().collect::<Vec<_>>(), &dir.join("home"));
            let name = |t: &PathBuf| t.strip_prefix(&dir).unwrap().display().to_string();
            trees.iter().map(name).collect()
        };
        let theirs = "mine/rust/theirs/part";
        let clone = "mine/rust/theirs/part/clone";
        let cases = [
            (vec!["mine/rust/lib"], vec!["mine"]),
            (vec!["mine/own/lib"], vec!["mine/own"]),
            (vec![theirs], vec![theirs]),
            (vec![theirs, clone], vec![clone, theirs]),
            (vec![clone, theirs], vec![clone, theirs]),
            (vec!["mine/new/lib"], vec!["mine/new/lib"]),
            (vec!["mine/cut/lib"], vec!["mine/cut/lib"]),
            (vec!["mine/odd/lib"], vec!["mine/odd"]),
            (vec!["plain/lib"], vec!["plain/lib"]),
        ];
        let found: Vec<_> = cases.iter().map(|(packages, _)| of(packages)).collect();
        fs::remove_dir_all(&dir).unwrap();
        for ((packages, want), found) in cases.iter().zip(found) {
            assert_eq!(found, *want, "{packages:?}");
        }
    }

    /// Those of the repository do not count: it may be somebody else's.
    #[test]
    fn cargo_reads_what_the_users_git_does() {
        if Command::new("git").arg("--version").output().is_err() {
            return eprintln!("skipped: no git");
        }
        let dir = std::env::temp_dir().join(format!("giong-gits-{}", std::process::id()));
        fs::create_dir_all(dir.join("home/more")).unwrap();
        fs::create_dir_all(dir.join("tree")).unwrap();
        let (home, tree) = (real(dir.join("home")), real(dir.join("tree")));
        let more = "[core]\n\tattributesFile = /srv/attributes\n";
        fs::write(home.join("more/work"), more).unwrap();
        fs::write(
            home.join(".gitconfig"),
            "[core]\n\texcludesFile = ~/.ignored\n\teditor = /bin/no\n\
             [include]\n\tpath = more/work\n\
             [includeIf \"gitdir:/no/such/\"]\n\tpath = ~/more/there\n",
        )
        .unwrap();
        // For the repositories that cargo keeps, say. It names itself, too.
        let there = "[include]\n\tpath = there\n\tpath = last\n";
        fs::write(home.join("more/there"), there).unwrap();
        let last = "[core]\n\texcludesFile = /srv/last\n";
        fs::write(home.join("more/last"), last).unwrap();
        fs::create_dir_all(home.join(".config/git")).unwrap();
        let beside = "[core]\n\texcludesFile = /srv/beside\n";
        fs::write(home.join(".config/git/config"), beside).unwrap();
        for args in [
            &["init", "-q"][..],
            &["config", "core.excludesFile", "/srv/theirs"],
        ] {
            assert!(git(&tree).args(args).status().unwrap().success());
        }
        let files = files_of_git(&tree, &home, None);
        fs::remove_dir_all(&dir).unwrap();
        for f in [
            &*home.join(".gitconfig"),
            &home.join(".config/git"),
            &home.join(".ignored"),
            &home.join("more/work"),
            &home.join("more/there"),
            &home.join("more/last"),
            Path::new("/srv/attributes"),
            Path::new("/srv/last"),
            Path::new("/srv/beside"),
        ] {
            assert!(files.iter().any(|p| p == f), "{}: {files:?}", f.display());
        }
        for f in ["/srv/theirs", "/bin/no"] {
            assert!(!files.contains(&f.into()), "{f}: {files:?}");
        }
    }

    /// The older of the two files may have nothing but the path in it.
    #[test]
    fn a_toolchain_is_named_by_its_path() {
        let dir = std::env::temp_dir().join(format!("giong-named-{}", std::process::id()));
        let app = dir.join("app/src");
        fs::create_dir_all(&app).unwrap();
        for (file, text, want) in [
            ("rust-toolchain", "/opt/own\n", Some("/opt/own".into())),
            ("rust-toolchain", "1.97.0\n", None),
            (
                "rust-toolchain",
                "[toolchain]\npath = \"/a\"\n",
                Some("/a".into()),
            ),
            ("rust-toolchain.toml", "/opt/own\n", None),
            (
                "rust-toolchain.toml",
                "[toolchain]\npath = \"../b\"\n",
                Some(dir.join("app/../b")),
            ),
        ] {
            let file = dir.join("app").join(file);
            fs::write(&file, text).unwrap();
            let own = toolchain_of_file(&app);
            fs::remove_file(&file).unwrap();
            assert_eq!(own, want, "{}: {text}", file.display());
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A path dependency is in a checkout of somebody else's: what that has in
    /// it, or around it, opens nothing that is not of it.
    #[test]
    fn a_checkout_beside_the_project_leads_nowhere() {
        if Command::new("git").arg("--version").output().is_err() {
            return eprintln!("skipped: no git");
        }
        let dir = std::env::temp_dir().join(format!("giong-checkout-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dir = real(dir);
        let write = |file: &str, text: &str| {
            let file = dir.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        let link = |file: &str, to: &str| {
            fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(to, dir.join(file)).unwrap();
        };
        for f in ["keys/id", "keys/id.json", "keys/Cargo.lock", "diary.txt"] {
            write(f, "mine");
        }
        write("app/Cargo.toml", "[package]\nname = \"app\"\n");
        write("theirs/rust/Cargo.toml", "[workspace]\n");
        write("theirs/rust/foo/src/lib.rs", "");
        link("theirs/rust/foo/Cargo.toml", "../manifest");
        write("theirs/rust/manifest", "[package]\nname = \"foo\"\n");
        // With one of these a directory is given entry by entry.
        write("theirs/rust/.env", "");
        write("theirs/rust/foo/.env", "");
        link("theirs/rust/keys", "../../keys");
        link("theirs/rust/foo/one", "../../../keys/id");
        link("theirs/rust/foo/Cargo.lock", "../../../keys/Cargo.lock");
        write(
            "theirs/.cargo/config.toml",
            "include = [\"../../diary.txt\"]\nbuild.target = [\"../keys/id.json\"]\n\
             resolver.lockfile-path = \"../keys/Cargo.lock\"\n\
             [source.crates-io]\nreplace-with = \"a\"\n[source.a]\ndirectory = \"../keys\"\n\
             [source.b]\ndirectory = \"/\"\nreplace-with = \"c\"\n\
             [source.c]\nlocal-registry = \"../keys\"\n",
        );
        link("theirs/.cargo/config", "../../diary.txt");
        link("theirs/Cargo.toml", "../diary.txt");
        // All of `theirs/rust` is open for it.
        let rust = dir.join("theirs/rust");
        git_in(&rust, &["init", "-q"]);
        git_in(&rust, &["add", "foo/Cargo.toml"]);
        let package = |name: &str, at: &str| {
            let manifest = dir.join(at).join("Cargo.toml");
            giong_json::json!({"name": name, "manifest_path": manifest.to_str().unwrap()})
        };
        let meta = giong_json::json!({
            "workspace_root": dir.join("app").to_str().unwrap(),
            "packages": [package("app", "app"), package("foo", "theirs/rust/foo")],
        });
        let of = || {
            let app = dir.join("app");
            let switch = Switch::off_for_test();
            layout(&meta, &app, &[], Vec::new(), "/giong".into(), &switch).map_err(|f| f.what)
        };
        let l = of();
        let rules = l.as_ref().map(policy::project).unwrap();
        // One of the user's own may do so, but not with the project in it.
        write(
            "app/.cargo/config.toml",
            "source.x.replace-with = \"a\"\nsource.a.directory = \"..\"\n",
        );
        let among = of();
        fs::remove_dir_all(&dir).unwrap();
        let l = l.unwrap();
        let theirs = dir.join("theirs/rust");
        assert_eq!(l.local, [dir.join("app"), theirs.clone()]);
        assert!(l.vendor.is_empty(), "{:?}", l.vendor);
        let of_it = |all: &[PathBuf]| -> Vec<String> {
            let all = all
                .iter()
                .filter_map(|p| p.strip_prefix(dir.join("theirs")).ok());
            all.map(|p| p.to_string_lossy().into_owned()).collect()
        };
        let of = |access: kernel::Access| {
            let mut all: Vec<PathBuf> = rules
                .iter()
                .filter(|(_, a)| *a == access)
                .map(|(p, _)| p.clone())
                .collect();
            all.sort();
            all.dedup();
            all
        };
        let reads = of(kernel::Access::Read);
        assert_eq!(
            of_it(&reads),
            [
                ".cargo/config.toml",
                "rust/.git",
                "rust/Cargo.toml",
                "rust/foo/src",
                "rust/manifest"
            ]
        );
        assert_eq!(of_it(&of(kernel::Access::List)), ["rust", "rust/foo"]);
        // Nor does cargo itself get what a manifest above it leads to.
        assert_eq!(of_it(&l.cargo_reads), ["rust/.git"]);
        for p in [&reads, &l.cargo_reads, &l.toolchains]
            .into_iter()
            .flatten()
        {
            let to_mine = ["keys", "diary.txt"]
                .iter()
                .any(|f| p.starts_with(dir.join(f)));
            assert!(!to_mine, "{p:?}");
        }
        assert!(among.unwrap_err().contains("among its vendored crates"));
    }

    /// The directories of git that cargo gets: a repository's own, a
    /// worktree's and a submodule's, and none that only a file or a link in
    /// somebody else's tree says is one.
    #[test]
    fn a_repository_is_one_that_knows_of_the_tree() {
        let dir = std::env::temp_dir().join(format!("giong-repository-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dir = real(dir);
        let write = |file: &str, text: &str| {
            let file = dir.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        let repository = |at: &str| {
            write(&format!("{at}/HEAD"), "ref: refs/heads/main\n");
            for d in ["objects", "refs"] {
                fs::create_dir_all(dir.join(at).join(d)).unwrap();
            }
        };
        // What `git clone`, `git submodule add` and `git worktree add` leave.
        repository("mine/.git");
        repository("mine/.git/modules/part");
        write("mine/part/.git", "gitdir: ../.git/modules/part\n");
        let config = "[core]\n\tworktree = ../../../part\n";
        write("mine/.git/modules/part/config", config);
        // One that was unpacked in a directory of the user's repository.
        write("mine/theirs/.git", "gitdir: ../.git\n");
        let tree = dir.join("tree/.git").display().to_string();
        for (name, back) in [("tree", &*tree), ("beside", "../../../../beside/.git")] {
            let git = format!("mine/.git/worktrees/{name}");
            write(&format!("{git}/HEAD"), "ref: refs/heads/it\n");
            write(&format!("{git}/commondir"), "../..\n");
            write(&format!("{git}/gitdir"), &format!("{back}\n"));
            let to = dir.join(&git).display().to_string();
            write(&format!("{name}/.git"), &format!("gitdir: {to}\n"));
        }
        write("keys/id", "mine");
        for d in ["objects", "refs"] {
            fs::create_dir_all(dir.join("theirs-headless/.git").join(d)).unwrap();
        }
        // What somebody else's archive may have in it.
        for (name, to) in [
            ("keys", "../keys"),
            ("root", "/"),
            ("other", "../mine/.git"),
            ("worktree", "../mine/.git/worktrees/tree"),
        ] {
            write(&format!("theirs-{name}/.git"), &format!("gitdir: {to}\n"));
        }
        for (name, common) in [("common", "/"), ("history", "../../mine/.git")] {
            write(&format!("theirs-{name}/.git"), "gitdir: it\n");
            repository(&format!("theirs-{name}/it"));
            write(&format!("theirs-{name}/it/commondir"), common);
            let back = "../.git\n";
            write(&format!("theirs-{name}/it/gitdir"), back);
        }
        repository("theirs-inside/.git");
        write("theirs-inside/.git/commondir", "../../mine/.git");
        for (name, to) in [("link", "../keys"), ("link-other", "../mine/.git")] {
            fs::create_dir_all(dir.join(format!("theirs-{name}"))).unwrap();
            let at = dir.join(format!("theirs-{name}/.git"));
            std::os::unix::fs::symlink(to, at).unwrap();
        }
        let of = |tree: &str, own: bool| {
            let mut all = git_dirs(&dir.join(tree), own);
            all.dedup();
            let all = all.iter().map(|p| p.strip_prefix(&dir).unwrap_or(p));
            all.map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        // The parts of a worktree say in their settings what they are for.
        repository("mine/.git/worktrees/tree/modules/part");
        write(
            "tree/part/.git",
            "gitdir: ../../mine/.git/worktrees/tree/modules/part\n",
        );
        let config = "mine/.git/worktrees/tree/modules/part/config";
        write(
            config,
            "[core]\n\tbare = false\n\tworktree = ../../../../../../tree/part\n",
        );
        write(
            "theirs-part/.git",
            "gitdir: ../mine/.git/worktrees/tree/modules/part\n",
        );
        let trees = fs::read_dir(&dir).unwrap().flatten();
        let trees = trees.map(|e| e.file_name().into_string().unwrap());
        let theirs: Vec<_> = trees
            .filter(|n| n.starts_with("theirs"))
            .map(|n| (of(&n, false), n))
            .collect();
        let found: Vec<_> = [
            "mine",
            "mine/src",
            "mine/part",
            "tree",
            "beside",
            "tree/part",
            "mine/theirs",
        ]
        .map(|tree| of(tree, false))
        .into();
        let mine = [
            "theirs-keys",
            "theirs-common",
            "theirs-link",
            "theirs-link-other",
        ]
        .map(|tree| of(tree, true));
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(theirs.len(), 11);
        for (dirs, name) in theirs {
            assert!(dirs.is_empty(), "{name}: {dirs:?}");
        }
        let git = "mine/.git";
        assert_eq!(found[0], [git]);
        assert_eq!(found[1], [git]);
        assert_eq!(found[2], ["mine/part/.git", "mine/.git/modules/part"]);
        assert_eq!(found[3], ["tree/.git", "mine/.git/worktrees/tree", git]);
        assert_eq!(found[4], ["beside/.git", "mine/.git/worktrees/beside", git]);
        let part = "mine/.git/worktrees/tree/modules/part";
        assert_eq!(found[5], ["tree/part/.git", part]);
        assert_eq!(found[6], [""; 0]);
        // In the user's own project a link may lead to a repository, but to
        // nothing else.
        assert_eq!(mine[0], [""; 0]);
        assert_eq!(mine[1], [""; 0]);
        assert_eq!(mine[2], [""; 0]);
        assert_eq!(mine[3], ["theirs-link-other/.git", git]);
    }

    /// Makes a target directory with the tag that cargo gives one that it
    /// makes: programs that back files up go by it, and so does giong's store.
    fn as_cargo_makes(dir: &Path) -> std::io::Result<()> {
        if dir.is_dir() {
            return Ok(());
        }
        fs::create_dir_all(dir)?;
        fs::write(
            dir.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n\
             # This file is a cache directory tag created by giong, in cargo's place.\n\
             # For information about cache directory tags see https://bford.info/cachedir/\n",
        )
    }

    /// `secrets`, and the files that those of them which are links lead to
    /// among the `local` trees: `.env` to `config/dev.env`. Not an example,
    /// which is for all to read.
    fn with_what_links_lead_to(mut secrets: Vec<PathBuf>, local: &[PathBuf]) -> Vec<PathBuf> {
        let is_link = |p: &&PathBuf| fs::symlink_metadata(p).is_ok_and(|m| m.is_symlink());
        let to = secrets.iter().filter(is_link).map(real);
        let to = to.filter(|p| p.is_file() && local.iter().any(|l| p.starts_with(l)));
        let to = to.filter(|p| !policy::is_example(p.file_name().unwrap_or_default()));
        secrets.extend(to.collect::<Vec<_>>());
        secrets
    }

    /// git, for a question about the tree at `dir` whose answer runs nothing
    /// that the settings in there name: they may have come with the tree.
    fn git(dir: &Path) -> Command {
        let mut git = Command::new("git");
        for of_a_hook in [
            "GIT_COMMON_DIR",
            "GIT_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_WORK_TREE",
        ] {
            git.env_remove(of_a_hook);
        }
        git.args(["--literal-pathspecs", "-c", "core.fsmonitor=false", "-C"])
            .arg(dir)
            .env("GIT_ALLOW_PROTOCOL", "none")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stderr(Stdio::null());
        git
    }

    /// What it answers to `input`, if it does, and soon: what it reads may have
    /// come with the tree, and be a pipe that nobody writes to.
    fn answer(git: &mut Command, input: Vec<u8>) -> Option<Vec<u8>> {
        answer_in(git, input, Duration::from_secs(10))
    }

    fn answer_in(git: &mut Command, input: Vec<u8>, time: Duration) -> Option<Vec<u8>> {
        git.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut git = git.spawn().ok()?;
        let (mut asks, mut says) = (git.stdin.take()?, git.stdout.take()?);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = asks.write_all(&input);
            drop(asks);
            let mut text = Vec::new();
            let _ = tx.send(says.read_to_end(&mut text).map(|_| text));
        });
        let text = rx.recv_timeout(time);
        if text.is_err() {
            let _ = git.kill();
        }
        let is_well = git.wait().is_ok_and(|s| s.success());
        text.ok()?.ok().filter(|_| is_well)
    }

    /// A repository that git can be asked about.
    struct Repository {
        tree: PathBuf,
        /// As [`git_dirs`] has them.
        dirs: Vec<PathBuf>,
    }

    impl Repository {
        /// The one with its top at `tree`. Not one whose list of files is a
        /// link: git would answer for a repository that has nothing to do with
        /// this tree, and which of the files it knows can be seen by what is
        /// open then.
        fn at(tree: &Path) -> Option<Self> {
            let dirs = git_dirs(tree, false);
            let is_top = tree.join(".git").exists();
            let dir = dirs.get(1).filter(|_| is_top)?;
            let is_list = |name: &OsStr| {
                let name = name.to_string_lossy();
                name == "index" || name.starts_with("sharedindex.")
            };
            let mut lists = fs::read_dir(dir).ok()?.flatten();
            let is_plain = |e: fs::DirEntry| e.file_type().is_ok_and(|t| t.is_file());
            let all = lists.all(|e| !is_list(&e.file_name()) || is_plain(e));
            let tree = tree.to_path_buf();
            all.then_some(Repository { tree, dirs })
        }

        /// git for a question about this repository. It is not left to look for
        /// one: where it finds this one broken it goes on to the next above.
        fn git(&self) -> Command {
            let mut git = git(&self.tree);
            git.arg("--git-dir").arg(&self.dirs[1]);
            git.arg("--work-tree").arg(&self.tree);
            git
        }

        /// Whether `file` is in it, and not only in its directory.
        fn knows(&self, file: &Path) -> bool {
            let list = answer(self.git().args(["ls-files", "-z", "--"]).arg(file), vec![]);
            list.is_some_and(|l| !l.is_empty())
        }

        /// Those of its `files` that it has just as they are, but for the ends
        /// of lines.
        fn keeps(&self, files: &[&Path]) -> Vec<PathBuf> {
            use std::os::unix::ffi::OsStrExt;
            // `<mode> <object> <stage>\t<name>`, for those that it knows.
            let mut ls = self.git();
            ls.args(["ls-files", "-s", "-z", "--"]).args(files);
            let list = answer(&mut ls, vec![]).unwrap_or_default();
            let known: Vec<(&[u8], PathBuf)> = list
                .split(|b| *b == 0)
                .filter_map(|entry| {
                    let at = entry.iter().position(|b| *b == b'\t')?;
                    let object = entry[..at].split(|b| *b == b' ').nth(1)?;
                    let file = self.tree.join(OsStr::from_bytes(&entry[at + 1..]));
                    Some((object, file))
                })
                .filter(|(_, file)| files.contains(&&**file))
                .collect();
            if known.is_empty() {
                return Vec::new();
            }
            let hash = ["hash-object", "--no-filters"];
            let mut now = self.git();
            now.args(hash).arg("--").args(known.iter().map(|(_, f)| f));
            let now = answer(&mut now, vec![]).unwrap_or_default();
            // With `core.autocrlf` git makes each line end in two characters.
            let in_one = |file: &Path| {
                let text = fs::read(file).ok()?;
                let ends = |(i, b): (usize, &u8)| *b == b'\r' && text.get(i + 1) == Some(&b'\n');
                let plain = text.iter().enumerate().filter(|&(i, b)| !ends((i, b)));
                let plain: Vec<u8> = plain.map(|(_, b)| *b).collect();
                let differs = plain.len() != text.len();
                differs.then(|| answer(self.git().args(hash).arg("--stdin"), plain))?
            };
            now.split(|b| *b == b'\n')
                .zip(known)
                .filter(|(now, (kept, file))| {
                    now == kept || in_one(file).is_some_and(|h| h.trim_ascii_end() == *kept)
                })
                .map(|(_, (_, file))| file)
                .collect()
        }
    }

    /// Those of the files `secrets` in the `local` trees that git keeps just as
    /// they are: a `.env.development` that was committed. What is in them is
    /// among git's objects, which the crates of the tree may read, so to close
    /// them hides nothing, and `git describe --dirty`, which has to read a file
    /// that is as old as the checkout, would call them changed. Each is asked
    /// for in the repository that is nearest: a submodule's files are not in the
    /// one around it.
    fn kept_by_git(secrets: &[PathBuf], local: &[PathBuf]) -> Vec<PathBuf> {
        let is_top = |d: &&Path| d.join(".git").exists();
        let tops = local.iter().map(|l| &**l).filter(is_top);
        let given: Vec<PathBuf> = tops.flat_map(|l| git_dirs(l, false)).collect();
        let is_open = |d: &PathBuf| given.contains(d) || local.iter().any(|l| d.starts_with(l));
        let mut of: BTreeMap<&Path, Vec<&Path>> = BTreeMap::new();
        for file in secrets {
            let is_file = fs::symlink_metadata(file).is_ok_and(|m| m.is_file());
            let is_local = |d: &&Path| local.iter().any(|l| d.starts_with(l));
            let mut around = file.ancestors().skip(1).take_while(is_local);
            // A path that is not UTF-8 cannot be passed on.
            let tree = around
                .find(is_top)
                .filter(|_| is_file && file.to_str().is_some());
            if let Some(tree) = tree {
                of.entry(tree).or_default().push(file);
            }
        }
        let ask = |(tree, files): (&Path, Vec<&Path>)| {
            let repository = Repository::at(tree)?;
            let is_open = repository.dirs.iter().all(is_open);
            is_open.then(|| repository.keeps(&files))
        };
        of.into_iter().filter_map(ask).flatten().collect()
    }

    /// git's settings of the user and of the machine, for a cargo in `dir`,
    /// with the files that they name: cargo asks git which files a package has,
    /// and reads its copies of the repositories that crates come from, and that
    /// ends when it cannot read one. Which are included can depend on the
    /// repository (`includeIf`), and cargo has some of its own, so it is all
    /// that are named.
    fn files_of_git(dir: &Path, home: &Path, config: Option<PathBuf>) -> Vec<PathBuf> {
        use std::os::unix::ffi::OsStrExt;
        let own = config.unwrap_or_else(|| home.join(".config"));
        let own = own.join("git");
        let files = [
            var("GIT_CONFIG_GLOBAL"),
            Some(home.join(".gitconfig")),
            Some(own.join("config")),
        ];
        let mut out = vec![home.join(".gitconfig"), home.join(".config/git"), own];
        // The machine's is where git was built to look.
        let mut next: Vec<Option<PathBuf>> = files.into_iter().flatten().map(Some).collect();
        next.push(None);
        let mut asked = HashSet::new();
        while let Some(file) = next.pop() {
            let is_there = file.as_ref().map_or(true, |f| f.is_file());
            if !is_there || asked.len() > 100 || !asked.insert(file.clone()) {
                continue;
            }
            let mut ask = git(dir);
            ask.env("HOME", home).arg("config");
            match &file {
                Some(file) => ask.arg("--file").arg(file),
                None => ask.arg("--system"),
            };
            ask.args(["--no-includes", "--show-origin", "-z", "--list"]);
            let all = answer(&mut ask, vec![]).unwrap_or_default();
            // `file:<name>`, then `<setting>\n<value>`.
            let mut parts = all.split(|b| *b == 0);
            while let (Some(from), Some(says)) = (parts.next(), parts.next()) {
                let end = says.iter().position(|b| *b == b'\n');
                let (Some(from), Some(end)) = (from.strip_prefix(b"file:"), end) else {
                    continue;
                };
                let from = Path::new(OsStr::from_bytes(from));
                let value = Path::new(OsStr::from_bytes(&says[end + 1..]));
                let named = value.strip_prefix("~").map(|f| home.join(f));
                out.push(from.to_path_buf());
                if includes_a_file(&says[..end]) {
                    let named = named.unwrap_or_else(|_| from.with_file_name(value));
                    out.push(named.clone());
                    next.push(Some(named));
                } else if names_a_file(&says[..end]) {
                    out.push(named.unwrap_or_else(|_| value.to_path_buf()));
                }
            }
        }
        out.retain(|f| f.is_absolute());
        out.sort();
        out.dedup();
        out
    }

    /// Whether it is a setting of git's by which cargo reads another file.
    fn names_a_file(setting: &[u8]) -> bool {
        [&b"core.excludesfile"[..], b"core.attributesfile"].contains(&setting)
    }

    /// Whether it is one by which git reads another file of settings.
    fn includes_a_file(setting: &[u8]) -> bool {
        let on_a_condition = setting.starts_with(b"includeif.") && setting.ends_with(b".path");
        setting == b"include.path" || on_a_condition
    }

    /// The repository that `dir` is in. Not one with the user's home in it.
    fn repository_of(dir: &Path, home: &Path) -> Option<PathBuf> {
        let mut around = dir.ancestors().take_while(|a| !home.starts_with(a));
        let found = around.find(|a| a.join(".git").exists());
        found.map(Path::to_path_buf)
    }

    /// What the crates of the path dependencies `packages` may read: of each the
    /// repository that it is a part of, if git says that it has the Cargo.toml,
    /// else its own directory. It may only have been put where it is, an
    /// archive that somebody else made, say, among what the user keeps there. A
    /// workspace around it is no reason: by a link and a `workspace` of its own
    /// such an archive has cargo itself take it for a member of the user's.
    fn trees_of(packages: &[&PathBuf], home: &Path) -> Vec<PathBuf> {
        let (mut trees, mut alone) = (Vec::<PathBuf>::new(), Vec::new());
        for package in packages {
            // In the directory of one that is alone there can be a part of more.
            if trees.iter().any(|t| package.starts_with(t)) {
                continue;
            }
            let manifest = package.join("Cargo.toml");
            let knows = |r: &PathBuf| Repository::at(r).is_some_and(|r| r.knows(&manifest));
            match repository_of(package, home).filter(knows) {
                Some(repository) => trees.push(repository),
                None => alone.push(package.to_path_buf()),
            }
        }
        trees.append(&mut alone);
        trees
    }

    /// The programs that cargo's `settings` name by a path, and the toolchains
    /// around the compilers among them and at `toolchain`.
    fn tools_named(settings: &Settings, toolchain: Option<PathBuf>) -> Vec<PathBuf> {
        let mut named = settings.programs();
        named.extend(toolchain.map(|t| t.join("bin/rustc")));
        let mut out = Vec::new();
        for program in named.into_iter().filter(|p| p.is_file()).map(real) {
            let around = program.parent().and_then(Path::parent);
            let toolchain = around.filter(|d| d.join("lib/rustlib").is_dir());
            out.extend(toolchain.map(Path::to_path_buf));
            out.push(program);
        }
        out
    }

    /// The directory of a toolchain that rustup is told by its path: by
    /// `RUSTUP_TOOLCHAIN`, or the file nearest to `dir`.
    fn own_toolchain(dir: &Path) -> Option<PathBuf> {
        match var("RUSTUP_TOOLCHAIN") {
            Some(t) => t.is_absolute().then_some(t),
            None => toolchain_of_file(dir),
        }
    }

    fn toolchain_of_file(dir: &Path) -> Option<PathBuf> {
        let files = ["rust-toolchain", "rust-toolchain.toml"];
        let mut above = dir.ancestors().flat_map(|d| files.map(|f| d.join(f)));
        let file = above.find(|f| f.is_file())?;
        let text = fs::read_to_string(&file).ok()?;
        // The older of the two may say it in one line, and nothing else.
        let line = Path::new(text.trim());
        if line.is_absolute() && file.ends_with(files[0]) {
            return Some(line.to_path_buf());
        }
        let says = crate::toml::parse(&text);
        let path = says.at(&["toolchain", "path"])?.text()?;
        Some(file.with_file_name(path))
    }

    /// The Rust programs on the path, where they really are (rustup's
    /// proxies, also with a `CARGO_HOME` that is not theirs), and the
    /// toolchain around them when it is not rustup's: `<dir>/bin/rustc`.
    /// cargo is started in `dir`.
    fn tools_of_path(dir: &Path) -> Vec<PathBuf> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut out = Vec::new();
        // Programs that these name, by a path or for the search path.
        let named = [
            Some(cargo().get_program().into()),
            std::env::var_os("RUSTC"),
            std::env::var_os("RUSTC_WORKSPACE_WRAPPER"),
        ];
        let named = named.into_iter().flatten().map(PathBuf::from);
        let named = named.map(|p| match p.components().count() {
            0 | 1 => p,
            _ => dir.join(p),
        });
        let named: Vec<PathBuf> = named.collect();
        let tools = ["cargo", "rustc", "rustdoc", "cargo-clippy", "clippy-driver"];
        let on_path = tools.map(PathBuf::from).into_iter().chain(named.clone());
        let on_path = on_path.map(|tool| {
            std::env::split_paths(&path)
                .map(|d| d.join(&tool))
                .find(|p| p.is_file())
        });
        for found in named
            .into_iter()
            .filter(|p| p.is_absolute())
            .chain(on_path.flatten())
        {
            let found = real(found);
            let around = found.parent().and_then(Path::parent);
            out.extend(
                around
                    .filter(|d| d.join("lib/rustlib").is_dir())
                    .map(Path::to_path_buf),
            );
            out.push(found);
        }
        out.sort();
        out.dedup();
        out
    }

    /// What is in `file`, which has to be one, and no larger than git's are: a
    /// pipe may never say anything.
    fn text_of(file: &Path) -> Option<String> {
        let is_file = fs::metadata(file).is_ok_and(|m| m.is_file() && m.len() < 1 << 24);
        is_file.then(|| fs::read_to_string(file).ok())?
    }

    /// Where git keeps what it knows about the tree at `root`, when that is
    /// not in it: cargo asks git which files a path package has. What names it
    /// may have come with somebody else's checkout and lead anywhere, so it
    /// has to be a repository, and one that knows of this tree unless the tree
    /// is the project's `own`.
    fn git_dirs(root: &Path, own: bool) -> Vec<PathBuf> {
        let Some(tree) = root.ancestors().find(|a| a.join(".git").exists()) else {
            return Vec::new();
        };
        // A name can end in a space.
        fn line(text: &str) -> &str {
            text.trim_end_matches(['\r', '\n'])
        }
        let git = real(tree).join(".git");
        let dir = if git.is_dir() {
            real(&git)
        } else {
            // A worktree: `gitdir: <repository>/.git/worktrees/<name>`, or a
            // submodule: `gitdir: ../.git/modules/<name>`.
            let text = text_of(&git).unwrap_or_default();
            let Some(dir) = line(&text).strip_prefix("gitdir: ") else {
                return Vec::new();
            };
            real(git.with_file_name(dir))
        };
        let named = |file: &str| text_of(&dir.join(file));
        let common = named("commondir").map_or_else(|| dir.clone(), |c| real(dir.join(line(&c))));
        let is_one = dir.join("HEAD").is_file()
            && common.join("objects").is_dir()
            && common.join("refs").is_dir()
            && (dir == common || dir.parent() == Some(&common.join("worktrees")));
        // What git sets in a submodule's, and a user can in any.
        let config = named("config").unwrap_or_default();
        let mut trees = config.lines().filter_map(|l| {
            let (key, tree) = l.split_once('=')?;
            let tree = tree.trim().trim_matches('"');
            (key.trim() == "worktree").then(|| real(dir.join(tree)))
        });
        let knows = own
            || dir == git
            || trees.any(|t| t == real(tree))
            || dir != common && named("gitdir").is_some_and(|g| real(dir.join(line(&g))) == git);
        if is_one && knows {
            vec![git, dir, common]
        } else {
            Vec::new()
        }
    }
}
