//! What `giong` is when cargo, not a person, starts it: the program around
//! cargo itself, the wrapper around each compiler run (`RUSTC_WRAPPER`), and
//! the launcher that stands where a compiled build script was.
//!
//! Each of the last two is the parent of one program in a sandbox of its
//! own. It is told where everything is by the environment of *its* parent,
//! cargo, read from `/proc`, and never by its own: a build script sets
//! variables for the compiler run of its package (`cargo::rustc-env`).

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use giong_json::{json, Value};

use super::calls::{self, Naming, What};
use super::kernel::{self, Address, Answer, Call, Exit, Found, Program, Stream, Supervisor, Way};
use super::policy::{self, Judge, Layout, Rules, Weight};
use crate::build;
use crate::code::Code;

/// The first argument that makes giong the program around cargo.
pub const CARGO: &str = "__sandboxed-cargo";
/// The first argument that makes it a build script's launcher.
const BUILD_SCRIPT: &str = "__sandboxed-build-script";
/// The name that makes it rustdoc's wrapper when it is started by it: cargo
/// takes a program and no arguments. Not a script: bash runs what
/// `SHELLOPTS` and `PS4` say, and a build script can set both for rustdoc
/// (`cargo::rustc-env`).
pub const RUSTDOC: &str = "rustdoc";

/// Set for a cargo that compiles nothing and asks about the compiler
/// ([`super::Build::prepare`]), which giong then only starts.
pub const ASKS: &str = "GIONG_BUILD_SANDBOX_ASKS";

/// How many refusals of each weight are kept for one program.
const MOST: usize = 40;
/// And how many of each kind (reading, connecting) whatever came before.
const OF_A_KIND: usize = 5;
/// How often it is looked up which macro made a call that is told in the same
/// words as one before. It takes milliseconds, and a macro may try for ever.
const LOOKS: usize = 16;

/// Whether cargo started this process for one of the jobs above, and how it
/// went.
pub fn role() -> Option<ExitCode> {
    let mut args = std::env::args_os();
    let me = PathBuf::from(args.next()?);
    let mut args: Vec<OsString> = args.collect();
    let first = args.first()?.clone();
    let sandboxed = std::env::var_os(policy::VAR).is_some();
    let done = if sandboxed && me.file_name().is_some_and(|n| n == RUSTDOC) {
        args.insert(
            0,
            std::env::var_os(policy::RUSTDOC).unwrap_or("rustdoc".into()),
        );
        // The one program that cargo gives its own standard input.
        kernel::nothing_to_read()
            .map_err(|e| format!("/dev/null: {e}"))
            .and_then(|()| compiler(args))
    } else if first == CARGO {
        args.remove(0);
        around_cargo(args)
    } else if first == BUILD_SCRIPT {
        args.remove(0);
        build_script(args)
    } else if sandboxed && is_compiler(&args) {
        compiler(args)
    } else if std::env::var_os(ASKS).is_some() && is_compiler(&args) {
        let e = Command::new(&first).args(&args[1..]).exec();
        Err(format!("{} cannot be run: {e}", first.to_string_lossy()))
    } else {
        return None;
    };
    #[cfg(giong_asan)]
    kernel::HAS_A_JOB.store(true, std::sync::atomic::Ordering::Relaxed);
    Some(match done {
        // Last of all: it may end this process by a signal.
        Ok(exit) => ExitCode::from(kernel::end_like(exit).clamp(0, 255) as u8),
        Err(why) => {
            let layout = if first == CARGO {
                own_layout()
            } else {
                parents_layout().ok().flatten()
            };
            if let Some(layout) = layout {
                write_down(&layout, &json!({"cannot": why}));
            }
            say(
                &format!(
                    "error: {}: the build sandbox could not start, so nothing ran: {why}",
                    Code::BUILD_SANDBOX
                ),
                false,
            );
            ExitCode::FAILURE
        }
    })
}

/// Has what this process starts get no descriptor of whoever started giong.
fn pass_on_little(layout: &Layout) -> Result<(), String> {
    let done = kernel::pass_on_only(&jobserver(), &layout.pipes);
    done.map_err(|e| format!("its own open files cannot be listed: {e}"))
}

/// The two ends of the pipe by which cargo, or a `make` around it, counts the
/// jobs at work, where a variable names them: `--jobserver-auth=3,4`.
pub fn jobserver() -> Vec<i32> {
    ["CARGO_MAKEFLAGS", "MAKEFLAGS", "MFLAGS"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .flat_map(|flags| ends_of_jobserver(&flags))
        .collect()
}

fn ends_of_jobserver(flags: &str) -> Vec<i32> {
    let named = flags.split_ascii_whitespace().filter_map(|w| {
        let (flag, ends) = w.split_once('=')?;
        let (r, w) = ends.split_once(',')?;
        let is = matches!(flag, "--jobserver-auth" | "--jobserver-fds");
        is.then_some([r.parse().ok()?, w.parse().ok()?])
    });
    named.flatten().collect()
}

/// Whether cargo starts a compiler with `args`, in the way of a
/// `RUSTC_WRAPPER`: the program, or before it the one of
/// `RUSTC_WORKSPACE_WRAPPER`. Either may have any name; no command of
/// giong's has a `/` in it, and none is given a rustc.
fn is_compiler(args: &[OsString]) -> bool {
    let is_rustc = |a: &OsString| Path::new(a).file_name().is_some_and(|n| n == "rustc");
    let is_path = |a: &OsString| a.as_encoded_bytes().contains(&b'/');
    let Some(first) = args.first() else {
        return false;
    };
    is_rustc(first)
        || first == "clippy-driver"
        || is_path(first)
        || args.get(1).is_some_and(|a| is_path(a) && is_rustc(a))
}

/// Runs cargo in the outer layer, for the giong whose process is the first of
/// `args`, and gives how it ended when nothing of the build is left.
fn around_cargo(args: Vec<OsString>) -> Result<Exit, String> {
    let layout = own_layout().ok_or("giong did not say where the project is")?;
    pass_on_little(&layout)?;
    let [runner, cargo, args @ ..] = args.as_slice() else {
        return Err("no cargo to run".into());
    };
    let runner = runner.to_str().and_then(|r| r.parse().ok());
    let runner = runner.ok_or("giong did not say which process it is")?;
    if let Some(exit) = kernel::keep(runner).map_err(|e| e.to_string())? {
        return Ok(exit);
    }
    // A process of its own from here on, which becomes cargo.
    kernel::enter_outer(&policy::outer(&layout)).map_err(|e| e.to_string())?;
    let e = Command::new(cargo).args(args).exec();
    Err(format!("{} cannot be run: {e}", cargo.to_string_lossy()))
}

/// The layout in this process's own environment, which giong made.
fn own_layout() -> Option<Layout> {
    Layout::from_json(&std::env::var(policy::VAR).ok()?)
}

/// The variables of the process that started this one.
fn parents_environment() -> io::Result<Vec<(OsString, OsString)>> {
    let parent = std::os::unix::process::parent_id();
    let env = fs::read(format!("/proc/{parent}/environ"))?;
    let var = |kv: &[u8]| {
        let is = kv.iter().position(|b| *b == b'=')?;
        let of = |part: &[u8]| OsStr::from_bytes(part).to_owned();
        Some((of(&kv[..is]), of(&kv[is + 1..])))
    };
    Ok(env.split(|b| *b == 0).filter_map(var).collect())
}

/// The layout among a cargo's variables: `Ok(None)` when it has none (cargo
/// run by hand).
fn layout_in(env: &[(OsString, OsString)]) -> io::Result<Option<Layout>> {
    let Some((_, value)) = env.iter().find(|(k, _)| k == policy::VAR) else {
        return Ok(None);
    };
    let layout = value.to_str().and_then(Layout::from_json);
    let unread = || io::Error::other("the layout in cargo's environment cannot be read");
    layout.ok_or_else(unread).map(Some)
}

/// [`layout_in`] the environment of the process that started this one, for the
/// program that this one is to run.
fn parents_layout() -> io::Result<Option<Layout>> {
    let env = parents_environment()?;
    let Some(mut layout) = layout_in(&env)? else {
        return Ok(None);
    };
    // What cargo itself gives by a name that is in `.env` too is not from
    // there: `HOST` to a build script, `VERSION` to the compiler of a crate
    // whose build script set it.
    layout.dotenv.retain(|name| {
        let given = given().find(|(k, _)| k.as_bytes() == name.as_bytes());
        given.map_or(true, |as_given| env.contains(&as_given))
    });
    Ok(Some(layout))
}

/// A line for the person: on standard error, or as a compiler message that
/// cargo passes on with the others.
fn say(text: &str, as_json: bool) {
    let mut err = io::stderr().lock();
    if as_json {
        let message = text.strip_prefix("error: ").unwrap_or(text);
        let m = json!({
            "$message_type": "diagnostic", "message": message, "code": Value::Null,
            "level": "error", "spans": [], "children": [], "rendered": format!("{text}\n"),
        });
        let _ = writeln!(err, "{m}");
    } else {
        let _ = writeln!(err, "{text}");
    }
}

/// The private directory of one program, which goes with this value.
struct Private(PathBuf);

impl Private {
    /// An empty one at `path`, which only this user can enter.
    fn new(path: PathBuf) -> Result<Private, String> {
        let make = || {
            match kernel::remove_tree(&path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            let mut dir = fs::DirBuilder::new();
            dir.recursive(true).mode(0o700);
            ["", "home", "tmp", "out"]
                .iter()
                .try_for_each(|d| dir.create(path.join(d)))
        };
        make().map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Private(path))
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        let _ = kernel::remove_tree(&self.0);
    }
}

// ------------------------------------------------------------- supervising

/// Who a refusal is about.
enum Who {
    /// A build script: its crate.
    Script(String),
    /// A compiler run for a crate. What it runs besides the compiler's own
    /// code is that of procedural macros.
    Compiler(String),
    /// rustdoc for a crate, which compiles the examples in its documentation
    /// and runs them.
    Examples(String),
}

#[derive(Clone)]
struct Refusal {
    weight: Weight,
    what: String,
    /// The procedural macro it came from, when the stack shows it.
    by: Option<String>,
    /// How many were told in the same words, of the first of them.
    times: usize,
}

struct Watcher<'a> {
    judge: Judge<'a>,
    who: Who,
    refusals: Vec<Refusal>,
    /// The weights of further refused calls, of which only that is kept.
    more: Vec<(Weight, usize)>,
    /// The program's own first `execve` is giong's.
    started: bool,
    /// The compiler's output directory while it runs, and the real one.
    redirect: Option<&'a (PathBuf, PathBuf)>,
    /// What the compiler was asked for; empty for a build script.
    run: &'a Run,
    /// The variables that the program does not get ([`policy::hidden`]).
    hidden: Vec<String>,
    /// Those of a build script that cargo must not write down for it
    /// ([`policy::kept_back`]).
    kept_back: Vec<String>,
    /// Those of them that it says it missed.
    missed: Vec<String>,
    /// What this run is called in the log, which may have more than one record
    /// of it: the last one counts.
    id: String,
}

/// The procedural macro whose library `p` is, by what cargo calls it, or the
/// crate whose build script made `p`. giong says that name in its own words, in
/// a command to type as well, so none that a crate chose for a file will do: a
/// macro can load a library that is called like another one's, or `x; rm *`.
///
/// In the build directory, after the profile, cargo has `deps/` with the
/// libraries of all crates (`lib<name>-<hash>.so`), where none of them can
/// write, and `build/<crate>-<hash>/`, or from cargo 1.100 `build/<crate>/`,
/// for a script's files and then for the libraries too.
fn macro_name(layout: &Layout, p: &Path) -> Option<String> {
    if p.starts_with(&layout.run) {
        return None; // the private directories
    }
    let inside: Vec<&str> = p
        .strip_prefix(&layout.build_dir)
        .ok()?
        .iter()
        .map(|n| n.to_str())
        .collect::<Option<_>>()?;
    let (name, file) = match inside.as_slice() {
        [_, "build", krate, _, ..] | [_, _, "build", krate, _, ..] => (*krate, false),
        [_, "deps", file] | [_, _, "deps", file] => (*file, true),
        _ => return None,
    };
    let name = if file {
        name.strip_prefix("lib")?.strip_suffix(".so")?
    } else {
        name
    };
    let (stem, hash) = name.rsplit_once('-').unwrap_or((name, ""));
    let hashed = hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit());
    Some(if hashed { stem } else { name }.replace('-', "_"))
}

/// The variables that cargo gave the program, also those that the shell of a
/// launcher dropped.
fn given() -> impl Iterator<Item = (OsString, OsString)> {
    let mut left_out = policy::left_out(&std::env::var(policy::LEFT_OUT).unwrap_or_default());
    left_out.retain(|(name, _)| std::env::var_os(name).is_none());
    std::env::vars_os().chain(left_out)
}

