//! Runs `cargo build` / `cargo check` / `cargo clippy` with JSON messages and
//! turns the compiler's diagnostics into findings.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use giong_json::Value;

use crate::code::Code;
use crate::leash::{
    kill_family, kill_tree, leashed, leashed_apart, let_go, stopped_to_ask, Priority,
};
use crate::project::{cargo, cargo_missing};
use crate::report::{Edit, Failure, Finding, Severity};
use crate::watch;

/// What one cargo run produced.
#[derive(Debug, Default)]
pub struct Outcome {
    pub ok: bool,
    pub findings: Vec<Finding>,
    /// How many of `findings` are errors of the compiler: the first ones. One
    /// mistake in a macro can make 100,000, too many to count for each.
    errors: usize,
    /// Rendered diagnostics, for people, errors first.
    pub rendered: Vec<String>,
    /// Executables built (path, target name).
    pub executables: Vec<(PathBuf, String)>,
    pub took: Duration,
    /// The last lines cargo itself wrote to stderr (dependency resolution,
    /// a manifest error), for when it failed before compiling.
    pub stderr_tail: Vec<String>,
    /// Cargo's own warnings about a manifest (its lints, such as
    /// `cargo::unused_dependencies`), which it writes as text on stderr.
    pub manifest: Vec<Finding>,
    /// The directories of the packages the build read from disk: the
    /// project's own and its path dependencies, a `[patch]` with a path
    /// too. Cargo names every package of the build, also one that was
    /// fresh. After an error, only the packages it came to before.
    pub local: BTreeSet<PathBuf>,
    /// Cargo's last message, `build-finished`: whether the build succeeded.
    /// Everything it builds is written by then, and none of its compilers
    /// runs any more.
    pub finished: Option<bool>,
    /// The wait for cargo to exit, when the outcome was given before that
    /// ([`run_for_service`]). Cargo holds its lock on the build directory for a
    /// part of it.
    pub leaving: Option<std::thread::JoinHandle<()>>,
    /// How many crates were compiled so far, not those that were fresh.
    pub compiled: usize,
    /// When the last build script of a package read from disk had run, by
    /// cargo's messages: such a script may write files of the project. Cargo
    /// names one that did not have to run too, but does so at once. `None`
    /// without any.
    pub scripts_until: Option<SystemTime>,
    /// The packages whose script was compiled, and that did not end yet.
    scripts: BTreeSet<String>,
    /// It was ended before it was done, or is older than a save.
    pub given_up: bool,
    /// It was ended because something in it asks at the terminal, where this
    /// one may not ([`Terminal::Written`]). Also `given_up`.
    pub asks: bool,
}

impl Outcome {
    /// The build is over: a script that failed, or was ended with it, is not
    /// named again.
    fn over(&mut self) {
        if !self.scripts.is_empty() {
            self.scripts_until = Some(SystemTime::now());
        }
    }
}

/// The variable for cargo's environment that keeps its incremental cache
/// where only `CI` turned it off, for a debug build in `root` with one of
/// `profiles` ([`FOR_DEV`], [`FOR_TESTS`]).
///
/// Cargo 1.99 and later compiles without the cache when the environment has
/// `CI`, whatever the value and whatever `[profile.dev]` says, so that an edit
/// costs a whole compile of its crate. The shell of a coding agent often sets
/// `CI` for its tools to print plainly, and the builds of `giong dev` are the
/// ones it waits for. The tests are built the same way where `giong dev` runs
/// or ran: cargo keeps what it compiled with the cache and without it apart,
/// so neither would find the other's work.
///
/// None when the user chose: `CARGO_INCREMENTAL` or `CARGO_BUILD_INCREMENTAL`
/// is set, or a file or a variable turns it off for one of the profiles, or
/// names a wrapper around rustc. That is most often sccache, which keeps no
/// incremental build and ends with an error when it sees
/// `CARGO_INCREMENTAL=1`: no build would work.
pub fn incremental_in_ci(root: &Path, profiles: &[&str]) -> Option<(&'static str, &'static str)> {
    let env = |key: &str| std::env::var_os(key).map(|v| v.to_string_lossy().into_owned());
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".cargo")))
        .or_else(|| Some(PathBuf::from(std::env::var_os("USERPROFILE")?).join(".cargo")));
    let configs = root
        .ancestors()
        .map(|d| d.join(".cargo"))
        .chain(cargo_home)
        .flat_map(|d| [d.join("config.toml"), d.join("config")]);
    let files = std::iter::once(root.join("Cargo.toml")).chain(configs);
    let files = files.filter_map(|f| std::fs::read_to_string(f).ok());
    only_ci_says_so(&env, files, profiles).then_some(("CARGO_INCREMENTAL", "1"))
}

/// The profile of the debug builds of `giong dev`.
pub const FOR_DEV: &[&str] = &["dev"];
/// That of `cargo test`, which has the settings of `dev` it does not change.
pub const FOR_TESTS: &[&str] = &["dev", "test"];

/// The variables that name a wrapper around rustc.
const RUSTC_WRAPPERS: [&str; 4] = [
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
];

fn only_ci_says_so(
    env: &dyn Fn(&str) -> Option<String>,
    mut files: impl Iterator<Item = String>,
    profiles: &[&str],
) -> bool {
    let off_for = |p: &&str| {
        let key = format!("CARGO_PROFILE_{}_INCREMENTAL", p.to_uppercase());
        env(&key).is_some_and(|v| v == "false")
    };
    env("CI").is_some()
        && env("CARGO_INCREMENTAL").is_none()
        && env("CARGO_BUILD_INCREMENTAL").is_none()
        && !profiles.iter().any(off_for)
        && !RUSTC_WRAPPERS
            .iter()
            .any(|key| env(key).is_some_and(|v| !v.is_empty()))
        && !files.any(|text| crate::manifest::turns_incremental_off(&text, profiles))
}

/// How [`run`] asks cargo for its messages. `giong dev --warm` passes the
/// same to the `giong check` it runs ahead.
pub const MESSAGE_FORMAT: &str = "--message-format=json-diagnostic-rendered-ansi";

/// How often [`run_for_service`] asks whether to give the build up.
const ASK_EVERY: Duration = Duration::from_millis(25);

/// Called with what cargo says while it runs: each line of its standard
/// error, and its progress bar each time it is drawn.
pub type Said = Box<dyn FnMut(&str) + Send>;

/// `cargo <subcommand> --message-format=json <args>` in `dir`, up to its exit.
pub fn run(dir: &Path, subcommand: &str, args: &[String]) -> Result<Outcome, Failure> {
    let start = Instant::now();
    let mut cmd = cargo();
    set_up(&mut cmd, dir, subcommand, args, &[], false);
    let mut child = cmd.spawn().map_err(cargo_missing)?;
    let err_thread = read_stderr(&mut child, None);
    let mut out = Outcome::default();
    for line in lossy_lines(child.stdout.take().expect("piped")) {
        message(&line, dir, &mut out);
    }
    let status = child.wait().map_err(cargo_missing)?;
    finish(&mut out, status, err_thread, start);
    Ok(out)
}

