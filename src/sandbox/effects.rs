//! The process's effect manifest: a [`Grant`] given to
//! [`Builder::effects`](crate::Builder::effects), which
//! [`seal`](super::seal) turns into kernel rules (Landlock paths and ports)
//! and giong checks before the seal.
//!
//! One per process, like the seal: the Landlock domain covers every thread.
//!
//! The start-up layers (the ring's operations, the open filters, and at the
//! seal seccomp's checks of open flags) judge operations by
//! [`FileAccess`], not by path. When the manifest grants a directory more
//! than the sandbox's `FileAccess` (writing beneath `/srv/data` in a
//! read-only sandbox), those layers take the wider access and Landlock
//! keeps it to the directory at the seal. Landlock has no rule for a file's
//! mode, owner, times and extended attributes, so these can then be set
//! anywhere. Taking the wider access needs a Landlock that covers every
//! thread (ABI 8): without it, [`Sandbox::require`] fails here and
//! [`Sandbox::best_effort`] keeps the sandbox's `FileAccess`, so the
//! directory gets only what the sandbox allows everywhere.
//!
//! Learning mode (`GIONG_EFFECTS_LEARN=<file>`): the sandbox runs in audit
//! mode, so that nothing is refused, every task runs under an empty grant in
//! audit mode, and each effect giong checks is written to the file as a
//! manifest line when a runtime ends
//! ([`GrantBuilder::rules`](crate::grant::GrantBuilder::rules) reads them
//! back, and `giong sandbox check` compares them with the manifest). An effect
//! that no such line can say (a program started by its name alone, a file in
//! `/dev`) is left out.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::{FileAccess, Mode, Sandbox};
use crate::error::{Code, Error};
use crate::grant::net::{canonical, is_loopback, is_private, is_special};
use crate::grant::text::Rule;
use crate::grant::{Access, Asked, Grant, Reach};

pub(crate) struct Effects {
    pub(crate) grant: Grant,
    /// The sandbox's own [`FileAccess`]: what is allowed outside the
    /// manifest's directories.
    pub(crate) baseline: FileAccess,
    /// The start-up layers let through more than `baseline` for the
    /// manifest's directories (see the module documentation).
    widened: bool,
    /// Learning mode: where the effects go, and the grant every task runs
    /// under.
    learn: Option<Learner>,
}

struct Learner {
    path: PathBuf,
    node: Arc<crate::grant::Node>,
    seen: Mutex<Seen>,
}

#[derive(Default)]
struct Seen {
    /// Manifest lines not yet written, but for files, with their rules.
    lines: BTreeMap<String, Rule>,
    /// Directories, and whether something in them was changed.
    dirs: BTreeMap<PathBuf, bool>,
    /// Addresses names resolved to: a connect to one is the name's, which
    /// has its line already.
    by_name: HashSet<IpAddr>,
}

/// More lines than a manifest needs: the rest of a runaway run (a new path
/// per request) is dropped rather than held.
const LEARN_LIMIT: usize = 4096;

/// Variable naming the file a learning run writes its effects to.
pub(crate) const LEARN_VAR: &str = "GIONG_EFFECTS_LEARN";

static EFFECTS: OnceLock<Effects> = OnceLock::new();

/// Held by a runtime that looks for the manifest and puts its own there.
static INSTALLING: Mutex<()> = Mutex::new(());

/// The process's manifest, once a runtime with one was configured.
pub(crate) fn get() -> Option<&'static Effects> {
    EFFECTS.get()
}

fn level(access: Access) -> FileAccess {
    match access {
        Access::ReadOnly => FileAccess::ReadOnly,
        _ => FileAccess::ReadWrite,
    }
}

/// The most that the manifest gives in any directory.
#[cfg(target_os = "linux")]
pub(crate) fn widest() -> FileAccess {
    let widest = get().and_then(|e| e.grant.widest_files());
    widest.map_or(FileAccess::None, level)
}