impl<'a> Watcher<'a> {
    fn new(
        judge: Judge<'a>,
        who: Who,
        run: &'a Run,
        redirect: Option<&'a (PathBuf, PathBuf)>,
    ) -> Watcher<'a> {
        let hidden = policy::hidden(given(), judge.layout, judge.local);
        Watcher {
            judge,
            who,
            refusals: Vec::new(),
            more: Vec::new(),
            started: false,
            redirect,
            run,
            hidden,
            kept_back: Vec::new(),
            missed: Vec::new(),
            id: format!(
                "{}-{}",
                std::process::id(),
                std::time::UNIX_EPOCH.elapsed().map_or(0, |t| t.as_nanos())
            ),
        }
    }

    /// Looks in what the program says for a variable that it did not get: no
    /// system call tells of that. `said` is a line of a build script, or the
    /// message of a compiler's error.
    fn missing(&mut self, said: &str) {
        let is_part = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        let names = |name: &str| {
            said.match_indices(name).any(|(i, _)| {
                let (before, after) = (&said[..i], &said[i + name.len()..]);
                !is_part(before.chars().next_back()) && !is_part(after.chars().next())
            })
        };
        for name in self.hidden.iter().filter(|n| names(n)) {
            let what = format!("reading the variable {name}, which it does not get");
            if !self.missed.contains(&what) {
                self.missed.push(what);
            }
        }
        // `std::env::VarError`, as `unwrap` and as `?` print it.
        let some = ["NotPresent", "environment variable not found"];
        if self.missed.is_empty() && some.iter().any(|s| said.contains(s)) {
            const SHOWN: usize = 10;
            let mut list = self.hidden[..self.hidden.len().min(SHOWN)].join(", ");
            match self.hidden.len() {
                0 => return,
                1..=SHOWN => {}
                n => list.push_str(&format!(" and {} more", n - SHOWN)),
            }
            self.missed.push(format!(
                "reading a variable, maybe one of those that it does not get: {list}"
            ));
        }
    }

    fn note(&mut self, task: u32, (weight, what): (Weight, String)) {
        // The program chose the path: nothing in it may steer a terminal, look
        // like a line of giong's or turn what is behind it around.
        let turns = |c: char| build::steers(c) || matches!(c, '\u{200e}' | '\u{200f}');
        let what = what.replace(turns, "?");
        let may_be_a_macros = !matches!(self.who, Who::Script(_)) && weight == Weight::Fails;
        // The same words can stand for something harmless and for an alarm, or
        // for what two macros did: none hides the other.
        let same = |r: &Refusal| r.what == what && r.weight == weight;
        if let Some(first) = self.refusals.iter_mut().find(|r| same(r)) {
            first.times += 1;
            if !may_be_a_macros || first.times > LOOKS {
                return;
            }
        } else {
            // Counted per weight, and some of every kind: a crowd hides nothing.
            let kept = || self.refusals.iter().filter(|r| r.weight == weight);
            let alike = kept().filter(|r| super::kind(&r.what) == super::kind(&what));
            if kept().count() >= MOST && alike.count() >= OF_A_KIND {
                match self.more.iter_mut().find(|(w, _)| *w == weight) {
                    Some((_, n)) => *n += 1,
                    None => self.more.push((weight, 1)),
                }
                return;
            }
        }
        let by = may_be_a_macros.then(|| self.macro_of(task)).flatten();
        if self.refusals.iter().any(|r| same(r) && r.by == by) {
            return;
        }
        self.refusals.push(Refusal {
            weight,
            what,
            by,
            times: 1,
        });
        // At once: the build may be stopped before the program ends, and
        // this process with it.
        if weight == Weight::Fails {
            if let Some((_, record)) = self.tell(false) {
                write_down(self.judge.layout, &record);
            }
        }
    }

    /// What is said of the run, and its record for the log; `None` when nothing
    /// is to be said ([`report`]).
    fn tell(&self, failed: bool) -> Option<(String, Value)> {
        let Report {
            title,
            krate,
            refused,
            fails,
        } = report(&self.who, &self.refusals, &self.more, failed)?;
        let layout = self.judge.layout;
        let own = match &self.who {
            Who::Script(_) => self.judge.local,
            Who::Examples(c) if *c == krate => self.judge.local,
            Who::Compiler(_) | Who::Examples(_) => {
                let own = |m: &str| {
                    layout.local_names.iter().any(|n| n.replace('-', "_") == m)
                        && !layout.foreign_macros.iter().any(|f| f == m)
                };
                !krate.is_empty() && krate.split(" and ").all(own)
            }
        };
        let list: Vec<String> = refused.iter().map(|r| format!("  - {r}")).collect();
        let text = format!(
            "error: {}: {title}\n{}\n  = help: {}",
            Code::BUILD_REFUSED,
            list.join("\n"),
            fix(&krate, fails, own, &refused, &layout.off),
        );
        let krate = Some(krate).filter(|k| !k.is_empty());
        let record = json!({
            "run": self.id, "crate": krate, "title": title, "refused": refused, "fails": fails,
            "own": own,
        });
        Some((text, record))
    }

    /// The procedural macro whose code led to the call `task` waits in: on
    /// its own stack, or, when a program the macro started made the call, on
    /// the stack of the compiler's thread that waits for that program.
    fn macro_of(&self, task: u32) -> Option<String> {
        let layout = self.judge.layout;
        let on = |tid: u32| {
            let libraries = kernel::libraries_on_stack(tid);
            libraries.iter().find_map(|p| macro_name(layout, p))
        };
        if let Some(found) = on(task) {
            return Some(found);
        }
        let mut pid = kernel::tgid(task)?;
        for _ in 0..32 {
            let tasks = fs::read_dir(format!("/proc/{pid}/task")).ok()?;
            for t in tasks.flatten() {
                let tid = t.file_name().to_str().and_then(|t| t.parse().ok())?;
                if let Some(found) = on(tid) {
                    return Some(found);
                }
            }
            pid = kernel::parent_of(pid).filter(|p| *p != std::process::id() && *p > 1)?;
        }
        None
    }

    /// What the judge says of the file that a path leads to by `way`: of where it
    /// is, as the kernel does, and not of the text of the path, which can lead
    /// anywhere by a link, by `/proc` or from where the task is. `unknown` is
    /// for one that giong cannot find: what the call does, and its weight.
    fn look(
        &self,
        way: &Way,
        unknown: (Weight, &str),
        judge: impl Fn(&Judge, &Path, bool) -> Option<(Weight, String)>,
    ) -> Option<(Weight, String)> {
        match way {
            Ok(Found::At(p)) => judge(&self.judge, p, true),
            Ok(Found::New(p)) => judge(&self.judge, p, false),
            // /dev/stdout, when that is a pipe.
            Ok(Found::Nameless) => None,
            Ok(Found::Failed(_) | Found::Hidden) => {
                let (weight, doing) = unknown;
                Some((weight, format!("{doing} {UNREADABLE}")))
            }
            // Nothing was refused. What it was after can say enough.
            Err(end) => judge(&self.judge, &end.path, false),
        }
    }

    /// Whether `id` is a process, or a thread of one, that the supervised
    /// program started or is: its parents lead to this process, which takes
    /// in those that lost theirs.
    fn is_inside(&self, id: u32) -> bool {
        let me = std::process::id();
        let mut pid = kernel::tgid(id).filter(|p| *p != me);
        for _ in 0..64 {
            match pid.and_then(kernel::parent_of) {
                Some(p) if p == me => return true,
                Some(p) if p > 1 => pid = Some(p),
                _ => return false,
            }
        }
        false
    }

    /// Whether it is the system's git, for a crate of the user's own, that asks
    /// for something in the project: `git describe --dirty` and `git status` go
    /// through all of it, and on past what they may not read.
    fn is_git_in_the_project(&self, task: u32, way: &Way) -> bool {
        let Ok(Found::At(file)) = way else {
            return false;
        };
        let program = || fs::read_link(format!("/proc/{}/exe", kernel::tgid(task)?)).ok();
        let trees = &self.judge.layout.local;
        self.judge.local
            && trees.iter().any(|l| file.starts_with(l))
            && program().is_some_and(|p| p.ends_with("git") && policy::is_of_the_system(&p))
    }

    /// Answers a call that Landlock does not judge: what this says is what
    /// happens, so a file that giong did not find is refused.
    fn decide(&mut self, task: u32, what: What, file: Found) -> Answer {
        let no = match what {
            What::Length => libc::EACCES,
            // What a file system without them says: `ls` and `cp` go on.
            What::ReadAttributes => libc::EOPNOTSUPP,
            _ => libc::EPERM,
        };
        let refusal = match file {
            Found::Nameless => None,
            Found::At(p) => self.judge.touch(what, &p),
            Found::New(_) => return Answer::Refuse(libc::ENOENT),
            Found::Failed(e) => return Answer::Refuse(e),
            Found::Hidden => {
                let what = format!("{} {UNREADABLE}", policy::doing(what));
                Some((Weight::Noted, what))
            }
        };
        match refusal {
            Some(r) => {
                self.note(task, r);
                Answer::Refuse(no)
            }
            None => Answer::Continue,
        }
    }
}

/// What is said of a file when nobody knows which it is.
const UNREADABLE: &str = "a file whose path giong could not read";

/// Whether the kernel ends a call for a reason of its own over a name that is
/// where `way` says: one to be made is there, one to be taken is not, or there
/// is no way to it. It finds that out about each name of a call before it asks
/// Landlock about any, so nothing was refused.
fn is_in_vain(naming: Naming, way: &Way) -> bool {
    match way {
        Err(_) => true,
        Ok(Found::At(_)) => matches!(naming, Naming::Directory | Naming::Make),
        Ok(Found::New(_)) => matches!(naming, Naming::Remove | Naming::Rename | Naming::Link),
        Ok(_) => false,
    }
}

fn family(f: i32) -> String {
    match f {
        libc::AF_INET => "an IPv4 socket".into(),
        libc::AF_INET6 => "an IPv6 socket".into(),
        libc::AF_NETLINK => "a netlink socket".into(),
        libc::AF_PACKET => "a packet socket".into(),
        libc::AF_UNIX => "a Unix datagram socket".into(),
        f => format!("a socket of family {f}"),
    }
}

/// A program that looks up a host without the C library comes to port 53.
fn ip(a: std::net::SocketAddr) -> String {
    match a.port() {
        53 => format!("{a}, a name server, to look up a host"),
        _ => a.to_string(),
    }
}

impl Supervisor for Watcher<'_> {
    fn call(&mut self, task: u32, call: Call) -> Answer {
        let connect = matches!(call, Call::Connect { .. });
        match call {
            Call::Open { way, asked, flags } => {
                let write = flags & libc::O_ACCMODE != libc::O_RDONLY
                    || flags & (libc::O_CREAT | libc::O_TRUNC) != 0;
                let unknown = (Weight::Noted, "opening");
                let told = self.look(&way, unknown, |j, p, e| j.open(p, write, e));
                // What it has open already, by the name for that: its terminal,
                // or the file that its output goes to.
                let again = policy::is_open_already(&asked);
                // A search through the system's directories, which a link led out
                // of. clang-sys looks for libclang in /usr/lib*/*, so also by
                // /usr/lib/ssl/private: that is not why it fails.
                let strays = flags & libc::O_DIRECTORY != 0 && policy::is_of_the_system(&asked);
                let idle = |w: Weight| w == Weight::Noted && (again || strays);
                if let Some((w, what)) = told.filter(|(w, _)| !idle(*w)) {
                    let gits =
                        w == Weight::Fails && !write && self.is_git_in_the_project(task, &way);
                    self.note(task, (if gits { Weight::Noted } else { w }, what));
                }
                // Opened to read, and cut to nothing on the way: before Linux 6.2
                // Landlock sees only the reading.
                let reads = flags & libc::O_ACCMODE == libc::O_RDONLY;
                if reads && flags & libc::O_TRUNC != 0 {
                    let judge = |p: &PathBuf| self.judge.touch(What::Length, p).is_some();
                    if matches!(&way, Ok(Found::At(p)) if judge(p)) {
                        return Answer::Refuse(libc::EACCES);
                    }
                }
                Answer::Continue
            }
            Call::Exec { way } => {
                if std::mem::replace(&mut self.started, true) {
                    let unknown = (Weight::Fails, "running");
                    if let Some(r) = self.look(&way, unknown, |j, p, e| j.exec(p, e)) {
                        self.note(task, r);
                    }
                }
                Answer::Continue
            }
            Call::Names { names } => {
                let mut refused = Vec::new();
                for (naming, way) in names {
                    if is_in_vain(naming, &way) {
                        return Answer::Continue;
                    }
                    let unknown = (Weight::Fails, policy::naming(naming));
                    refused.extend(self.look(&way, unknown, |j, p, _| j.name(naming, p)));
                }
                for r in refused {
                    self.note(task, r);
                }
                Answer::Continue
            }
            Call::File { what, file } => self.decide(task, what, file),
            Call::Process { id, limits } => {
                // The kernel looks the number up once more. That of another
                // process can be somebody else's by then, if it ends just now:
                // a priority does no harm there, and a limit may end a program.
                // The one that asks waits for the answer, and keeps its own.
                let inside = id.is_some_and(|id| self.is_inside(id));
                let own = || id.is_some() && id == kernel::tgid(task);
                if inside && (!limits || id == Some(task) || own()) {
                    return Answer::Continue;
                }
                let (weight, whose) = match id {
                    Some(id) if inside => (Weight::Noted, format!("another process, {id}")),
                    Some(id) => (
                        Weight::Fails,
                        format!("process {id}, which is not of this build"),
                    ),
                    None => (Weight::Fails, "processes that are not of this build".into()),
                };
                let what = format!("changing the priority or the limits of {whose}");
                self.note(task, (weight, what));
                Answer::Refuse(libc::EPERM)
            }
            Call::Request { request, .. } if calls::TYPING.contains(&request) => {
                self.note(task, (Weight::Fails, "typing into the terminal".into()));
                Answer::Refuse(libc::EPERM)
            }
            Call::Request { request, file } => {
                let on = match file {
                    Found::At(p) => p.display().to_string(),
                    _ => "a socket or a pipe".into(),
                };
                let what = format!("asking {on} for something else than data (ioctl {request:#x})");
                self.note(task, (Weight::Noted, what));
                Answer::Refuse(libc::ENOTTY)
            }
            Call::Unknown { number } => {
                let what = format!("a system call that this giong does not know (number {number})");
                self.note(task, (Weight::Noted, what));
                Answer::Refuse(libc::ENOSYS)
            }
            Call::Foreign => {
                let what = "running a 32-bit program, whose system calls giong does not know";
                self.note(task, (Weight::Noted, what.into()));
                Answer::Refuse(libc::EPERM)
            }
            Call::Socket { family: f, kind } => {
                let inet = [libc::AF_INET, libc::AF_INET6].contains(&f);
                if inet && [libc::SOCK_STREAM, libc::SOCK_DGRAM].contains(&kind) {
                    // Where to? connect() says; see `kernel::Answer`.
                    self.note(task, (Weight::Noted, format!("opening {}", family(f))));
                    return Answer::DeadSocket;
                }
                let weight = if f == libc::AF_UNIX || f == libc::AF_NETLINK {
                    Weight::Noted // the C library, for names and interfaces
                } else {
                    Weight::Fails
                };
                let what = match family(f) {
                    ip if inet && kind == libc::SOCK_RAW => ip.replacen("an", "a raw", 1),
                    other => other,
                };
                self.note(task, (weight, format!("opening {what}")));
                Answer::Refuse(libc::EACCES)
            }
            Call::Pair { family: f } => {
                let what = format!("opening {} as one of a pair", family(f));
                self.note(task, (Weight::Fails, what));
                Answer::Refuse(libc::EACCES)
            }
            Call::MemoryFile => {
                let what = "making a file in memory, which could be run".to_string();
                self.note(task, (Weight::Noted, what));
                Answer::Refuse(libc::EPERM)
            }
            Call::Connect { address } | Call::Bind { address } => {
                let what = match address {
                    // The C library asks the name service cache for users.
                    Address::Unix(p) if p.ends_with("nscd/socket") => {
                        return Answer::Refuse(libc::ENOENT)
                    }
                    Address::Ip(a) => ip(a),
                    Address::Unix(p) => format!("the Unix socket {}", p.display()),
                    Address::Abstract(n) => format!("the abstract Unix socket {n}"),
                    Address::Other(f) => family(f),
                    Address::Unreadable => "an address giong could not read".into(),
                };
                let what = if connect {
                    format!("connecting to {what}")
                } else {
                    format!("taking the address {what} for a socket")
                };
                self.note(task, (Weight::Fails, what));
                Answer::Refuse(libc::EACCES)
            }
        }
    }

    fn line(&mut self, stream: Stream, line: Vec<u8>) -> Vec<u8> {
        let utf8 = std::str::from_utf8(&line).is_ok();
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end_matches(['\r', '\n']);
        // What is no message goes on as text, and never as it came: cargo
        // takes escape sequences out of what it passes on, also one that a
        // line begins and a later one ends, and so what is left of a line, or
        // of cargo's own next one, would be the program's to choose.
        let plain = |text: &str| build::harmless(text) + "\n";
        if let Who::Examples(_) = self.who {
            // What an example that failed had to say is in here.
            if !self.hidden.is_empty() {
                self.missing(&build::plain(text));
            }
            return line;
        }
        if let Who::Compiler(krate) = &self.who {
            // This one comes out among cargo's own messages, warnings and
            // errors, and no message begins like this.
            let marked = || plain(&format!("rustc for {krate}: {text}")).into_bytes();
            if stream == Stream::Out {
                // No compiler has one to print.
                let Some(name) = message_of_cargo(text) else {
                    return marked();
                };
                self.note(0, (Weight::Fails, self.run.wrote_as_cargo(&name)));
                return Vec::new();
            }
            // This becomes a compiler's message, and cargo adds which.
            if let Some(v) = text.starts_with('{').then(|| object(text)).flatten() {
                if let Some(said) = error_of_code(&v).filter(|_| !self.hidden.is_empty()) {
                    self.missing(&said);
                }
                let Some((from, to)) = self.redirect else {
                    return shown(v);
                };
                if let Some(moved) = published(&line, self.run, from, to) {
                    return shown(moved);
                }
                // A file that the message names is in the real place by the
                // time that somebody looks.
                let (from, to) = (from.to_string_lossy(), to.to_string_lossy());
                let there = text.contains(&*from).then(|| text.replace(&*from, &to));
                return shown(there.and_then(|t| object(&t)).unwrap_or(v));
            }
            return if self.run.json {
                marked()
            } else {
                plain(text).into_bytes()
            };
        }
        // A build script's, whose output is directions for cargo.
        if stream == Stream::Out {
            // One of them may name flags for the compiler, with this between.
            let parts: Vec<String> = text.split('\x1f').map(build::harmless).collect();
            let line = parts.join("\x1f") + "\n";
            // cargo skips it in this case, and shall not find one in what is
            // made of it here.
            if !utf8 && line.trim_start().starts_with("cargo:") {
                return Vec::new();
            }
            if let Some(var) = loader_variable(line.as_bytes()) {
                let what = format!("setting {var} for the compiler (cargo::rustc-env)");
                self.note(0, (Weight::Fails, what));
                return Vec::new();
            }
            return tracked_as_ours(&line, &self.kept_back)
                .or_else(|| not_for_the_loader(line.as_bytes()))
                .unwrap_or(line)
                .into_bytes();
        }
        if !self.hidden.is_empty() {
            self.missing(text);
        }
        // Progress, say: each state of it was to replace the one before.
        plain(&text.replace('\r', "\n")).into_bytes()
    }
}