/// The lines cargo writes to stdout, through a channel that ends when they
/// do: whoever reads them can do something else between two.
fn stdout_lines(child: &mut Child) -> Receiver<String> {
    let stdout = child.stdout.take().expect("piped");
    let (lines, read) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in lossy_lines(stdout) {
            if lines.send(line).is_err() {
                return;
            }
        }
    });
    read
}

/// [`run`] with variables added to cargo's environment, for a build whose
/// binary is started next: the outcome is given as soon as cargo says that
/// the build is done ([`leave`]).
///
/// `give_up` is asked before cargo starts, and every [`ASK_EVERY`] until then,
/// with how many crates cargo has compiled: the first build of a project can
/// take minutes, and cargo prints nothing to a pipe. When it says so the build
/// ends, with every process cargo started ([`Outcome::given_up`]). So does one
/// that has to ask a person where it cannot ([`Outcome::asks`]). With `said`,
/// cargo is asked for its progress bar there.
pub fn run_for_service(
    dir: &Path,
    subcommand: &str,
    args: &[String],
    env: &[(&str, &str)],
    said: Option<Said>,
    terminal: Terminal,
    give_up: &mut dyn FnMut(usize) -> bool,
) -> Result<Outcome, Failure> {
    let mut cmd = cargo();
    set_up(&mut cmd, dir, subcommand, args, env, said.is_some());
    watched(cmd, dir, said, terminal, give_up)
}

/// `cmd`, a cargo that works in `dir`, run as [`run_for_service`] says.
fn watched(
    cmd: Command,
    dir: &Path,
    said: Option<Said>,
    terminal: Terminal,
    give_up: &mut dyn FnMut(usize) -> bool,
) -> Result<Outcome, Failure> {
    let start = Instant::now();
    let mut out = Outcome::default();
    if give_up(0) {
        out.given_up = true;
        return Ok(out);
    }
    let Started {
        mut child,
        end,
        with_us: _with_us,
    } = begin(cmd, terminal).map_err(cargo_missing)?;
    let err_thread = read_stderr(&mut child, said);
    let read = stdout_lines(&mut child);
    let mut asked = Instant::now();
    loop {
        match read.recv_timeout(ASK_EVERY.saturating_sub(asked.elapsed())) {
            Ok(line) => message(&line, dir, &mut out),
            Err(RecvTimeoutError::Timeout) => {}
            // Cargo's messages end when cargo does.
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if told(&out) {
            leave(&mut out, child, start);
            return Ok(out);
        }
        if asked.elapsed() >= ASK_EVERY {
            out.asks = terminal == Terminal::Written && stopped_to_ask(&child);
            if out.asks || give_up(out.compiled) {
                end(&mut child);
                out.over();
                out.given_up = true;
                return Ok(out);
            }
            asked = Instant::now();
        }
    }
    let_go(&mut child);
    let status = child.wait().map_err(cargo_missing)?;
    // What `sh` says when there is no such program.
    if status.code() == Some(127) && out.findings.is_empty() {
        return Err(cargo_missing(std::io::ErrorKind::NotFound.into()));
    }
    finish(&mut out, status, err_thread, start);
    Ok(out)
}

/// What a cargo that `giong dev` starts has of the terminal that `giong dev`
/// was started from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Terminal {
    /// Cargo may have to ask for something there, such as the password of a
    /// git server. Nothing else may read there meanwhile.
    Asks,
    /// What it asks there it does not get: the kernel stops it, and it has to
    /// run again as one that [`Asks`](Terminal::Asks) ([`Outcome::asks`]). Few
    /// builds have to ask. A build script may write there.
    Written,
    /// None: `giong dev` runs in the background, or was started from none.
    /// What would ask a person says that it cannot ([`leashed_apart`]).
    None,
}

/// A cargo that `giong dev` can stop.
struct Started {
    child: Child,
    /// Stops it, with what it started.
    end: fn(&mut Child),
    /// For one that is not on a leash, which would keep it from reading at the
    /// terminal.
    with_us: Option<EndsWithUs>,
}

/// Starts `cmd`, a cargo, whose output is read.
fn begin(mut cmd: Command, terminal: Terminal) -> std::io::Result<Started> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let held = match terminal {
        Terminal::Asks => None,
        Terminal::Written => Some(leashed(cmd.get_program(), Priority::Normal)),
        Terminal::None => Some(leashed_apart(cmd.get_program())),
    };
    let held = held.map(|held| on_a_leash(&cmd, held).spawn());
    if let Some(Ok(child)) = held {
        return Ok(Started {
            child,
            end: kill_tree,
            with_us: None,
        });
    }
    // Also without a `sh` to hold the leash.
    let child = cmd.spawn()?;
    let with_us = Some(EndsWithUs::new(&child));
    Ok(Started {
        child,
        end: kill_family,
        with_us,
    })
}

/// `held`, which has the program of `cmd` on a leash ([`leashed`]), with all
/// that `cmd` was given, and its output read as that of `cmd`.
fn on_a_leash(cmd: &Command, mut held: Command) -> Command {
    held.args(cmd.get_args());
    for (name, value) in cmd.get_envs() {
        match value {
            Some(value) => held.env(name, value),
            None => held.env_remove(name),
        };
    }
    if let Some(dir) = cmd.get_current_dir() {
        held.current_dir(dir);
    }
    held.stdout(Stdio::piped()).stderr(Stdio::piped());
    held
}

/// Has cargo write the `Cargo.lock` that the workspace at `root` does not have
/// yet, as its first build would: it may fetch the index of the registry, and
/// the packages that are in git. When it fails, that build would too, for the
/// same reason. Run as a build is ([`run_for_service`]).
///
/// `cargo update --workspace` does what `cargo generate-lockfile` does where
/// there is no lock yet. Where cargo's `resolver.lockfile-path` keeps the lock
/// elsewhere there may be one, in which the second raises every version and the
/// first none.
///
/// It is given up after [`crate::store::LOCK_TIMEOUT`], but not while it may
/// ask: a person may take longer to answer, and the build would ask again.
pub fn write_lock(
    root: &Path,
    said: Option<Said>,
    terminal: Terminal,
    give_up: &mut dyn FnMut() -> bool,
) -> Result<Outcome, Failure> {
    let mut cmd = cargo();
    cmd.args(crate::store::WRITE_LOCK).current_dir(root);
    let began = Instant::now();
    let limit = (terminal != Terminal::Asks).then_some(crate::store::LOCK_TIMEOUT);
    let mut over = |_| limit.is_some_and(|limit| began.elapsed() >= limit) || give_up();
    watched(cmd, root, said, terminal, &mut over)
}

/// While it is held, a `SIGTERM` that ends the runner ends this cargo too
/// (Unix), which lets go of its lock on the build directory. What cargo
/// started comes to its own end; a git that asks for a password goes on asking.
struct EndsWithUs;

impl EndsWithUs {
    fn new(cargo: &Child) -> EndsWithUs {
        #[cfg(unix)]
        crate::unixproc::ends_with_us(crate::unixproc::A_BUILD, Some(cargo.id()));
        #[cfg(not(unix))]
        let _ = cargo;
        EndsWithUs
    }
}