/// Records `grant` as the process's manifest and widens `sandbox`'s
/// [`FileAccess`] to what the start-up layers must let through for it.
pub(crate) fn install(grant: &Grant, sandbox: &mut Sandbox) -> io::Result<()> {
    let _first = INSTALLING.lock().unwrap_or_else(|e| e.into_inner());
    let baseline = match EFFECTS.get() {
        Some(e) if e.grant.same(grant) => e.baseline,
        Some(_) => {
            return Err(Error::new(
                Code::SandboxConflict,
                "another runtime of this process already has an effect manifest, and the \
                 kernel rules of the seal cover the whole process",
                "give every runtime of the process the same Grant (clone it), or start the \
                 other runtime in its own process",
            )
            .into())
        }
        None => {
            // The first manifest is the one the process gets.
            crate::grant::refuse_settling("the effect manifest of the process")?;
            sandbox.files
        }
    };
    sandbox.own = Some(sandbox.files);
    if let Some(path) = std::env::var_os(LEARN_VAR).filter(|p| !p.is_empty()) {
        return learn(grant, sandbox, baseline, PathBuf::from(path));
    }
    let wanted = grant.widest_files().map(level).unwrap_or(FileAccess::None);
    // Elsewhere there is no layer but giong's own check, which reads the
    // manifest itself (and which the file operations of Windows do not
    // make).
    let mut widened = false;
    if wanted > baseline && sandbox.mode != Mode::Audit && cfg!(target_os = "linux") {
        if landlock_covers_threads() {
            sandbox.files = wanted;
            widened = true;
        } else if sandbox.mode == Mode::Require {
            return Err(Error::new(
                Code::SandboxUnavailable,
                format!(
                    "the effect manifest grants directories FileAccess::{wanted:?} beyond the \
                     sandbox's FileAccess::{baseline:?}, and only Landlock (ABI 8, which covers \
                     every thread) can keep that to those directories; this kernel's cannot"
                ),
                "run on a kernel with Landlock ABI 8 (Linux 7.0), widen the sandbox's \
                 FileAccess itself, or use Sandbox::best_effort",
            )
            .into());
        } else {
            crate::error::say(format_args!(
                "giong: the effect manifest's directories get only FileAccess::{baseline:?} \
                 (Sandbox::best_effort): this kernel's Landlock cannot keep FileAccess::{wanted:?} \
                 to them"
            ));
        }
    }
    // As much as the first runtime of the process has everywhere: the ring of
    // a stricter one lets it through too, and giong's own check keeps it to
    // the manifest's directories. (Not through a link in them, nor does the
    // seal: `Builder::effects` says so.)
    sandbox.files = sandbox.files.max(wanted.min(baseline));
    let _ = EFFECTS.set(Effects {
        grant: grant.clone(),
        baseline,
        widened,
        learn: None,
    });
    Ok(())
}

/// Learning mode: nothing is refused, and every effect is recorded.
fn learn(
    grant: &Grant,
    sandbox: &mut Sandbox,
    baseline: FileAccess,
    path: PathBuf,
) -> io::Result<()> {
    sandbox.mode = Mode::Audit;
    if EFFECTS.get().is_none() {
        crate::error::say(format_args!(
            "giong: {LEARN_VAR} is set: this run refuses nothing (the sandbox is in audit mode) \
             and adds each effect it has to {} as a manifest line",
            path.display()
        ));
    }
    let _ = EFFECTS.set(Effects {
        grant: grant.clone(),
        baseline,
        widened: false,
        learn: Some(Learner {
            path,
            node: crate::grant::Node::push_root(Grant::learner()),
            seen: Mutex::new(Seen::default()),
        }),
    });
    Ok(())
}

impl Effects {
    /// A learning run (`GIONG_EFFECTS_LEARN`): nothing is enforced.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn learning(&self) -> bool {
        self.learn.is_some()
    }
}

/// The grant chain every task runs under in learning mode.
pub(crate) fn learning_node() -> Option<Arc<crate::grant::Node>> {
    EFFECTS.get()?.learn.as_ref().map(|l| l.node.clone())
}