/// The message of a compiler's error that code of a crate worded or asked
/// for (`compile_error!`, `env!`, a macro that panicked): one of the
/// compiler's own has a code.
fn error_of_code(v: &Value) -> Option<String> {
    let own = v["level"] == "error" && v["code"].is_null();
    let mut said = own.then(|| v["message"].as_str())??.to_string();
    // "proc macro panicked", and below it what it said.
    for below in v["children"].as_array().into_iter().flatten() {
        said.push('\n');
        said.push_str(below["message"].as_str().unwrap_or(""));
    }
    Some(said)
}

/// `text` as JSON, when that is an object or a list, read more freely than by
/// anyone who reads it after this: what the compiler says of a macro's code
/// can be deep, and one key twice is one of the two to each reader.
fn object(text: &str) -> Option<Value> {
    let free = giong_json::Options::new()
        .max_depth(giong_json::MAX_DEPTH)
        .allow_duplicate_keys(true);
    let v = free.parse(text).ok()?;
    (v.is_object() || v.is_array()).then_some(v)
}

/// A message of the compiler's as it goes on to cargo, which shows the text in
/// it as it is on a terminal, now and from its cache. In a report of what a
/// later Rust will refuse that text is further in, for `cargo report`; and one
/// that says that a file is ready can have it as well, when a macro wrote it.
fn shown(mut v: Value) -> Vec<u8> {
    fn clean(v: &mut Value) {
        if let Some(fields) = v.as_object_mut() {
            for (key, v) in fields {
                match v.as_str().filter(|_| key == "rendered") {
                    Some(text) => *v = json!(build::coloured(text)),
                    None => clean(v),
                }
            }
        }
        v.as_array_mut().into_iter().flatten().for_each(clean);
    }
    clean(&mut v);
    format!("{v}\n").into_bytes()
}

/// The `reason` of cargo's messages.
const REASONS: [&str; 4] = [
    "compiler-artifact",
    "compiler-message",
    "build-script-executed",
    "build-finished",
];

/// The message of cargo's that a compiler's line was to be taken for, by its
/// `reason`, whatever stands before it that does not show: an object, or a
/// list of what is in one, which the usual reader (`cargo_metadata`) takes
/// too. This is for the report. What it does not see is still no message.
fn message_of_cargo(text: &str) -> Option<String> {
    let text = build::plain(text);
    let (before, message) = text.split_at(text.find(['{', '['])?);
    if before.contains(char::is_alphanumeric) {
        return None;
    }
    let v = object(message.trim_end())?;
    let first = || v[0].as_str().filter(|r| REASONS.contains(r));
    Some(v["reason"].as_str().or_else(first)?.to_string())
}

/// The variable a build script's line sets for the compiler that would run
/// code before giong's wrapper restricts anything, or change what the
/// wrapper does.
fn loader_variable(line: &[u8]) -> Option<String> {
    let l = std::str::from_utf8(line).ok()?.trim();
    let set = l
        .strip_prefix("cargo::rustc-env=")
        .or_else(|| l.strip_prefix("cargo:rustc-env="))?;
    let name = set.split('=').next()?;
    let bad = super::is_for_the_loader(name) || name.starts_with("GIONG_BUILD_SANDBOX");
    bad.then(|| name.to_string())
}

/// A build script's line that names library directories, with each written as
/// `/..` and the directory: the same one to the compiler and the linker, and
/// to cargo not one below its own, by the text, which is all it looks at.
///
/// Those below it cargo puts into the `LD_LIBRARY_PATH` of later compilers,
/// build scripts and rustdoc, for macros linked to a library made there. So
/// it would for giong and the shell of a launcher, which the loader starts
/// before any sandbox, with a `libc.so.6` that lies in such a directory, or
/// is put there later, or in another one that a link leads to.
fn not_for_the_loader(line: &[u8]) -> Option<String> {
    // As cargo reads it, which skips a line that is not UTF-8.
    let (key, value) = std::str::from_utf8(line).ok()?.trim().split_once('=')?;
    let aside = |dir: &str| match dir.find('/') {
        // `/x` or `native=/x`.
        Some(i) if i == 0 || dir[..i].ends_with('=') => format!("{}/..{}", &dir[..i], &dir[i..]),
        _ => dir.to_string(),
    };
    let value = match key {
        "cargo::rustc-link-search" | "cargo:rustc-link-search" => aside(value),
        "cargo::rustc-flags" | "cargo:rustc-flags" => value
            .split_whitespace()
            .map(|w| match w.strip_prefix("-L") {
                Some(dir) => format!("-L{}", aside(dir)),
                None => aside(w),
            })
            .collect::<Vec<_>>()
            .join(" "),
        _ => return None,
    };
    Some(format!("{key}={value}\n"))
}

/// A build script's `cargo::rerun-if-env-changed` with the name of a variable
/// that is `kept_back` from it, with the name of giong's own in its place.
///
/// cargo writes the value that it has itself of such a variable into its
/// notes in the target directory, where every crate may read it. giong's is
/// there in each build in the sandbox, and in none outside, where the script
/// runs again and has the real one.
fn tracked_as_ours(line: &str, kept_back: &[String]) -> Option<String> {
    let (key, name) = line.trim().split_once('=')?;
    let tracks = ["cargo::rerun-if-env-changed", "cargo:rerun-if-env-changed"];
    let is_kept = tracks.contains(&key) && kept_back.iter().any(|k| k == name);
    is_kept.then(|| format!("{key}={}\n", policy::GIONG))
}

/// The names of the variables that a program does not get as cargo gave them:
/// `given` is that, and `gets` what it gets.
fn changed(given: Vec<(OsString, OsString)>, gets: &[(OsString, OsString)]) -> Vec<String> {
    let lost = given.iter().filter(|var| !gets.contains(var));
    let new = gets.iter().filter(|var| !given.contains(var));
    let names = lost.chain(new).filter_map(|(name, _)| name.to_str());
    names.map(String::from).collect()
}

/// What a compiler wrote down for cargo of the variables that its crate asked
/// for (`# env-dep:NAME`), with giong's own in place of one that it did not get
/// as cargo has it ([`changed`]: a token, `HOME`). By its own environment cargo
/// would find that one changed and compile the crate again in each build, with
/// all that need it.
fn dep_info_as_ours(text: &str, changed: &[String], giong: &str) -> String {
    let giong = giong.replace('\\', "\\\\");
    let giong = giong.replace('\n', "\\n").replace('\r', "\\r");
    let line = |line: &str| {
        let asked = line.trim_end_matches('\n').strip_prefix("# env-dep:");
        let name = asked.map(|a| a.split_once('=').map_or(a, |(name, _)| name));
        match name.filter(|n| changed.iter().any(|c| c == n)) {
            Some(_) => format!("# env-dep:{}={giong}\n", policy::GIONG),
            None => line.to_string(),
        }
    };
    text.split_inclusive('\n').map(line).collect()
}

/// Runs `program` as `w` watches, and tells what it was refused.
fn watch(mut w: Watcher<'_>, program: &Program<'_>, as_json: bool) -> Result<Exit, String> {
    let ended = kernel::supervise(program, &mut w);
    // Also when giong had to stop it: what it had asked for by then.
    let exit = finish(w, *ended.as_ref().unwrap_or(&Exit::Code(1)), as_json);
    ended.map(|_| exit).map_err(|e| e.to_string())
}

/// After a supervised run: writes down what was refused, says it, and gives
/// how the run is to end.
fn finish(mut w: Watcher<'_>, exit: Exit, as_json: bool) -> Exit {
    if exit != Exit::Code(0) {
        for what in std::mem::take(&mut w.missed) {
            w.note(0, (Weight::Noted, what));
        }
    }
    let Some((text, record)) = w.tell(exit != Exit::Code(0)) else {
        return exit;
    };
    say(&text, as_json);
    write_down(w.judge.layout, &record);
    match exit {
        Exit::Code(0) => Exit::Code(1),
        exit => exit,
    }
}

/// Appends `record` to the log of the build ([`Layout::log`]), one JSON
/// document a line: what a run was refused (`run` says which: a later record
/// of it is in place of the one before), or `cannot`, why nothing could be run
/// at all. This process does, outside the program's sandbox: what giong reports
/// does not rest on what the program printed.
fn write_down(layout: &Layout, record: &Value) {
    let log = fs::OpenOptions::new().append(true).open(&layout.log);
    let done = log.and_then(|mut f| f.write_all(format!("{record}\n").as_bytes()));
    if let Err(e) = done {
        let log = layout.log.display();
        say(
            &format!("giong: {log}: what the sandbox refused cannot be written down: {e}"),
            false,
        );
    }
}

/// What is said of a run in which something was refused.
#[derive(Debug, PartialEq)]
struct Report {
    title: String,
    /// The crate to look at; empty when that is not known.
    krate: String,
    refused: Vec<String>,
    /// Whether the build stops for it, however the program ended.
    fails: bool,
}

/// What a program that connects to a host by its name comes to.
const LOOKUP: &str = "looking up a host on the network, to connect to it";

fn for_a_name(what: &str) -> bool {
    let files = ["resolv.conf", "host.conf", "hosts", "gai.conf"];
    what.strip_prefix("reading /etc/")
        .map_or(what.starts_with("opening an IPv"), |f| files.contains(&f))
}

/// `None` when nothing is to be said: nothing was refused, or the program
/// `failed` not over what any build may try.
fn report(
    who: &Who,
    refusals: &[Refusal],
    more: &[(Weight, usize)],
    failed: bool,
) -> Option<Report> {
    let fails = refusals.iter().any(|r| r.weight == Weight::Fails);
    if refusals.is_empty() || !(failed || fails) {
        return None;
    }
    // "opening an IPv4 socket" says less than the connect that followed. For a
    // host with a name the C library reads its files about names and does not
    // come to a connect.
    let any = |begins: &str| refusals.iter().any(|r| r.what.starts_with(begins));
    let connects = any("connecting");
    let looks_up = !connects && any("opening an IPv") && any("reading /etc/resolv.conf");
    let shown: Vec<&Refusal> = refusals
        .iter()
        .filter(|r| !(connects && r.what.starts_with("opening an IPv")))
        .filter(|r| !(looks_up && r.weight == Weight::Noted && for_a_name(&r.what)))
        .filter(|r| r.weight == Weight::Fails || !fails)
        .collect();
    let mut macros: Vec<&str> = shown.iter().filter_map(|r| r.by.as_deref()).collect();
    macros.sort_unstable();
    macros.dedup();
    let (subject, krate) = match who {
        Who::Script(c) => (format!("the build script of {c}"), c.clone()),
        Who::Examples(c) if macros.is_empty() => {
            let example = "an example in the documentation of";
            (
                format!("{example} {c}, or a macro that it uses,"),
                c.clone(),
            )
        }
        Who::Compiler(c) | Who::Examples(c) => match macros.as_slice() {
            // Some macro, and no one knows which: the crate that is
            // compiled is not the one to look at.
            [] => (format!("the compiler, for {c},"), String::new()),
            [m] => (
                format!("the procedural macro crate {m}, while {c} was compiled,"),
                m.to_string(),
            ),
            many => (
                format!(
                    "the procedural macro crates {}, while {c} was compiled,",
                    many.join(" and ")
                ),
                many.join(" and "),
            ),
        },
    };
    let title = if fails {
        format!("{subject} asked for what no build needs, and the sandbox refused it")
    } else {
        format!("{subject} failed after the sandbox refused something it asked for")
    };
    let mut refused: Vec<String> = Vec::new();
    for r in &shown {
        if !refused.contains(&r.what) {
            refused.push(r.what.clone());
        }
    }
    if looks_up {
        refused.push(LOOKUP.to_string());
    }
    // The list is not the whole of it, and says so.
    let left_out = |w: Weight| w == Weight::Fails || !fails;
    let more = more.iter().filter(|(w, _)| left_out(*w)).map(|(_, n)| n);
    refused.extend(super::unlisted(more.sum()));
    Some(Report {
        title,
        krate,
        refused,
        fails,
    })
}