impl Drop for EndsWithUs {
    fn drop(&mut self) {
        #[cfg(unix)]
        crate::unixproc::ends_with_us(crate::unixproc::A_BUILD, None);
    }
}

/// The files and directories in `list`, which cargo writes beside a program
/// (`app.d`), for make (`target/debug/app: a.rs b.sql`): what its build read
/// from disk but for the packages of a registry, with what `include_str!`
/// names and what a build script asked to be run again for. The watcher names
/// `/p/app/src/../../a.sql` as `/p/a.sql`, and so does this.
pub fn files_read(list: &str, root: &Path) -> BTreeSet<PathBuf> {
    let mut read = BTreeSet::new();
    let named = |path: PathBuf| match path.components().any(|c| c == Component::ParentDir) {
        true => watch::resolved(&path),
        false => path,
    };
    for line in list.lines() {
        // The program's own path may have a colon in it (`C:\...`).
        let Some((_, files)) = line.split_once(": ") else {
            continue;
        };
        let mut path = String::new();
        // A space in a path has a backslash before it.
        for part in files.split_inclusive(' ') {
            match part.strip_suffix("\\ ") {
                Some(start) => {
                    path.push_str(start);
                    path.push(' ');
                }
                None => {
                    path.push_str(part.trim_end_matches(' '));
                    // Relative when `build.dep-info-basedir` is set.
                    read.insert(named(root.join(std::mem::take(&mut path))));
                }
            }
        }
    }
    read
}