/// Records `effect`, which the learning grant let through, as a manifest
/// line.
pub(crate) fn learned(effect: &Asked<'_>) {
    let Some(l) = EFFECTS.get().and_then(|e| e.learn.as_ref()) else {
        return;
    };
    let mut seen = l.seen.lock().unwrap_or_else(|e| e.into_inner());
    match *effect {
        Asked::ConnectAddr(addr) if seen.by_name.contains(&canonical(addr.ip())) => return,
        Asked::Path { path, reach, .. } => {
            let mut dirs = needed(path, reach);
            // What was looked for where nothing is needs no rule: it is not
            // there with one either.
            if !dirs.is_empty() && dirs.iter().all(|dir| !dir.exists()) {
                return;
            }
            let builds = |dir: &PathBuf| {
                let rule = Rule::Files(dir.clone(), Access::ReadOnly);
                seen.dirs.contains_key(dir) || crate::grant::builds(&rule).is_ok()
            };
            dirs.retain(builds);
            if dirs.is_empty() {
                drop(seen);
                return left_out(effect);
            }
            for dir in dirs {
                if seen.dirs.len() < LEARN_LIMIT || seen.dirs.contains_key(&dir) {
                    *seen.dirs.entry(dir).or_default() |= reach.writes();
                }
            }
            return;
        }
        _ => {}
    }
    let rule = match *effect {
        // A metadata service too: this is the run of whoever asked for it.
        Asked::ConnectAddr(to) => crate::grant::written_rule(to.ip(), Some(to.port())),
        _ => crate::grant::missing_rule(effect),
    };
    match rule {
        Ok(rule) if seen.has(&rule) || crate::grant::builds(&rule).is_ok() => seen.add(rule),
        _ => {
            drop(seen);
            left_out(effect);
        }
    }
}

/// The directories that rules have to give for `reach` of `path`. The rules of
/// a process are the kernel's in the end, and that goes through links: so for a
/// path through one, those where it leads, as a rule names no link itself.
fn needed(path: &Path, reach: Reach) -> Vec<PathBuf> {
    let Ok(path) = crate::grant::lexical(path) else {
        return Vec::new();
    };
    // A change by path needs the right on the directory that holds the name
    // (creating, removing and renaming change it); reading a directory needs it
    // on the directory itself.
    let dir_of = |path: &Path| match !reach.writes() && path.is_dir() {
        true => path.to_path_buf(),
        false => path.parent().unwrap_or(path).to_path_buf(),
    };
    let mut dirs = vec![dir_of(&path)];
    // giong's own check before the seal compares the path as it is written.
    dirs.retain(|dir| matches!(crate::grant::link_on(dir, true), Ok(None)));
    if !matches!(crate::grant::link_on(&path, true), Ok(None)) {
        // What is not there yet is where its directory is.
        let real = std::fs::canonicalize(&path).or_else(|_| {
            let dir = std::fs::canonicalize(path.parent().unwrap_or(&path))?;
            Ok::<_, std::io::Error>(dir.join(path.file_name().unwrap_or_default()))
        });
        dirs.extend(real.map(|real| dir_of(&real)));
    }
    dirs.dedup();
    dirs
}

impl Seen {
    fn has(&self, rule: &Rule) -> bool {
        self.lines.contains_key(&rule.text())
    }

    fn add(&mut self, rule: Rule) {
        if self.lines.len() < LEARN_LIMIT {
            self.lines.insert(rule.text(), rule);
        }
    }
}

/// Says, once, that an effect is not in the file.
fn left_out(effect: &Asked<'_>) {
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Ordering::Relaxed) {
        crate::error::say(format_args!(
            "giong: {LEARN_VAR}: an effect of this run is not in the file, as no line of a \
             manifest can say it (a program started by its name and not by its path, a file or a \
             program in /dev, /proc or /sys, a host that is no name, a socket or a program in a \
             directory that the run changed): {effect}. Others like it are left out without a word."
        ));
    }
}

/// Records where the name `host` led in learning mode: the rule that the name
/// needs to lead into a private network, or for this machine the rules of the
/// addresses beside it, and the addresses themselves (see [`Seen::by_name`]).
pub(crate) fn learned_resolution(host: &str, port: Option<u16>, ips: &[IpAddr]) {
    let Some(l) = EFFECTS.get().and_then(|e| e.learn.as_ref()) else {
        return;
    };
    let mut seen = l.seen.lock().unwrap_or_else(|e| e.into_inner());
    let rule = crate::grant::missing_rule(&Asked::Resolve { host, port });
    let to = match &rule {
        Ok(Rule::Connect(to)) => Some(&**to),
        _ => None,
    };
    let localhost = to.is_some_and(|to| to.starts_with("localhost:"));
    for ip in ips.iter().map(|&ip| canonical(ip)) {
        if is_special(ip) && !(localhost && is_loopback(ip)) {
            // No rule for a name leads there.
            if let Some(port) = port {
                if let Ok(rule) = crate::grant::written_rule(ip, Some(port)) {
                    seen.add(rule);
                }
            }
            continue;
        }
        if let (true, Some(to)) = (is_private(ip), to) {
            seen.add(Rule::ConnectPrivate(to.to_owned()));
        }
        if seen.by_name.len() < LEARN_LIMIT {
            seen.by_name.insert(ip);
        }
    }
}