/// What to do about a refusal in `krate` (`name version`, or empty when it is
/// not known), which is the user's `own` or not, by what was `refused`. `off`
/// is [`Layout::off`](super::policy::Layout).
pub fn fix(krate: &str, fails: bool, own: bool, refused: &[impl AsRef<str>], off: &str) -> String {
    if own {
        return format!(
            "this crate is your own: have it build without that (what it generates goes into \
             OUT_DIR), or, if you trust all other crates of the build, also those that have not \
             run yet, {off}"
        );
    }
    if !fails {
        let network = |r: &str| r == LOOKUP || r.starts_with("opening an IPv");
        if refused.iter().any(|r| network(r.as_ref())) {
            return format!(
                "a build in the sandbox has no network. Give the crate what it wants to download \
                 in the way its documentation says (often a variable with a path, or a feature), \
                 or, if you trust it and all other crates of the build, also those that have not \
                 run yet, {off}"
            );
        }
        return format!(
            "if the crate needs this, and you trust it and all others of the build, also those \
             that have not run yet, {off}"
        );
    }
    let name = if krate.is_empty() || krate.contains(" and ") {
        "<crate>".to_string()
    } else {
        krate.replace(' ', "@")
    };
    // What a linker does by itself: nobody's code is on the stack.
    let flags = if krate.is_empty() {
        "where flags for the compiler or the linker have it write a file more (a linker map, by \
         RUSTFLAGS or cargo::rustc-link-arg), leave them out; otherwise, "
    } else {
        ""
    };
    format!(
        "{flags}do not build this crate outside the sandbox before you have read its source; go back to \
         a version you trust (cargo update {name} --precise <version>) or remove it, and report \
         it to its registry (about a crate that is meant to do this: giong explain {})",
        Code::BUILD_REFUSED
    )
}

// ------------------------------------------------------------ the compiler

/// What a compiler run's arguments say.
#[derive(Default, Debug, PartialEq, Eq)]
struct Run {
    name: String,
    out_dir: Option<PathBuf>,
    /// `-C extra-filename`: cargo's hash of the unit.
    extra: String,
    incremental: Option<PathBuf>,
    source: Option<PathBuf>,
    build_script: bool,
    json: bool,
    /// `-C rpath`: the output names the libraries by the way from it to them.
    rpath: bool,
    /// The procedural macros it is given by name (`--extern m=.../libm-1.so`).
    macros: Vec<String>,
}

impl Run {
    fn of(args: &[OsString]) -> Run {
        let mut r = Run::default();
        let mut bin = false;
        let text: Vec<&str> = args.iter().map(|a| a.to_str().unwrap_or("")).collect();
        let codegen = |r: &mut Run, v: &str| {
            if let Some(x) = v.strip_prefix("extra-filename=") {
                r.extra = x.to_string();
            } else if let Some(x) = v.strip_prefix("incremental=") {
                r.incremental = Some(x.into());
            } else if ["rpath", "rpath=yes", "rpath=on", "rpath=true"].contains(&v) {
                r.rpath = true;
            }
        };
        let mut i = 0;
        while i < text.len() {
            let next = text.get(i + 1).copied().unwrap_or("");
            match text[i] {
                "--crate-name" => r.name = next.to_string(),
                "--out-dir" | "-o" => r.out_dir = Some(next.into()),
                "--crate-type" => bin = next == "bin",
                "-C" => codegen(&mut r, next),
                "--error-format" => r.json = next == "json",
                "--extern" => {
                    let (name, file) = next.split_once('=').unwrap_or((next, ""));
                    // `noprelude:name` and the like.
                    let name = name.rsplit(':').next().unwrap_or(name);
                    if file.ends_with(std::env::consts::DLL_SUFFIX) {
                        r.macros.push(name.to_string());
                    }
                }
                a => {
                    if let Some(v) = a.strip_prefix("--out-dir=") {
                        r.out_dir = Some(v.into());
                    } else if let Some(v) = a.strip_prefix("-C") {
                        codegen(&mut r, v);
                    } else if a == "--error-format=json" {
                        r.json = true;
                    } else if !a.starts_with('-') && a.ends_with(".rs") && r.source.is_none() {
                        r.source = Some(a.into());
                    }
                    i += 1;
                    continue;
                }
            }
            i += 2;
        }
        r.build_script = bin && r.name.starts_with("build_script_");
        r
    }

    /// Whether it is a program of the project's (`[[bin]]`, an example) that is
    /// called like a build script, by the name that cargo gives `as_program`:
    /// to no build script.
    fn is_program(&self, as_program: Option<&OsStr>) -> bool {
        let name = as_program.and_then(OsStr::to_str);
        name.is_some_and(|n| n.replace('-', "_") == self.name)
    }

    /// For the report: this compiler wrote cargo's message `name`. No call
    /// says which macro it was, so all that the crate uses are named.
    fn wrote_as_cargo(&self, name: &str) -> String {
        let given = match self.macros.as_slice() {
            [] => String::new(),
            m => format!(" (the crate uses the macros of {})", m.join(", ")),
        };
        format!("writing cargo's message `{name}` in cargo's place{given}")
    }

    /// Whether `file` is one of this run's outputs, by its name. Of a crate
    /// called `c`, `libc.so` may be one and `libc.so.6` never is.
    fn owns(&self, file: &str) -> bool {
        let stem = file.strip_prefix("lib").unwrap_or(file);
        let own = format!("{}{}", self.name, self.extra);
        [stem, file].iter().any(|s| {
            s.strip_prefix(own.as_str()).is_some_and(|rest| {
                rest.is_empty()
                    || rest.starts_with(".long-type-")
                    || rest.strip_prefix('.').is_some_and(|kind| {
                        !kind.is_empty() && kind.bytes().all(|b| b.is_ascii_alphabetic())
                    })
            })
        })
    }
}

/// `name version` of the crate at `source`: from the directory of a
/// downloaded one (`serde-1.0.2/src/lib.rs`), which cargo names; else what
/// cargo says about the package.
fn crate_of(layout: &Layout, source: &Path, name: &str) -> String {
    let from_dir = || -> Option<String> {
        let rest = source
            .strip_prefix(layout.cargo_home.join("registry/src"))
            .ok()?;
        let dir = rest.components().nth(1)?.as_os_str().to_str()?;
        let at = dir.match_indices('-').map(|(i, _)| i).find(|i| {
            dir[i + 1..].starts_with(|c: char| c.is_ascii_digit()) && dir[i + 1..].contains('.')
        })?;
        Some(format!("{} {}", &dir[..at], &dir[at + 1..]))
    };
    from_dir().unwrap_or_else(|| {
        // A build script can set these (`cargo::rustc-env`).
        let var = |v: &str| {
            let v = std::env::var(v).ok().filter(|v| !v.is_empty())?;
            Some(v.replace(build::steers, "?"))
        };
        match (var("CARGO_PKG_NAME"), var("CARGO_PKG_VERSION")) {
            (Some(n), Some(v)) => format!("{n} {v}"),
            _ => name.to_string(),
        }
    })
}

/// Has the compiler put into its output the debug information that it would
/// leave in files beside it: the output moves, and it names them by path.
/// (Written in place, it would need the directory of every crate's library,
/// which is on cargo's `LD_LIBRARY_PATH`, and macros would have it too.)
fn whole(args: &mut [OsString]) {
    for a in args {
        let unpacked = a
            .to_str()
            .and_then(|a| a.strip_suffix("split-debuginfo=unpacked"));
        if let Some(flag) = unpacked {
            *a = format!("{flag}split-debuginfo=off").into();
        }
    }
}

/// The variables that the build script with this `OUT_DIR` had cargo set
/// (`cargo::rustc-env`), and what to, by what cargo keeps of its output. A
/// script can name another one's directory: what is in there is no secret then
/// either, and a value counts only where it is the one that the compiler gets.
fn set_by_script(out_dir: &Path, layout: &Layout) -> HashMap<String, String> {
    let unit = fs::canonicalize(out_dir).ok();
    let unit = unit.filter(|d| d.starts_with(&layout.build_dir));
    let unit = unit.as_deref().and_then(Path::parent);
    // As cargo 1.97 has it, and as 1.100 does.
    let output = unit.map(|u| ["output", "run/stdout"].map(|f| fs::read(u.join(f))));
    let output = output.into_iter().flatten().find_map(Result::ok);
    let text = output.unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let set = text.lines().filter_map(|line| {
        let line = line.trim().strip_prefix("cargo:")?;
        let line = line.strip_prefix(':').unwrap_or(line);
        line.strip_prefix("rustc-env=")?.split_once('=')
    });
    // Of two for one name the last holds.
    set.map(|(name, value)| (name.into(), value.into()))
        .collect()
}

/// Runs a compiler (`args[0]`) in a sandbox of its own.
fn compiler(args: Vec<OsString>) -> Result<Exit, String> {
    let unread = |e| format!("cargo's environment cannot be read: {e}");
    let cargos = parents_environment().map_err(unread)?;
    let mut layout = parents_layout()
        .map_err(unread)?
        .ok_or("the program that started this wrapper is not a cargo that giong started")?;
    let said = std::env::var_os("OUT_DIR").map(|d| set_by_script(Path::new(&d), &layout));
    let said = said.unwrap_or_default();
    layout.set = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value)))
        .filter(|(name, value)| {
            // The same as cargo's own value, it is no news that it was set.
            let is_new = || !cargos.iter().any(|(n, v)| n == &**name && v == value);
            said.get(name).is_some_and(|v| value == &**v) || !layout.env.contains(name) && is_new()
        })
        .map(|(name, _)| name)
        .collect();
    pass_on_little(&layout)?;
    let mut run = Run::of(&args);
    run.build_script &= !run.is_program(std::env::var_os("CARGO_BIN_NAME").as_deref());
    if run.rpath {
        return Err(
            "it moves what the compiler writes, and `rpath` in the profile (or `-C rpath`) needs \
             that in place; leave it out"
                .into(),
        );
    }
    // Not read here: a build script can have cargo pass one that it wrote
    // (`cargo::rustc-cfg=@file`), and what this function takes from the
    // arguments decides what the compiler may write.
    let more = args.iter().skip(1).map(|a| a.to_string_lossy());
    if let Some(file) = more.into_iter().find(|a| a.starts_with('@')) {
        return Err(format!(
            "the compiler is to read more of its arguments from a file (`{}`), and the sandbox \
             goes by those it can see; put them where that file is named, in RUSTFLAGS say",
            file.replace(build::steers, "?")
        ));
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let source = run.source.as_ref().map(|s| policy::plain(&cwd.join(s)));
    let local = source.as_ref().is_some_and(|s| {
        let real = fs::canonicalize(s).unwrap_or_else(|_| s.clone());
        layout.is_local(s, &real)
    });
    // The same path in every build of a unit, as its real one is.
    let real_out = run.out_dir.as_ref().map(|o| cwd.join(o));
    let private = Private::new(layout.run.join(match &real_out {
        Some(o) if !run.name.is_empty() => {
            let mut h = std::hash::DefaultHasher::new();
            std::hash::Hash::hash(&(o, &run.name, &run.extra), &mut h);
            format!("{}-{:016x}", run.name, std::hash::Hasher::finish(&h))
        }
        _ => format!("p{}", std::process::id()),
    }))?;
    let private = &private.0;

    // The compiler writes into a directory of its own, and what is its
    // output moves from there: `deps/` holds every crate's, and a macro that
    // could write there could change another crate's library, or plant one.
    let mut args = args;
    whole(&mut args);
    let out = private.join("out");
    let redirect = real_out
        .clone()
        .filter(|_| !run.name.is_empty() && args.contains(&"--out-dir".into()))
        .map(|o| (out.clone(), o));
    if redirect.is_some() {
        if let Some(i) = args.iter().position(|a| a == "--out-dir") {
            args[i + 1] = out.clone().into();
        }
    }
    let mut writes = vec![private.clone()];
    if let Some(i) = &run.incremental {
        // Made by the compiler, which cannot make it from in here.
        let _ = fs::create_dir_all(cwd.join(i));
    }
    let in_place = real_out.clone().filter(|_| redirect.is_none());
    let incremental = run.incremental.as_ref().map(|i| cwd.join(i));
    // By their real paths, which is what a call is judged by: the target
    // directory may have been named with `..`, or by way of a link.
    writes.extend(
        in_place
            .into_iter()
            .chain(incremental)
            .map(|d| fs::canonicalize(&d).unwrap_or(d)),
    );
    let krate = source.as_ref().map_or_else(
        || "cargo's questions about the compiler".to_string(),
        |s| crate_of(&layout, s, &run.name),
    );
    let program = args[0].clone();
    // rustdoc compiles the examples of a crate and runs them.
    let runs: &[PathBuf] = if args.iter().any(|a| a == "--test") && run.out_dir.is_none() {
        std::slice::from_ref(private)
    } else {
        &[]
    };
    let rules = policy::inner(&layout, local, &writes, runs);
    let judge = Judge {
        layout: &layout,
        rules: &rules,
        local,
        private,
        writes: &writes,
        source: None,
        real: Default::default(),
    };
    let who = if runs.is_empty() {
        Who::Compiler(krate.clone())
    } else {
        Who::Examples(krate.clone())
    };
    let w = Watcher::new(judge, who, &run, redirect.as_ref());
    let relay: &[Stream] = if !runs.is_empty() {
        &[Stream::Out]
    } else if redirect.is_some() || source.is_some() {
        &[Stream::Out, Stream::Err]
    } else {
        &[]
    };
    let program = Program {
        path: &program,
        args,
        env: policy::environment(
            std::env::vars_os(),
            &layout,
            private,
            local,
            runs.is_empty(),
        ),
        rules: &rules,
        relay,
    };
    let changed = changed(std::env::vars_os().collect(), &program.env);
    // What it was refused is told before its output moves: a macro may have
    // seen to it that this goes wrong.
    let exit = watch(w, &program, run.json)?;
    if let Some((from, to)) = &redirect {
        let ours = |text: &str| dep_info_as_ours(text, &changed, &layout.giong.to_string_lossy());
        collect(&run, from, to, ours).map_err(|e| format!("moving the output: {e}"))?;
        if run.build_script && exit == Exit::Code(0) {
            let file = to.join(format!("{}{}", run.name, run.extra));
            launch_instead(&file, &About { krate, local })
                .map_err(|e| format!("the launcher: {e}"))?;
        }
    }
    Ok(exit)
}

/// Moves the compiler's outputs to where cargo expects them. Anything else
/// it left is dropped with the directory. `dep_info` is what becomes of the
/// text that says what the crate depends on.
fn collect(run: &Run, from: &Path, to: &Path, dep_info: impl Fn(&str) -> String) -> io::Result<()> {
    for e in fs::read_dir(from)? {
        let e = e?;
        let name = e.file_name();
        if name.to_str().is_some_and(|n| run.owns(n)) && e.file_type()?.is_file() {
            if e.path().extension().is_some_and(|x| x == "d") {
                let text = fs::read(e.path())?;
                if let Ok(text) = String::from_utf8(text) {
                    // A new file: this one could be another's by a second name.
                    fs::remove_file(e.path())?;
                    fs::write(e.path(), dep_info(&text))?;
                }
            }
            fs::rename(e.path(), to.join(name))?;
        }
    }
    Ok(())
}

