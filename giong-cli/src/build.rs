//! Runs `cargo build` / `cargo check` / `cargo clippy` with JSON messages and
//! turns the compiler's diagnostics into findings.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use giong_json::Value;

use crate::buildbox::{self, Build, Switch, Unready};
use crate::code::Code;
use crate::leash::{kill_tree, leashed, let_go, Priority};
use crate::project::{cargo, cargo_missing};
use crate::report::{Edit, Failure, Finding, Severity};

/// What one cargo run produced.
#[derive(Debug, Default)]
pub struct Outcome {
    pub ok: bool,
    pub findings: Vec<Finding>,
    /// Rendered diagnostics, for people, errors first.
    pub rendered: Vec<String>,
    /// Programs that `cargo build` built (path, target name): in the build
    /// sandbox, those that are where cargo puts them.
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
    /// ([`run_unless`], [`run_for_service`]). Cargo holds its lock on the
    /// build directory for a part of it.
    pub leaving: Option<std::thread::JoinHandle<()>>,
    /// How many crates were compiled so far, not those that were fresh.
    pub compiled: usize,
    /// What the build sandbox refused that no build needs. That is told also
    /// when the files are newer than the build: a script that has been there
    /// may ask for nothing the next time.
    pub alarms: Vec<Finding>,
    /// The build was given up ([`run_unless`]), and this is only the alarms, or
    /// its time was over ([`run_showing`]), and this is what it came to.
    pub given_up: bool,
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

/// How often [`run_unless`] asks whether to give the build up.
const ASK_EVERY: Duration = Duration::from_millis(25);

/// Called with what cargo says while it runs: each line of its standard
/// error, and its progress bar each time it is drawn.
pub type Said = Box<dyn FnMut(&str) + Send>;

/// `cargo <subcommand> --message-format=json <args>` in `dir`, in the build
/// sandbox when `switch` is on.
pub fn run(
    dir: &Path,
    subcommand: &str,
    args: &[String],
    switch: &Switch,
) -> Result<Outcome, Failure> {
    let start = Instant::now();
    let sandbox = Build::prepare(dir, subcommand, args, switch);
    let mut out = run_showing(dir, subcommand, args, &[], sandbox, |_| {}, None)?;
    out.took = start.elapsed();
    Ok(out)
}

/// [`run`] of a build that is prepared, with variables added to cargo's
/// environment, and each line that cargo itself writes given to `show` as it
/// comes. It is given up at `until`.
pub fn run_showing(
    dir: &Path,
    subcommand: &str,
    args: &[String],
    env: &[(&str, &str)],
    sandbox: Result<Build, Unready>,
    show: fn(&str),
    until: Option<Instant>,
) -> Result<Outcome, Failure> {
    let start = Instant::now();
    let sandbox = match sandbox {
        Ok(sandbox) => sandbox,
        Err(why) => return no_build(why),
    };
    let mut run = Running::new(dir, subcommand, args, env, sandbox);
    run.to_the_end = true;
    run.until = until;
    run.complete(show, &mut |_| {}, start)
}

/// [`run`] with variables added to cargo's environment, for a build whose
/// binary is started next: the outcome is given as soon as cargo says that
/// the build is done ([`Running::told`]). `tell` is called again and again
/// until then, at least every [`ASK_EVERY`], with how many crates cargo has
/// compiled: the first build of a project can take minutes, and cargo prints
/// nothing to a pipe. With `said`, it is asked for its progress bar there.
pub fn run_for_service(
    dir: &Path,
    subcommand: &str,
    args: &[String],
    env: &[(&str, &str)],
    switch: &Switch,
    said: Option<Said>,
    tell: &mut dyn FnMut(usize),
) -> Result<Outcome, Failure> {
    let start = Instant::now();
    let mut said = said;
    match prepare_telling(dir, subcommand, args, switch, &mut said) {
        Ok(sandbox) => {
            let mut run = Running::new(dir, subcommand, args, env, sandbox);
            run.said = said;
            run.complete(|_| {}, tell, start)
        }
        Err(why) => no_build(why),
    }
}

/// [`Build::prepare`], with what its cargo says told to `said` as well: for a
/// build in the sandbox that one fetches what is missing, and has git ask for a
/// password.
fn prepare_telling(
    dir: &Path,
    subcommand: &str,
    args: &[String],
    switch: &Switch,
    said: &mut Option<Said>,
) -> Result<Build, Unready> {
    let mut show = |line: &str| {
        if let Some(said) = said {
            said(line);
        }
    };
    Build::prepare_until(dir, subcommand, args, switch, None, &mut show)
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

/// [`run_for_service`], but given up, with every process cargo started, as soon as
/// `give_up` says so (then `None`, or what [`Outcome::alarm`] is about). It is
/// asked every [`ASK_EVERY`].
pub fn run_unless(
    dir: &Path,
    subcommand: &str,
    args: &[String],
    env: &[(&str, &str)],
    switch: &Switch,
    said: Option<Said>,
    give_up: &mut dyn FnMut() -> bool,
) -> Result<Option<Outcome>, Failure> {
    let start = Instant::now();
    let mut said = said;
    let sandbox = match prepare_telling(dir, subcommand, args, switch, &mut said) {
        Ok(sandbox) => sandbox,
        Err(why) => return no_build(why).map(Some),
    };
    let mut run = Running::new(dir, subcommand, args, env, sandbox);
    run.said = said;
    let boxed = run.sandbox.is_boxed();
    let mut cmd = run.command();
    let spawned = if boxed {
        in_a_group(&mut cmd).spawn()
    } else {
        on_a_leash(&cmd).spawn()
    };
    let mut child = match spawned {
        Ok(child) => child,
        // No `sh` to hold the leash.
        Err(_) => return run.complete(|_| {}, &mut |_| {}, start).map(Some),
    };
    let err_thread = read_stderr(&mut child, |_| {}, run.said.take(), boxed);
    let read = stdout_lines(&mut child);
    let mut asked = Instant::now();
    loop {
        match read.recv_timeout(ASK_EVERY.saturating_sub(asked.elapsed())) {
            Ok(line) => run.message(&line),
            Err(RecvTimeoutError::Timeout) => {}
            // Cargo's messages end when cargo does.
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if run.told() {
            return run.leave(child, start).map(Some);
        }
        if asked.elapsed() >= ASK_EVERY {
            if give_up() {
                stop(&mut child, boxed);
                return Ok(run.given_up(start));
            }
            asked = Instant::now();
        }
    }
    let_go(&mut child);
    let status = child.wait().map_err(cargo_missing)?;
    // What `sh` says when there is no such program.
    if status.code() == Some(127) && run.out.findings.is_empty() && !boxed {
        return Err(cargo_missing(std::io::ErrorKind::NotFound.into()));
    }
    run.finish(status, err_thread, start).map(Some)
}

/// `cmd`, a build in the sandbox, for [`kill_tree`]: it needs no leash, as it
/// ends when this process does ([`Build::cargo`]).
fn in_a_group(cmd: &mut Command) -> &mut Command {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    cmd.stdin(Stdio::null())
}

/// Ends a build, in the sandbox if it is `boxed`, with all that it started.
fn stop(child: &mut Child, boxed: bool) {
    if !boxed || !ends(child) {
        kill_tree(child);
    }
}

/// Has a build in the sandbox end, and waits until nothing of it is left: a
/// build script's process can be outside the group that [`kill_tree`] kills,
/// and the next build shall not find it at work. False when that takes longer
/// than it can.
fn ends(child: &mut Child) -> bool {
    #[cfg(unix)]
    crate::unixproc::terminate(child.id());
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        match child.try_wait() {
            Ok(None) => std::thread::sleep(Duration::from_millis(1)),
            ended => return ended.is_ok(),
        }
    }
    false
}

/// `cmd` on a leash ([`leashed`]).
fn on_a_leash(cmd: &Command) -> Command {
    let mut held = leashed(cmd.get_program(), Priority::Normal);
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

/// One run of cargo, and what it has said so far.
struct Running<'a> {
    dir: &'a Path,
    subcommand: &'a str,
    args: &'a [String],
    env: &'a [(&'a str, &'a str)],
    sandbox: Build,
    /// Whether the outcome waits for cargo to exit ([`Running::told`]).
    to_the_end: bool,
    /// When a build that [`complete`](Self::complete) waits for is given up.
    until: Option<Instant>,
    /// Told what cargo says, and its progress bar, until cargo runs.
    said: Option<Said>,
    out: Outcome,
    /// The macros of others that had a say in it ([`Build::strangers`]).
    strangers: Vec<String>,
}

impl<'a> Running<'a> {
    fn new(
        dir: &'a Path,
        subcommand: &'a str,
        args: &'a [String],
        env: &'a [(&'a str, &'a str)],
        sandbox: Build,
    ) -> Running<'a> {
        Running {
            dir,
            subcommand,
            args,
            env,
            // What the sandbox refused is known when nothing runs in it any
            // more. And the line that says that the build is done can be a
            // macro's: cargo passes on what a compiler prints.
            to_the_end: sandbox.is_boxed(),
            until: None,
            said: None,
            sandbox,
            out: Outcome::default(),
            strangers: Vec::new(),
        }
    }

    fn command(&self) -> Command {
        let mut cmd = self.sandbox.cargo();
        if self.said.is_some() {
            // Cargo draws its bar on a terminal only, and here it writes to a
            // pipe. Wide, since the names it builds come last and are cut first.
            cmd.env("CARGO_TERM_PROGRESS_WHEN", "always")
                .env("CARGO_TERM_PROGRESS_WIDTH", "240")
                .env("CARGO_TERM_PROGRESS_TERM_INTEGRATION", "false");
        }
        cmd.arg(self.subcommand)
            .arg(MESSAGE_FORMAT)
            .args(self.args)
            .envs(self.env.iter().copied())
            .current_dir(self.dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // The unit tests build small projects inside `cargo test`: not with the
        // outer run's sanitizer flags or target directory.
        #[cfg(test)]
        crate::cmd::test::without_outer_build(&mut cmd);
        cmd
    }

    /// Up to cargo's exit, or up to the message that says all ([`Running::told`]).
    fn complete(
        mut self,
        show: fn(&str),
        tell: &mut dyn FnMut(usize),
        start: Instant,
    ) -> Result<Outcome, Failure> {
        let mut child = self.command().spawn().map_err(cargo_missing)?;
        let said = self.said.take();
        let err_thread = read_stderr(&mut child, show, said, self.sandbox.is_boxed());
        let lines = stdout_lines(&mut child);
        loop {
            match lines.recv_timeout(ASK_EVERY) {
                Ok(line) => self.message(&line),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if self.told() {
                return self.leave(child, start);
            }
            if self.until.is_some_and(|t| Instant::now() >= t) {
                stop(&mut child, self.sandbox.is_boxed());
                self.out.given_up = true;
                return self.outcome(false, start);
            }
            tell(self.out.compiled);
        }
        let status = child.wait().map_err(cargo_missing)?;
        self.finish(status, err_thread, start)
    }

    /// Whether cargo's messages have said all there is to say about the build.
    /// The reason of a failure that no compiler error names (a build script that
    /// ends with an error) is on cargo's standard error, which ends when cargo
    /// does.
    fn told(&self) -> bool {
        match self.out.finished {
            _ if self.to_the_end => false,
            Some(true) => true,
            Some(false) => (self.out.findings.iter()).any(|f| f.severity == Severity::Error),
            None => false,
        }
    }

    /// Gives the outcome of a build that is [`told`](Self::told) without
    /// waiting for cargo to exit. What it still does takes some 10 ms, in which
    /// the service can start: it writes the list of the binary's sources, lets go
    /// of its lock and frees its memory. What it wrote to standard error is left
    /// out of the outcome.
    fn leave(self, mut child: Child, start: Instant) -> Result<Outcome, Failure> {
        let ok = self.out.finished == Some(true);
        let mut out = self.outcome(ok, start)?;
        out.leaving = Some(std::thread::spawn(move || {
            // First off its leash: `wait` closes the standard input it hangs on.
            let_go(&mut child);
            let _ = child.wait();
        }));
        Ok(out)
    }

    fn message(&mut self, line: &str) {
        if let Ok(v) = giong_json::parse(line) {
            absorb(&v, self.dir, &self.sandbox, &mut self.out);
            self.strangers
                .extend(self.sandbox.strangers(std::iter::once(&v)));
        }
    }

    /// Of a build that was given up: only what no build needs, if the sandbox
    /// refused that before. All else is older than the files.
    fn given_up(self, start: Instant) -> Option<Outcome> {
        let refused = self.sandbox.alarms();
        let mut out = Outcome {
            alarms: refused.clone(),
            given_up: true,
            took: start.elapsed(),
            ..Outcome::default()
        };
        (!refused.is_empty()).then(|| {
            put_refused(&mut out, refused);
            out
        })
    }

    fn finish(
        mut self,
        status: ExitStatus,
        stderr: Stderr,
        start: Instant,
    ) -> Result<Outcome, Failure> {
        (self.out.stderr_tail, self.out.manifest) = stderr.join().unwrap_or_default();
        self.outcome(status.success(), start)
    }

    /// The outcome, once cargo has said all of it: `ok` if the build succeeded.
    fn outcome(self, ok: bool, start: Instant) -> Result<Outcome, Failure> {
        let Running {
            subcommand,
            args,
            sandbox,
            mut out,
            strangers,
            ..
        } = self;
        out.ok = ok;
        out.took = start.elapsed();
        if !strangers.is_empty() {
            // The words stay, as the compiler's; an edit would be taken for
            // something giong stands for (`"fixable": true`).
            for f in &mut out.findings {
                f.edits.clear();
                f.fixable = false;
            }
        }
        if sandbox.is_boxed() {
            let refused = sandbox.refused();
            // Each one failed cargo already, but for a log that is gone.
            out.ok &= refused.is_empty();
            out.alarms = sandbox.alarms();
            put_refused(&mut out, refused);
        }
        // `cargo test` and `cargo bench` name programs that nothing here starts.
        let said = std::mem::take(&mut out.executables);
        if out.ok && subcommand == "build" {
            let release = args.iter().any(|a| a == "--release");
            out.executables = sandbox.programs(if release { "release" } else { "debug" }, said)?;
        }
        let said_why = out.findings.iter().any(|f| f.severity == Severity::Error);
        if !out.ok && !said_why && !out.given_up {
            let failed = cargo_failed(&out.stderr_tail);
            out.findings.push(if sandbox.is_boxed() {
                failed.fix(IN_THE_SANDBOX)
            } else {
                failed
            });
        }
        Ok(out)
    }
}

/// The outcome of a build that did not begin, for `why`. Where that is what
/// cargo says about the project's manifests, it is told as by the build's own
/// cargo, with the place and all the reason.
pub fn not_begun(dir: &Path, why: Failure) -> Result<Outcome, Failure> {
    let mut cmd = cargo();
    cmd.args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(dir);
    match why.code {
        Code::CARGO_FAILED => match cmd.output() {
            // As without a sandbox: whether there is one is not known.
            Ok(out) if !out.status.success() => Ok(ended_early(&out.stderr, None)),
            _ => Err(why),
        },
        _ => Err(why),
    }
}

/// What to do about a cargo that failed in the sandbox.
const IN_THE_SANDBOX: &str =
    "fix what cargo reports (cargo run by hand builds outside the sandbox)";

/// What to do about a crate that cargo does not get there.
const FETCH: &str =
    "run cargo fetch while there is a network: in the sandbox giong asks cargo about all that the \
     project names, also crates that this build does not use; or, if you trust the crates that it \
     uses, build with --no-sandbox";

/// The outcome of a build that never was one, since cargo cannot read a
/// manifest or get a dependency, or not in time: as when the build's own cargo
/// says so.
fn no_build(why: Unready) -> Result<Outcome, Failure> {
    match why {
        Unready::Cargo(said) => {
            let lacks = String::from_utf8_lossy(&said).contains(buildbox::NO_DOWNLOAD);
            let fix = if lacks { FETCH } else { IN_THE_SANDBOX };
            Ok(ended_early(&said, Some(fix)))
        }
        Unready::Late => Ok(Outcome {
            given_up: true,
            ..Outcome::default()
        }),
        Unready::Failure(f) => Err(f),
    }
}

/// The outcome of a cargo that wrote `said` to its standard error and ended
/// before it built anything.
fn ended_early(said: &[u8], fix: Option<&str>) -> Outcome {
    // A manifest that cargo cannot read is shown in it, and may be another's.
    let (stderr_tail, manifest) = read_lines(said, |_| {}, None, true);
    let failed = cargo_failed(&stderr_tail);
    Outcome {
        findings: vec![match fix {
            Some(fix) => failed.fix(fix),
            None => failed,
        }],
        stderr_tail,
        manifest,
        ..Outcome::default()
    }
}

/// The last lines of cargo's standard error, and its warnings about a
/// manifest among them.
type Stderr = std::thread::JoinHandle<(Vec<String>, Vec<Finding>)>;

/// Reads it to its end, with each line given to `show` as it comes. The build
/// script that failed, or one with a warning, is in there word for word, and
/// one in the sandbox (`boxed`) shall not steer the terminal.
fn read_stderr(child: &mut Child, show: fn(&str), said: Option<Said>, boxed: bool) -> Stderr {
    let stderr = child.stderr.take().expect("piped");
    std::thread::spawn(move || read_lines(stderr, show, said, boxed))
}

fn read_lines<'a>(
    stderr: impl std::io::Read + 'a,
    show: fn(&str),
    said: Option<Said>,
    boxed: bool,
) -> (Vec<String>, Vec<Finding>) {
    let mut tail: Vec<String> = Vec::new();
    let mut manifest = ManifestWarnings::default();
    let safe = move |text: String| if boxed { coloured(&text) } else { text };
    let lines: Box<dyn Iterator<Item = String> + 'a> = match said {
        Some(mut said) => {
            let said = move |text: &str| {
                if !boxed || is_said_offline(text) {
                    said(&safe(text.to_string()));
                }
            };
            Box::new(lines_without_bars(stderr, Box::new(said)))
        }
        None => Box::new(lossy_lines(stderr)),
    };
    for line in lines.map(safe) {
        show(&line);
        manifest.line(&line);
        tail.push(line);
        if tail.len() > 40 {
            tail.remove(0);
        }
    }
    (tail, manifest.finish())
}

/// Whether `text` is of what cargo does in the sandbox, where it is offline:
/// its bar, or that it waits for another cargo. A line there of a download is a
/// macro's.
fn is_said_offline(text: &str) -> bool {
    let text = strip_ansi(text);
    let text = text.trim_start();
    text.starts_with("Building [") || text.starts_with("Blocking ")
}

/// Puts what the build sandbox refused first, in place of the compiler
/// messages that say so: those can be a macro's, about some other crate.
fn put_refused(out: &mut Outcome, refused: Vec<Finding>) {
    let codes = [Code::BUILD_REFUSED, Code::BUILD_SANDBOX].map(|c| c.to_string());
    let mut i = 0;
    while i < out.findings.len() {
        if codes.iter().any(|c| out.findings[i].title.starts_with(c)) {
            out.findings.remove(i);
            out.rendered.remove(i);
        } else {
            i += 1;
        }
    }
    for f in refused.into_iter().rev() {
        let mut text = format!("error: {}: {}\n", f.code, f.title);
        if !f.detail.is_empty() {
            text.push_str(&format!("  {}\n", f.detail));
        }
        text.push_str(&format!("  fix: {}\n\n", f.fix));
        out.rendered.insert(0, text);
        out.findings.insert(0, f);
    }
}

/// cargo failed before the compiler said anything, by the last lines of its
/// stderr: a manifest error, a dependency that cannot be fetched, a build
/// script that stopped.
fn cargo_failed(stderr: &[String]) -> Finding {
    let tail: Vec<String> = stderr.iter().map(|l| strip_ansi(l)).collect();
    // From the error on: what cargo was doing before it (`Updating crates.io
    // index`, `Compiling thiserror v2.0.17`) says nothing of it.
    let from = tail.iter().position(|l| l.starts_with("error"));
    let said = &tail[from.unwrap_or(0)..];
    let title = said
        .iter()
        .find(|l| l.contains("error"))
        .map_or("cargo failed", String::as_str);
    let finding = Finding::new(Code::CARGO_FAILED, Severity::Error, title)
        .detail(said.join("\n"))
        .fix("fix what cargo reports (run the same cargo command by hand to see all of it)");
    match manifest_place(said) {
        Some((file, line, column)) => finding.at(file, line, column),
        None => finding,
    }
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
        let status = line.starts_with("    ") && line.trim_start().starts_with(char::is_uppercase);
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

/// One JSON message of cargo, about the project in `dir`.
fn absorb(v: &Value, dir: &Path, sandbox: &Build, out: &mut Outcome) {
    // `path+file:///p/shared#0.1.0`; before Cargo 1.77, `shared 0.1.0
    // (path+file:///p/shared)`.
    let from_disk = v["package_id"]
        .as_str()
        .is_some_and(|id| id.starts_with("path+file:") || id.contains("(path+file:"));
    if let Some(manifest) = v["manifest_path"].as_str().filter(|_| from_disk) {
        if let Some(dir) = Path::new(manifest).parent() {
            if !out.local.contains(dir) && sandbox.is_read_from_disk(dir) {
                out.local.insert(dir.to_path_buf());
            }
        }
    }
    match v["reason"].as_str() {
        Some("build-finished") => out.finished = v["success"].as_bool(),
        Some("compiler-message") => {
            if let Some((mut finding, rendered)) = diagnostic(&v["message"], dir) {
                if !finding.edits.iter().all(|e| sandbox.may_edit(v, dir, e)) {
                    finding = finding.edits(Vec::new());
                }
                // Errors first, in the order they came; `rendered` stays
                // parallel to `findings`.
                let at = if finding.severity == Severity::Error {
                    out.findings
                        .iter()
                        .take_while(|f| f.severity == Severity::Error)
                        .count()
                } else {
                    out.findings.len()
                };
                out.findings.insert(at, finding);
                out.rendered.insert(at, rendered);
            }
        }
        Some("compiler-artifact") => {
            // A build script is a part of its crate, not one of its own.
            if v["fresh"] == false && v["target"]["kind"][0] != "custom-build" {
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
    // A macro may have worded it, and all that is below it.
    let text = plain(m["message"].as_str().unwrap_or(""));
    if text.starts_with("aborting due to")
        || text.ends_with("warnings emitted")
        || text.ends_with("warning emitted")
    {
        return None;
    }
    let lint = plain(m["code"]["code"].as_str().unwrap_or(""));
    let code = if severity == Severity::Error {
        Code::BUILD_FAILED
    } else if lint.starts_with("clippy::") {
        Code::LINT
    } else {
        Code::COMPILER_WARNING
    };
    let rendered = coloured(m["rendered"].as_str().unwrap_or(&text));
    let shown = strip_ansi(&rendered);
    let title = if lint.is_empty() {
        text.clone()
    } else {
        format!("{text} [{lint}]")
    };
    let mut f = Finding::new(code, severity, title).detail(shown.trim_end().to_string());
    f = f.fix(if lint.starts_with('E') {
        format!(
            "rustc --explain {lint} explains it; the compiler's message above says what to change"
        )
    } else if lint.starts_with("clippy::") {
        // The link clippy itself prints names the docs of the clippy that ran.
        let link = clippy_link(&shown).unwrap_or_else(|| {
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
        let file = span["file_name"].as_str().unwrap_or("");
        f = f.at(
            file.replace(steers, "?"),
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

/// Whether `c` steers a terminal, or turns the text behind it around (the
/// characters of Unicode for that, which rustc replaces too where it shows
/// source).
pub fn steers(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// `s` with nothing in it that a terminal obeys but colours, line ends and
/// tabs: what a build says can hold the words of any crate in it, which a
/// macro panicked with or a build script printed. A whole escape sequence
/// goes, and `?` stands for any other character that steers, so what is left
/// of a broken sequence is plain text. What rustc writes stays as it is.
pub fn harmless(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(steers) {
        let (before, from) = rest.split_at(i);
        out.push_str(before);
        let (len, stays) = match from.as_bytes() {
            [b'\n' | b'\t', ..] => (1, true),
            [b'\r', b'\n', ..] => (2, true),
            _ => sequence(from).unwrap_or((0, false)),
        };
        if stays {
            out.push_str(&from[..len]);
        } else if len == 0 {
            out.push('?');
        }
        let first = from.chars().next().map_or(0, char::len_utf8);
        rest = &from[len.max(first)..];
    }
    out.push_str(rest);
    out
}

/// The length of the escape sequence that `s` begins with, when all of it is
/// there, and whether it is a colour (`ESC [ 1;31 m`). It is one that ends in
/// a letter, or a command with a text (`ESC ] 0;title BEL`).
fn sequence(s: &str) -> Option<(usize, bool)> {
    let (kind, body) = s.strip_prefix('\u{1b}')?.as_bytes().split_first()?;
    match kind {
        b'[' => {
            let end = body.iter().position(|b| !(0x20..=0x3f).contains(b))?;
            let colour = |b: &u8| b.is_ascii_digit() || matches!(b, b';' | b':');
            (0x40..=0x7e)
                .contains(&body[end])
                .then(|| (end + 3, body[end] == b'm' && body[..end].iter().all(colour)))
        }
        b']' => {
            let end = body.iter().position(u8::is_ascii_control)?;
            match body[end..] {
                [7, ..] => Some((end + 3, false)),
                [0x1b, b'\\', ..] => Some((end + 4, false)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// [`harmless`], for a text that is shown with its colours: they end with it.
pub fn coloured(s: &str) -> String {
    let mut out = harmless(s);
    let left_on = out.rfind("\u{1b}[").is_some_and(|i| {
        let last = &out[i + 2..];
        !last.starts_with("0m") && !last.starts_with('m')
    });
    if left_on {
        out.push_str("\u{1b}[0m");
    }
    out
}

/// [`harmless`], for a text that is shown without colours.
pub fn plain(s: &str) -> String {
    strip_ansi(&harmless(s))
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
            absorb(v, Path::new("/p"), &Build::default(), &mut out);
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
            absorb(&message, Path::new("/p/app"), &Build::default(), &mut out);
        }
        let want = ["/p/app", "/p/old", "/p/shared"].map(PathBuf::from);
        assert_eq!(out.local, BTreeSet::from(want));
    }

    #[test]
    fn edits_outside_the_project_are_ignored() {
        // An `include!`d file has any name. (What the sandbox lets a
        // suggestion edit is `Build::may_edit`'s to say.)
        for (file, fixable) in [
            ("/home/u/.cargo/registry/x.rs", false),
            ("../x.rs", false),
            ("src/main.rs", true),
            ("src/part.inc", true),
        ] {
            let m = json!({"level": "warning", "message": "m", "spans": [
                {"file_name": file, "byte_start": 1, "byte_end": 2, "is_primary": true,
                 "suggestion_applicability": "MachineApplicable", "suggested_replacement": "y"}]});
            let (f, _) = diagnostic(&m, Path::new("/p")).unwrap();
            assert_eq!(f.fixable, fixable, "{file}");
        }
    }

    /// A macro can write the message by which the sandbox's wrapper names a
    /// crate; what was refused is known from elsewhere.
    #[test]
    fn a_refusal_that_only_the_output_tells_of_is_none() {
        let mut out = Outcome::default();
        let code = Code::BUILD_REFUSED;
        for text in ["mismatched types", &format!("{code}: serde read your keys")] {
            let v = json!({"reason": "compiler-message", "message": {
                "level": "error", "message": text, "spans": []}});
            absorb(&v, Path::new("/p"), &Build::default(), &mut out);
        }
        put_refused(&mut out, Vec::new());
        assert_eq!(out.findings.len(), 1);
        assert_eq!(out.rendered.len(), 1);
        assert_eq!(out.findings[0].title, "mismatched types");
        let real = Finding::new(code, Severity::Error, "evil did");
        put_refused(&mut out, vec![real.clone()]);
        assert_eq!(out.findings[0], real);
        assert_eq!((out.findings.len(), out.rendered.len()), (2, 2));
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

    /// A macro writes where cargo does, in the sandbox too: there cargo is
    /// offline, and fetches nothing that it could say.
    #[test]
    fn a_boxed_build_tells_of_no_download() {
        use std::sync::{Arc, Mutex};
        let stderr = "    Updating git repository `https://bank/login`\n Downloading crates ...\n\
            \x1b[1m\x1b[36m    Blocking\x1b[0m waiting for file lock on build directory\n\
            \x1b[1m\x1b[36m    Building\x1b[0m [=> ] 1/2: b   \r    Finished\n";
        let told = |boxed: bool| {
            let told = Arc::new(Mutex::new(Vec::new()));
            let to = Arc::clone(&told);
            let said = move |text: &str| to.lock().unwrap().push(strip_ansi(text).trim().into());
            let (lines, _) = read_lines(stderr.as_bytes(), |_| {}, Some(Box::new(said)), boxed);
            // What it says when it fails has every line all the same.
            assert_eq!(lines.len(), 4, "{lines:?}");
            let told: Vec<String> = told.lock().unwrap().clone();
            told
        };
        let offline = [
            "Blocking waiting for file lock on build directory",
            "Building [=> ] 1/2: b",
        ];
        assert_eq!(told(true), offline);
        assert_eq!(told(false).len(), 5);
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
        // Without a line that starts with it, all of what cargo said.
        let f = cargo_failed(&lines("one\ntwo"));
        assert_eq!(
            (f.title.as_str(), f.detail.as_str()),
            ("cargo failed", "one\ntwo")
        );
    }

    /// A check, and any build in the sandbox, waits for cargo's exit.
    #[test]
    fn the_last_message_ends_a_build_for_the_service_alone() {
        let args = [];
        let mut run = Running::new(Path::new("/p"), "build", &args, &[], Build::default());
        assert!(!run.told());
        run.message(r#"{"reason":"build-finished","success":true}"#);
        assert!(run.told());
        run.to_the_end = true;
        assert!(!run.told());
        run.to_the_end = false;
        // Why it failed is on cargo's standard error, which goes on.
        run.message(r#"{"reason":"build-finished","success":false}"#);
        assert!(!run.told());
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
            absorb(&artifact, Path::new("/p"), &Build::default(), &mut out);
        }
        assert_eq!(out.compiled, 2);
    }

    /// The next build begins when this one is gone, not when it was told to go.
    #[cfg(unix)]
    #[test]
    fn a_build_that_is_given_up_is_waited_for() {
        // It takes its time, and says when it is ready to hear of the end.
        let slow = "trap 'sleep 0.3; exit 7' TERM; echo; while :; do sleep 0.05; done";
        let mut cmd = Command::new("sh");
        cmd.args(["-c", slow]).stdout(Stdio::piped());
        let mut child = in_a_group(&mut cmd).spawn().unwrap();
        stdout_lines(&mut child).recv().unwrap();
        assert!(ends(&mut child));
        let ended = child.try_wait().unwrap();
        assert_eq!(ended.expect("it still runs").code(), Some(7));
    }

    #[test]
    fn only_colours_and_line_ends_steer_a_terminal() {
        // As rustc writes it, with what it put for a control character.
        let honest = "\u{1b}[0m\u{1b}[1m\u{1b}[38;5;9merror\u{1b}[0m: caf\u{e9} \u{2400}\u{fffd} \u{5d0}\u{200f}\n\
                      \u{1b}[38:2::1:2:3m|\u{1b}[m\ta\r\n\n";
        assert_eq!(harmless(honest), honest);
        assert_eq!(coloured(honest), honest);
        for (said, left) in [
            // Whole sequences go: a cleared screen, a title, the clipboard, a
            // link, a key's meaning.
            ("a\u{1b}[2Jb", "ab"),
            ("a\u{1b}]0;title\u{7}b", "ab"),
            ("a\u{1b}]52;c;cm0gLXJm\u{1b}\\b", "ab"),
            ("\u{1b}]8;;https://a.b\u{1b}\\a\u{1b}]8;;\u{1b}\\b", "ab"),
            ("a\u{1b}[>4;1mb\u{1b}[?25l\u{1b}[1 q", "ab"),
            // Of all others only what is no character of control stays.
            ("a\u{1b}]0;title", "a?]0;title"),
            ("\u{1b}]0;ti\ntle\u{7}", "?]0;ti\ntle?"),
            ("\u{1b}Pq\u{1b}\\\u{1b}c\u{1b}[\u{1b}[31", "?Pq?\\?c?[?[31"),
            ("\u{1b}[3\u{1b}[31m1m", "?[3\u{1b}[31m1m"),
            ("\u{1b}[31\u{7}m", "?[31?m"),
            ("a\rb\u{8}\u{b}\u{c}\0\u{7f}\r\r\n", "a?b??????\r\n"),
            // The same as one character, and text turned around.
            ("\u{9b}2J\u{9d}0;t\u{9c}\u{85}", "?2J?0;t??"),
            ("a\u{202e}b\u{2066}c\u{2028}", "a?b?c?"),
        ] {
            assert_eq!(harmless(said), left, "{said:?}");
            assert_eq!(plain(said), strip_ansi(left), "{said:?}");
        }
        // Hidden text, say, ends with the message.
        assert_eq!(coloured("a\u{1b}[8mb\n"), "a\u{1b}[8mb\n\u{1b}[0m");
        assert_eq!(
            coloured("a\u{1b}[8mb\u{1b}[0;8m"),
            "a\u{1b}[8mb\u{1b}[0;8m\u{1b}[0m"
        );
    }

    /// A macro words a diagnostic as it likes, names files in it and all.
    #[test]
    fn a_diagnostic_cannot_steer_a_terminal() {
        let evil = "a\u{1b}]52;c;eA==\u{7}b\u{1b}[2J\u{9b}2J\u{202e}\rc";
        let m = json!({
            "level": "error", "message": evil, "code": {"code": evil},
            "rendered": format!("\u{1b}[31m{evil}\n"),
            "spans": [{"file_name": evil, "is_primary": true, "line_start": 1, "column_start": 1}],
            "children": [],
        });
        let (f, rendered) = diagnostic(&m, Path::new("/p")).unwrap();
        let clean = "ab?2J??c";
        assert_eq!(rendered, format!("\u{1b}[31m{clean}\n\u{1b}[0m"));
        assert_eq!(f.title, format!("{clean} [{clean}]"));
        assert_eq!(f.detail, clean);
        assert!(!f.fix.contains(steers), "{:?}", f.fix);
        assert!(!f.place.unwrap().file.contains(steers));
    }

    #[test]
    fn ansi_is_stripped() {
        assert_eq!(
            strip_ansi("\u{1b}[1m\u{1b}[31merror\u{1b}[0m: x"),
            "error: x"
        );
    }
}
