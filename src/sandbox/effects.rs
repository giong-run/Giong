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
//! manifest line when a runtime ends ([`Grant::parse`] reads them back, and
//! `giong sandbox check` compares them with the manifest).

use std::collections::{BTreeSet, HashSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::{FileAccess, Mode, Sandbox};
use crate::error::{Code, Error};
use crate::grant::{Access, Effect, Grant};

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
    /// Manifest lines not yet written.
    lines: BTreeSet<String>,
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

/// Records `grant` as the process's manifest and widens `sandbox`'s
/// [`FileAccess`] to what the start-up layers must let through for it.
pub(crate) fn install(grant: &Grant, sandbox: &mut Sandbox) -> io::Result<()> {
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
        None => sandbox.files,
    };
    if let Some(path) = std::env::var_os(LEARN_VAR).filter(|p| !p.is_empty()) {
        return learn(grant, sandbox, baseline, PathBuf::from(path));
    }
    let wanted = grant.widest_files().map(level).unwrap_or(baseline);
    // Elsewhere giong's own check is the only layer, and it reads the
    // manifest itself.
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
pub(crate) fn learned(effect: &Effect<'_>) {
    let Some(l) = EFFECTS.get().and_then(|e| e.learn.as_ref()) else {
        return;
    };
    let mut seen = l.seen.lock().unwrap_or_else(|e| e.into_inner());
    let line = match *effect {
        Effect::Resolve { host, port } => {
            let host = host.trim_start_matches('[').trim_end_matches(']');
            match (host.parse::<IpAddr>(), port) {
                (Ok(ip), Some(p)) => connect_addr(SocketAddr::new(ip, p)),
                (Ok(ip), None) => format!("connect_net {ip}/{} any port", full(ip)),
                (Err(_), p) => {
                    let host = host.trim_end_matches('.').to_ascii_lowercase();
                    match p {
                        Some(p) => format!("connect {host}:{p}"),
                        None => format!("connect {host}:*"),
                    }
                }
            }
        }
        Effect::ConnectAddr(addr) => {
            if seen.by_name.contains(&canonical(addr.ip())) {
                return;
            }
            connect_addr(addr)
        }
        Effect::ConnectUnix(path) => format!("unix {}", absolute(path).display()),
        Effect::Listen(addr) => match canonical(addr.ip()) {
            IpAddr::V6(ip) => format!("listen [{ip}]:{}", addr.port()),
            IpAddr::V4(ip) => format!("listen {ip}:{}", addr.port()),
        },
        Effect::Path { path, write, .. } => {
            let path = absolute(path);
            // A change by path needs the right on the directory that holds
            // the name (creating, removing and renaming change it); reading
            // a directory needs it on the directory itself.
            let dir = if !write && path.is_dir() {
                path.as_path()
            } else {
                path.parent().unwrap_or(&path)
            };
            let access = if write { "read-write" } else { "read-only" };
            format!("files {} {access}", dir.display())
        }
        Effect::Run(program) => format!("run {}", program.to_string_lossy()),
    };
    if seen.lines.len() < LEARN_LIMIT {
        seen.lines.insert(line);
    }
}

/// Records the addresses a name resolved to in learning mode (see
/// [`Seen::by_name`]).
pub(crate) fn learned_resolution(ips: &[IpAddr]) {
    let Some(l) = EFFECTS.get().and_then(|e| e.learn.as_ref()) else {
        return;
    };
    let mut seen = l.seen.lock().unwrap_or_else(|e| e.into_inner());
    if seen.by_name.len() < LEARN_LIMIT {
        seen.by_name.extend(ips.iter().map(|&ip| canonical(ip)));
    }
}

fn connect_addr(addr: SocketAddr) -> String {
    match canonical(addr.ip()) {
        IpAddr::V6(ip) => format!("connect [{ip}]:{}", addr.port()),
        IpAddr::V4(ip) => format!("connect {ip}:{}", addr.port()),
    }
}

fn full(ip: IpAddr) -> u8 {
    if ip.is_ipv4() {
        32
    } else {
        128
    }
}

fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

/// `path` from the root, with `.` and `..` taken out lexically.
fn absolute(path: &Path) -> PathBuf {
    let joined;
    let path = if path.is_absolute() {
        path
    } else {
        joined = std::env::current_dir().unwrap_or_default().join(path);
        &joined
    };
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

/// Called when a runtime ends: writes what a learning run saw, and warns
/// when the manifest widened the start-up layers and the process was never
/// sealed.
pub(crate) fn runtime_ended() {
    let Some(e) = EFFECTS.get() else {
        return;
    };
    if let Some(l) = &e.learn {
        let lines = std::mem::take(&mut l.seen.lock().unwrap_or_else(|e| e.into_inner()).lines);
        if let Err(err) = append(&l.path, &compact(lines)) {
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

/// `lines` with each `files` line beneath another that allows as much
/// taken out, and a read-only line dropped where the same directory is
/// read-write.
fn compact(lines: BTreeSet<String>) -> Vec<String> {
    let mut dirs: Vec<(PathBuf, bool)> = Vec::new();
    let mut out = Vec::new();
    for line in lines {
        match line.strip_prefix("files ").and_then(|r| r.rsplit_once(' ')) {
            Some((dir, access)) => dirs.push((PathBuf::from(dir), access == "read-write")),
            None => out.push(line),
        }
    }
    // Shorter paths first, so that a directory is kept before what is
    // beneath it.
    dirs.sort_by_key(|(d, _)| d.components().count());
    let mut kept: Vec<(PathBuf, bool)> = Vec::new();
    for (dir, write) in dirs {
        if let Some(k) = kept.iter_mut().find(|(k, _)| *k == dir) {
            k.1 |= write;
            continue;
        }
        if kept
            .iter()
            .any(|(k, w)| (*w || !write) && dir.starts_with(k))
        {
            continue;
        }
        kept.push((dir, write));
    }
    // A read-write directory may now cover read-only ones kept earlier
    // beneath it.
    let covered = |d: &Path, w: bool| {
        kept.iter()
            .any(|(k, kw)| k.as_path() != d && (*kw || !w) && d.starts_with(k))
    };
    let mut files: Vec<String> = kept
        .iter()
        .filter(|(d, w)| !covered(d, *w))
        .map(|(d, w)| {
            let access = if *w { "read-write" } else { "read-only" };
            format!("files {} {access}", d.display())
        })
        .collect();
    files.sort();
    files.extend(out);
    files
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