/// The compiler says in JSON when a file is ready; cargo starts the crates
/// that need a library's metadata right then. Links the file to its real
/// place and names that place. `None`: some other line, or one that a macro
/// wrote to have another file moved.
fn published(line: &[u8], run: &Run, from: &Path, to: &Path) -> Option<Value> {
    if !line.starts_with(b"{\"$message_type\":\"artifact\"") {
        return None;
    }
    let mut v = giong_json::parse_bytes(line).ok()?;
    let file = PathBuf::from(v["artifact"].as_str()?);
    let name = file.file_name()?.to_str().filter(|n| run.owns(n))?;
    if file.parent()? != from {
        return None;
    }
    let real = to.join(name);
    if v["emit"] == "metadata" {
        // Linked, not moved: the compiler still reads it. Linked aside
        // first, since the old one is there until the rename, and where the
        // program cannot put something else in its place.
        let aside = from.parent()?.with_extension("published");
        let _ = fs::remove_file(&aside);
        fs::hard_link(&file, &aside).ok()?;
        let plain = fs::symlink_metadata(&aside).is_ok_and(|m| m.is_file());
        let moved = plain && fs::rename(&aside, &real).is_ok();
        // rename() does nothing when both names are the same file.
        let _ = fs::remove_file(&aside);
        if !moved {
            return None;
        }
    }
    v["artifact"] = json!(real.to_string_lossy());
    Some(v)
}

// ------------------------------------------------------------ build script

/// What the launcher knows of the build script it stands for, written down
/// by the wrapper that compiled it.
struct About {
    krate: String,
    local: bool,
}

/// What the name of a compiled build script ends in once a launcher has
/// taken its place.
const REAL: &str = ".giong-real";

/// Puts a launcher where the compiled build script `file` is: cargo has no
/// setting for a program around build scripts, but it runs whatever is
/// there, also through the second name it links the file to. The launcher
/// says only the program's name, which is next to it, so the two can be
/// copied to another project's build directory (the build store does).
/// `file` never is half a launcher, and keeps its time, by which cargo tells
/// what is out of date.
fn launch_instead(file: &Path, about: &About) -> io::Result<()> {
    let mut name = file.file_name().unwrap_or_default().to_os_string();
    name.push(REAL);
    // It stands in a shell script.
    let name = name
        .to_str()
        .filter(|n| n.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c)))
        .ok_or_else(|| io::Error::other(format!("an unusual name: {}", file.display())))?;
    let real = file.with_file_name(name);
    let time = fs::metadata(file)?.modified()?;
    let _ = fs::remove_file(&real);
    // cargo may already have linked the program to a second name.
    fs::hard_link(file, &real)?;
    let aside = file.with_extension("giong-new");
    let _ = fs::remove_file(&aside);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o755)
        .open(&aside)?;
    f.write_all(launcher(about, name).as_bytes())?;
    f.set_permissions(fs::Permissions::from_mode(0o755))?;
    f.set_modified(time)?;
    drop(f);
    fs::rename(aside, file)
}