fn set_up(
    cmd: &mut Command,
    dir: &Path,
    subcommand: &str,
    args: &[String],
    env: &[(&str, &str)],
    bar: bool,
) {
    if bar {
        // Cargo draws its bar on a terminal only, and here it writes to a
        // pipe. Wide, since the names it builds come last and are cut first.
        cmd.env("CARGO_TERM_PROGRESS_WHEN", "always")
            .env("CARGO_TERM_PROGRESS_WIDTH", "240")
            .env("CARGO_TERM_PROGRESS_TERM_INTEGRATION", "false");
    }
    cmd.arg(subcommand)
        .arg(MESSAGE_FORMAT)
        .args(args)
        .envs(env.iter().copied())
        .current_dir(dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The unit tests build small projects inside `cargo test`: not with the
    // outer run's sanitizer flags or target directory.
    #[cfg(test)]
    crate::cmd::test::without_outer_build(cmd);
}

/// The last lines of cargo's standard error, and its warnings about a
/// manifest among them.
type Stderr = std::thread::JoinHandle<(Vec<String>, Vec<Finding>)>;

fn read_stderr(child: &mut Child, said: Option<Said>) -> Stderr {
    let stderr = child.stderr.take().expect("piped");
    std::thread::spawn(move || {
        let mut tail: Vec<String> = Vec::new();
        let mut manifest = ManifestWarnings::default();
        let lines: Box<dyn Iterator<Item = String>> = match said {
            Some(said) => Box::new(lines_without_bars(stderr, said)),
            None => Box::new(lossy_lines(stderr)),
        };
        for line in lines {
            manifest.line(&line);
            tail.push(line);
            if tail.len() > 40 {
                tail.remove(0);
            }
        }
        (tail, manifest.finish())
    })
}

fn message(line: &str, dir: &Path, out: &mut Outcome) {
    if let Ok(v) = giong_json::parse(line) {
        absorb(&v, dir, out);
    }
}

/// Whether cargo's messages have said all there is to say about the build.
/// The reason of a failure that no compiler error names (a build script that
/// ends with an error) is on cargo's standard error, which ends when cargo
/// does.
fn told(out: &Outcome) -> bool {
    match out.finished {
        Some(true) => true,
        Some(false) => out.findings.iter().any(|f| f.severity == Severity::Error),
        None => false,
    }
}

/// Gives the outcome of a build that is [`told`] without waiting for cargo to
/// exit. What it still does takes some 10 ms, in which the service can start:
/// it writes the list of the binary's sources, lets go of its lock and frees
/// its memory. What it wrote to standard error is left out of the outcome.
fn leave(out: &mut Outcome, mut child: Child, start: Instant) {
    out.ok = out.finished == Some(true);
    out.took = start.elapsed();
    out.leaving = Some(std::thread::spawn(move || {
        // First off its leash: `wait` closes the standard input it hangs on.
        let_go(&mut child);
        let _ = child.wait();
    }));
}

fn finish(out: &mut Outcome, status: ExitStatus, stderr: Stderr, start: Instant) {
    (out.stderr_tail, out.manifest) = stderr.join().unwrap_or_default();
    out.ok = status.success();
    out.took = start.elapsed();
    if !out.ok && !out.findings.iter().any(|f| f.severity == Severity::Error) {
        out.findings.push(cargo_failed(&out.stderr_tail));
    }
}

/// cargo failed before the compiler said anything, by the last lines of its
/// stderr: a manifest error, a dependency that cannot be fetched, a build
/// script that stopped.
fn cargo_failed(stderr: &[String]) -> Finding {
    let tail: Vec<String> = stderr.iter().map(|l| strip_ansi(l)).collect();
    let from = start_of_error(&tail);
    let (before, said) = tail.split_at(from.unwrap_or(0));
    // git, and the ssh it starts, say themselves why they could not fetch,
    // before cargo says that they could not. When it says something else, git
    // was answered the next time it asked. Once, however often cargo tried.
    let fetch = manifest_place(said).is_none() && said.iter().any(|l| is_of_a_fetch(l));
    let mut why: Vec<&String> = Vec::new();
    for line in before.iter().filter(|l| fetch && is_of_git(l)) {
        if !why.contains(&line) {
            why.push(line);
        }
    }
    let fix = if why.iter().any(|l| wants_a_person(l)) {
        ASK_GIT_YOURSELF
    } else if said
        .iter()
        .any(|l| l.contains("failed to authenticate when "))
    {
        HAVE_GIT_ASK
    } else {
        "fix what cargo reports (run the same cargo command by hand to see all of it)"
    };
    let title = said
        .iter()
        .find(|l| l.contains("error"))
        .map_or("cargo failed", String::as_str);
    let finding = Finding::new(Code::CARGO_FAILED, Severity::Error, title)
        .detail(
            why.into_iter()
                .chain(said)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .fix(fix);
    match manifest_place(said) {
        Some((file, line, column)) => finding.at(file, line, column),
        None => finding,
    }
}

/// Where the error begins that cargo ended with. What it was doing before
/// (`Updating crates.io index`, `Compiling thiserror v2.0.17`) says nothing of
/// it, and not each line that starts with `error` is that one:
///
/// - git has lines that start so too.
/// - Cargo shows the mistake in each Cargo.toml that it finds in a git
///   repository, in a test's of the package as well, and goes on without that
///   one. It is the cause only when cargo says next that it could not get the
///   package.
pub(crate) fn start_of_error(said: &[String]) -> Option<usize> {
    let errors = (0..said.len()).filter(|i| said[*i].starts_with("error") && !is_of_git(&said[*i]));
    let errors: Vec<usize> = errors.collect();
    let end = |n: usize| errors.get(n + 1).copied().unwrap_or(said.len());
    let mistake = |n: usize| manifest_place(&said[errors[n]..end(n)]).is_some();
    let fetch = (0..errors.len()).rfind(|n| is_of_a_fetch(&said[errors[*n]]));
    let last = fetch
        .or((0..errors.len()).find(|n| !mistake(*n)))
        .or(errors.len().checked_sub(1))?;
    // Nothing that cargo or git did stands between the mistake and the rest.
    let next = |n: &usize| {
        let mut lines = said[errors[*n]..errors[*n + 1]].iter();
        mistake(*n) && !lines.any(|l| is_status(l) || is_of_git(l))
    };
    let first = match fetch.is_some() || mistake(last) {
        true => (0..last).rev().take_while(next).last(),
        false => None,
    };
    Some(errors[first.unwrap_or(last)])
}

/// Whether cargo says in `line` what it is doing: `   Compiling syn v2.0.1`.
fn is_status(line: &str) -> bool {
    line.starts_with("    ") && line.trim_start().starts_with(char::is_uppercase)
}

/// What to do when git could not fetch for want of a password or a key: what is
/// fetched once is not asked for again.
pub const ASK_GIT_YOURSELF: &str =
    "run cargo fetch once in a terminal and answer git there, or give git a credential helper, or \
     ssh a key";

/// [`ASK_GIT_YOURSELF`] for the git that is part of cargo, which asks nobody.
const HAVE_GIT_ASK: &str =
    "give git a credential helper, or ssh-agent a key; or set net.git-fetch-with-cli = true in \
     cargo's configuration: the git command then asks for the password";

/// Whether `fix` is what to do for want of a password or a key: no change of the
/// code mends that.
pub fn asks_for_a_secret(fix: &str) -> bool {
    [ASK_GIT_YOURSELF, HAVE_GIT_ASK].contains(&fix)
}

/// Whether `line` is cargo saying that it could not get a package, or an index
/// of them.
fn is_of_a_fetch(line: &str) -> bool {
    [
        "failed to get `",
        "failed to load source",
        "nable to update ",
        "failed to fetch",
        "failed to clone",
        "failed to update submodule",
        "failed to download",
        "`git fetch ",
    ]
    .iter()
    .any(|said| line.contains(said))
}

/// Whether `line` is git, or ssh, saying that it could not ask a person for a
/// password, or that the server took none of what it got.
fn wants_a_person(line: &str) -> bool {
    [
        "fatal: could not read Username",
        "fatal: could not read Password",
        "fatal: Authentication failed",
        "Host key verification failed",
    ]
    .iter()
    .any(|start| line.starts_with(start))
        || line.contains(": Permission denied (")
}

/// Whether git, the ssh it started, or their server said `line`, of something
/// other than how far it is (`remote: Counting objects:  20% (1/5)`).
pub(crate) fn is_of_git(line: &str) -> bool {
    if let Some(server) = line.strip_prefix("remote: ") {
        return !(server.contains(" objects: ") || server.starts_with("Total "));
    }
    [
        // GitHub over ssh: `ERROR: Repository not found.`
        "ERROR: ",
        "error: RPC failed",
        "error: cannot run ",
        "error: unable to read askpass response",
        "fatal: ",
        "ssh: ",
        "Host key verification failed",
    ]
    .iter()
    .any(|start| line.starts_with(start))
        || line.contains(": Permission denied (")
        // `error: 1042 bytes of body are still expected`
        || (line.starts_with("error: ") && line.ends_with(" are still expected"))
}

/// Cargo's warnings about a manifest, from its stderr: a block that starts
/// with `warning: ` and points at a `Cargo.toml` line (` --> Cargo.toml:7:1`),
/// up to the next message or status line.
#[cfg(test)]
fn manifest_findings(lines: impl Iterator<Item = String>) -> Vec<Finding> {
    let mut m = ManifestWarnings::default();
    for l in lines {
        m.line(&l);
    }
    m.finish()
}

/// The place in a `Cargo.toml` that a message of cargo points at.
fn manifest_place(message: &[String]) -> Option<(String, u32, u32)> {
    message.iter().find_map(|l| {
        let at = l.trim_start().strip_prefix("--> ")?;
        let mut parts = at.rsplitn(3, ':');
        let column: u32 = parts.next()?.trim().parse().ok()?;
        let line: u32 = parts.next()?.parse().ok()?;
        let file = parts.next()?;
        (file == "Cargo.toml" || file.ends_with("/Cargo.toml") || file.ends_with("\\Cargo.toml"))
            .then(|| (file.to_string(), line, column))
    })
}

#[derive(Default)]
struct ManifestWarnings {
    /// The lines of the warning being read.
    block: Vec<String>,
    found: Vec<Finding>,
}

impl ManifestWarnings {
    fn line(&mut self, line: &str) {
        let line = strip_ansi(line);
        let status = is_status(&line);
        if line.starts_with("warning: ") || line.starts_with("error") || status {
            self.end();
        }
        // "warning: `x` (manifest) generated 1 warning" sums up: not one.
        let starts = line.starts_with("warning: ") && !line.contains(" generated ");
        if starts || (!self.block.is_empty() && !status) {
            self.block.push(line);
        }
    }

    fn end(&mut self) {
        let block = std::mem::take(&mut self.block);
        let Some(first) = block.first() else { return };
        let Some((file, line, column)) = manifest_place(&block) else {
            return;
        };
        let text = first.trim_start_matches("warning: ").to_string();
        // "= note: `cargo::unused_dependencies` is set to `warn` by default"
        let lint = block.iter().find_map(|l| {
            let rest = l.trim_start().strip_prefix("= note: `")?;
            let (name, _) = rest.split_once('`')?;
            name.starts_with("cargo::").then(|| name.to_string())
        });
        let title = match lint {
            Some(lint) => format!("{text} [{lint}]"),
            None => text,
        };
        let fix = block
            .iter()
            .find_map(|l| l.trim_start().strip_prefix("help: "))
            .map_or_else(
                || "cargo's message above says what to change in the manifest".to_string(),
                |h| format!("{h} (in {file})"),
            );
        self.found.push(
            Finding::new(Code::COMPILER_WARNING, Severity::Warning, title)
                .detail(block.join("\n").trim_end().to_string())
                .fix(fix)
                .at(file, line, column),
        );
    }

    fn finish(mut self) -> Vec<Finding> {
        self.end();
        self.found
    }
}

/// The lines of a stream, any bytes that are not UTF-8 replaced: a build script
/// or a test may print anything, and a reader that stopped at the first such line would
/// leave it writing into a closed pipe.
pub(crate) fn lossy_lines(stream: impl std::io::Read) -> impl Iterator<Item = String> {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    std::iter::from_fn(move || {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => None,
            Ok(_) => {
                if buf.ends_with(b"\n") {
                    buf.pop();
                    if buf.ends_with(b"\r") {
                        buf.pop();
                    }
                }
                Some(String::from_utf8_lossy(&buf).into_owned())
            }
        }
    })
}

/// [`lossy_lines`] of cargo's standard error when it draws its progress bar
/// there, without the bar. Cargo ends each bar with a carriage return and
/// writes the next bar, or a line, over it, as in
/// `Building [==>   ] 3/10: serde\r   Compiling syn v2.0.1\n`. `said` gets
/// the bars and the lines, each as soon as it is there.
fn lines_without_bars(stream: impl std::io::Read, mut said: Said) -> impl Iterator<Item = String> {
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    std::iter::from_fn(move || loop {
        let (used, end) = match reader.fill_buf() {
            Ok(bytes) => match bytes.iter().position(|b| matches!(b, b'\r' | b'\n')) {
                Some(at) => {
                    line.extend_from_slice(&bytes[..at]);
                    (at + 1, Some(bytes[at]))
                }
                None => {
                    line.extend_from_slice(bytes);
                    (bytes.len(), None)
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => (0, None),
        };
        reader.consume(used);
        if end.is_none() && used > 0 {
            continue;
        }
        if end.is_none() && line.is_empty() {
            return None;
        }
        let text = String::from_utf8_lossy(&std::mem::take(&mut line)).into_owned();
        said(&text);
        if end != Some(b'\r') {
            return Some(text);
        }
        // The end of a line that a program of Windows wrote, not of a bar:
        // only the next byte says, and it may be a long time coming.
        if reader.fill_buf().is_ok_and(|next| next.starts_with(b"\n")) {
            reader.consume(1);
            return Some(text);
        }
    })
}

/// One JSON message of cargo.
pub fn absorb(v: &Value, dir: &Path, out: &mut Outcome) {
    // `path+file:///p/shared#0.1.0`; before Cargo 1.77, `shared 0.1.0
    // (path+file:///p/shared)`.
    let id = v["package_id"].as_str().unwrap_or("");
    let from_disk = id.starts_with("path+file:") || id.contains("(path+file:");
    if let Some(manifest) = v["manifest_path"].as_str().filter(|_| from_disk) {
        if let Some(dir) = Path::new(manifest).parent() {
            if !out.local.contains(dir) {
                out.local.insert(dir.to_path_buf());
            }
        }
    }
    match v["reason"].as_str() {
        Some("build-finished") => {
            out.finished = v["success"].as_bool();
            out.over();
        }
        Some("build-script-executed") if from_disk => {
            out.scripts.remove(id);
            out.scripts_until = Some(SystemTime::now());
        }
        Some("compiler-message") => {
            if let Some((finding, rendered)) = diagnostic(&v["message"], dir) {
                // Errors first, in the order they came; `rendered` stays
                // parallel to `findings`.
                let at = if finding.severity == Severity::Error {
                    out.errors += 1;
                    out.errors - 1
                } else {
                    out.findings.len()
                };
                out.findings.insert(at, finding);
                out.rendered.insert(at, rendered);
            }
        }
        Some("compiler-artifact") => {
            // A build script is a part of its crate, not one of its own.
            let script = v["target"]["kind"][0] == "custom-build";
            if script && from_disk {
                out.scripts.insert(id.to_string());
            }
            if v["fresh"] == false && !script {
                out.compiled += 1;
            }
            if let Some(exe) = v["executable"].as_str() {
                let name = v["target"]["name"].as_str().unwrap_or("").to_string();
                out.executables.push((PathBuf::from(exe), name));
            }
        }
        _ => {}
    }
}

/// A rustc or clippy diagnostic as a finding (errors and warnings; notes and
/// the "aborting due to" summary are left out).
pub fn diagnostic(m: &Value, dir: &Path) -> Option<(Finding, String)> {
    let level = m["level"].as_str()?;
    let severity = match level {
        "error" | "error: internal compiler error" => Severity::Error,
        "warning" => Severity::Warning,
        _ => return None,
    };
    let text = m["message"].as_str().unwrap_or("").to_string();
    if text.starts_with("aborting due to")
        || text.ends_with("warnings emitted")
        || text.ends_with("warning emitted")
    {
        return None;
    }
    let lint = m["code"]["code"].as_str().unwrap_or("");
    let code = if severity == Severity::Error {
        Code::BUILD_FAILED
    } else if lint.starts_with("clippy::") {
        Code::LINT
    } else {
        Code::COMPILER_WARNING
    };
    let rendered = m["rendered"].as_str().unwrap_or(&text).to_string();
    let plain = strip_ansi(&rendered);
    let title = if lint.is_empty() {
        text.clone()
    } else {
        format!("{text} [{lint}]")
    };
    let mut f = Finding::new(code, severity, title).detail(plain.trim_end().to_string());
    f = f.fix(if lint.starts_with('E') {
        format!(
            "rustc --explain {lint} explains it; the compiler's message above says what to change"
        )
    } else if lint.starts_with("clippy::") {
        // The link clippy itself prints names the docs of the clippy that ran.
        let link = clippy_link(&plain).unwrap_or_else(|| {
            format!(
                "https://rust-lang.github.io/rust-clippy/master/#{}",
                lint.trim_start_matches("clippy::")
            )
        });
        format!("follow clippy's suggestion ({link})")
    } else {
        "the compiler's message above says what to change".to_string()
    });
    let spans = m["spans"].as_array().cloned().unwrap_or_default();
    if let Some(span) = spans.iter().find(|s| s["is_primary"] == true) {
        let file = span["file_name"].as_str().unwrap_or("").to_string();
        f = f.at(
            file,
            span["line_start"].as_u64().unwrap_or(1) as u32,
            span["column_start"].as_u64().unwrap_or(1) as u32,
        );
    }
    // Machine-applicable suggestions become edits giong fix can apply.
    let mut edits = Vec::new();
    collect_edits(m, dir, &mut edits);
    if !edits.is_empty() {
        f = f.edits(edits);
    }
    Some((f, rendered))
}

/// The lint's documentation link in clippy's message, for the version that ran.
fn clippy_link(rendered: &str) -> Option<String> {
    let at = rendered.find("https://rust-lang.github.io/rust-clippy/")?;
    let link: String = rendered[at..]
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, ')' | '>' | '`'))
        .collect();
    Some(link)
}

/// A file cargo names relative to the workspace, or under it. A rooted path
/// counts as absolute everywhere: on Windows `/home/u/x.rs` has a root but no
/// drive, and `is_absolute` alone would take it for a project file.
fn in_project(path: &Path, dir: &Path) -> bool {
    use std::path::Component;
    if path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let rooted = path
        .components()
        .next()
        .is_some_and(|c| matches!(c, Component::RootDir | Component::Prefix(_)));
    !rooted || path.starts_with(dir)
}

fn collect_edits(m: &Value, dir: &Path, edits: &mut Vec<Edit>) {
    for s in m["spans"].as_array().into_iter().flatten() {
        if s["suggestion_applicability"] == "MachineApplicable" {
            if let (Some(file), Some(start), Some(end), Some(rep)) = (
                s["file_name"].as_str(),
                s["byte_start"].as_u64(),
                s["byte_end"].as_u64(),
                s["suggested_replacement"].as_str(),
            ) {
                // Only files of the project, never of a dependency.
                if !in_project(Path::new(file), dir) {
                    continue;
                }
                edits.push(Edit {
                    file: file.to_string(),
                    start: start as usize,
                    end: end as usize,
                    replacement: rep.to_string(),
                });
            }
        }
    }
    for child in m["children"].as_array().into_iter().flatten() {
        collect_edits(child, dir, edits);
    }
}

/// Removes ANSI colour sequences.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use giong_json::json;

    #[test]
    fn diagnostics_become_findings_with_edits() {
        let m = json!({
            "level": "warning",
            "message": "unused variable: `x`",
            "code": {"code": "unused_variables"},
            "rendered": "\u{1b}[33mwarning\u{1b}[0m: unused variable: `x`\n --> src/main.rs:2:9\n",
            "spans": [{"file_name": "src/main.rs", "line_start": 2, "column_start": 9,
                       "is_primary": true, "byte_start": 20, "byte_end": 21,
                       "suggestion_applicability": null, "suggested_replacement": null}],
            "children": [{"level": "help", "message": "prefix it", "spans": [
                {"file_name": "src/main.rs", "byte_start": 20, "byte_end": 21, "is_primary": true,
                 "suggestion_applicability": "MachineApplicable", "suggested_replacement": "_x"}]}]
        });
        let (f, rendered) = diagnostic(&m, Path::new("/p")).unwrap();
        assert_eq!(f.severity, Severity::Warning);
        assert_eq!(f.code, Code::COMPILER_WARNING);
        assert_eq!(f.title, "unused variable: `x` [unused_variables]");
        assert!(f.detail.starts_with("warning: unused variable"));
        assert_eq!(f.place.as_ref().unwrap().line, 2);
        assert!(f.fixable);
        assert_eq!(f.edits[0].replacement, "_x");
        assert!(rendered.contains('\u{1b}'));
    }

    #[test]
    fn errors_come_first_and_summaries_are_dropped() {
        let mut out = Outcome::default();
        let warn = json!({"reason": "compiler-message", "message": {"level": "warning", "message": "w", "spans": []}});
        let err = json!({"reason": "compiler-message", "message": {"level": "error", "message": "mismatched types", "code": {"code": "E0308"}, "spans": []}});
        let summary = json!({"reason": "compiler-message", "message": {"level": "error", "message": "aborting due to 1 previous error", "spans": []}});
        let exe = json!({"reason": "compiler-artifact", "executable": "/p/target/debug/app", "target": {"name": "app"}});
        for v in [&warn, &err, &summary, &exe] {
            absorb(v, Path::new("/p"), &mut out);
        }
        assert_eq!(out.findings.len(), 2);
        assert_eq!(out.findings[0].title, "mismatched types [E0308]");
        assert!(out.findings[0].fix.contains("rustc --explain E0308"));
        assert_eq!(
            out.executables,
            [(PathBuf::from("/p/target/debug/app"), "app".to_string())]
        );
    }

    #[test]
    fn incremental_builds_come_back_unless_the_user_turned_them_off() {
        let asks = |vars: &[(&str, &str)], file: &str| {
            let env = |key: &str| {
                let var = vars.iter().find(|(k, _)| *k == key);
                var.map(|(_, v)| v.to_string())
            };
            let asks = |profiles| only_ci_says_so(&env, std::iter::once(file.into()), profiles);
            // Nothing below is about the tests alone.
            assert_eq!(asks(FOR_DEV), asks(FOR_TESTS), "{vars:?} {file}");
            asks(FOR_DEV)
        };
        assert!(!asks(&[], ""));
        // Cargo takes any value for a CI, an empty one too.
        for ci in ["1", "true", "false", ""] {
            assert!(asks(&[("CI", ci)], ""), "CI={ci:?}");
        }
        assert!(asks(&[("CI", "1")], "[profile.dev]\nincremental = true\n"));
        assert!(!asks(
            &[("CI", "1")],
            "[profile.dev]\nincremental = false\n"
        ));
        for chosen in [
            ("CARGO_INCREMENTAL", "0"),
            ("CARGO_INCREMENTAL", "1"),
            ("CARGO_BUILD_INCREMENTAL", "false"),
            ("CARGO_PROFILE_DEV_INCREMENTAL", "false"),
            ("RUSTC_WRAPPER", "/usr/bin/sccache"),
            ("CARGO_BUILD_RUSTC_WRAPPER", "sccache"),
        ] {
            assert!(!asks(&[("CI", "1"), chosen], ""), "{chosen:?}");
        }
        // Empty is cargo's way to name none.
        assert!(asks(&[("CI", "1"), ("RUSTC_WRAPPER", "")], ""));
        let sccache = "[build]\nrustc-wrapper = \"sccache\"\n";
        assert!(!asks(&[("CI", "1")], sccache));

        // What is said for the tests counts for them, and not for the service.
        for (vars, file) in [
            (vec!["CI"], "[profile.test]\nincremental = false\n"),
            (vec!["CI", "CARGO_PROFILE_TEST_INCREMENTAL"], ""),
        ] {
            let env = |key: &str| vars.contains(&key).then(|| "false".to_string());
            let asks = |profiles| only_ci_says_so(&env, std::iter::once(file.into()), profiles);
            assert!(asks(FOR_DEV) && !asks(FOR_TESTS), "{vars:?} {file}");
        }
    }

    /// Every message names its package: those read from disk are told from
    /// the registry's and git's, in the form of an older cargo too.
    #[test]
    fn a_build_names_the_packages_it_read_from_disk() {
        let mut out = Outcome::default();
        for (id, manifest) in [
            ("path+file:///p/app#0.1.0", "/p/app/Cargo.toml"),
            (
                "path+file:///p/shared#renamed@0.1.0",
                "/p/shared/Cargo.toml",
            ),
            ("old 0.1.0 (path+file:///p/old)", "/p/old/Cargo.toml"),
            (
                "registry+https://github.com/rust-lang/crates.io-index#libc@0.2.1",
                "/home/u/.cargo/registry/src/libc-0.2.1/Cargo.toml",
            ),
            ("git+https://h/x#0.1.0", "/home/u/.cargo/git/x/Cargo.toml"),
        ] {
            let message =
                json!({"reason": "compiler-artifact", "package_id": id, "manifest_path": manifest});
            absorb(&message, Path::new("/p/app"), &mut out);
        }
        let want = ["/p/app", "/p/old", "/p/shared"].map(PathBuf::from);
        assert_eq!(out.local, BTreeSet::from(want));
    }

    /// The scripts of packages read from disk count, until each has run. One
    /// that failed is not named again: the end of the build tells of it.
    #[test]
    fn a_build_says_until_when_the_scripts_of_the_project_ran() {
        let app = "path+file:///p/app#0.1.0";
        let libc = "registry+https://github.com/rust-lang/crates.io-index#libc@0.2.1";
        let compiled = |id: &str, kind: &str| json!({"reason": "compiler-artifact", "package_id": id, "target": {"kind": [kind]}});
        let ran = |id: &str| json!({"reason": "build-script-executed", "package_id": id});
        let end = json!({"reason": "build-finished", "success": true});
        let until = |messages: &[Value]| {
            let mut out = Outcome::default();
            for message in messages {
                absorb(message, Path::new("/p/app"), &mut out);
            }
            out.scripts_until
        };
        let theirs = [
            compiled(libc, "custom-build"),
            ran(libc),
            compiled(app, "bin"),
            end.clone(),
        ];
        assert_eq!(until(&theirs), None);
        assert!(until(&[ran(app)]).is_some());
        assert_eq!(until(&[compiled(app, "custom-build")]), None);
        assert!(until(&[compiled(app, "custom-build"), end.clone()]).is_some());
        // The compiler ran after it: the end of the build is not its end.
        let mut out = Outcome::default();
        for message in [compiled(app, "custom-build"), ran(app)] {
            absorb(&message, Path::new("/p/app"), &mut out);
        }
        let had = out.scripts_until;
        absorb(&end, Path::new("/p/app"), &mut out);
        assert_eq!(out.scripts_until, had);
    }

    /// As cargo writes them: the program, a colon, and the paths with each
    /// space escaped. A file outside the package has the way there in its
    /// path, which no other name of it has.
    #[test]
    fn the_files_a_program_was_built_from_are_read_from_cargos_list() {
        let root = Path::new("/p/my app");
        let list = "/p/my\\ app/target/debug/app: /p/my\\ app/src/../../a\\ \\ b.sql \
                    /p/my\\ app/src/main.rs build.rs\n\n";
        let want = ["/p/a  b.sql", "/p/my app/build.rs", "/p/my app/src/main.rs"];
        let got = files_read(list, root);
        assert_eq!(got, BTreeSet::from(want.map(PathBuf::from)));
        assert_eq!(files_read("", root), BTreeSet::new());
    }

    #[test]
    fn edits_outside_the_project_are_ignored() {
        let m = json!({"level": "warning", "message": "m", "spans": [
            {"file_name": "/home/u/.cargo/registry/x.rs", "byte_start": 1, "byte_end": 2, "is_primary": true,
             "suggestion_applicability": "MachineApplicable", "suggested_replacement": "y"}]});
        let (f, _) = diagnostic(&m, Path::new("/p")).unwrap();
        assert!(!f.fixable);
    }

    #[test]
    fn clippy_links_name_the_version_that_ran() {
        let text = "warning: x\n  = help: for further information visit https://rust-lang.github.io/rust-clippy/rust-1.97.0/index.html#len_zero\n";
        assert_eq!(
            clippy_link(text).as_deref(),
            Some("https://rust-lang.github.io/rust-clippy/rust-1.97.0/index.html#len_zero")
        );
        assert_eq!(clippy_link("warning: x"), None);
    }

    #[test]
    fn only_project_files_take_edits() {
        let p = Path::new("/p");
        assert!(in_project(Path::new("src/main.rs"), p));
        assert!(in_project(Path::new("/p/src/main.rs"), p));
        assert!(!in_project(Path::new("/home/u/.cargo/registry/x.rs"), p));
        assert!(!in_project(Path::new("../other/src/lib.rs"), p));
        assert!(!in_project(Path::new("src/../../x.rs"), p));
    }

    /// Cargo's own lints (`cargo::unused_dependencies`, Cargo 1.100) are
    /// text on stderr, not JSON messages: each becomes a warning at its
    /// manifest line, and nothing else cargo says does.
    #[test]
    fn cargo_lints_on_stderr_become_findings() {
        let stderr = "    Checking ud v0.1.0 (/p)\n\
            warning: unused dependency `dep`\n \
            --> Cargo.toml:7:1\n  |\n7 | dep = { path = \"dep\" }\n  | ^^^^^^^^^^^^^^^^^^^^^^\n  |\n  \
            = note: `cargo::unused_dependencies` is set to `warn` by default\n\
            help: consider removing the dependency on `dep`\n\
            warning: `ud` (manifest) generated 1 warning\n\
            warning: some/other/thing.rs is not a manifest\n --> src/main.rs:1:1\n\
            warning: unused manifest key: package.colour\n\
            \u{1b}[33mwarning\u{1b}[0m: unused dependency `b`\n --> member/Cargo.toml:9:1\n\
            \u{20}   Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.16s\n";
        let found = manifest_findings(stderr.lines().map(String::from));
        assert_eq!(found.len(), 2, "{found:?}");
        let f = &found[0];
        assert_eq!(f.severity, Severity::Warning);
        assert_eq!(f.code, Code::COMPILER_WARNING);
        assert_eq!(
            f.title,
            "unused dependency `dep` [cargo::unused_dependencies]"
        );
        let place = f.place.as_ref().unwrap();
        assert_eq!(
            (place.file.as_str(), place.line, place.column),
            ("Cargo.toml", 7, 1)
        );
        assert!(f.detail.contains("dep = { path"), "{}", f.detail);
        assert!(
            f.fix.contains("consider removing the dependency"),
            "{}",
            f.fix
        );
        assert!(!f.detail.contains("generated 1 warning"), "{}", f.detail);
        let place = found[1].place.as_ref().unwrap();
        assert_eq!((place.file.as_str(), place.line), ("member/Cargo.toml", 9));
        assert_eq!(found[1].title, "unused dependency `b`");
    }

    /// What cargo writes to a pipe when it is asked for its bar there, with
    /// a line end of Windows and a line that is cut off.
    #[test]
    fn the_progress_bar_is_told_and_is_in_no_line() {
        use std::sync::{Arc, Mutex};
        let stderr = b"   Compiling a v0.1.0\n    Building [>  ] 0/2: a   \r    \
            Building [=> ] 1/2: b   \rwarning: unused\r\nCMake Error [x]: no\r\n    Finished\r\nlast";
        let told = Arc::new(Mutex::new(Vec::new()));
        let said = {
            let told = Arc::clone(&told);
            Box::new(move |text: &str| told.lock().unwrap().push(text.trim().to_string()))
        };
        let lines: Vec<String> = lines_without_bars(&stderr[..], said).collect();
        assert_eq!(
            lines,
            [
                "   Compiling a v0.1.0",
                "warning: unused",
                "CMake Error [x]: no",
                "    Finished",
                "last"
            ]
        );
        let told = told.lock().unwrap();
        assert_eq!(
            told[1..3],
            ["Building [>  ] 0/2: a", "Building [=> ] 1/2: b"]
        );
        assert_eq!(told.len(), 7);
    }

    #[test]
    fn a_failure_of_cargo_starts_at_its_error_and_has_its_place() {
        let lines = |s: &str| s.lines().map(String::from).collect::<Vec<_>>();
        let f = cargo_failed(&lines(
            "    Updating crates.io index\n   Compiling thiserror v2.0.17\n\
             \u{1b}[1m\u{1b}[31merror\u{1b}[0m: failed to run custom build command for `shop`\n\n\
             Caused by:\n  migrations/2_x.sql: the name is not NNNN_name.sql",
        ));
        assert_eq!(
            f.title,
            "error: failed to run custom build command for `shop`"
        );
        assert!(f.detail.starts_with("error: failed to run"), "{}", f.detail);
        assert!(f.detail.ends_with("not NNNN_name.sql"), "{}", f.detail);
        assert!(f.place.is_none());

        let f = cargo_failed(&lines(
            "error: key with no value, expected `=`\n --> Cargo.toml:12:6\n   |\n12 | giong\n   |      ^",
        ));
        let place = f.place.as_ref().unwrap();
        assert_eq!(
            (place.file.as_str(), place.line, place.column),
            ("Cargo.toml", 12, 6)
        );
        // The same of a dependency, which cargo cannot get then.
        let mistake = "error: string values must be quoted, expected literal string";
        let f = cargo_failed(&lines(&format!(
            "{mistake}\n --> ../deeper/Cargo.toml:2:8\n  |\n2 | name = deeper\n  |        \
             ^^^^^^\nerror: failed to get `deeper` as a dependency of package `shared v0.1.0`"
        )));
        assert_eq!(f.title, mistake);
        assert_eq!(f.place.map(|p| (p.line, p.column)), Some((2, 8)));
        // What git said of it comes first.
        let git = "fatal: could not read Username for 'https://git.example': No such device or \
                   address";
        let f = cargo_failed(&lines(&format!(
            "    Updating git repository `https://git.example/shop`\n{git}\nerror: failed to \
             get `shop` as a dependency of package `web v0.1.0`"
        )));
        assert!(f.title.starts_with("error: failed to get `shop`"));
        assert!(f.detail.starts_with(git), "{}", f.detail);
        assert_eq!(f.detail.lines().count(), 2, "{}", f.detail);
        assert_eq!(f.fix, ASK_GIT_YOURSELF);

        // Once, however often cargo tried, and the server's own words too.
        let ssh = "ERROR: Repository not found.\nfatal: Could not read from remote repository.\n";
        let f = cargo_failed(&lines(&format!("{ssh}{ssh}error: failed to get `shop`")));
        assert_eq!(f.detail, format!("{ssh}error: failed to get `shop`"));
        assert_ne!(f.fix, ASK_GIT_YOURSELF);

        // git has errors of its own.
        let askpass = "error: unable to read askpass response from /bin/false";
        let tried = "warning: spurious network error (1 tries remaining): process failed";
        let got = "error: failed to get `shop` as a dependency of package `web`";
        let f = cargo_failed(&lines(&format!(
            "{askpass}\n{git}\n{tried}\n{askpass}\n{git}\n{got}\n\nCaused by:\n  failed to load source"
        )));
        assert_eq!(f.title, got);
        assert!(
            f.detail.starts_with(&format!("{askpass}\n{git}\n{got}")),
            "{}",
            f.detail
        );
        assert_eq!(f.fix, ASK_GIT_YOURSELF);

        // The git in cargo asks nobody.
        let f = cargo_failed(&lines(&format!(
            "{got}\n\nCaused by:\n  failed to authenticate when downloading repository"
        )));
        assert_eq!(f.fix, HAVE_GIT_ASK);

        // A mistake that cargo shows and goes on without: the Cargo.toml of a
        // test in a git repository. It is not why something else failed.
        let skipped = "error: unclosed table, expected `]`\n --> \
                       ../home/git/checkouts/a/tests/bad/Cargo.toml:1:9\n  |\n1 | [package\n  |         ^\n";
        let updating = "    Updating git repository `https://git.example/shop`\n";
        let f = cargo_failed(&lines(&format!("{skipped}{updating}{git}\n{got}")));
        assert_eq!(f.detail, format!("{git}\n{got}"));
        assert_eq!((f.fix.as_str(), f.place), (ASK_GIT_YOURSELF, None));
        let script = "error: failed to run custom build command for `web`\n  no openssl here";
        for between in ["", "   Compiling web v0.1.0\n"] {
            let f = cargo_failed(&lines(&format!("{skipped}{between}{script}")));
            assert_eq!((f.detail.as_str(), f.place), (script, None));
        }
        // It is, with all that cargo shows, when that is the package's own.
        let own = skipped.replace("/tests/bad", "");
        let f = cargo_failed(&lines(&format!("{git}\n{own}{skipped}{got}")));
        assert_eq!(f.detail, format!("{own}{skipped}{got}"));
        assert_ne!(f.fix, ASK_GIT_YOURSELF);
        let place = f.place.unwrap().file;
        assert_eq!(place, "../home/git/checkouts/a/Cargo.toml");
        // git's, in a transfer that broke off once.
        let broken = "error: 1042 bytes of body are still expected\n";
        let f = cargo_failed(&lines(&format!("{broken}{script}")));
        assert_eq!(f.detail, script);

        // Asked once more, git got the right password: that is not why.
        let f = cargo_failed(&lines(&format!(
            "{git}\n   Compiling web v0.1.0\nerror: failed to run custom build command for \
             `web`\n  no openssl here"
        )));
        assert!(!f.detail.contains("fatal"), "{}", f.detail);
        assert_ne!(f.fix, ASK_GIT_YOURSELF);

        // Not how far it was with another package.
        let far = [
            "Enumerating objects: 5, done.        ",
            "Counting objects:  20% (1/5)        ",
            "Compressing objects: 100% (3/3), done.        ",
            "Total 5 (delta 0), reused 0 (delta 0), pack-reused 0        ",
        ];
        for line in far {
            assert!(!is_of_git(&format!("remote: {line}")), "{line}");
        }
        assert!(is_of_git("remote: Invalid username or token."));

        // Without a line that starts with it, all of what cargo said.
        let f = cargo_failed(&lines("one\ntwo"));
        assert_eq!(
            (f.title.as_str(), f.detail.as_str()),
            ("cargo failed", "one\ntwo")
        );
    }

    /// Asked to end before it began, a build starts no cargo: this one could
    /// not even be started.
    #[test]
    fn a_build_that_is_over_before_it_begins_starts_no_cargo() {
        let nowhere = Path::new("/nonexistent/giong");
        let built = run_for_service(
            nowhere,
            "build",
            &[],
            &[],
            None,
            Terminal::None,
            &mut |_| true,
        );
        assert!(built.unwrap().given_up);
        let written = write_lock(nowhere, None, Terminal::None, &mut || true);
        assert!(written.unwrap().given_up);
        assert!(write_lock(nowhere, None, Terminal::None, &mut || false).is_err());
    }

    /// `giong dev` says how far a first build is by this count.
    #[test]
    fn crates_compiled_are_counted_without_fresh_ones_and_build_scripts() {
        let mut out = Outcome::default();
        for (fresh, kind) in [
            (false, "lib"),
            (true, "lib"),
            (false, "custom-build"),
            (false, "bin"),
        ] {
            let artifact = json!({"reason": "compiler-artifact", "fresh": fresh,
                                  "target": {"kind": [kind], "name": "x"}, "executable": null});
            absorb(&artifact, Path::new("/p"), &mut out);
        }
        assert_eq!(out.compiled, 2);
    }

    #[test]
    fn ansi_is_stripped() {
        assert_eq!(
            strip_ansi("\u{1b}[1m\u{1b}[31merror\u{1b}[0m: x"),
            "error: x"
        );
    }
}