/// Called when a runtime ends: writes what a learning run saw, and warns
/// when the manifest widened the start-up layers and the process was never
/// sealed.
pub(crate) fn runtime_ended() {
    let Some(e) = EFFECTS.get() else {
        return;
    };
    if let Some(l) = &e.learn {
        let lines = l.seen.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Err(err) = append(&l.path, &lines) {
            crate::error::say(format_args!(
                "giong: could not add the effects of this run to {} ({LEARN_VAR}): {err}",
                l.path.display()
            ));
        }
        return;
    }
    static SAID: AtomicBool = AtomicBool::new(false);
    if e.widened && !super::is_sealed() && !SAID.swap(true, Ordering::Relaxed) {
        crate::error::say(format_args!(
            "giong: this runtime's effect manifest let the start-up layers allow {:?} file \
             access beyond the sandbox's FileAccess::{:?}, and the process was never sealed: \
             only giong's own check of paths kept that to the manifest's directories, which a \
             symbolic link gets past. Call giong::sandbox::seal() once start-up is done.",
            match e.grant.widest_files() {
                Some(Access::ReadOnly) => "read",
                _ => "read and write",
            },
            e.baseline
        ));
    }
}

impl Seen {
    /// What was seen since the last time, as lines of a manifest, without
    /// those that another makes superfluous: a directory beneath one with as
    /// much access, and `connect` beside `connect_private` for a name. (A
    /// grant does not take less access beneath more: the line would read as if
    /// it took something away.) Nor does it take a socket or a program in a
    /// directory that it may write to: they are left out.
    fn take(&mut self) -> Vec<String> {
        let dirs = std::mem::take(&mut self.dirs);
        let lines = std::mem::take(&mut self.lines);
        let within = |dir: &Path, write: bool| {
            let mut above = dir.ancestors().skip(1).filter_map(|up| dirs.get(up));
            above.any(|&all| all || !write)
        };
        let written = |dir: &Path| dir.ancestors().any(|up| dirs.get(up) == Some(&true));
        let kept_out = |rule: &Rule| match rule {
            Rule::Connect(to) => lines.contains_key(&Rule::ConnectPrivate(to.clone()).text()),
            Rule::ConnectUnix(path) if written(path) => {
                left_out(&Asked::ConnectUnix(path));
                true
            }
            Rule::Run(path) => {
                let written = |dir: &Path| written(dir).then_some(());
                let replaced = crate::grant::replaceable(path, written).is_some();
                if replaced {
                    left_out(&Asked::Run(path.as_os_str()));
                }
                replaced
            }
            _ => false,
        };
        let kept = dirs.iter().filter(|(dir, &write)| !within(dir, write));
        let access = |write: bool| match write {
            true => Access::ReadWrite,
            false => Access::ReadOnly,
        };
        let files = kept.map(|(dir, &write)| Rule::Files(dir.clone(), access(write)).text());
        let others = lines.iter().filter(|(_, rule)| !kept_out(rule));
        files.chain(others.map(|(line, _)| line.clone())).collect()
    }
}

/// Adds `lines` to the end of `path`, in one write, so that the processes
/// of a test run can share the file.
fn append(path: &Path, lines: &[String]) -> io::Result<()> {
    use std::io::Write;
    if lines.is_empty() {
        return Ok(());
    }
    let mut text = String::new();
    for l in lines {
        text.push_str(l);
        text.push('\n');
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(text.as_bytes())
}

#[cfg(target_os = "linux")]
fn landlock_covers_threads() -> bool {
    matches!(super::landlock::abi(), Ok(abi) if abi >= super::landlock::TSYNC_ABI)
}

#[cfg(not(target_os = "linux"))]
fn landlock_covers_threads() -> bool {
    false
}