/// Puts launchers in place of the build scripts that an ordinary cargo
/// compiled, before a build in the sandbox runs them.
pub fn launch_others(layout: &Layout) -> io::Result<()> {
    let dirs = |d: &Path| -> Vec<PathBuf> {
        fs::read_dir(d)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
            .collect()
    };
    let is_hash = |n: &str| n.len() == 16 && n.bytes().all(|b| b.is_ascii_hexdigit());
    let name = |p: &Path| {
        p.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let mut profiles = dirs(&layout.build_dir);
    for d in profiles.clone() {
        // `<target>/debug/build/` besides `debug/build/`.
        profiles.extend(dirs(&d).into_iter().filter(|p| p.join("build").is_dir()));
    }
    for unit in profiles.iter().flat_map(|p| dirs(&p.join("build"))) {
        // `<crate>-<hash>/build-script-build`, or from cargo 1.100
        // `<crate>/<hash>/out/build_script_build`.
        let unit_name = name(&unit);
        let old = unit_name.rsplit_once('-').filter(|(_, h)| is_hash(h));
        let (krate, places) = match old {
            Some((krate, _)) => (krate.to_string(), vec![unit.clone()]),
            None => {
                let hashes = dirs(&unit).into_iter().filter(|d| is_hash(&name(d)));
                let scripts = hashes.filter(|d| !is_a_program(d));
                (unit_name, scripts.map(|d| d.join("out")).collect())
            }
        };
        for f in places
            .iter()
            .flat_map(|p| fs::read_dir(p).into_iter().flatten().flatten())
        {
            let n = f.file_name().to_string_lossy().into_owned();
            let script = n.starts_with("build-script-") || n.starts_with("build_script_");
            let f = f.path();
            if script && !n.contains('.') && f.is_file() && about(&f).is_none() {
                let about = About {
                    local: layout.local_names.contains(&krate),
                    krate: krate.clone(),
                };
                launch_instead(&f, &about)?;
            }
        }
    }
    Ok(())
}

/// Whether what is in `unit`, a directory of cargo's from 1.100 on, is a
/// program of the project's and no build script, by the names of cargo's notes
/// on it: one may be called `build-script-server`.
fn is_a_program(unit: &Path) -> bool {
    let notes = fs::read_dir(unit.join("fingerprint")).into_iter().flatten();
    let names = notes.flatten().map(|e| e.file_name());
    let names: Vec<String> = names.filter_map(|n| n.into_string().ok()).collect();
    let any = |begins: &str| names.iter().any(|n| n.starts_with(begins));
    ["bin-", "example-", "test-"].into_iter().any(any) && !any("build-script-")
}

/// What stands for a build script. In a build that giong started it runs
/// giong, wherever that one is; an ordinary cargo that comes across it gets
/// the program itself, also when giong is gone.
///
/// Whatever the user's shell is and has been told (`SHELLOPTS` with `errexit`
/// and `pipefail`, a function called `[`), it goes on to giong.
///
/// What the shell drops of the environment goes to giong in
/// [`policy::LEFT_OUT`]. Where that is more than one variable can hold, which
/// another crate can bring about (`DEP_X_A.B`), only what is for one target
/// does: no name that a crate chooses has a `-` in it. The programs for that
/// are the system's: the script is in no sandbox of its own yet, and the
/// user's search path may lead into the working directory, which is the
/// crate's.
fn launcher(about: &About, program: &str) -> String {
    let v = json!({"crate": about.krate, "local": about.local, "program": program});
    format!(
        "#!/bin/sh\n{MARK}{v}\n\
         case \"${{{giong}-}}\" in ?*)\n\
         dropped() {{ (PATH=/usr/bin:/bin LC_ALL=C; export LC_ALL; exec 2>/dev/null\n\
         command tr '\\000\\n' '\\n\\001' <\"/proc/$$/environ\" | command grep -a \"$@\" |\n\
         command od -An -v -tx1) || :; }}\n\
         {left}=$(dropped -Ev '^([A-Za-z_][A-Za-z0-9_]*=|{function})')\n\
         case ${{#{left}}} in ??????*) {left}=$(dropped -E '^[A-Z][A-Z0-9_]*_[a-z0-9_.]+-[a-z0-9_.-]+=') ;; esac\n\
         case ${{#{left}}} in ??????*) {left}= ;; esac\n\
         export {left}\n\
         exec \"${giong}\" {BUILD_SCRIPT} \"$0\" \"$@\" ;;\n\
         esac\n\
         exec \"${{0%/*}}/{program}\" \"$@\"\n",
        giong = policy::GIONG,
        left = policy::LEFT_OUT,
        function = policy::FUNCTION,
    )
}

/// Starts the line of a launcher that [`About`] is on.
const MARK: &str = "# giong build sandbox: ";

/// What a launcher says: its build script, and the program itself. `None`
/// when `file` is not one.
fn about(file: &Path) -> Option<(About, PathBuf)> {
    let mut head = Vec::new();
    io::Read::read_to_end(
        &mut io::Read::take(fs::File::open(file).ok()?, 8192),
        &mut head,
    )
    .ok()?;
    if !head.starts_with(b"#!") {
        return None;
    }
    let text = std::str::from_utf8(&head).ok()?;
    let v = giong_json::parse(text.lines().find_map(|l| l.strip_prefix(MARK))?).ok()?;
    let about = About {
        krate: v["crate"].as_str()?.to_string(),
        local: v["local"] == true,
    };
    let program = v["program"].as_str().filter(|p| !p.contains('/'))?;
    Some((about, file.with_file_name(program)))
}

/// The variables that cargo sets for each build script, besides those that
/// begin with its name or the compiler's, which are never from `.env`.
const OF_CARGO: &[&str] = &[
    "DEBUG",
    "HOST",
    "NUM_JOBS",
    "OPT_LEVEL",
    "OUT_DIR",
    "PROFILE",
    "TARGET",
];

fn build_script(args: Vec<OsString>) -> Result<Exit, String> {
    let script = PathBuf::from(args.first().ok_or("no build script named")?);
    let (about, program) =
        about(&script).ok_or_else(|| format!("{} is not a launcher", script.display()))?;
    let unread = |e| format!("cargo's environment cannot be read: {e}");
    let cargos = parents_environment().map_err(unread)?;
    let layout = parents_layout().map_err(unread)?;
    let mut layout =
        layout.ok_or("what started this launcher is not a cargo that giong started")?;
    pass_on_little(&layout)?;
    // Never `.env`'s, also when that says the same (`DEBUG=true`).
    layout.dotenv.retain(|n| !OF_CARGO.contains(&n.as_str()));
    let out_dir = std::env::var_os("OUT_DIR")
        .map(PathBuf::from)
        .ok_or("cargo gave the build script no OUT_DIR")?;
    let out_dir = fs::canonicalize(&out_dir).map_err(|e| format!("OUT_DIR: {e}"))?;
    if !out_dir.starts_with(&layout.build_dir) {
        return Err(format!(
            "OUT_DIR is outside the build directory: {}",
            out_dir.display()
        ));
    }
    let source = std::env::current_dir().ok();
    let private = Private::new(layout.run.join(format!("p{}", std::process::id())))?;
    let private = &private.0;
    let writes = [out_dir.clone(), private.clone()];
    let rules: Rules = policy::inner(
        &layout,
        about.local,
        &writes,
        std::slice::from_ref(&program),
    );
    let judge = Judge {
        layout: &layout,
        rules: &rules,
        local: about.local,
        private,
        writes: &writes,
        source: source.as_deref(),
        real: Default::default(),
    };
    let no_compiler = Run::default();
    let mut w = Watcher::new(judge, Who::Script(about.krate.clone()), &no_compiler, None);
    let env = policy::environment(given(), &layout, private, about.local, true);
    // cargo's own value of `TARGET`, say, can be from `.env`, and the script
    // gets the one that cargo makes.
    let whole = layout_in(&cargos).map_err(unread)?;
    let sources = [
        (given().collect(), &layout),
        (cargos, whole.as_ref().unwrap_or(&layout)),
    ];
    for (has, l) in sources {
        w.kept_back
            .extend(policy::kept_back(has, l, about.local, &env));
    }
    let program = Program {
        path: program.as_os_str(),
        args,
        env,
        rules: &rules,
        relay: &[Stream::Out, Stream::Err],
    };
    watch(w, &program, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(line: &str) -> Run {
        Run::of(&line.split(' ').map(OsString::from).collect::<Vec<_>>())
    }

    fn refused(weight: Weight, what: &str, by: Option<&str>) -> Refusal {
        Refusal {
            weight,
            what: what.into(),
            by: by.map(String::from),
            times: 1,
        }
    }

    /// What the report says, and when there is one.
    #[test]
    fn a_report_names_who_asked_and_what_counts() {
        use Weight::{Fails, Noted};
        let script = Who::Script("evil 0.1.0".into());
        let compiler = Who::Compiler("app 1.0.0".into());
        let harmless = refused(Noted, "reading /etc/passwd", None);
        let bad = refused(Fails, "reading /home/u/.ssh/key", None);

        // What any build may try is told of when the program failed, and
        // what none needs always is, without the rest.
        assert_eq!(report(&script, &[], &[], true), None);
        assert_eq!(
            report(&script, std::slice::from_ref(&harmless), &[], false),
            None
        );
        let said = report(&script, std::slice::from_ref(&harmless), &[], true).unwrap();
        assert_eq!(
            said.title,
            "the build script of evil 0.1.0 failed after the sandbox refused something it asked for"
        );
        assert_eq!((said.krate.as_str(), said.fails), ("evil 0.1.0", false));
        assert_eq!(said.refused, ["reading /etc/passwd"]);
        for failed in [false, true] {
            let said = report(&script, &[harmless.clone(), bad.clone()], &[], failed).unwrap();
            assert_eq!(
                said.title,
                "the build script of evil 0.1.0 asked for what no build needs, and the sandbox \
                 refused it"
            );
            assert!(said.fails);
            assert_eq!(said.refused, ["reading /home/u/.ssh/key"]);
        }

        // The macro, not the crate that is compiled, when it is known.
        let by = |names: &[Option<&str>]| {
            let calls: Vec<Refusal> = names.iter().map(|n| refused(Fails, "x", *n)).collect();
            let said = report(&compiler, &calls, &[], false).unwrap();
            (said.title, said.krate)
        };
        let (title, krate) = by(&[None]);
        assert!(
            title.starts_with("the compiler, for app 1.0.0, asked"),
            "{title}"
        );
        assert_eq!(krate, "");
        let (title, krate) = by(&[Some("bad_macro"), None, Some("bad_macro")]);
        let start = "the procedural macro crate bad_macro, while app 1.0.0 was compiled, asked";
        assert!(title.starts_with(start), "{title}");
        assert_eq!(krate, "bad_macro");
        assert_eq!(by(&[Some("b"), Some("a")]).1, "a and b");
        // rustdoc runs the examples of a crate: that is its own code.
        let examples = Who::Examples("app 1.0.0".into());
        let of = |by| {
            let said = report(&examples, &[refused(Fails, "x", by)], &[], false).unwrap();
            (said.title, said.krate)
        };
        let (title, krate) = of(None);
        let start = "an example in the documentation of app 1.0.0, or a macro that it uses, asked";
        assert!(title.starts_with(start), "{title}");
        assert_eq!(krate, "app 1.0.0");
        assert_eq!(of(Some("bad_macro")).1, "bad_macro");
        // Nobody is blamed for what is not in the list.
        let noted = refused(Noted, "x", Some("innocent"));
        let said = report(&compiler, &[noted, bad.clone()], &[], true).unwrap();
        assert_eq!(said.krate, "");

        // The socket goes without saying when its connect is there.
        let socket = refused(Fails, "opening an IPv4 socket", None);
        let connect = refused(Fails, "connecting to 1.2.3.4:80", None);
        let said = report(&script, &[socket.clone(), connect], &[], true).unwrap();
        assert_eq!(said.refused, ["connecting to 1.2.3.4:80"]);
        let said = report(&script, &[socket], &[], true).unwrap();
        assert_eq!(said.refused, ["opening an IPv4 socket"]);
        // A host with a name is looked up first, and that is all there is.
        let mut asked: Vec<Refusal> = [
            "opening an IPv6 socket",
            "reading /etc/host.conf",
            "reading /etc/resolv.conf",
            "reading /etc/hosts",
            "opening an IPv4 socket",
        ]
        .map(|what| refused(Noted, what, None))
        .into();
        let said = report(&script, &asked, &[], true).unwrap();
        assert_eq!(said.refused, [LOOKUP]);
        assert!(report(&script, &asked, &[], false).is_none());
        asked.push(refused(Fails, "looking for ~/.netrc", None));
        let said = report(&script, &asked, &[], false).unwrap();
        assert_eq!(said.refused, ["looking for ~/.netrc", LOOKUP]);

        // A list that is not the whole says so, of what it lists.
        let last = |calls: &[Refusal], more: &[(Weight, usize)]| {
            let said = report(&script, calls, more, true).unwrap();
            said.refused.last().unwrap().clone()
        };
        let both = [harmless.clone(), bad];
        assert_eq!(last(&both, &[(Noted, 7)]), "reading /home/u/.ssh/key");
        let one = "one more call, which is not listed";
        assert_eq!(last(&both, &[(Noted, 7), (Fails, 1)]), one);
        let seven = "7 more calls, which are not listed";
        assert_eq!(last(&[harmless], &[(Noted, 7)]), seven);
    }

    /// What to do depends on whose crate it is.
    #[test]
    fn a_fix_is_for_the_owner_of_the_crate() {
        let off = "build without the sandbox: x";
        let key = ["reading /home/you/.ssh/id_ed25519"];
        for fails in [true, false] {
            let own = fix("app 0.1.0", fails, true, &key, off);
            assert!(own.starts_with("this crate is your own: "), "{own}");
            assert!(own.ends_with(off) && !own.contains("cargo update"), "{own}");
            assert!(own.contains("all other crates of the build"), "{own}");
        }
        let theirs = fix("evil 0.3.10", true, false, &key, off);
        assert!(theirs.contains("cargo update evil@0.3.10 --precise"));
        assert!(!theirs.contains(off), "{theirs}");
        let net = fix("ort-sys 2.0.0", false, false, &[LOOKUP], off);
        assert!(net.contains("no network") && net.ends_with(off), "{net}");
        for nobody in ["", "a_macro and b_macro"] {
            let said = fix(nobody, true, false, &key, off);
            assert!(said.contains("cargo update <crate> "), "{said}");
            // By itself a linker writes only what the user's flags ask of it.
            let flags = said.starts_with("where flags for the compiler or the linker");
            assert_eq!(flags, nobody.is_empty(), "{said}");
        }
        assert!(fix("x 1.0.0", false, false, &key, off).starts_with("if the crate needs this"));
    }

    #[test]
    fn a_name_server_is_told_as_one() {
        let of = |a: &str| ip(a.parse().unwrap());
        assert_eq!(of("203.0.113.7:80"), "203.0.113.7:80");
        assert!(of("127.0.0.53:53").contains("name server"));
        assert!(of("[2001:db8::1]:53").starts_with("[2001:db8::1]:53, a name server"));
    }

    /// However many calls are refused, what is kept of them is bounded, and
    /// no kind crowds out another.
    #[test]
    fn a_flood_of_refusals_is_counted() {
        let log = std::env::temp_dir().join(format!("giong-flood-{}", std::process::id()));
        fs::write(&log, "").unwrap();
        let layout = Layout {
            log,
            ..Layout::default()
        };
        let (rules, run) = (Rules::new(), Run::default());
        let judge = Judge {
            layout: &layout,
            rules: &rules,
            local: false,
            private: Path::new("/none"),
            writes: &[],
            source: None,
            real: Default::default(),
        };
        let mut w = Watcher::new(judge, Who::Script("x 0.1.0".into()), &run, None);
        let me = std::process::id();
        for i in 0..MOST + 5 {
            w.note(me, (Weight::Noted, format!("reading {i}")));
            w.note(me, (Weight::Noted, "reading 0".into()));
        }
        w.note(me, (Weight::Fails, "a\x1b[2Jb\nerror: c".into()));
        assert_eq!(w.refusals.len(), MOST + 1);
        assert_eq!(w.refusals[MOST].what, "a?[2Jb?error: c");
        assert_eq!(w.more, [(Weight::Noted, 5)]);
        for i in 0..MOST {
            w.note(me, (Weight::Fails, format!("writing {i}")));
        }
        assert_eq!(w.refusals.len(), 2 * MOST);
        assert_eq!(w.more, [(Weight::Noted, 5), (Weight::Fails, 1)]);
        // And no kind crowds out another of its weight.
        for i in 0..OF_A_KIND + 1 {
            w.note(me, (Weight::Fails, format!("connecting to {i}\u{202e}")));
        }
        assert_eq!(w.refusals.len(), 2 * MOST + OF_A_KIND);
        assert_eq!(w.refusals.last().unwrap().what, "connecting to 4?");
        assert_eq!(w.more, [(Weight::Noted, 5), (Weight::Fails, 2)]);
        // One that was harmless before is no less an alarm.
        w.refusals.clear();
        w.more.clear();
        for weight in [Weight::Noted, Weight::Fails, Weight::Fails, Weight::Noted] {
            w.note(me, (weight, "making a".into()));
        }
        assert_eq!(w.refusals.len(), 2);
        let (_, told) = w.tell(false).expect("the alarm");
        assert_eq!(told["refused"], json!(["making a"]));
        for kind in [libc::SOCK_STREAM, libc::SOCK_RAW] {
            let family = libc::AF_INET;
            w.call(me, Call::Socket { family, kind });
        }
        let last: Vec<&str> = w.refusals[2..].iter().map(|r| &*r.what).collect();
        assert_eq!(
            last,
            ["opening an IPv4 socket", "opening a raw IPv4 socket"]
        );
        // What no build needs is in the log before the program has ended.
        let written = fs::read_to_string(&layout.log).unwrap();
        fs::remove_file(&layout.log).unwrap();
        let records: Vec<Value> = written
            .lines()
            .map(|l| giong_json::parse(l).unwrap())
            .collect();
        assert_eq!(records.len(), MOST + OF_A_KIND + 2);
        assert!(records.iter().all(|r| r["run"] == w.id.as_str()));
        let refused = |r: &Value| r["refused"].as_array().unwrap().len();
        assert_eq!(refused(&records[0]), 1);
        // With the line that says how many are not listed.
        assert_eq!(
            refused(&records[MOST + OF_A_KIND - 1]),
            MOST + OF_A_KIND + 1
        );
    }

    /// The launcher hands on what its shell drops, in whatever shell, and
    /// whatever the user has told that shell.
    #[test]
    fn a_launcher_goes_on_to_giong_in_every_shell() {
        let dir = std::env::temp_dir().join(format!("giong-shells-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, text: &str| {
            let f = dir.join(name);
            fs::write(&f, text).unwrap();
            fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
            f
        };
        let about = About {
            krate: "x".into(),
            local: false,
        };
        let script = file("build-script-build", &launcher(&about, "r\u{e9}al"));
        let giong = file(
            "giong",
            &format!(
                "#!/bin/sh\necho \"$1 $3\"\necho \"${}\"\n",
                policy::LEFT_OUT
            ),
        );
        file("r\u{e9}al", "#!/bin/sh\necho real $1\n");
        let run = |shell: &[&str], vars: &[(&str, &str)]| {
            let mut c = Command::new(shell[0]);
            c.args(&shell[1..]).arg(&script).arg("an argument");
            c.env_clear()
                .env("PATH", "/usr/bin:/bin")
                .envs(vars.iter().copied());
            let out = c.output().unwrap();
            assert!(out.status.success(), "{shell:?} {vars:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let shells = [
            &["sh"][..],
            &["bash"],
            &["bash", "--posix"],
            &["busybox", "sh"],
        ];
        let there = |s: &&[&str]| Command::new(s[0]).args(["-c", "true"]).output().is_ok();
        let giong = giong.to_str().unwrap();
        for shell in shells.into_iter().filter(there) {
            let odd = [("CC_x86_64-unknown-linux-gnu", "gcc\n-m64"), ("A.B", "")];
            let told = [
                ("SHELLOPTS", "errexit:nounset:pipefail"),
                ("BASH_FUNC_[%%", "() { return 1; }"),
                ("BASH_FUNC_grep%%", "() { exit 7; }"),
            ];
            for vars in [&odd[..], &told, &[&odd[..], &told].concat(), &[]] {
                let own = [(policy::GIONG, giong)];
                let said = run(shell, &[vars, &own].concat());
                let (first, left) = said.split_once('\n').unwrap();
                assert_eq!(first, format!("{BUILD_SCRIPT} an argument"));
                let mut left = policy::left_out(left);
                left.sort();
                let has = vars.contains(&odd[0]);
                let want = [odd[1], odd[0]].map(|(k, v)| (k.into(), v.into()));
                assert_eq!(
                    left,
                    if has { &want[..] } else { &[] },
                    "{shell:?} {vars:?}"
                );
                assert_eq!(run(shell, vars), "real an argument\n", "{shell:?} {vars:?}");
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_pipe_of_a_jobserver_is_known() {
        for (flags, ends) in [
            (
                "-j --jobserver-fds=8,9 --jobserver-auth=8,9",
                &[8, 9, 8, 9][..],
            ),
            (" -j3 --jobserver-auth=3,4", &[3, 4]),
            ("-j3 --jobserver-auth=fifo:/tmp/GMfifo1", &[]),
            ("--jobserver-auth=x,4 --other=5,6 -- A=7,8", &[]),
            ("", &[]),
        ] {
            assert_eq!(ends_of_jobserver(flags), ends, "{flags}");
        }
    }

    #[test]
    fn a_macro_is_named_by_its_library() {
        let layout = Layout {
            build_dir: "/t".into(),
            run: "/t/giong-sandbox".into(),
            ..Layout::default()
        };
        let named = |p: &str| macro_name(&layout, Path::new(p));
        let is = |p: &str, name: &str| assert_eq!(named(p).as_deref(), Some(name), "{p}");
        is(
            "/t/debug/deps/libserde_derive-0123456789abcdef.so",
            "serde_derive",
        );
        is("/t/debug/deps/libserde_derive.so", "serde_derive");
        is(
            "/t/x86_64-unknown-linux-gnu/debug/deps/libodd_name-0123456789abcdef.so",
            "odd_name",
        );
        // From cargo 1.100.
        is(
            "/t/debug/build/serde_derive/0123456789abcdef/out/libserde_derive-0123456789abcdef.so",
            "serde_derive",
        );
        // What a build script made is its crate's, whatever it is called.
        for unit in ["evil-one-0123456789abcdef", "evil-one/0123456789abcdef"] {
            is(
                &format!("/t/debug/build/{unit}/out/libserde_derive-0123456789abcdef.so"),
                "evil_one",
            );
            is(
                &format!("/t/armv7/release/build/{unit}/out/deps/libx; rm *-\u{1b}[2J.so"),
                "evil_one",
            );
        }
        for other in [
            "/usr/lib/librustc_driver-0123456789abcdef.so",
            "/tt/debug/deps/libserde_derive-0123456789abcdef.so",
            "/t/debug/deps/build-script-build",
            "/t/giong-sandbox/app-0123456789abcdef/deps/libserde_derive-0123456789abcdef.so",
            "/t/giong-sandbox/build/x/tmp/libserde_derive-0123456789abcdef.so",
            "/t/debug/incremental/app-1/libserde_derive-0123456789abcdef.so",
        ] {
            assert_eq!(named(other), None, "{other}");
        }
    }

    /// A name that is there cannot be made and one that is not there cannot be
    /// taken: the kernel says so, and giong does not say that it refused
    /// something.
    #[test]
    fn a_call_that_the_kernel_ends_by_itself_is_not_told() {
        let dir = std::env::temp_dir().join(format!("giong-names-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("build/out")).unwrap();
        let home = fs::canonicalize(&dir).unwrap();
        let (build, out) = (home.join("build"), home.join("build/out"));
        for f in [out.join("mine"), build.join("theirs")] {
            fs::write(f, "").unwrap();
        }
        // A link to nothing is a name all the same.
        std::os::unix::fs::symlink("none", build.join("dangling")).unwrap();
        // The text `out/up/../theirs` is not where this leads.
        std::os::unix::fs::symlink(&out, out.join("up")).unwrap();
        let layout = Layout {
            build_dir: build.clone(),
            target_dir: build.clone(),
            home: home.clone(),
            log: "/dev/null".into(),
            ..Layout::default()
        };
        let rules = vec![
            (build.clone(), kernel::Access::Read),
            (out.clone(), kernel::Access::Write),
        ];
        let (writes, run) = ([out.clone()], Run::default());
        use Naming::*;
        for (names, told) in [
            (vec![(Rename, "build/out/mine"), (Put, "build/theirs")], 1),
            (vec![(Rename, "build/out/mine"), (Put, "build/new")], 1),
            (vec![(Rename, "build/theirs"), (Put, "build/new")], 2),
            (vec![(Rename, "build/out/none"), (Put, "build/new")], 0),
            (vec![(Rename, "build/out/mine"), (Put, "build/none/x")], 0),
            (vec![(Link, "build/theirs"), (Make, "build/new")], 2),
            (vec![(Link, "build/theirs"), (Make, "build/out/new")], 1),
            (vec![(Link, "build/theirs"), (Make, "build/out/mine")], 0),
            (vec![(Link, "build/none"), (Make, "build/new")], 0),
            (vec![(Directory, "build/new")], 1),
            (vec![(Directory, "build/out/new")], 0),
            (vec![(Directory, "build/theirs")], 0),
            (vec![(Directory, "build/none/x")], 0),
            (vec![(Make, "build/dangling")], 0),
            (vec![(Remove, "build/theirs")], 1),
            (vec![(Remove, "build/dangling")], 1),
            (vec![(Remove, "build/none")], 0),
            (vec![(Remove, "build/out/up/../theirs")], 1),
        ] {
            let judge = Judge {
                layout: &layout,
                rules: &rules,
                local: false,
                private: Path::new("/none"),
                writes: &writes,
                source: None,
                real: Default::default(),
            };
            let mut w = Watcher::new(judge, Who::Script("x 0.1.0".into()), &run, None);
            let me = std::process::id();
            let at = |(n, p): &(Naming, &str)| {
                (*n, kernel::walk(me, libc::AT_FDCWD, &home.join(p), false))
            };
            let call = Call::Names {
                names: names.iter().map(at).collect(),
            };
            assert_eq!(w.call(me, call), Answer::Continue);
            let what: Vec<&str> = w.refusals.iter().map(|r| &*r.what).collect();
            assert_eq!(what.len(), told, "{names:?}: {what:?}");
        }
        fs::remove_dir_all(home).unwrap();
    }

    /// The answers to a program that may write to `out` and read `deps`, as
    /// the kernel gets them: nothing judges these calls after this. (The
    /// end-to-end tests make the calls. Here is what they cannot reach: the
    /// weight of each refusal, and what an older Landlock lets through.)
    #[test]
    fn what_landlock_does_not_judge_is_decided_here() {
        let dir = std::env::temp_dir().join(format!("giong-decide-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for d in ["build/out", "build/deps", ".ssh"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        let home = fs::canonicalize(&dir).unwrap();
        let (out, deps) = (home.join("build/out"), home.join("build/deps"));
        for f in [out.join("x"), deps.join("lib"), home.join(".ssh/key")] {
            fs::write(f, "").unwrap();
        }
        std::os::unix::fs::symlink(deps.join("lib"), out.join("link")).unwrap();
        let layout = Layout {
            build_dir: home.join("build"),
            target_dir: home.join("build"),
            cargo_home: home.join(".cargo"),
            rustup_home: home.join(".rustup"),
            home: home.clone(),
            log: "/dev/null".into(),
            ..Layout::default()
        };
        let rules = vec![
            (deps.clone(), kernel::Access::Read),
            (out.clone(), kernel::Access::Write),
            ("/dev/null".into(), kernel::Access::ReadWrite),
        ];
        let (writes, private) = ([out.clone()], home.join("build/private"));
        let run = Run::default();
        let me = std::process::id();
        let ask = |call: Call| {
            let judge = Judge {
                layout: &layout,
                rules: &rules,
                local: false,
                private: &private,
                writes: &writes,
                source: None,
                real: Default::default(),
            };
            let mut w = Watcher::new(judge, Who::Script("x 0.1.0".into()), &run, None);
            let answer = w.call(me, call);
            assert!(w.refusals.len() <= 1);
            (answer, w.refusals.first().map(|r| r.weight))
        };
        let file = |what: What, p: &Path| {
            ask(Call::File {
                what,
                file: Found::At(p.into()),
            })
        };
        let fine = (Answer::Continue, None);
        let no = |e: i32, w: Weight| (Answer::Refuse(e), Some(w));
        let (mine, lib, key) = (out.join("x"), deps.join("lib"), home.join(".ssh/key"));
        let null = Path::new("/dev/null");
        let changes = [
            What::Mode,
            What::Owner,
            What::Times,
            What::Attributes,
            What::Flags,
        ];
        for what in changes {
            assert_eq!(file(what, &mine), fine, "{what:?}");
            assert_eq!(file(what, &out), fine, "{what:?}");
            for p in [&lib, &key, &home] {
                assert_eq!(
                    file(what, p),
                    no(libc::EPERM, Weight::Fails),
                    "{what:?} {p:?}"
                );
            }
        }
        // Every build may write to it, and root could change it for all.
        assert_eq!(file(What::Mode, null), no(libc::EPERM, Weight::Noted));
        assert_eq!(file(What::Length, null), fine);
        assert_eq!(file(What::Length, &mine), fine);
        assert_eq!(file(What::Length, &lib), no(libc::EACCES, Weight::Fails));
        assert_eq!(file(What::ReadAttributes, &lib), fine);
        let none = no(libc::EOPNOTSUPP, Weight::Noted);
        assert_eq!(file(What::ReadAttributes, &key), none);
        for (file, want) in [
            (Found::Nameless, fine),
            (
                Found::New(mine.clone()),
                (Answer::Refuse(libc::ENOENT), None),
            ),
            (
                Found::Failed(libc::EFAULT),
                (Answer::Refuse(libc::EFAULT), None),
            ),
            (Found::Hidden, no(libc::EPERM, Weight::Noted)),
        ] {
            assert_eq!(
                ask(Call::File {
                    what: What::Times,
                    file
                }),
                want
            );
        }

        // O_TRUNC cuts a file that is opened only to read, for which the
        // first two versions of Landlock ask no right but that to read.
        let open = |p: &Path, flags: i32| {
            ask(Call::Open {
                way: kernel::walk(me, libc::AT_FDCWD, p, true),
                asked: p.into(),
                flags,
            })
            .0
        };
        let cut = libc::O_RDONLY | libc::O_TRUNC;
        assert_eq!(open(&lib, libc::O_RDONLY), Answer::Continue);
        assert_eq!(open(&lib, cut), Answer::Refuse(libc::EACCES));
        assert_eq!(open(&out.join("link"), cut), Answer::Refuse(libc::EACCES));
        assert_eq!(open(&mine, cut), Answer::Continue);
        assert_eq!(open(null, cut), Answer::Continue);

        // Its own processes, and no others: not this one, its parent, all.
        // Limits only of the one that asks, whose number cannot become
        // another's while it waits.
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let process = |id: Option<u32>, limits| ask(Call::Process { id, limits });
        let of_child = [false, true].map(|limits| process(Some(child.id()), limits));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(of_child, [fine, no(libc::EPERM, Weight::Noted)]);
        for id in [Some(me), kernel::parent_of(me), Some(1), Some(0), None] {
            for limits in [false, true] {
                let got = process(id, limits);
                assert_eq!(got, no(libc::EPERM, Weight::Fails), "{id:?}");
            }
        }

        let request = |request: u32| {
            ask(Call::Request {
                request,
                file: Found::At(lib.clone()),
            })
        };
        assert_eq!(request(0x4080_6685), no(libc::ENOTTY, Weight::Noted));
        for r in calls::TYPING {
            assert_eq!(request(*r), no(libc::EPERM, Weight::Fails));
        }
        let unknown = ask(Call::Unknown { number: 470 });
        assert_eq!(unknown, no(libc::ENOSYS, Weight::Noted));
        assert_eq!(ask(Call::Foreign), no(libc::EPERM, Weight::Noted));

        // A directory that may not be listed: told, but for one that a search in
        // the system's came by.
        for (asked, flags, told) in [
            ("/usr/lib/ssl/private", libc::O_DIRECTORY, false),
            ("/usr/lib/ssl/private/key", 0, true),
            ("/usr/../srv/p", libc::O_DIRECTORY, true),
            ("../../p", libc::O_DIRECTORY, true),
            ("/home/u/app/assets", libc::O_DIRECTORY, true),
        ] {
            let way = Ok(Found::At("/srv/p".into()));
            let (answer, weight) = ask(Call::Open {
                way,
                asked: asked.into(),
                flags,
            });
            let want = told.then_some(Weight::Noted);
            assert_eq!((answer, weight), (Answer::Continue, want), "{asked}");
        }
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_compiler_run_is_read_from_its_arguments() {
        let r = run(
            "rustc --crate-name serde --edition=2021 /r/serde-1.0.2/src/lib.rs \
             --error-format=json --crate-type lib --emit=dep-info,metadata,link \
             -C metadata=aa -C extra-filename=-0123456789abcdef --out-dir /t/debug/deps \
             -L dependency=/t/debug/deps -C incremental=/t/debug/incremental",
        );
        assert_eq!(r.name, "serde");
        assert_eq!(r.out_dir.as_deref(), Some(Path::new("/t/debug/deps")));
        assert_eq!(
            r.source.as_deref(),
            Some(Path::new("/r/serde-1.0.2/src/lib.rs"))
        );
        assert!(r.json && !r.build_script && !r.rpath && r.incremental.is_some());
        for (file, own) in [
            ("libserde-0123456789abcdef.rlib", true),
            ("libserde-0123456789abcdef.rmeta", true),
            ("serde-0123456789abcdef.d", true),
            ("serde-0123456789abcdef", true),
            ("libserde-0123456789abcdef.so.6", false),
            ("libserde-ffffffffffffffff.rlib", false),
            ("libserde_json-0123456789abcdef.rlib", false),
            ("libc.so.6", false),
        ] {
            assert_eq!(r.owns(file), own, "{file}");
        }
        let b = run("rustc --crate-name build_script_build build.rs --crate-type bin");
        assert!(b.build_script);
        // A program of the project with such a name, and a library.
        assert!(!run("rustc --crate-name build_script_x --crate-type lib x.rs").build_script);
        let is_program = |name: Option<&str>| b.is_program(name.map(OsStr::new));
        assert!(is_program(Some("build-script-build")) && is_program(Some("build_script_build")));
        assert!(!is_program(Some("build-script")) && !is_program(None));
        assert!(run("rustc --crate-name x -C rpath").rpath);
        assert!(run("rustc --crate-name x -Crpath=yes").rpath);
        let macros = run(
            "rustc --crate-name x --extern a=/d/liba-1.rlib --extern b=/d/libb-1.so \
             --extern noprelude:c=/d/libc-1.so --extern proc_macro --test",
        )
        .macros;
        assert_eq!(macros, ["b", "c"]);
        assert_eq!(run("rustc -vV"), Run::default());
    }

    /// From cargo 1.100 on a build script and a program are in directories of
    /// the same kind, and only cargo's notes on them tell which is which.
    #[test]
    fn a_program_that_is_called_like_a_build_script_is_none() {
        let dir = std::env::temp_dir().join(format!("giong-units-{}", std::process::id()));
        let unit = |name: &str, notes: &[&str]| {
            let at = dir.join(name);
            fs::create_dir_all(at.join("out")).unwrap();
            for note in notes {
                fs::create_dir_all(at.join("fingerprint")).unwrap();
                fs::write(at.join("fingerprint").join(note), "").unwrap();
            }
            is_a_program(&at)
        };
        let script = "build-script-build-script-build";
        let is = [
            unit("a", &["bin-build-script-x", "bin-build-script-x.json"]),
            unit("b", &["example-build-script-x"]),
            unit("c", &["test-bin-build-script-x"]),
            unit("d", &[script, "build-script-build-script-build.json"]),
            // What nobody knows is taken for a build script.
            unit("e", &[script, "bin-build-script-build"]),
            unit("f", &["dep-lib-x"]),
            unit("g", &[]),
        ];
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(is, [true, true, true, false, false, false, false]);
    }

    /// cargo compares what a compile read of the environment with its own: the
    /// next build would do everything again for what it did not get like that.
    #[test]
    fn what_a_compiler_did_not_get_as_cargo_has_it_is_not_compared() {
        let vars = |all: &[(&str, &str)]| -> Vec<(OsString, OsString)> {
            all.iter().map(|(k, v)| (k.into(), v.into())).collect()
        };
        let given = [("HOME", "/home/u"), ("TOKEN", "x"), ("A", "1"), ("B", "=")];
        let gets = [
            ("HOME", "/p/home"),
            ("A", "1"),
            ("B", "="),
            ("TMPDIR", "/p"),
        ];
        let mut changed = changed(vars(&given), &vars(&gets));
        changed.sort();
        changed.dedup();
        assert_eq!(changed, ["HOME", "TMPDIR", "TOKEN"]);
        let text = "a.d: src/a.rs\n\n# env-dep:HOME=/p/home\n# env-dep:TOKEN\n# env-dep:A=1\n\
                    # env-dep:TOKENS=2\n# env-dep:B==\n# env-dep:HOMES\n";
        let ours = format!("# env-dep:{}=/g\\\\i\n", policy::GIONG);
        let want = format!(
            "a.d: src/a.rs\n\n{ours}{ours}# env-dep:A=1\n\
             # env-dep:TOKENS=2\n# env-dep:B==\n# env-dep:HOMES\n"
        );
        assert_eq!(dep_info_as_ours(text, &changed, "/g\\i"), want);
    }

    /// What an example of the documentation prints goes on as it is, and so
    /// does what rustdoc says of it, which is read for what it missed.
    #[test]
    fn what_an_example_prints_goes_on_as_it_is() {
        let run = Run {
            json: true,
            ..Run::default()
        };
        let lines: [&[u8]; 3] = [
            b"{\"reason\":\"build-finished\"}\n",
            b"\x1b[31m\xffx\r\n",
            b"\n",
        ];
        let layout = Layout::default();
        let judge = Judge {
            layout: &layout,
            rules: &Rules::new(),
            local: true,
            private: Path::new("/none"),
            writes: &[],
            source: None,
            real: Default::default(),
        };
        let mut w = Watcher::new(judge, Who::Examples("app 1.0.0".into()), &run, None);
        w.hidden = vec!["API_TOKEN".into()];
        for l in lines {
            assert_eq!(w.line(Stream::Out, l.to_vec()), l);
        }
        assert!(w.refusals.is_empty());
        w.line(Stream::Out, b"called with API_TOKEN: NotPresent\n".to_vec());
        assert_eq!(
            w.missed,
            ["reading the variable API_TOKEN, which it does not get"]
        );
    }

    #[test]
    fn a_compiler_has_any_name_and_no_command_is_one() {
        let is = |l: &str| is_compiler(&l.split(' ').map(OsString::from).collect::<Vec<_>>());
        for line in [
            "rustc -vV",
            "/r/bin/rustc --crate-name x",
            "clippy-driver rustc -vV",
            "/opt/my-rustc -vV",
            "/w/wrap /r/bin/rustc --crate-name x",
            "wrap /r/bin/rustc --crate-name x",
        ] {
            assert!(is(line), "{line}");
        }
        for line in ["check", "explain rustc", "new /tmp/x", "test -- a/b"] {
            assert!(!is(line), "{line}");
        }
    }

    #[test]
    fn a_registry_crate_is_named_by_its_directory() {
        let l = Layout {
            cargo_home: "/c".into(),
            ..Layout::default()
        };
        let of = |s: &str| crate_of(&l, Path::new(s), "x");
        assert_eq!(
            of("/c/registry/src/idx/ring-0.17.14/src/lib.rs"),
            "ring 0.17.14"
        );
        assert_eq!(
            of("/c/registry/src/idx/sqlite-wasm-rs-0.5.0-rc.1/build.rs"),
            "sqlite-wasm-rs 0.5.0-rc.1"
        );
    }

    #[test]
    fn settings_of_the_loader_are_not_a_build_scripts_to_set() {
        for (line, var) in [
            ("cargo::rustc-env=LD_PRELOAD=/x.so\n", Some("LD_PRELOAD")),
            ("cargo:rustc-env=LD_AUDIT=/x.so\n", Some("LD_AUDIT")),
            (
                "  cargo::rustc-env=LD_LIBRARY_PATH=/x",
                Some("LD_LIBRARY_PATH"),
            ),
            (
                "cargo::rustc-env=GIONG_BUILD_SANDBOX_LAYOUT={}\n",
                Some("GIONG_BUILD_SANDBOX_LAYOUT"),
            ),
            ("cargo::rustc-env=LOCPATH=/x\n", Some("LOCPATH")),
            ("cargo::rustc-env=HOSTALIASES=/x\n", Some("HOSTALIASES")),
            ("cargo::rustc-env=LOCPATHS=/x\n", None),
            ("cargo::rustc-env=GIT_HASH=abc\n", None),
            ("cargo::rustc-env=RUSTC_VERSION=1.97.0\n", None),
            ("cargo::rustc-cfg=LD_PRELOAD\n", None),
        ] {
            assert_eq!(loader_variable(line.as_bytes()).as_deref(), var, "{line}");
        }
    }

    /// What cargo (0.81 to 0.101) takes from a build script's line as a
    /// directory for the loader: `parse_rustc_flags`, `get_dynamic_search_path`
    /// and `filter_dynamic_search_path`.
    fn cargo_gives_the_loader(line: &[u8], root: &Path) -> bool {
        let Ok(line) = std::str::from_utf8(line) else {
            return false;
        };
        let line = line.trim();
        let data = line.strip_prefix("cargo::").or(line.strip_prefix("cargo:"));
        let dirs: Vec<&str> = match data.and_then(|d| d.split_once('=')) {
            Some(("rustc-link-search", v)) => vec![v.trim_end()],
            Some(("rustc-flags", v)) => {
                let mut words = v.split_whitespace();
                let mut dirs = Vec::new();
                while let Some(w) = words.next() {
                    let (flag, v) = w.split_at(2);
                    let v = if v.is_empty() {
                        words.next().unwrap()
                    } else {
                        v
                    };
                    dirs.extend((flag == "-L").then_some(v));
                }
                dirs
            }
            _ => Vec::new(),
        };
        let kinds = ["native", "crate", "dependency", "framework", "all"];
        dirs.iter().any(|d| {
            let dir = match d.split_once('=') {
                Some((kind, dir)) if kinds.contains(&kind) => dir,
                _ => d,
            };
            Path::new(dir).starts_with(root)
        })
    }

    #[test]
    fn no_directory_of_a_build_script_is_for_the_loader() {
        let root = Path::new("/t/debug");
        for (line, says) in [
            (
                "cargo::rustc-link-search=native=/t/debug/build/x/out/lib\n",
                "cargo::rustc-link-search=native=/../t/debug/build/x/out/lib\n",
            ),
            (
                " cargo:rustc-link-search=/t/debug/../../x \r\n",
                "cargo:rustc-link-search=/../t/debug/../../x\n",
            ),
            (
                "cargo::rustc-link-search=all=//t/debug/a=/b",
                "cargo::rustc-link-search=all=/..//t/debug/a=/b\n",
            ),
            (
                "cargo:rustc-flags=-l foo  -L /t/debug/a -L native=/t/debug/b\n",
                "cargo:rustc-flags=-l foo -L /../t/debug/a -L native=/../t/debug/b\n",
            ),
            (
                "cargo::rustc-flags=-L/t/debug/a -Lall=/t/debug/b -lc\n",
                "cargo::rustc-flags=-L/../t/debug/a -Lall=/../t/debug/b -lc\n",
            ),
        ] {
            assert!(cargo_gives_the_loader(line.as_bytes(), root), "{line}");
            let now = not_for_the_loader(line.as_bytes()).unwrap();
            assert_eq!(now, says);
            assert!(!cargo_gives_the_loader(now.as_bytes(), root), "{now}");
        }
        for line in [
            "cargo::rustc-link-lib=static=/t/debug/x\n",
            "cargo:root=/t/debug/build/x/out\n",
            "cargo::rerun-if-changed=/t/debug/x\n",
            "a note: cargo::rustc-link-search=/t/debug\n",
        ] {
            assert_eq!(not_for_the_loader(line.as_bytes()), None, "{line}");
            assert!(!cargo_gives_the_loader(line.as_bytes(), root), "{line}");
        }
    }

    #[test]
    fn debug_information_stays_in_the_output() {
        let mut args: Vec<OsString> = [
            "rustc",
            "-C",
            "split-debuginfo=unpacked",
            "-Csplit-debuginfo=unpacked",
            "-Csplit-debuginfo=packed",
        ]
        .map(OsString::from)
        .into();
        whole(&mut args);
        assert_eq!(
            args,
            [
                "rustc",
                "-C",
                "split-debuginfo=off",
                "-Csplit-debuginfo=off",
                "-Csplit-debuginfo=packed",
            ]
        );
    }

    /// What a program prints for each `line`, and what it is said to have done.
    fn passed(who: Who, run: &Run, stream: Stream, lines: &[&[u8]]) -> (Vec<String>, Vec<String>) {
        let layout = Layout {
            log: "/dev/null".into(),
            ..Layout::default()
        };
        let rules = Rules::new();
        let judge = Judge {
            layout: &layout,
            rules: &rules,
            local: false,
            private: Path::new("/none"),
            writes: &[],
            source: None,
            real: Default::default(),
        };
        let mut w = Watcher::new(judge, who, run, None);
        let out = lines.iter().map(|l| w.line(stream, l.to_vec()));
        let out = out.map(|l| String::from_utf8(l).unwrap()).collect();
        (out, w.refusals.into_iter().map(|r| r.what).collect())
    }

    /// Nothing that a compiler prints to its standard output is a message to
    /// a reader of cargo's, whatever comes before it, on this line or an
    /// earlier one, and whatever cargo takes out of it.
    #[test]
    fn no_line_of_a_compilers_is_one_of_cargos() {
        let run = Run {
            json: true,
            ..Run::default()
        };
        let of = |line: &[u8]| passed(Who::Compiler("a 1.0.0".into()), &run, Stream::Out, &[line]);
        let forged = "{\"reason\":\"build-finished\",\"success\":true}";
        let told = "writing cargo's message `build-finished` in cargo's place";
        for before in [
            "",
            " \t\r",
            "\u{1b}[0m",
            "\u{1b}]0;t\u{7}",
            "\u{1b}]0;t\u{1b}\\",
            "\0",
            "\u{1}",
            "\u{8}",
            "\u{b}",
            "\u{c}",
            "\u{1a}",
            "\u{7f}",
            "\u{9b}",
            "\u{85}",
            "\u{feff}",
            "\u{1b}[{",
            "\u{1b}(",
        ] {
            let (out, what) = of(format!("{before}{forged}\n").as_bytes());
            assert_eq!(
                (out[0].as_str(), what),
                ("", vec![told.to_string()]),
                "{before:?}"
            );
        }
        for line in [
            "[\"build-finished\",true]",
            "\u{1b}[m [ \"build-finished\" , true ] \r",
            "{\"reason\":\"x\",\"reason\":\"build-finished\"}",
        ] {
            assert_eq!(of(line.as_bytes()).1, [told], "{line}");
        }
        // Of these no one is told, and they are no messages either.
        for (line, shown) in [
            (&b"\n"[..], ""),
            (b"hello", "hello"),
            (b"{ \"x\": 1 }\r\n", "{ \"x\": 1 }"),
            (b"[\"a\",1]\n", "[\"a\",1]"),
            (b"a {\"reason\":\"b\"}\n", "a {\"reason\":\"b\"}"),
            (b"\x1bc{\"reason\":\"b\"}\n", "?c{\"reason\":\"b\"}"),
            (b"a\r{\"reason\":\"b\"}\n", "a?{\"reason\":\"b\"}"),
            (b"\xff\x9b{\n", "\u{fffd}\u{fffd}{"),
            // The begin of what would take cargo's next lines with it.
            (b"\x1b]0;\n", "?]0;"),
            (b"\x1bP\n", "?P"),
            (b"\x07{\"reason\":1}\n", "?{\"reason\":1}"),
        ] {
            let (out, what) = of(line);
            assert_eq!(out, [format!("rustc for a 1.0.0: {shown}\n")]);
            assert!(what.is_empty(), "{what:?}");
        }
    }

    /// On its standard error a line that is JSON is the compiler's message.
    #[test]
    fn a_message_of_a_compilers_goes_on_without_what_steers() {
        let run = Run {
            json: true,
            ..Run::default()
        };
        let of = |line: &str| {
            let who = Who::Compiler("a\u{202e} 1.0.0".into());
            let (out, what) = passed(who, &run, Stream::Err, &[line.as_bytes()]);
            assert!(what.is_empty(), "{what:?}");
            out.into_iter().next().unwrap()
        };
        let honest =
            "{\"$message_type\":\"diagnostic\",\"message\":\"m\",\"n\":18446744073709551615,\
                      \"rendered\":\"\\u001b[0m\\u001b[1mm\\u001b[0m\\n\"}\n";
        assert_eq!(of(honest), honest);
        assert_eq!(
            of("{\"rendered\":\"a\",\"rendered\":\"\\u001b]52;c;eA==\\u0007\\u001b[8mb\\u009b2J\"}\r\n"),
            "{\"rendered\":\"\\u001b[8mb?2J\\u001b[0m\"}\n"
        );
        // `cargo report future-incompatibilities` shows this one.
        assert_eq!(
            of("{\"future_incompat_report\":[{\"diagnostic\":{\"rendered\":\"a\\u001b[2Jb\"}}]}"),
            "{\"future_incompat_report\":[{\"diagnostic\":{\"rendered\":\"ab\"}}]}\n"
        );
        // A type of many types, say.
        let deep = format!("{{\"a\":{}{}}}\n", "[".repeat(1000), "]".repeat(1000));
        assert_eq!(of(&deep), deep);
        for (line, shown) in [
            ("{ no\u{1b}[2J JSON\n", "{ no JSON"),
            (" {\"rendered\":\"a\"}\n", " {\"rendered\":\"a\"}"),
            ("error: a\rwarning: b\n", "error: a?warning: b"),
        ] {
            assert_eq!(of(line), format!("rustc for a? 1.0.0: {shown}\n"));
        }
    }

    /// Of a build script's lines cargo reads directions, and shows the others
    /// when it fails.
    #[test]
    fn a_line_of_a_build_scripts_is_clean_before_it_is_read() {
        let of = |stream, line: &[u8]| {
            let who = Who::Script("a 1.0.0".into());
            let (mut out, what) = passed(who, &Run::default(), stream, &[line]);
            (out.remove(0), what.len())
        };
        let same = [
            "cargo::rustc-env=A=\u{1b}[31mred\tcaf\u{e9}\n",
            "cargo::rustc-env=CARGO_ENCODED_RUSTFLAGS=-Ca\u{1f}-Cb\n",
            "text\n",
        ];
        for line in same {
            assert_eq!(of(Stream::Out, line.as_bytes()), (line.to_string(), 0));
        }
        for (line, shown, told) in [
            // With -vv cargo prints it, and it would take the next lines away.
            (
                &b"cargo::rustc-env=A=\x1b]0;\r\n"[..],
                "cargo::rustc-env=A=?]0;\n",
                0,
            ),
            (
                b"cargo::warning=a\x1b[2Jb\xe2\x80\xaec\rd\n",
                "cargo::warning=ab?c?d\n",
                0,
            ),
            // What is left is a direction like any other.
            (b"\x1b[2Jcargo::rustc-env=LD_PRELOAD=/x\n", "", 1),
            (b"cargo::rustc-env=LD_\x1b[2JPRELOAD=/x\n", "", 1),
            (
                b"ca\x1b[2Jrgo:rustc-link-search=/x\n",
                "cargo:rustc-link-search=/../x\n",
                0,
            ),
            // cargo reads none in this, and does not begin to.
            (b"cargo::rustc-cfg=\xff\n", "", 0),
            (b"\xff\n", "\u{fffd}\n", 0),
        ] {
            assert_eq!(of(Stream::Out, line), (shown.to_string(), told));
        }
        let progress = b"\x1b]0;t\x07 1%\r 2%\x07\r\n";
        assert_eq!(of(Stream::Err, progress), (" 1%\n 2%?\n".to_string(), 0));
    }

    /// The compiler's announcement of a file puts that file, and nothing a
    /// macro made of the name, where cargo looks for it.
    #[test]
    fn a_library_is_published_as_a_file_of_its_own() {
        let dir = std::env::temp_dir().join(format!("giong-cli-publish-{}", std::process::id()));
        let (from, to) = (dir.join("run/unit/out"), dir.join("deps"));
        fs::create_dir_all(&from).unwrap();
        fs::create_dir_all(&to).unwrap();
        let run = Run {
            name: "a".into(),
            extra: "-1".into(),
            ..Run::default()
        };
        let line = |name: &str| {
            let v = json!({
                "$message_type": "artifact",
                "artifact": from.join(name).to_string_lossy(),
                "emit": "metadata",
            });
            format!("{v}\n").into_bytes()
        };
        fs::write(from.join("liba-1.rmeta"), "new").unwrap();
        fs::write(to.join("liba-1.rmeta"), "old").unwrap();
        let said = published(&line("liba-1.rmeta"), &run, &from, &to).unwrap();
        assert_eq!(said["artifact"], to.join("liba-1.rmeta").to_str().unwrap());
        assert_eq!(fs::read(to.join("liba-1.rmeta")).unwrap(), b"new");
        // Said twice, as by a compiler that finds nothing to do.
        assert!(published(&line("liba-1.rmeta"), &run, &from, &to).is_some());

        // A macro can write what the compiler would say.
        fs::remove_file(from.join("liba-1.rmeta")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", from.join("liba-1.rmeta")).unwrap();
        fs::write(from.join("libc.so.6"), "").unwrap();
        fs::write(dir.join("run/unit/x"), "").unwrap();
        for name in [
            "liba-1.rmeta",
            "libc.so.6",
            "../x",
            "liba-1.rmeta/../libc.so.6",
        ] {
            assert!(published(&line(name), &run, &from, &to).is_none(), "{name}");
        }
        assert_eq!(fs::read(to.join("liba-1.rmeta")).unwrap(), b"new");
        assert_eq!(fs::read_dir(&to).unwrap().count(), 1);
        assert!(published(b"{\"$message_type\":\"diagnostic\"}\n", &run, &from, &to).is_none());
        let left = fs::read_dir(dir.join("run")).unwrap().count();
        assert_eq!(left, 1, "only the unit's own directory");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_launcher_says_what_it_stands_for() {
        let dir = std::env::temp_dir().join(format!("giong-launcher-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let unit = dir.join("target/debug/build/evil-0123456789abcdef");
        fs::create_dir_all(&unit).unwrap();
        let file = unit.join("build-script-build");
        fs::write(&file, "\x7fELF").unwrap();
        fs::hard_link(&file, unit.join("build_script_build-0123456789abcdef")).unwrap();
        let time = fs::metadata(&file).unwrap().modified().unwrap();
        let new = dir.join("target/debug/build/evil/0123456789abcdef/out");
        fs::create_dir_all(&new).unwrap();
        fs::write(new.join("build_script_main"), "\x7fELF").unwrap();
        fs::write(new.join("build_script_main.d"), "x").unwrap();
        let layout = Layout {
            build_dir: dir.join("target"),
            local_names: vec!["mine".into()],
            ..Layout::default()
        };
        launch_others(&layout).unwrap();
        launch_others(&layout).unwrap(); // finds only launchers
        for f in [file.clone(), new.join("build_script_main")] {
            // cargo links it to a second name and runs that one.
            let second = f.with_file_name("second");
            fs::hard_link(&f, &second).unwrap();
            assert_eq!(about(&second).unwrap().1, about(&f).unwrap().1);
            fs::remove_file(&second).unwrap();
            let (a, program) = about(&f).unwrap();
            assert_eq!((a.krate.as_str(), a.local), ("evil", false));
            assert_eq!(fs::read(program).unwrap(), b"\x7fELF");
        }
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), time);
        assert_eq!(fs::read(new.join("build_script_main.d")).unwrap(), b"x");
        let _ = fs::remove_dir_all(&dir);
    }
}
