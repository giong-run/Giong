//! Watching a project for changes.
//!
//! On Linux the kernel says when something in a watched directory changes
//! (inotify, `src/inotify.rs`), and so does macOS (FSEvents,
//! `src/fsevents.rs`). Elsewhere, and where events cannot be trusted or had
//! (a network file system, the inotify watch limit used up,
//! `GIONG_DEV_WATCH=poll`), the files' modification times and lengths are
//! looked at every [`POLL_MIN`] to [`POLL`], the smaller the project the
//! sooner. Either way the answer comes from the same look at the files
//! ([`Snapshot`]): an event only says when to look, and with events
//! everything is also looked at every [`RESCAN`], in case one was missed.
//!
//! Build output, version control and dependency folders are skipped, as is
//! anything under a directory cargo marked as its own, what the project's
//! `.gitignore` ignores (but `.env`), editors' swap files, and SQLite
//! databases, which a running service writes.

#[cfg(any(target_os = "macos", test))]
use std::any::Any;
#[cfg(any(target_os = "linux", target_os = "macos", test))]
use std::collections::HashSet;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", test))]
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

#[cfg(any(target_os = "macos", test))]
use crate::fsevents::Event;

/// Directory names never watched.
pub const SKIP: &[&str] = &[
    "target",
    ".git",
    ".hg",
    ".svn",
    ".giong",
    "node_modules",
    ".idea",
    ".vscode",
    ".direnv",
];

/// The most files watched; past it the rest are ignored (and said so).
pub const MAX_FILES: usize = 50_000;

/// The longest pause between two looks at the files without events, and the
/// longest [`Watcher::next_until`] waits before giving control back.
pub const POLL: Duration = Duration::from_millis(250);
/// The shortest pause between two looks without events.
pub const POLL_MIN: Duration = Duration::from_millis(50);
/// Without events, the pause after a look is this many times what the look
/// took ([`pause_after`]).
const POLL_SHARE: u32 = 20;
/// How long the files must stay unchanged before a build starts (an editor
/// saving several files, a formatter running after a save), while a file
/// may still be being written: always when polling, which cannot tell.
pub const SETTLE: Duration = Duration::from_millis(120);
/// The same once every file written to was closed or moved into place (the
/// events say so): enough for the next file of an editor's "save all" or
/// a formatter's next write to come.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // inotify is Linux only
pub const SETTLE_CLOSED: Duration = Duration::from_millis(30);
/// The same when the caller gives a build up for a newer save
/// ([`Watcher::hurry`], [`Watcher::saved_since`]): a build may then start
/// before the last file of a "save all" is there. Not zero: a file written
/// again within one tick of the file system's clock, to the same length,
/// would look the same as before.
pub const SETTLE_HURRY: Duration = Duration::from_millis(10);
/// The same with FSEvents (macOS), which says as much. Its events pass
/// through a service of the system that hands them on in batches, so those
/// of files saved together can come further apart than the writes were:
/// the next one is given longer than inotify's, which come at once.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))] // FSEvents is macOS only
pub const SETTLE_FSEVENTS: Duration = Duration::from_millis(50);
/// The longest a change waits for the files to settle.
pub const MAX_SETTLE: Duration = Duration::from_secs(2);
/// How often a wait for a change asks whether to give up
/// ([`Watcher::next_until`]).
pub const SLICE: Duration = Duration::from_millis(25);
/// With events, how often everything is looked at anyway: every [`RESCAN`],
/// and [`RESCAN_SHARE`] times as long as the look takes, up to [`RESCAN_MAX`],
/// in a project so large that this is longer. Nothing is found by it as a
/// rule, so it is to cost a runner that waits next to nothing.
pub const RESCAN: Duration = Duration::from_secs(2);
const RESCAN_MAX: Duration = Duration::from_secs(5);
const RESCAN_SHARE: u32 = 100;
/// How often the files are looked at again because directories were made
/// meanwhile. Enough for a few made one in the other; while a large tree is
/// copied the change is told first, and the look once it settled finds the
/// rest.
const MAX_AGAIN: u32 = 8;
/// The changes in a row found by the look every [`RESCAN`], with no event
/// about them, after which events are given up here: two, as one can have
/// been made just before the look, its event still on the way.
const UNHEARD: u32 = 2;

/// What a file looked like.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
}

/// Every watched file and its stamp.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub files: BTreeMap<PathBuf, Stamp>,
    /// The directories looked into (the ones to watch for events).
    pub dirs: BTreeSet<PathBuf>,
    /// More files than [`MAX_FILES`] were found.
    pub truncated: bool,
}

/// What kind of change a set of paths is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Change {
    /// Only `.env`: restart without building.
    Env,
    /// Anything else: build, then restart.
    Code,
}

/// Whether a directory is never looked into: by name, marked by cargo
/// (`CACHEDIR.TAG`), ignored by git, or another checkout of the repository
/// kept inside this one ([`linked_worktree`]). `rel` is its path from the
/// root (`None` for the root itself).
fn skips_dir(path: &Path, rel: Option<&Path>, ignore: &Ignore) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    SKIP.contains(&name)
        || path.join("CACHEDIR.TAG").exists()
        || rel.is_some_and(|r| ignore.ignores(r, true) || linked_worktree(path))
}

/// Whether `dir` is the top of a checkout made with `git worktree add`: its
/// `.git` is a file that names a folder in the repository's `worktrees/`. (A
/// submodule's `.git` is a file too, but names one in `modules/`: it may hold
/// a path dependency, so it is part of the project around it.) Coding agents
/// keep such checkouts inside the main one (`.claude/worktrees/<name>`).
pub fn linked_worktree(dir: &Path) -> bool {
    let folder = git_folder(dir);
    let parent = folder.as_deref().and_then(Path::parent);
    parent.is_some_and(|p| p.ends_with("worktrees"))
}

/// Whether `dir` is the top of a checkout that stands for itself: it has a
/// `.git`, and not the one of a submodule, which belongs to the checkout
/// around it.
pub fn checkout_top(dir: &Path) -> bool {
    let submodule = || {
        let folder = git_folder(dir).filter(|_| !linked_worktree(dir));
        folder.is_some_and(|f| f.components().any(|c| c.as_os_str() == "modules"))
    };
    dir.join(".git").exists() && !submodule()
}

/// The folder that the `.git` in `dir` names, when that is a file.
fn git_folder(dir: &Path) -> Option<PathBuf> {
    let git = dir.join(".git");
    let text = git.is_file().then(|| fs::read_to_string(git).ok())??;
    Some(text.strip_prefix("gitdir:")?.trim().into())
}

/// Whether `dir` is in a checkout made with `git worktree add`, at its top or
/// below.
pub fn in_linked_worktree(dir: &Path) -> bool {
    dir.ancestors()
        .find(|d| d.join(".git").exists())
        .is_some_and(linked_worktree)
}

/// Whether a file is not watched: an editor's swap or backup file, a SQLite
/// database, or a path git ignores (but `.env`).
fn skips_file(name: &str, rel: Option<&Path>, ignore: &Ignore) -> bool {
    // Editors' swap and backup files.
    if name.ends_with('~')
        || name.ends_with(".swp")
        || name.ends_with(".swx")
        || name.starts_with(".#")
        || name == "4913"
    {
        return true;
    }
    // A service's own data (#514): its SQLite database changes
    // while it runs, and a restart for that would write it again.
    if is_sqlite(name) {
        return true;
    }
    // `.env` is ignored by git but restarts the service on purpose.
    name != ".env" && rel.is_some_and(|r| ignore.ignores(r, false))
}

impl Snapshot {
    /// Looks at every file under `roots` (files or directories). Under a
    /// directory root, what its `.gitignore` ignores is not looked at: the
    /// file is read again each time, so an edit to it counts at once. Where
    /// one root is inside another, its files are looked at once, by the
    /// rules of the root that comes first. That one is the project, looked
    /// at whole; the others are packages it is built from, and a package
    /// inside such a one is another package: the build may not read it, and
    /// it is a root itself when it does ([`roots`]). A dependency at the top
    /// of a large workspace would otherwise bring all of it.
    pub fn take(roots: &[PathBuf]) -> Snapshot {
        let mut snap = Snapshot::default();
        for (i, root) in roots.iter().enumerate() {
            snap.add(root, i == 0);
        }
        snap
    }

    /// Looks again at the files of the roots in `touched`, and keeps the
    /// others as they were seen.
    fn look_again(&mut self, roots: &[PathBuf], touched: &BTreeSet<PathBuf>) {
        for root in touched {
            // In this order what is under a root comes right after it.
            let its = |p: &&PathBuf| deepest(roots, p) == Some(root);
            let from = || (Bound::Included(root.as_path()), Bound::Unbounded);
            let files = self.files.range::<Path, _>(from()).map(|(p, _)| p);
            let files = files.take_while(|p| p.starts_with(root)).filter(its);
            for path in files.cloned().collect::<Vec<_>>() {
                self.files.remove(&path);
            }
            let dirs = self.dirs.range::<Path, _>(from());
            let dirs = dirs.take_while(|p| p.starts_with(root)).filter(its);
            for path in dirs.cloned().collect::<Vec<_>>() {
                self.dirs.remove(&path);
            }
        }
        for (i, root) in roots.iter().enumerate() {
            if touched.contains(root) {
                self.add(root, i == 0);
            }
        }
    }

    fn add(&mut self, root: &Path, whole: bool) {
        if !self.truncated {
            self.walk(root, root, whole, &Ignore::read(root));
        }
    }

    fn walk(&mut self, root: &Path, path: &Path, whole: bool, ignore: &Ignore) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        let rel = path
            .strip_prefix(root)
            .ok()
            .filter(|r| !r.as_os_str().is_empty());
        if meta.is_dir() {
            // Another root's already.
            if self.dirs.contains(path) || skips_dir(path, rel, ignore) {
                return;
            }
            let Ok(entries) = fs::read_dir(path) else {
                return;
            };
            let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            if !whole && rel.is_some() && children.iter().any(|c| c.ends_with("Cargo.toml")) {
                return;
            }
            self.dirs.insert(path.to_path_buf());
            children.sort();
            for c in children {
                if self.truncated {
                    return;
                }
                self.walk(root, &c, whole, ignore);
            }
        } else if meta.is_file() {
            if self.files.len() >= MAX_FILES {
                self.truncated = true;
                return;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if skips_file(name, rel, ignore) {
                return;
            }
            self.files.insert(
                path.to_path_buf(),
                Stamp {
                    modified: meta.modified().ok(),
                    len: meta.len(),
                },
            );
        }
    }

    /// Files added, removed or changed since `before`, sorted. Both maps are
    /// in the same order, so they are read side by side: a lookup of each
    /// path in the other one took longer than looking at the files.
    pub fn changed_since(&self, before: &Snapshot) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut had = before.files.iter().peekable();
        for (path, stamp) in &self.files {
            while let Some((gone, _)) = had.next_if(|(p, _)| *p < path) {
                out.push(gone.clone());
            }
            let same = had.next_if(|(p, _)| *p == path);
            if same.map(|(_, before)| before) != Some(stamp) {
                out.push(path.clone());
            }
        }
        out.extend(had.map(|(gone, _)| gone.clone()));
        out
    }
}

/// A SQLite database or one of the files SQLite keeps beside it.
fn is_sqlite(name: &str) -> bool {
    let base = ["-wal", "-shm", "-journal"]
        .iter()
        .find_map(|s| name.strip_suffix(s))
        .unwrap_or(name);
    [".db", ".sqlite", ".sqlite3"]
        .iter()
        .any(|ext| base.len() > ext.len() && base.ends_with(ext))
}

/// The patterns of a project's top-level `.gitignore`, in the parts of git's
/// syntax projects use: `#` comments, `!` to take a path back, a trailing `/`
/// for directories only, a leading or inner `/` to anchor a pattern at the
/// root (else it matches a name at any depth), and `*`, `?`, `**` and `[...]`.
/// The last pattern that matches decides, and nothing under an ignored
/// directory is looked at, as in git. `.gitignore` files further down are not
/// read.
#[derive(Debug, Default)]
pub struct Ignore {
    rules: Vec<Rule>,
}

#[derive(Debug)]
struct Rule {
    glob: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
}

impl Ignore {
    /// The patterns in `root/.gitignore`; none when it cannot be read.
    pub fn read(root: &Path) -> Ignore {
        match fs::read_to_string(root.join(".gitignore")) {
            Ok(text) => Ignore::parse(&text),
            Err(_) => Ignore::default(),
        }
    }

    pub fn parse(text: &str) -> Ignore {
        let mut rules = Vec::new();
        for line in text.lines() {
            let line = line.trim_end_matches([' ', '\t', '\r']);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (negated, line) = match line.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, line.strip_prefix('\\').unwrap_or(line)),
            };
            let (dir_only, line) = match line.strip_suffix('/') {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            let anchored = line.contains('/');
            let glob = line.strip_prefix('/').unwrap_or(line);
            if glob.is_empty() {
                continue;
            }
            rules.push(Rule {
                glob: glob.to_string(),
                negated,
                dir_only,
                anchored,
            });
        }
        Ignore { rules }
    }

    /// Whether `rel`, a path relative to the root, is ignored.
    pub fn ignores(&self, rel: &Path, is_dir: bool) -> bool {
        let Some(rel) = rel.to_str() else {
            return false;
        };
        // Windows separates components with `\`; elsewhere it is part of a name.
        let rel = if cfg!(windows) {
            rel.replace('\\', "/")
        } else {
            rel.to_string()
        };
        let name = rel.rsplit('/').next().unwrap_or(&rel);
        let mut ignored = false;
        for rule in &self.rules {
            if rule.dir_only && !is_dir {
                continue;
            }
            let hit = if rule.anchored {
                glob(rule.glob.as_bytes(), rel.as_bytes())
            } else {
                glob(rule.glob.as_bytes(), name.as_bytes())
            };
            if hit {
                ignored = !rule.negated;
            }
        }
        ignored
    }
}

/// Matches `text` against a gitignore glob: `*` and `?` stop at `/`, `**`
/// as a whole component crosses any number of them.
pub(crate) fn glob(p: &[u8], t: &[u8]) -> bool {
    match p.first() {
        None => t.is_empty(),
        Some(b'*') if p.get(1) == Some(&b'*') => {
            let rest = &p[2..];
            // `**/x` also matches `x` at this level; `a/**` everything below.
            let rest_after_slash = rest.strip_prefix(b"/").unwrap_or(rest);
            if rest.is_empty() {
                return true;
            }
            (0..=t.len()).any(|i| (i == 0 || t[i - 1] == b'/') && glob(rest_after_slash, &t[i..]))
        }
        Some(b'*') => (0..=t.len())
            .take_while(|&i| i == 0 || t[i - 1] != b'/')
            .any(|i| glob(&p[1..], &t[i..])),
        Some(b'?') => t.first().is_some_and(|&c| c != b'/') && glob(&p[1..], &t[1..]),
        Some(b'[') => {
            let Some(end) = p.iter().skip(2).position(|&c| c == b']').map(|i| i + 2) else {
                return t.first() == Some(&b'[') && glob(&p[1..], &t[1..]);
            };
            let Some(&c) = t.first() else { return false };
            if c == b'/' {
                return false;
            }
            let (negate, set) = match p[1] {
                b'!' | b'^' => (true, &p[2..end]),
                _ => (false, &p[1..end]),
            };
            let mut found = false;
            let mut i = 0;
            while i < set.len() {
                if i + 2 < set.len() && set[i + 1] == b'-' {
                    found |= set[i] <= c && c <= set[i + 2];
                    i += 3;
                } else {
                    found |= set[i] == c;
                    i += 1;
                }
            }
            found != negate && glob(&p[end + 1..], &t[1..])
        }
        Some(&c) => t.first() == Some(&c) && glob(&p[1..], &t[1..]),
    }
}

/// The directories to watch for a service built from `packages`, the
/// directories of the packages its build reads from disk (its own, the other
/// members of its workspace, its path dependencies): `project` first, then
/// each package that is not under a root already. One that is there but not
/// looked into, because the project's `.gitignore` names it or a symbolic
/// link leads to it, is a root of its own. Cargo also reads the `Cargo.toml`
/// of the workspace that such a package is in ([`manifests_above`]).
pub fn roots<'a>(project: &Path, packages: impl IntoIterator<Item = &'a PathBuf>) -> Vec<PathBuf> {
    let mut roots = vec![project.to_path_buf()];
    let mut snap = Snapshot::take(&roots);
    // In this order a directory comes before the ones inside it.
    let packages: BTreeSet<PathBuf> = packages.into_iter().map(|p| resolved(p)).collect();
    for dir in packages {
        // Past the limit nothing more would be looked at.
        if snap.truncated {
            break;
        }
        // A directory that is not there yet counts once it is made.
        let covered =
            snap.dirs.contains(&dir) || (!dir.exists() && roots.iter().any(|r| dir.starts_with(r)));
        if covered {
            continue;
        }
        let mut above = manifests_above(&dir);
        above.retain(|m| !snap.files.contains_key(m) && !roots.contains(m));
        snap.add(&dir, false);
        roots.push(dir);
        roots.extend(above);
    }
    roots
}

/// A path with its symbolic links followed, which the walk does not do. Left
/// as it is on Windows, where the result is a `\\?\` path that no other
/// path here starts with.
pub fn resolved(path: &Path) -> PathBuf {
    if cfg!(windows) {
        return path.to_path_buf();
    }
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The `Cargo.toml` files above the package in `dir`, up to that of its
/// workspace, which the package may inherit from (`version.workspace = true`).
/// One that names no workspace counts too: it may be the workspace's, broken
/// by the save that this look came after.
fn manifests_above(dir: &Path) -> Vec<PathBuf> {
    let of_workspace = |manifest: &Path| {
        fs::read_to_string(manifest)
            .is_ok_and(|text| text.lines().any(|l| l.trim().starts_with("[workspace")))
    };
    let mut above = Vec::new();
    if of_workspace(&dir.join("Cargo.toml")) {
        return above;
    }
    for dir in dir.ancestors().skip(1) {
        let manifest = dir.join("Cargo.toml");
        if manifest.is_file() {
            let last = of_workspace(&manifest);
            above.push(manifest);
            if last {
                break;
            }
        }
    }
    above
}

/// The directory of `dirs` that `path` is in, the deepest when they are
/// inside one another.
pub fn deepest<'a>(
    dirs: impl IntoIterator<Item = &'a PathBuf>,
    path: &Path,
) -> Option<&'a PathBuf> {
    dirs.into_iter()
        .filter(|d| path.starts_with(d))
        .max_by_key(|d| d.components().count())
}

/// `path` as seen from `dir`, for people: `src/main.rs`, `../shared/src/lib.rs`.
/// The whole path when the two have nothing but the file system in common.
pub fn relative(dir: &Path, path: &Path) -> String {
    let common = dir
        .components()
        .zip(path.components())
        .take_while(|(a, b)| a == b)
        .count();
    let named = path
        .components()
        .take(common)
        .any(|c| matches!(c, std::path::Component::Normal(_)));
    if !named {
        return path.display().to_string();
    }
    let up = dir.components().count() - common;
    let out: PathBuf = std::iter::repeat(std::path::Component::ParentDir)
        .take(up)
        .chain(path.components().skip(common))
        .collect();
    out.display().to_string()
}

/// What changed, once the files settled.
#[derive(Debug)]
pub struct Changes {
    /// Files added, removed or changed, sorted.
    pub files: Vec<PathBuf>,
    /// When the change was first seen.
    pub seen_at: Instant,
}

/// How long to wait before the next look when the last one took `look`:
/// [`POLL_SHARE`] times as long, from [`POLL_MIN`] to [`POLL`]. A small
/// project is then looked at five times as often as a large one, and looking
/// takes about a twentieth of one core at most, except in a project so large
/// that a look takes longer than a twentieth of [`POLL`].
fn pause_after(look: Duration) -> Duration {
    (look * POLL_SHARE).clamp(POLL_MIN, POLL)
}

/// How long after a look at everything that took `look` the next one is due
/// although no event came.
fn rescan_after(look: Duration) -> Duration {
    (look * RESCAN_SHARE).clamp(RESCAN, RESCAN_MAX)
}

/// What the notes say of polling.
fn polling_rate() -> String {
    format!(
        "looking at the files every {} to {} ms",
        POLL_MIN.as_millis(),
        POLL.as_millis()
    )
}

/// Watches the files under some roots and says what changed.
pub struct Watcher {
    roots: Vec<PathBuf>,
    seen: Snapshot,
    /// `None` when polling.
    events: Option<Events>,
    notes: Vec<String>,
    /// See [`Watcher::hurry`].
    hurry: bool,
    /// What the last look took, and when it ended.
    look_took: Duration,
    looked_at: Instant,
    /// How often the files were looked at.
    #[cfg(test)]
    pub looks: u32,
}

impl Watcher {
    /// Looks at the files once and starts watching them: with events where
    /// the system has them (Linux, macOS), unless `GIONG_DEV_WATCH=poll`.
    pub fn new(roots: Vec<PathBuf>) -> Watcher {
        let mut w = Watcher::polling(roots);
        if !std::env::var("GIONG_DEV_WATCH").is_ok_and(|v| v == "poll") {
            w.start_events(system_events);
        }
        w
    }

    /// Polling only, whatever the system has.
    fn polling(roots: Vec<PathBuf>) -> Watcher {
        let mut w = Watcher {
            roots,
            seen: Snapshot::default(),
            events: None,
            notes: Vec::new(),
            hurry: false,
            look_took: Duration::ZERO,
            looked_at: Instant::now(),
            #[cfg(test)]
            looks: 0,
        };
        w.seen = w.look();
        w
    }

    /// Whether the next change is told after a short quiet time
    /// ([`SETTLE_HURRY`]) instead of once the files have settled: for a
    /// caller that asks [`Watcher::saved_since`] while it builds.
    pub fn hurry(&mut self, on: bool) {
        self.hurry = on;
    }

    /// Whether `changed` is told in a hurry. Not `.env` alone: it starts the
    /// service again without a build that a save right after it gives up, so
    /// the two would be two starts.
    fn may_hurry(&self, changed: &[PathBuf]) -> bool {
        self.hurry && classify(changed) != Some(Change::Env)
    }

    /// Whether a file was saved since the last change told, without telling
    /// which: the next [`Watcher::look_now`] does. For a caller that builds.
    /// `Cargo.lock` does not count, which cargo itself writes during a build.
    /// Polling looks at the files no more often than it does otherwise
    /// ([`pause_after`]), unless `now`; so do events that come some time after
    /// the save.
    pub fn saved_since(&mut self, now: bool) -> bool {
        if self.events.is_some() {
            let told = self.read_events(Duration::ZERO);
            let late = self.events.as_ref().is_some_and(|ev| ev.source.late());
            if !told && !(now && late) {
                return false;
            }
            let files = self.scan(!told);
            return self.differs(&files);
        }
        if !now && self.looked_at.elapsed() < pause_after(self.look_took) {
            return false;
        }
        let files = self.look();
        self.differs(&files)
    }

    fn differs(&self, now: &Snapshot) -> bool {
        now.changed_since(&self.seen)
            .iter()
            .any(|p| !p.file_name().is_some_and(|n| n == "Cargo.lock"))
    }

    /// The files as they were last seen.
    pub fn seen(&self) -> &Snapshot {
        &self.seen
    }

    /// Takes `Cargo.lock` as it is in `now` as seen, and nothing else.
    pub fn set_lock_seen(&mut self, now: &Snapshot) {
        let lock = |p: &PathBuf| p.file_name().is_some_and(|n| n == "Cargo.lock");
        let seen = &mut self.seen.files;
        seen.retain(|p, _| !lock(p));
        seen.extend(
            now.files
                .iter()
                .filter(|f| lock(f.0))
                .map(|f| (f.0.clone(), *f.1)),
        );
    }

    /// What is watched, the project first.
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Watches `roots` from now on. What was seen under the roots that stay
    /// is kept, so a change there that was not told yet still is. What is
    /// under a new root counts as seen, but for the files written at `since`
    /// or later: when the build that read them began, by the clock of the
    /// file system. Such a file may be newer than what the build read, so
    /// the next look tells it as a change. True when there is one.
    pub fn set_roots(&mut self, roots: Vec<PathBuf>, since: SystemTime) -> bool {
        let before = std::mem::replace(&mut self.roots, roots);
        if self.events.is_some() {
            let added = self.roots.iter().filter(|r| !before.contains(r));
            if let Some(why) = added.filter_map(|r| on_a_network(r)).next() {
                self.fall_back(why);
            }
        }
        let now = self.scan(true);
        let roots = &self.roots;
        let mut files = std::mem::take(&mut self.seen.files);
        files.retain(|p, _| deepest(&before, p).is_some_and(|r| roots.contains(r)));
        for (path, stamp) in &now.files {
            let new_root = deepest(roots, path).is_some_and(|r| !before.contains(r));
            let read = stamp.modified.map_or(true, |at| at < since);
            if new_root && read && !files.contains_key(path) {
                files.insert(path.clone(), *stamp);
            }
        }
        self.seen = Snapshot {
            files,
            dirs: now.dirs.clone(),
            truncated: now.truncated,
        };
        !now.changed_since(&self.seen).is_empty()
    }

    /// `events` or `polling`.
    pub fn mode(&self) -> &'static str {
        if self.events.is_some() {
            "events"
        } else {
            "polling"
        }
    }

    /// What the watcher has to say since the last call: why it polls.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    /// Looks at the files.
    fn look(&mut self) -> Snapshot {
        let start = Instant::now();
        let snap = Snapshot::take(&self.roots);
        self.looked_at = Instant::now();
        self.look_took = self.looked_at - start;
        #[cfg(test)]
        {
            self.looks += 1;
        }
        snap
    }

    /// Looks at the roots in `touched` and takes the others as they are in
    /// `known`; at every file without the two.
    fn look_from(
        &mut self,
        known: Option<Snapshot>,
        touched: Option<&BTreeSet<PathBuf>>,
    ) -> Snapshot {
        let (Some(mut snap), Some(touched)) = (known, touched) else {
            return self.look();
        };
        snap.look_again(&self.roots, touched);
        #[cfg(test)]
        {
            self.looks += 1;
        }
        snap
    }

    /// Waits at most about `wait` for a change; when one comes, waits for
    /// the files to settle and says what changed since the last change.
    #[cfg(test)]
    pub fn next(&mut self, wait: Duration) -> Option<Changes> {
        self.next_with(wait, &mut || {})
    }

    /// [`Watcher::next`], calling `seen` as soon as a change is seen, before
    /// waiting for the files to settle (which can take up to
    /// [`MAX_SETTLE`] while a file is being written): a change seen always
    /// comes back as [`Changes`].
    #[cfg(test)]
    pub fn next_with(&mut self, wait: Duration, seen: &mut dyn FnMut()) -> Option<Changes> {
        self.next_until(wait, seen, &mut || false)
    }

    /// [`Watcher::next_with`], giving up the wait for a change (with `None`)
    /// as soon as `interrupt` says so; it is asked every [`SLICE`].
    pub fn next_until(
        &mut self,
        wait: Duration,
        seen: &mut dyn FnMut(),
        interrupt: &mut dyn FnMut() -> bool,
    ) -> Option<Changes> {
        if self.events.is_some() {
            return self.next_event_forced(wait, seen, false, interrupt);
        }
        // Looks whenever one is due, and waits in slices between.
        let until = Instant::now() + wait;
        loop {
            let due = self.looked_at + pause_after(self.look_took);
            if Instant::now() >= due {
                if let Some(changes) = self.next_poll(seen) {
                    return Some(changes);
                }
            }
            let now = Instant::now();
            if now >= until {
                return None;
            }
            let due = self.looked_at + pause_after(self.look_took);
            let left = until.min(due).saturating_duration_since(now);
            std::thread::sleep(left.min(SLICE));
            if interrupt() {
                return None;
            }
        }
    }

    /// [`Watcher::next_with`] without waiting for an event or the next
    /// poll: looks at every file at once (`giong dev wait` asked), then, as
    /// `next_with`, waits for a change it finds to settle.
    pub fn look_now(&mut self, seen: &mut dyn FnMut()) -> Option<Changes> {
        if self.events.is_some() {
            return self.next_event_forced(Duration::ZERO, seen, true, &mut || false);
        }
        self.next_poll(seen)
    }

    /// Looks at the files, without events: what changed, once it settled.
    fn next_poll(&mut self, seen: &mut dyn FnMut()) -> Option<Changes> {
        let now = self.look();
        let mut changed = now.changed_since(&self.seen);
        if changed.is_empty() {
            return None;
        }
        seen();
        let seen_at = Instant::now();
        let deadline = seen_at + MAX_SETTLE;
        let mut settled = now;
        loop {
            std::thread::sleep(if self.may_hurry(&changed) {
                SETTLE_HURRY
            } else {
                SETTLE
            });
            let again = self.look();
            let more = again.changed_since(&settled);
            let quiet = more.is_empty();
            // Kept even when the wait ends: a change to code after one to
            // .env must still build.
            changed.extend(more);
            settled = again;
            if quiet || Instant::now() > deadline {
                break;
            }
        }
        Some(self.changes(changed, settled, seen_at))
    }

    /// `files` changed up to `settled`, which is what was seen from now on.
    fn changes(&mut self, mut files: Vec<PathBuf>, settled: Snapshot, seen_at: Instant) -> Changes {
        files.sort();
        files.dedup();
        self.seen = settled;
        Changes { files, seen_at }
    }

    /// Goes from polling to the events of `source`, or says why not.
    fn start_events(&mut self, source: impl FnOnce(&[PathBuf]) -> StartedSource) {
        if !self.roots.iter().all(|r| r.is_dir()) {
            return;
        }
        match source(&self.roots) {
            Ok(Some(source)) => {
                self.events = Some(Events {
                    source,
                    last_scan: Instant::now(),
                    took: Duration::ZERO,
                    known: None,
                    unheard: 0,
                });
            }
            Ok(None) => return,
            Err(why) => {
                self.notes.push(why);
                return;
            }
        }
        // Watches every directory, then looks again: a file written before
        // its directory was watched raised no event.
        let snap = self.scan(true);
        if self.events.is_some() {
            self.seen = snap;
        }
    }

    /// Looks at the files, and watches the directories found. Unless
    /// `everything`, only at the roots that had an event since the last look.
    /// What was made in a new directory before it was watched raised no
    /// event: the files are looked at again, until a look finds no directory
    /// the one before it did not ([`MAX_AGAIN`] times at most).
    fn scan(&mut self, everything: bool) -> Snapshot {
        let Some(ev) = self.events.as_mut() else {
            return self.look();
        };
        let known = ev.known.take().filter(|k| !everything && !k.truncated);
        let touched = ev.source.touched().filter(|_| known.is_some());
        let partly = touched.is_some();
        let mut snap = self.look_from(known, touched.as_ref());
        for _ in 0..MAX_AGAIN {
            let Some(ev) = self.events.as_mut() else {
                return snap;
            };
            let ignores = self
                .roots
                .iter()
                .map(|r| (r.clone(), Ignore::read(r)))
                .collect();
            // A root that is a file, or is not there yet, has its events in
            // the directory that holds it.
            let beside: Vec<PathBuf> = self
                .roots
                .iter()
                .filter(|r| !snap.dirs.contains(*r))
                .filter_map(|r| holder(r).map(Path::to_path_buf))
                .collect();
            let mut dirs = std::borrow::Cow::Borrowed(&snap.dirs);
            if !beside.is_empty() {
                dirs.to_mut().extend(beside);
            }
            match ev.source.sync(&dirs, ignores) {
                Ok(true) => {}
                Ok(false) => break,
                Err(why) => {
                    self.fall_back(why);
                    return snap;
                }
            }
            let again = self.look_from(Some(snap.clone()), touched.as_ref());
            let all_watched = again.dirs.is_subset(&snap.dirs);
            snap = again;
            if all_watched {
                break;
            }
        }
        if let Some(ev) = self.events.as_mut() {
            if !partly {
                ev.last_scan = Instant::now();
                ev.took = self.look_took;
            }
            ev.known = Some(snap.clone());
        }
        snap
    }

    fn fall_back(&mut self, why: String) {
        self.events = None;
        self.notes.push(why);
    }

    fn read_events(&mut self, wait: Duration) -> bool {
        let Some(ev) = self.events.as_mut() else {
            std::thread::sleep(wait);
            return true;
        };
        match ev.source.read(wait) {
            Ok(relevant) => {
                if relevant {
                    ev.unheard = 0;
                }
                relevant
            }
            Err(e) => {
                self.fall_back(format!("file events stopped ({e}): {}", polling_rate()));
                true
            }
        }
    }

    /// The next change by the system's events; `force` looks at the files
    /// whatever the events say.
    fn next_event_forced(
        &mut self,
        wait: Duration,
        seen: &mut dyn FnMut(),
        force: bool,
        interrupt: &mut dyn FnMut() -> bool,
    ) -> Option<Changes> {
        // Reads in slices, so that `interrupt` is asked while nothing comes.
        let until = Instant::now() + wait;
        let relevant = loop {
            let left = until.saturating_duration_since(Instant::now());
            if self.read_events(left.min(SLICE)) {
                break true;
            }
            if left <= SLICE {
                break false;
            }
            if interrupt() {
                return None;
            }
        };
        let rescan = force
            || self
                .events
                .as_ref()
                .map_or(true, |ev| ev.last_scan.elapsed() >= rescan_after(ev.took));
        if !relevant && !rescan {
            return None;
        }
        let seen_at = Instant::now();
        let mut last = self.scan(rescan);
        let mut changed = last.changed_since(&self.seen);
        self.still_written(&changed);
        if changed.is_empty() {
            return None;
        }
        seen();
        let deadline = seen_at + MAX_SETTLE;
        let mut heard = relevant;
        loop {
            let hurry = self.may_hurry(&changed);
            heard |= self.wait_for_quiet(deadline, hurry);
            let look = self.scan(false);
            let more = look.changed_since(&last);
            last = look;
            let again = self.still_written(&more);
            changed.extend(more);
            if !again || Instant::now() >= deadline {
                break;
            }
        }
        if !heard && !force {
            self.count_unheard(&changed);
        }
        Some(self.changes(changed, last, seen_at))
    }

    /// Waits until no event came for a moment: a short one once every file
    /// written was closed ([`SETTLE_HURRY`] in a `hurry`), a longer one while
    /// one may still be being written. Whether an event came.
    fn wait_for_quiet(&mut self, deadline: Instant, hurry: bool) -> bool {
        let mut heard = false;
        let mut last = Instant::now();
        loop {
            let Some(ev) = self.events.as_ref() else {
                // Fell back to polling: wait as polling does.
                std::thread::sleep(SETTLE);
                return heard;
            };
            // SETTLE: a file may still be being written.
            let quiet = match ev.source.quiet() {
                q if hurry && q < SETTLE => SETTLE_HURRY,
                q => q,
            };
            let until = (last + quiet).min(deadline);
            let now = Instant::now();
            if now >= until {
                return heard;
            }
            if self.read_events(until - now) {
                heard = true;
                last = Instant::now();
            }
        }
    }

    /// Whether some of `changed`, which differ between two looks, are still
    /// being written: [`Source::still_written`].
    fn still_written(&mut self, changed: &[PathBuf]) -> bool {
        self.events
            .as_mut()
            .is_some_and(|ev| ev.source.still_written(changed))
    }

    /// Counts a change that only the look every [`RESCAN`] found, if an
    /// event was due. Events that do not come would make each save wait for
    /// that look, longer than polling does: [`UNHEARD`] in a row, and the
    /// files are polled.
    fn count_unheard(&mut self, changed: &[PathBuf]) {
        let Some(ev) = self.events.as_mut() else {
            return;
        };
        if !ev.source.was_due(changed) {
            return;
        }
        ev.unheard += 1;
        if ev.unheard >= UNHEARD {
            self.fall_back(format!(
                "the last {UNHEARD} changes raised no file event: {}",
                polling_rate()
            ));
        }
    }
}

/// The system's events, and when everything was last looked at.
struct Events {
    source: Box<dyn Source>,
    last_scan: Instant,
    /// How long that look at everything took.
    took: Duration,
    /// What the last look saw: the next one is only at the roots that had an
    /// event since ([`Source::touched`]), not at every package of a large
    /// dependency. `None`: everything is looked at next.
    known: Option<Snapshot>,
    /// The changes found without an event since the last one that had one.
    unheard: u32,
}

/// Where a watcher hears that the files may have changed: [`InotifyEvents`]
/// on Linux, [`FsEvents`] on macOS.
trait Source: Send {
    /// Reads the events that come within `wait`: whether one of them may be
    /// a change (not a skipped file).
    fn read(&mut self, wait: Duration) -> io::Result<bool>;

    /// The roots that the events read since the last call are about. `None`
    /// when they do not say, or some were lost: anything may have changed.
    fn touched(&mut self) -> Option<BTreeSet<PathBuf>>;

    /// Watches exactly `dirs`, the directories the last look found, for the
    /// roots in `ignores` (the project's first) with what each ignores:
    /// whether a directory was added (its files may have been written before
    /// it was watched). Fails, with the note to show, when events cannot be
    /// had any more.
    fn sync(
        &mut self,
        dirs: &BTreeSet<PathBuf>,
        ignores: Vec<(PathBuf, Ignore)>,
    ) -> Result<bool, String>;

    /// Whether an event may come after the return of the call that changed
    /// the file, so that none yet does not mean no change.
    fn late(&self) -> bool {
        false
    }

    /// How long no event must come for the files to have settled.
    fn quiet(&self) -> Duration;

    /// Told after each look which files differ from the look before it:
    /// whether one may still be being written although no event says so, and
    /// the files are to be looked at again.
    fn still_written(&mut self, changed: &[PathBuf]) -> bool;

    /// Told of a change that no event came for: whether one should have.
    fn was_due(&mut self, changed: &[PathBuf]) -> bool;
}

/// A source of events, none where the system has none, or the note that says
/// why the files are polled.
type StartedSource = Result<Option<Box<dyn Source>>, String>;

/// Windows: no events are read, the files are polled.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn system_events(_roots: &[PathBuf]) -> StartedSource {
    Ok(None)
}

/// The note for a root on a network file system, `None` for any other.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn on_a_network(root: &Path) -> Option<String> {
    #[cfg(target_os = "macos")]
    use crate::fsevents::network_filesystem;
    #[cfg(target_os = "linux")]
    use crate::inotify::network_filesystem;
    let fs = network_filesystem(root)?;
    Some(format!(
        "{} is on {fs}, where a change made on another machine raises no event: {}",
        root.display(),
        polling_rate()
    ))
}

/// Windows polls everywhere.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn on_a_network(_root: &Path) -> Option<String> {
    None
}

/// The directory whose events tell of `root`: itself, or the one that holds
/// it when it is a file or is not there yet.
fn holder(root: &Path) -> Option<&Path> {
    if root.is_dir() {
        return Some(root);
    }
    root.parent().filter(|d| d.is_dir())
}

/// Whether an event about `path`, an entry of a watched directory, may be a
/// change: not when the look at the files would skip it. `rel` is its path
/// from the root.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn entry_counts(path: &Path, rel: Option<&Path>, is_dir: bool, ignore: &Ignore) -> bool {
    if is_dir {
        return !skips_dir(path, rel, ignore);
    }
    let name = path.file_name().unwrap_or_default();
    !skips_file(&name.to_string_lossy(), rel, ignore)
}

/// The most files kept as being written, or as complete, between two looks:
/// past it a change only waits a little longer to settle.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
const MAX_TOLD: usize = 1024;

/// The kernel's events (Linux) and what they need: the rules to skip what
/// is not watched, and which files may still be being written.
#[cfg(target_os = "linux")]
struct InotifyEvents {
    ino: crate::inotify::Inotify,
    ignores: Vec<(PathBuf, Ignore)>,
    writing: HashSet<PathBuf>,
    /// See [`Source::touched`].
    touched: Option<BTreeSet<PathBuf>>,
}

#[cfg(target_os = "linux")]
fn system_events(roots: &[PathBuf]) -> StartedSource {
    if let Some(why) = roots.iter().find_map(|r| on_a_network(r)) {
        return Err(why);
    }
    let ino = crate::inotify::Inotify::new().map_err(|e| {
        format!(
            "no file events ({e}; fs.inotify.max_user_instances?): {}",
            polling_rate()
        )
    })?;
    Ok(Some(Box::new(InotifyEvents {
        ino,
        ignores: Vec::new(),
        writing: HashSet::new(),
        touched: None,
    })))
}

#[cfg(target_os = "linux")]
impl InotifyEvents {
    /// The root an event about an entry of a watched directory is in, when
    /// the entry counts.
    fn root_of(&self, e: &crate::inotify::Event, path: &Path) -> Option<PathBuf> {
        // By the rules of the root that looks at it ([`Snapshot::take`]).
        // None: beside a root that is a file ([`holder`]).
        let (root, ignore) = self
            .ignores
            .iter()
            .filter(|(r, _)| path.starts_with(r))
            .max_by_key(|(r, _)| r.components().count())?;
        entry_counts(path, path.strip_prefix(root).ok(), e.is_dir(), ignore).then(|| root.clone())
    }
}

#[cfg(target_os = "linux")]
impl Source for InotifyEvents {
    fn read(&mut self, wait: Duration) -> io::Result<bool> {
        let mut relevant = false;
        for e in self.ino.read(wait)? {
            if e.overflow() {
                // Events were lost: look at everything.
                self.writing.clear();
                self.touched = None;
                relevant = true;
                continue;
            }
            if e.name.is_none() {
                // The watched directory itself moved or went.
                self.touched = None;
                relevant = true;
                continue;
            }
            let path = e.path();
            let Some(root) = self.root_of(&e, &path) else {
                continue;
            };
            relevant = true;
            if let Some(touched) = &mut self.touched {
                touched.insert(root);
            }
            if e.finished() {
                self.writing.remove(&path);
            } else if e.modified() && self.writing.len() < MAX_TOLD {
                self.writing.insert(path);
            }
        }
        Ok(relevant)
    }

    fn touched(&mut self) -> Option<BTreeSet<PathBuf>> {
        self.touched.replace(BTreeSet::new())
    }

    fn sync(
        &mut self,
        dirs: &BTreeSet<PathBuf>,
        ignores: Vec<(PathBuf, Ignore)>,
    ) -> Result<bool, String> {
        self.ignores = ignores;
        let gone: Vec<PathBuf> = self
            .ino
            .watched()
            .filter(|d| !dirs.contains(*d))
            .cloned()
            .collect();
        for d in gone {
            self.ino.remove(&d);
        }
        let mut added = false;
        for d in dirs {
            if self.ino.watches(d) {
                continue;
            }
            match self.ino.add(d) {
                Ok(()) => added = true,
                Err(e) if e.raw_os_error() == Some(libc::ENOSPC) => {
                    return Err(format!(
                        "the inotify watches are used up ({e}; {} directories to watch here): \
                         {} instead. To see changes at once, raise the limit: sudo sysctl \
                         fs.inotify.max_user_watches=524288",
                        dirs.len(),
                        polling_rate()
                    ));
                }
                // Gone since the walk, or not readable: the walk skips it too.
                Err(_) => {}
            }
        }
        Ok(added)
    }

    fn quiet(&self) -> Duration {
        if self.writing.is_empty() {
            SETTLE_CLOSED
        } else {
            SETTLE
        }
    }

    /// Never: inotify tells of each write, and of the close after it.
    fn still_written(&mut self, _changed: &[PathBuf]) -> bool {
        false
    }

    /// Always, for the same reason.
    fn was_due(&mut self, _changed: &[PathBuf]) -> bool {
        true
    }
}

/// FSEvents (macOS) and which files may still be being written. The events
/// come on a thread of the system, which keeps what matters of them in the
/// [`Inbox`]. All of it but the stream itself is plain code, so that the
/// tests of every platform feed it events.
#[cfg(any(target_os = "macos", test))]
struct FsEvents {
    start: StartStream,
    inbox: Arc<Inbox>,
    /// Dropping it ends the events.
    stream: Box<dyn Any + Send>,
    /// The files an event said are complete before the last look began: what
    /// it says during the look can be of a file the look had passed.
    finished: HashSet<PathBuf>,
    writing: HashSet<PathBuf>,
    /// The files of the last change that no event came for, until one does.
    untold: HashSet<PathBuf>,
}

/// Starts a stream that delivers the events under some real paths.
#[cfg(any(target_os = "macos", test))]
type StartStream = Box<dyn Fn(&[PathBuf], Arc<Inbox>) -> io::Result<Box<dyn Any + Send>> + Send>;

#[cfg(target_os = "macos")]
fn system_events(roots: &[PathBuf]) -> StartedSource {
    if let Some(why) = roots.iter().find_map(|r| on_a_network(r)) {
        return Err(why);
    }
    let start: StartStream = Box::new(|dirs, inbox| {
        let stream = crate::fsevents::Stream::start(dirs, move |events| inbox.deliver(events))?;
        Ok(Box::new(stream))
    });
    match FsEvents::open(roots, start) {
        Ok(events) => Ok(Some(Box::new(events))),
        Err(e) => Err(format!("no file events ({e}): {}", polling_rate())),
    }
}

/// What the events said since the watcher last read, written by the thread
/// they come on.
#[cfg(any(target_os = "macos", test))]
#[derive(Default)]
struct Inbox {
    heard: Mutex<Heard>,
    arrived: Condvar,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Default)]
struct Heard {
    roots: Vec<Root>,
    /// The real paths of the directories the stream is over ([`holder`]).
    over: Vec<PathBuf>,
    /// The directories watched, by their real paths.
    dirs: HashSet<PathBuf>,
    /// An event came that may be a change.
    relevant: bool,
    /// See [`Source::touched`].
    touched: Option<BTreeSet<PathBuf>>,
    /// The files an event said are complete, since the last look.
    finished: HashSet<PathBuf>,
    /// A root itself was moved or deleted: the stream says no more of it.
    root_changed: bool,
}

/// A watched root: its path as given, by which the files are known, its real
/// path, by which the events name them, and what it ignores.
#[cfg(any(target_os = "macos", test))]
struct Root {
    path: PathBuf,
    real: PathBuf,
    ignore: Ignore,
}

#[cfg(any(target_os = "macos", test))]
impl Inbox {
    /// Takes the events the system gives, on its thread. A build writes
    /// thousands of files under `target`: their events end here, and only
    /// one that may be a change wakes the watcher.
    fn deliver(&self, events: &mut dyn Iterator<Item = Event<'_>>) {
        let Ok(mut heard) = self.heard.lock() else {
            // An earlier call panicked, and the watcher knows.
            return;
        };
        for e in events {
            heard.take(&e);
        }
        if heard.relevant {
            self.arrived.notify_one();
        }
    }
}

#[cfg(any(target_os = "macos", test))]
impl Heard {
    fn take(&mut self, e: &Event<'_>) {
        if e.everything() {
            self.root_changed |= e.root_changed();
            self.touched = None;
            self.relevant = true;
            return;
        }
        // By the rules of the root that looks at it ([`Snapshot::take`]).
        let root = self
            .roots
            .iter()
            .filter(|r| e.path.starts_with(&r.real))
            .max_by_key(|r| r.real.components().count());
        let Some(root) = root else {
            // Beside a root that is a file ([`holder`]), or else above every
            // root, or a name for one not thought of: a look too many costs
            // less than a save not seen.
            if !self.over.iter().any(|d| e.path.starts_with(d)) {
                self.touched = None;
                self.relevant = true;
            }
            return;
        };
        let rel = e.path.strip_prefix(&root.real).unwrap_or(e.path);
        if !self.counts(e, rel, &root.ignore) {
            return;
        }
        self.relevant = true;
        if e.finished() && !e.is_dir() && self.finished.len() < MAX_TOLD {
            self.finished.insert(under(&root.path, rel));
        }
        if let Some(touched) = &mut self.touched {
            if !touched.contains(&root.path) {
                touched.insert(root.path.clone());
            }
        }
    }

    /// Whether an event is about something watched. One stream tells of
    /// everything below the root, so an entry counts only in a directory the
    /// last look went into, which are those inotify would watch: nothing
    /// under a skipped directory does, however deep. A directory made since
    /// then raised an event in the one that holds it, and the look for that
    /// event finds what is in it.
    fn counts(&self, e: &Event<'_>, rel: &Path, ignore: &Ignore) -> bool {
        if e.is_dir() && self.dirs.contains(e.path) {
            return true;
        }
        e.path.parent().is_some_and(|d| self.dirs.contains(d))
            && entry_counts(e.path, Some(rel), e.is_dir(), ignore)
    }
}

/// `rel` under `root`, or `root` itself when it is empty: `join` would end
/// the path of a file with a slash.
#[cfg(any(target_os = "macos", test))]
fn under(root: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() {
        return root.to_path_buf();
    }
    root.join(rel)
}

/// What a panic in [`Inbox::deliver`] leaves behind.
#[cfg(any(target_os = "macos", test))]
fn panicked<T>(_: PoisonError<T>) -> io::Error {
    io::Error::other("a bug in giong: taking an event panicked")
}

/// `dirs` without those inside another: a stream tells of all that is below
/// its directories.
#[cfg(any(target_os = "macos", test))]
fn outermost(mut dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    // In this order a directory comes before the ones inside it.
    dirs.sort();
    dirs.dedup_by(|inside, dir| inside.starts_with(dir));
    dirs
}

#[cfg(any(target_os = "macos", test))]
impl FsEvents {
    fn open(roots: &[PathBuf], start: StartStream) -> io::Result<FsEvents> {
        let (inbox, stream) = FsEvents::connect(roots, &start)?;
        Ok(FsEvents {
            start,
            inbox,
            stream,
            finished: HashSet::new(),
            writing: HashSet::new(),
            untold: HashSet::new(),
        })
    }

    /// The directories a stream has to be over for `roots` as they are now.
    fn wants(roots: &[PathBuf]) -> Vec<PathBuf> {
        let real = |r: &PathBuf| fs::canonicalize(holder(r)?).ok();
        outermost(roots.iter().filter_map(real).collect())
    }

    /// A new stream over `roots` and the inbox it delivers to.
    fn connect(
        roots: &[PathBuf],
        start: &StartStream,
    ) -> io::Result<(Arc<Inbox>, Box<dyn Any + Send>)> {
        let mut heard = Heard::default();
        for (i, root) in roots.iter().enumerate() {
            let found = holder(root).map(|d| Ok((d, fs::canonicalize(d)?)));
            let (dir, real) = match found {
                Some(Ok(found)) => found,
                // The project's own directory: nothing to tell of.
                Some(Err(e)) if i == 0 => return Err(e),
                None if i == 0 => return Err(io::ErrorKind::NotFound.into()),
                // Seen by the look every [`RESCAN`] once it is there.
                _ => continue,
            };
            let rel = root.strip_prefix(dir).unwrap_or(Path::new(""));
            heard.roots.push(Root {
                path: root.clone(),
                real: under(&real, rel),
                ignore: Ignore::default(),
            });
            heard.over.push(real);
        }
        heard.over = outermost(std::mem::take(&mut heard.over));
        let real = heard.over.clone();
        let inbox = Arc::new(Inbox {
            heard: Mutex::new(heard),
            arrived: Condvar::new(),
        });
        let stream = start(&real, inbox.clone())?;
        Ok((inbox, stream))
    }
}

#[cfg(any(target_os = "macos", test))]
impl Source for FsEvents {
    fn read(&mut self, wait: Duration) -> io::Result<bool> {
        let heard = self.inbox.heard.lock().map_err(panicked)?;
        let (mut heard, _) = self
            .inbox
            .arrived
            .wait_timeout_while(heard, wait, |h| !h.relevant)
            .map_err(panicked)?;
        self.writing.retain(|f| !heard.finished.contains(f));
        if heard.relevant {
            self.untold.clear();
        }
        Ok(std::mem::take(&mut heard.relevant))
    }

    fn touched(&mut self) -> Option<BTreeSet<PathBuf>> {
        let mut heard = self.inbox.heard.lock().ok()?;
        self.finished.extend(heard.finished.drain());
        heard.touched.replace(BTreeSet::new())
    }

    fn sync(
        &mut self,
        dirs: &BTreeSet<PathBuf>,
        ignores: Vec<(PathBuf, Ignore)>,
    ) -> Result<bool, String> {
        let stopped = |e: io::Error| format!("file events stopped ({e}): {}", polling_rate());
        let (over, lost) = {
            let heard = self.inbox.heard.lock().map_err(|e| stopped(panicked(e)))?;
            (heard.over.clone(), heard.root_changed)
        };
        let roots: Vec<PathBuf> = ignores.iter().map(|(root, _)| root.clone()).collect();
        let there = roots.first().is_some_and(|project| project.is_dir());
        if there && (lost || over != FsEvents::wants(&roots)) {
            // Other roots, or another directory at the path of one, of which
            // the old stream says nothing. (Its lock is let go of above:
            // dropping the old stream waits for a callback that wants it.)
            (self.inbox, self.stream) = FsEvents::connect(&roots, &self.start).map_err(&stopped)?;
        }
        let mut heard = self.inbox.heard.lock().map_err(|e| stopped(panicked(e)))?;
        for (path, ignore) in ignores {
            if let Some(root) = heard.roots.iter_mut().find(|r| r.path == path) {
                root.ignore = ignore;
            }
        }
        let real: HashSet<PathBuf> = dirs
            .iter()
            .filter_map(|d| {
                let inside = heard.roots.iter().filter(|r| d.starts_with(&r.path));
                match inside.max_by_key(|r| r.path.components().count()) {
                    Some(r) => Some(under(&r.real, d.strip_prefix(&r.path).ok()?)),
                    None => fs::canonicalize(d).ok(),
                }
            })
            .collect();
        let added = !real.is_subset(&heard.dirs);
        heard.dirs = real;
        Ok(added)
    }

    /// Handed on by a service of the system: 13 ms after the save on an M4.
    fn late(&self) -> bool {
        true
    }

    fn quiet(&self) -> Duration {
        if self.writing.is_empty() {
            SETTLE_FSEVENTS
        } else {
            SETTLE
        }
    }

    /// FSEvents tells of a file's content when the file is closed, not at
    /// each write: one that differs between two looks, and that no event said
    /// is complete, is still open, or was only touched. Either way it is
    /// given [`SETTLE`] and another look.
    fn still_written(&mut self, changed: &[PathBuf]) -> bool {
        let Ok(mut heard) = self.inbox.heard.lock() else {
            return false;
        };
        let before = std::mem::take(&mut self.finished);
        self.writing = changed
            .iter()
            .filter(|f| !heard.finished.remove(*f) && !before.contains(*f))
            .cloned()
            .collect();
        !self.writing.is_empty()
    }

    /// Not when the same files changed as the last time: a file held open (a
    /// long download, a log) grows from look to look, and its event comes
    /// when it is closed. A save of another file has one of its own.
    fn was_due(&mut self, changed: &[PathBuf]) -> bool {
        let due = changed.iter().any(|f| !self.untold.contains(f));
        self.untold = changed.iter().cloned().collect();
        due
    }
}

/// `.env` alone needs a restart; anything else a build.
pub fn classify(changed: &[PathBuf]) -> Option<Change> {
    if changed.is_empty() {
        return None;
    }
    let env_only = changed
        .iter()
        .all(|p| p.file_name().is_some_and(|n| n == ".env"));
    Some(if env_only { Change::Env } else { Change::Code })
}

/// Whether a change of the file at `path` can make cargo build dependencies,
/// not only the project's own code.
pub fn builds_dependencies(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        matches!(
            n,
            "Cargo.toml" | "Cargo.lock" | "config.toml" | "rust-toolchain" | "rust-toolchain.toml"
        )
    })
}

/// Whether a changed file at `path`, under `root`, can matter to a running
/// service only through its build: the code (`*.rs`), cargo's and the
/// tools' settings, documentation (`*.md` at the top of the project or
/// under `docs/`), and the tests, benchmarks,
/// examples and CI files no service reads. When such a change builds a
/// binary identical to the one that serves, `giong dev` keeps it serving.
/// Anything else (`.env`, a template, a static file, a migration read at
/// start-up) may be read by the service while it starts: it restarts.
pub fn build_only(root: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    let mut parts = rel.components();
    let first = parts.next().and_then(|c| c.as_os_str().to_str());
    let nested = parts.next().is_some();
    if nested
        && first.is_some_and(|d| {
            matches!(
                d,
                "tests" | "benches" | "examples" | ".github" | ".cargo" | ".claude" | ".cursor"
            )
        })
    {
        return true;
    }
    let Some(name) = rel.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.ends_with(".rs") {
        return true;
    }
    // Markdown at the top or under docs/ is documentation; elsewhere
    // (content/, templates/, static/) a service may read it at start-up.
    if name.ends_with(".md") {
        return !nested || first == Some("docs");
    }
    matches!(
        name,
        "Cargo.toml"
            | "Cargo.lock"
            | "rust-toolchain"
            | "rust-toolchain.toml"
            | "rustfmt.toml"
            | ".rustfmt.toml"
            | "clippy.toml"
            | ".clippy.toml"
            | "deny.toml"
            | ".dockerignore"
            | ".gitignore"
            | ".env.example"
            | ".mcp.json"
    ) || name.starts_with("Dockerfile")
        || name.starts_with("LICENSE")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsevents::flag;

    #[test]
    fn changes_are_seen_and_noise_is_not() {
        let d = std::env::temp_dir().join(format!("giong-cli-watch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("src")).unwrap();
        fs::create_dir_all(d.join("target/debug")).unwrap();
        fs::create_dir_all(d.join("nested-target")).unwrap();
        fs::write(d.join("nested-target/CACHEDIR.TAG"), "x").unwrap();
        fs::write(d.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(d.join(".env"), "A=1").unwrap();
        let a = Snapshot::take(std::slice::from_ref(&d));
        assert_eq!(a.files.len(), 2, "{:?}", a.files.keys());
        // Build output and editor files change nothing.
        fs::write(d.join("target/debug/app"), "bin").unwrap();
        fs::write(d.join("src/.main.rs.swp"), "swap").unwrap();
        fs::write(d.join("src/main.rs~"), "backup").unwrap();
        assert!(Snapshot::take(std::slice::from_ref(&d))
            .changed_since(&a)
            .is_empty());
        // A different length is a change even within one time tick.
        fs::write(d.join(".env"), "A=12").unwrap();
        let b = Snapshot::take(std::slice::from_ref(&d));
        let changed = b.changed_since(&a);
        assert_eq!(changed, [d.join(".env")]);
        assert_eq!(classify(&changed), Some(Change::Env));
        // New and removed files.
        fs::write(d.join("src/lib.rs"), "").unwrap();
        fs::remove_file(d.join("src/main.rs")).unwrap();
        let c = Snapshot::take(std::slice::from_ref(&d));
        let changed = c.changed_since(&b);
        assert_eq!(changed, [d.join("src/lib.rs"), d.join("src/main.rs")]);
        assert_eq!(classify(&changed), Some(Change::Code));
        assert_eq!(classify(&[]), None);
        fs::remove_dir_all(&d).unwrap();
    }

    /// #514: in a project from `giong new` (SQLite), the service writes
    /// `data/app.db-wal` and `data/app.db-shm` while it runs; `giong dev`
    /// took that for a change and restarted it, which wrote them again.
    #[test]
    fn a_running_services_database_and_gitignored_paths_are_not_changes() {
        let d = std::env::temp_dir().join(format!("giong-cli-watch-ignore-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("src")).unwrap();
        fs::create_dir_all(d.join("data")).unwrap();
        fs::create_dir_all(d.join("logs")).unwrap();
        // The template's .gitignore.
        fs::write(
            d.join(".gitignore"),
            "/target\n/.giong\n.env\n/data\n*.log\n",
        )
        .unwrap();
        fs::write(d.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(d.join(".env"), "A=1").unwrap();
        let a = Snapshot::take(std::slice::from_ref(&d));
        let mut seen: Vec<_> = a
            .files
            .keys()
            .map(|p| p.strip_prefix(&d).unwrap().to_path_buf())
            .collect();
        seen.sort();
        assert_eq!(
            seen,
            [
                PathBuf::from(".env"),
                ".gitignore".into(),
                "src/main.rs".into()
            ]
        );
        for f in [
            "data/app.db",
            "data/app.db-wal",
            "data/app.db-shm",
            "logs/today.log",
        ] {
            fs::write(d.join(f), "x").unwrap();
        }
        // SQLite files outside an ignored directory, in a project whose
        // .gitignore does not name them.
        fs::write(d.join("local.sqlite3"), "x").unwrap();
        fs::write(d.join("local.sqlite3-journal"), "x").unwrap();
        assert_eq!(
            Snapshot::take(std::slice::from_ref(&d)).changed_since(&a),
            Vec::<PathBuf>::new()
        );
        // .env still counts, though git ignores it.
        fs::write(d.join(".env"), "A=12").unwrap();
        assert_eq!(
            Snapshot::take(std::slice::from_ref(&d)).changed_since(&a),
            [d.join(".env")]
        );
        fs::remove_dir_all(&d).unwrap();
    }

    /// A git worktree kept inside the project is another checkout: a save in
    /// it builds nothing here. A submodule is part of the project, wherever
    /// the project itself is kept.
    #[test]
    fn a_worktree_inside_the_project_is_not_watched_and_a_submodule_is() {
        let d = std::env::temp_dir().join(format!("giong-cli-worktrees-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        for (dir, git) in [
            (".claude/worktrees/a", "/w/.git/worktrees/a"),
            ("relative", "../.git/worktrees/relative"),
            ("sub", "/home/me/worktrees/main/.git/modules/sub"),
        ] {
            fs::create_dir_all(d.join(dir).join("src")).unwrap();
            fs::write(d.join(dir).join(".git"), format!("gitdir: {git}\n")).unwrap();
            fs::write(d.join(dir).join("src/lib.rs"), "").unwrap();
        }
        let seen = Snapshot::take(std::slice::from_ref(&d));
        let has = |p: &str| seen.files.contains_key(&d.join(p));
        assert!(!has(".claude/worktrees/a/src/lib.rs"), "{seen:?}");
        assert!(!has("relative/src/lib.rs"), "{seen:?}");
        assert!(has("sub/src/lib.rs"), "{seen:?}");
        // The project itself may be such a checkout: it is watched.
        let inside = d.join("relative");
        let seen = Snapshot::take(std::slice::from_ref(&inside));
        assert!(seen.files.contains_key(&inside.join("src/lib.rs")));
        let _ = fs::remove_dir_all(&d);
    }

    /// While it builds, `giong dev` asks whether a file was saved: that does
    /// not take the change away from the next look, cargo's own `Cargo.lock`
    /// does not count, and nothing saved is no.
    #[test]
    fn a_save_during_a_build_is_noticed_and_still_told() {
        let d = std::env::temp_dir().join(format!("giong-cli-saved-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("src")).unwrap();
        fs::write(d.join("src/lib.rs"), "").unwrap();
        for new in [Watcher::new, Watcher::polling] {
            let mut w = new(vec![d.clone()]);
            let mode = w.mode();
            w.hurry(true);
            assert!(!w.saved_since(true), "{mode}");
            fs::write(d.join("Cargo.lock"), format!("# {mode}")).unwrap();
            assert!(!w.saved_since(true), "{mode}");
            fs::write(d.join("src/lib.rs"), format!("// saved, {mode}")).unwrap();
            assert!(w.saved_since(true), "{mode}");
            let told = w.look_now(&mut || {}).expect("a change");
            assert_eq!(
                told.files,
                [d.join("Cargo.lock"), d.join("src/lib.rs")],
                "{mode}"
            );
            assert!(!w.saved_since(true), "{mode}");

            // Told apart from a save beside it once a build wrote it.
            fs::write(d.join("Cargo.lock"), format!("# {mode} again")).unwrap();
            fs::write(d.join("src/lib.rs"), format!("// {mode} again")).unwrap();
            w.set_lock_seen(&Snapshot::take(&w.roots));
            let c = w.look_now(&mut || {}).expect("the save");
            assert_eq!(c.files, [d.join("src/lib.rs")]);
        }
        let _ = fs::remove_dir_all(&d);
    }

    /// Waits for the watcher's next change (10 s at most).
    fn next_change(w: &mut Watcher) -> Changes {
        let start = Instant::now();
        loop {
            if let Some(c) = w.next(POLL) {
                return c;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "no change seen ({})",
                w.mode()
            );
        }
    }

    /// Both ways of watching (events where the system has them, polling)
    /// see saves, new directories, several files saved at once, and
    /// removals, and nothing of what is skipped.
    #[test]
    fn the_watcher_sees_saves_and_skips_noise_with_events_and_polling() {
        for events in [true, false] {
            let d = std::env::temp_dir()
                .join(format!("giong-cli-watcher-{}-{events}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(d.join("src")).unwrap();
            fs::create_dir_all(d.join("data")).unwrap();
            fs::create_dir_all(d.join("target/debug")).unwrap();
            fs::write(d.join(".gitignore"), "/target\n/data\n").unwrap();
            fs::write(d.join("src/main.rs"), "fn main() {}").unwrap();
            fs::write(d.join(".env"), "A=1").unwrap();
            let mut w = if events {
                Watcher::new(vec![d.clone()])
            } else {
                Watcher::polling(vec![d.clone()])
            };
            if events
                && cfg!(any(target_os = "linux", target_os = "macos"))
                && std::env::var_os("GIONG_DEV_WATCH").is_none()
            {
                assert_eq!(w.mode(), "events", "{:?}", w.take_notes());
            }
            if !events {
                assert_eq!(w.mode(), "polling");
            }
            assert_eq!(w.seen().files.len(), 3);
            assert!(w.next(Duration::from_millis(20)).is_none());

            fs::write(d.join("src/main.rs"), "fn main() { }").unwrap();
            let c = next_change(&mut w);
            assert_eq!(c.files, [d.join("src/main.rs")]);
            assert_eq!(classify(&c.files), Some(Change::Code));

            // Noise: build output, a running service's database, an
            // editor's swap file. Nothing comes of it.
            fs::write(d.join("target/debug/app"), "bin").unwrap();
            fs::write(d.join("data/app.db-wal"), "x").unwrap();
            fs::write(d.join("local.sqlite3"), "x").unwrap();
            fs::write(d.join("src/.main.rs.swp"), "x").unwrap();
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(600) {
                let c = w.next(Duration::from_millis(100));
                assert!(c.is_none(), "{c:?}");
            }

            // A new directory, written to at once.
            fs::create_dir_all(d.join("src/api")).unwrap();
            fs::write(d.join("src/api/mod.rs"), "").unwrap();
            let c = next_change(&mut w);
            assert_eq!(c.files, [d.join("src/api/mod.rs")]);
            // ...and watched from then on.
            fs::write(d.join("src/api/mod.rs"), "pub fn f() {}").unwrap();
            assert_eq!(next_change(&mut w).files, [d.join("src/api/mod.rs")]);

            // Several files saved at once are one change.
            fs::write(d.join("src/a.rs"), "").unwrap();
            fs::write(d.join("src/b.rs"), "").unwrap();
            fs::write(d.join("src/main.rs"), "mod a; mod b; fn main() {}").unwrap();
            let mut files = next_change(&mut w).files;
            // Polling may have looked between two of the writes.
            if files.len() < 3 {
                files.extend(next_change(&mut w).files);
                files.sort();
            }
            assert_eq!(
                files,
                [
                    d.join("src/a.rs"),
                    d.join("src/b.rs"),
                    d.join("src/main.rs")
                ]
            );

            // An atomic save (written aside, renamed over), .env alone, a
            // removal.
            fs::write(d.join("src/.b.rs.tmp"), "// b").unwrap();
            fs::rename(d.join("src/.b.rs.tmp"), d.join("src/b.rs")).unwrap();
            assert_eq!(next_change(&mut w).files, [d.join("src/b.rs")]);
            fs::write(d.join(".env"), "A=12").unwrap();
            let c = next_change(&mut w);
            assert_eq!(classify(&c.files), Some(Change::Env));
            fs::remove_file(d.join("src/a.rs")).unwrap();
            assert_eq!(next_change(&mut w).files, [d.join("src/a.rs")]);
            fs::remove_dir_all(&d).unwrap();
        }
    }

    /// Added, removed and changed files, at the ends and in between.
    #[test]
    fn two_looks_differ_in_what_was_added_removed_or_changed() {
        let look = |files: &[(&str, u64)]| Snapshot {
            files: files
                .iter()
                .map(|&(p, len)| {
                    let modified = None;
                    (PathBuf::from(p), Stamp { modified, len })
                })
                .collect(),
            ..Snapshot::default()
        };
        let before = look(&[("a", 1), ("b", 1), ("d", 1), ("d/x", 1), ("y", 1), ("z", 1)]);
        let after = look(&[("b", 1), ("c", 1), ("d", 2), ("d/x", 1), ("d.x", 1)]);
        let want = ["a", "c", "d", "d.x", "y", "z"].map(PathBuf::from);
        assert_eq!(after.changed_since(&before), want);
        assert_eq!(before.changed_since(&after), want);
        assert!(after.changed_since(&after).is_empty());
        assert_eq!(look(&[]).changed_since(&look(&[("a", 1)])), want[..1]);
    }

    fn tree(tag: &str, files: &[&str]) -> PathBuf {
        let d = std::env::temp_dir().join(format!("giong-cli-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let d = resolved(&d);
        for file in files {
            fs::create_dir_all(d.join(file).parent().unwrap()).unwrap();
            fs::write(d.join(file), "").unwrap();
        }
        d
    }

    /// Every package the build reads is watched, each once: one inside the
    /// project is the project's already, unless its `.gitignore` leaves it
    /// out. Of a dependency, a package inside it that the build does not
    /// read is left out.
    #[test]
    fn a_package_is_a_root_only_when_no_other_root_has_it() {
        let d = tree(
            "roots",
            &[
                "app/Cargo.toml",
                "app/src/main.rs",
                "app/crates/core/Cargo.toml",
                "app/vendored/dep/Cargo.toml",
                "shared/Cargo.toml",
                "shared/src/lib.rs",
                "shared/inner/Cargo.toml",
                "shared/inner/src/lib.rs",
                "shared/unused/Cargo.toml",
                "shared/unused/src/lib.rs",
                "group/Cargo.toml",
                "group/one/Cargo.toml",
                "group/two/Cargo.toml",
                "own/Cargo.toml",
                "own/three/Cargo.toml",
            ],
        );
        fs::write(d.join("app/.gitignore"), "/vendored\n").unwrap();
        // Its workspace's Cargo.toml counts, also when a save has just broken it
        // (the group's is empty); a package that is a workspace has none above.
        fs::write(d.join("own/three/Cargo.toml"), "[workspace]\n").unwrap();
        let app = d.join("app");
        let packages: Vec<PathBuf> = [
            "shared/inner",
            "app",
            "app/crates/core",
            "app/vendored/dep",
            "shared",
            "group/one",
            "group/two",
            "own/three",
            // Not there yet: seen once it is made.
            "app/later",
            "later",
        ]
        .iter()
        .map(|p| d.join(p))
        .collect();
        let got = roots(&app, &packages);
        let want = [
            "app",
            "app/vendored/dep",
            "group/one",
            "group/Cargo.toml",
            "group/two",
            "later",
            "own/three",
            "shared",
            "shared/inner",
        ];
        assert_eq!(got, want.map(|p| d.join(p)));
        let snap = Snapshot::take(&got);
        let has = |p: &str| snap.files.contains_key(&d.join(p));
        assert!(has("shared/src/lib.rs") && has("shared/inner/src/lib.rs"));
        assert!(!has("shared/unused/src/lib.rs"));

        // Around the project there may be a package too, which it is part of.
        let core = d.join("app/crates/core");
        let got = roots(&core, [&app]);
        assert_eq!(got, [core.clone(), app.clone()]);
        assert_eq!(deepest(&got, &core.join("Cargo.toml")), Some(&core));
        assert_eq!(deepest(&got, &app.join("src/main.rs")), Some(&app));
        assert_eq!(deepest(&got, &d), None);
        fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_package_behind_a_link_is_watched_where_it_is() {
        let d = tree(
            "roots-link",
            &["app/Cargo.toml", "shared/Cargo.toml", "shared/src/lib.rs"],
        );
        std::os::unix::fs::symlink("../shared", d.join("app/shared")).unwrap();
        let got = roots(&d.join("app"), [&d.join("app/shared")]);
        assert_eq!(got, [d.join("app"), d.join("shared")]);
        fs::remove_dir_all(&d).unwrap();
    }

    /// Roots that come after the first build: what the build read is known,
    /// a file written since it began is a change, and from then on saves
    /// there are seen as in the project, also of a single file and in a
    /// directory that is made later.
    #[test]
    fn roots_added_later_are_watched_from_the_build_on() {
        for events in [true, false] {
            let d = tree(
                &format!("roots-later-{events}"),
                &["app/a.rs", "shared/old.rs", "ws/Cargo.toml", "ws/other.txt"],
            );
            let app = vec![d.join("app")];
            let mut w = if events {
                Watcher::new(app.clone())
            } else {
                Watcher::polling(app.clone())
            };
            let mode = w.mode();
            let roots = ["app", "shared", "ws/Cargo.toml", "later"].map(|p| d.join(p));
            let long_ago = SystemTime::now() - Duration::from_secs(3600);
            fs::File::options()
                .write(true)
                .open(d.join("shared/old.rs"))
                .and_then(|f| f.set_modified(long_ago))
                .unwrap();
            let began = SystemTime::now() - Duration::from_secs(1800);
            fs::File::options()
                .write(true)
                .open(d.join("ws/Cargo.toml"))
                .and_then(|f| f.set_modified(long_ago))
                .unwrap();
            fs::write(d.join("shared/new.rs"), "").unwrap();
            // Changed in the project and not told yet: still a change.
            fs::write(d.join("app/a.rs"), "// a").unwrap();
            assert!(w.set_roots(roots.to_vec(), began));
            assert_eq!(w.mode(), mode, "{:?}", w.take_notes());
            assert_eq!(w.roots(), roots);
            let c = w.look_now(&mut || {}).expect("the two changes");
            assert_eq!(c.files, [d.join("app/a.rs"), d.join("shared/new.rs")]);
            assert!(!w.set_roots(roots.to_vec(), began));

            for file in ["shared/old.rs", "ws/Cargo.toml", "app/a.rs"] {
                fs::write(d.join(file), "// saved").unwrap();
                assert_eq!(next_change(&mut w).files, [d.join(file)]);
            }
            // Beside the one file, in a directory that is not watched.
            fs::write(d.join("ws/other.txt"), "x").unwrap();
            assert!(w.look_now(&mut || {}).is_none());
            fs::create_dir_all(d.join("later")).unwrap();
            fs::write(d.join("later/lib.rs"), "").unwrap();
            assert_eq!(next_change(&mut w).files, [d.join("later/lib.rs")]);

            // Without a root its files are not there, and nothing changed.
            assert!(!w.set_roots(app, began));
            assert!(w.look_now(&mut || {}).is_none());
            fs::remove_dir_all(&d).unwrap();
        }
    }

    #[test]
    fn a_path_is_shown_as_seen_from_the_project() {
        let show = |dir: &str, path: &str| relative(Path::new(dir), Path::new(path));
        let up = |p: &str| PathBuf::from(p).display().to_string();
        if cfg!(unix) {
            assert_eq!(show("/w/app", "/w/app/src/main.rs"), "src/main.rs");
            assert_eq!(
                show("/w/app", "/w/shared/src/lib.rs"),
                "../shared/src/lib.rs"
            );
            assert_eq!(show("/w/a/b", "/w/x"), "../../x");
            assert_eq!(show("/w/app", "/srv/x.rs"), "/srv/x.rs");
        } else {
            assert_eq!(show(r"C:\w\app", r"C:\w\x\a.rs"), up(r"..\x\a.rs"));
            assert_eq!(show(r"C:\w\app", r"D:\x\a.rs"), up(r"D:\x\a.rs"));
        }
    }

    /// `look_now` sees a save at once, without an event read or the next
    /// poll (`giong dev wait` asks for it), and nothing when nothing changed.
    #[test]
    fn a_look_now_sees_a_save_without_waiting() {
        for events in [true, false] {
            let d = std::env::temp_dir()
                .join(format!("giong-cli-look-{}-{events}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(d.join("src")).unwrap();
            fs::write(d.join("src/main.rs"), "fn main() {}").unwrap();
            let mut w = if events {
                Watcher::new(vec![d.clone()])
            } else {
                Watcher::polling(vec![d.clone()])
            };
            let mut told = 0;
            assert!(w.look_now(&mut || told += 1).is_none());
            assert_eq!(told, 0);
            fs::write(d.join("src/main.rs"), "fn main() { }").unwrap();
            let c = w.look_now(&mut || told += 1).expect("the save");
            assert_eq!(c.files, [d.join("src/main.rs")]);
            assert_eq!(told, 1);
            assert!(w.look_now(&mut || told += 1).is_none());
            fs::remove_dir_all(&d).unwrap();
        }
    }

    /// A wait for a change ends as soon as `interrupt` says so, with
    /// nothing, both ways of watching (`giong dev wait` asking).
    #[test]
    fn a_wait_for_a_change_can_be_interrupted() {
        for events in [true, false] {
            let d = std::env::temp_dir().join(format!(
                "giong-cli-interrupt-{}-{events}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("a.rs"), "").unwrap();
            let mut w = if events {
                Watcher::new(vec![d.clone()])
            } else {
                Watcher::polling(vec![d.clone()])
            };
            let start = Instant::now();
            let mut asked = 0;
            // A look that finds nothing ends a wait too: macOS can still
            // tell of a.rs, written just before the watching began.
            while asked < 3 {
                let c = w.next_until(Duration::from_secs(30), &mut || {}, &mut || {
                    asked += 1;
                    asked == 3
                });
                assert!(c.is_none());
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "{:?}",
                    start.elapsed()
                );
            }
            assert_eq!(asked, 3);
            fs::remove_dir_all(&d).unwrap();
        }
    }

    /// A change is told the moment it is seen, before the watcher waits
    /// for the files to settle: `giong dev status` says `building` from
    /// then on, not after a file still being written settles.
    #[test]
    fn a_change_is_told_before_the_files_settle() {
        for events in [true, false] {
            let d = std::env::temp_dir()
                .join(format!("giong-cli-seen-{}-{events}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(d.join("src")).unwrap();
            fs::write(d.join("src/main.rs"), "fn main() {}").unwrap();
            let mut w = if events {
                Watcher::new(vec![d.clone()])
            } else {
                Watcher::polling(vec![d.clone()])
            };
            // A file written for 1 s, held open: the watcher waits for it.
            let path = d.join("notes.md");
            let writer = std::thread::spawn(move || {
                use std::io::Write;
                let mut f = fs::File::create(&path).unwrap();
                for _ in 0..20 {
                    f.write_all(b"line\n").unwrap();
                    f.flush().unwrap();
                    // NTFS shows a file's new size and time to a stat only
                    // once its handle closes: there it is written in steps
                    // that each close.
                    #[cfg(windows)]
                    {
                        drop(f);
                        f = fs::OpenOptions::new().append(true).open(&path).unwrap();
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
            let start = Instant::now();
            let mut told = None;
            let changes = loop {
                if let Some(c) = w.next_with(POLL, &mut || {
                    told.get_or_insert_with(Instant::now);
                }) {
                    break c;
                }
                assert!(start.elapsed() < Duration::from_secs(10), "no change seen");
            };
            let returned = Instant::now();
            writer.join().unwrap();
            assert_eq!(changes.files, [d.join("notes.md")]);
            let told = told.expect("the change was not told before it settled");
            // Told before the wait for the files to settle, not after it:
            // that wait is at least SETTLE_CLOSED long, whatever the
            // machine's load does to the writer's sleeps and to the polls.
            // (No bound on how soon after the first write it is told: a
            // loaded Windows runner took 865 ms for a 250 ms poll.)
            assert!(
                returned.duration_since(told) >= SETTLE_CLOSED,
                "told {:?} after the writing began, only {:?} before the end ({})",
                told.duration_since(start),
                returned.duration_since(told),
                w.mode()
            );
            let _ = fs::remove_dir_all(&d);
        }
    }

    /// In a hurry a change is told after a short quiet time, which is there
    /// all the same: an editor saves more than one file. `.env` alone, which
    /// no build that a later save gives up follows, waits as it always did.
    #[test]
    fn a_hurry_is_short_and_not_for_env_alone() {
        for events in [true, false] {
            let d = std::env::temp_dir()
                .join(format!("giong-cli-hurry-{}-{events}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            let mut w = if events {
                Watcher::new(vec![d.clone()])
            } else {
                Watcher::polling(vec![d.clone()])
            };
            w.hurry(true);
            let usual = if w.mode() == "polling" {
                SETTLE
            } else if cfg!(target_os = "macos") {
                SETTLE_FSEVENTS
            } else {
                SETTLE_CLOSED
            };
            let mut n = 0;
            let mut waited = |w: &mut Watcher, name: &str| {
                n += 1;
                fs::write(d.join(name), format!("{n:0n$}")).unwrap();
                let start = Instant::now();
                let mut told = None;
                while w
                    .next_with(POLL, &mut || {
                        told.get_or_insert_with(Instant::now);
                    })
                    .is_none()
                {
                    assert!(start.elapsed() < Duration::from_secs(10), "no change seen");
                }
                told.expect("the change was not told").elapsed()
            };
            assert!(waited(&mut w, ".env") >= usual, "{}", w.mode());
            // The machine's load only makes a wait longer: one of many shows
            // the time asked for.
            let hurried = (0..50).any(|_| {
                let t = waited(&mut w, "main.rs");
                assert!(t >= Duration::from_millis(10), "{t:?} ({})", w.mode());
                t < usual
            });
            assert!(hurried, "never in a hurry ({})", w.mode());
            let _ = fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn the_pause_between_two_looks_follows_what_a_look_takes() {
        let ms = |ms| Duration::from_millis(ms);
        // A small project: the shortest pause, five looks for one before.
        assert_eq!(pause_after(Duration::from_micros(300)), POLL_MIN);
        assert_eq!(pause_after(Duration::from_micros(2_500)), ms(50));
        // Between the two ends, a look takes a 21st of the time.
        assert_eq!(pause_after(ms(5)), ms(100));
        assert_eq!(pause_after(Duration::from_micros(12_500)), POLL);
        // A large project, or a machine held up: what it was before.
        assert_eq!(pause_after(ms(80)), POLL);
        assert_eq!(pause_after(Duration::from_secs(5)), POLL);
        // With events, a look at everything is only a precaution.
        assert_eq!(rescan_after(ms(2)), RESCAN);
        assert_eq!(rescan_after(ms(30)), ms(3_000));
        assert_eq!(rescan_after(ms(400)), RESCAN_MAX);
    }

    /// Without events a look is made when it is due, and none before, however
    /// often a change is asked for.
    #[test]
    fn a_poll_looks_when_it_is_due() {
        let d = project("poll-due", &[("src/main.rs", "fn main() {}")]);
        let mut w = Watcher::polling(vec![d.clone()]);
        assert!(w.look_took > Duration::ZERO);
        w.looked_at = Instant::now() + Duration::from_secs(3600);
        let looks = w.looks;
        for _ in 0..5 {
            assert!(w.next(Duration::ZERO).is_none());
        }
        assert_eq!(w.looks, looks, "looked before it was due");
        w.looked_at = Instant::now() - POLL;
        assert!(w.next(Duration::ZERO).is_none());
        assert_eq!(w.looks, looks + 1);
        fs::remove_dir_all(&d).unwrap();
    }

    /// A project of `files` in a new directory.
    fn project(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let d = std::env::temp_dir().join(format!("giong-cli-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        for (path, text) in files {
            let path = d.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        d
    }

    /// A watcher with the events of FSEvents, which the test gives in place
    /// of the system: what macOS runs, but the stream itself.
    struct Fed {
        w: Watcher,
        real: PathBuf,
        /// An inbox for each stream started.
        streams: Arc<Mutex<Vec<Arc<Inbox>>>>,
        /// The directories of the last stream.
        over: Arc<Mutex<Vec<PathBuf>>>,
    }

    const CREATED: u32 = 0x100;
    const FILE: u32 = flag::ITEM_IS_FILE;
    const DIR: u32 = flag::ITEM_IS_DIR;
    const SAVED: u32 = flag::ITEM_MODIFIED | FILE;

    impl Fed {
        fn new(root: &Path) -> Fed {
            Fed::within(root, root)
        }

        /// Of the project at `root`, with events named from `dir`, which
        /// holds it.
        fn within(dir: &Path, root: &Path) -> Fed {
            let streams = Arc::new(Mutex::new(Vec::new()));
            let over = Arc::new(Mutex::new(Vec::new()));
            let mut w = Watcher::polling(vec![root.to_path_buf()]);
            w.start_events(|roots| {
                let (streams, over) = (streams.clone(), over.clone());
                let start: StartStream = Box::new(move |dirs, inbox| {
                    streams.lock().unwrap().push(inbox);
                    *over.lock().unwrap() = dirs.to_vec();
                    Ok(Box::new(()))
                });
                Ok(Some(Box::new(FsEvents::open(roots, start).unwrap())))
            });
            assert_eq!(w.mode(), "events");
            Fed {
                w,
                real: fs::canonicalize(dir).unwrap(),
                streams,
                over,
            }
        }

        fn inbox(&self) -> Arc<Inbox> {
            self.streams.lock().unwrap().last().unwrap().clone()
        }

        /// Gives an event about `path`, under the directory.
        fn tell(&self, path: &str, flags: u32) {
            let path = self.real.join(path);
            let event = Event { path: &path, flags };
            self.inbox().deliver(&mut std::iter::once(event));
        }

        fn source(&mut self) -> &mut dyn Source {
            &mut *self.w.events.as_mut().unwrap().source
        }

        /// Whether the events since the last call ask for a look.
        fn asks(&mut self) -> bool {
            self.source().read(Duration::ZERO).unwrap()
        }

        /// The change a look finds [`RESCAN`] after the last one.
        fn rescan(&mut self) -> Option<Changes> {
            self.w.events.as_mut().unwrap().last_scan = Instant::now() - RESCAN_MAX;
            self.w.next(Duration::ZERO)
        }
    }

    /// One stream tells of everything below the root. What cargo writes
    /// under target, and all else that is skipped, asks for no look at the
    /// files; what is watched does.
    #[test]
    fn fsevents_of_skipped_files_ask_for_no_look() {
        let d = project(
            "fsevents-skip",
            &[
                (".gitignore", "/target\n/data\n*.log\n"),
                ("src/main.rs", "fn main() {}"),
                ("target/debug/deps/a.o", ""),
                ("out/CACHEDIR.TAG", ""),
                ("out/debug/a.o", ""),
                ("agent/.git", "gitdir: /w/.git/worktrees/agent\n"),
                ("agent/src/main.rs", ""),
                (".git/index", ""),
                ("data/app.db", ""),
            ],
        );
        let mut fed = Fed::new(&d);
        fed.asks();
        for i in 0..5_000 {
            fed.tell(&format!("target/debug/deps/{i}.o"), CREATED | SAVED);
        }
        for (path, flags) in [
            ("target", CREATED | DIR),
            ("target/debug", CREATED | DIR),
            ("target/debug", flag::MUST_SCAN_SUBDIRS),
            ("out", DIR),
            ("out/debug/a.o", SAVED),
            ("agent", DIR),
            ("agent/src/main.rs", SAVED),
            (".git/index.lock", CREATED | SAVED),
            (".giong/dev.json", SAVED),
            ("node_modules/x/index.js", CREATED | SAVED),
            ("data/app.db-wal", SAVED),
            ("src/today.log", CREATED | SAVED),
            ("src/.main.rs.swp", CREATED | SAVED),
            ("src/main.rs~", CREATED | flag::ITEM_RENAMED | FILE),
            ("local.sqlite3-journal", CREATED | SAVED),
        ] {
            fed.tell(path, flags);
            assert!(!fed.asks(), "{path} {flags:#x}");
        }
        for (path, flags) in [
            ("src/main.rs", SAVED),
            ("src/new.rs", CREATED | FILE),
            ("src/main.rs", flag::ITEM_REMOVED | FILE),
            (".env", SAVED),
            (".gitignore", SAVED),
            ("src/api", CREATED | DIR),
            ("src", flag::ITEM_RENAMED | DIR),
            ("src", flag::MUST_SCAN_SUBDIRS),
            ("", DIR),
            // Lost events: whatever path they name.
            ("target", flag::MUST_SCAN_SUBDIRS | flag::USER_DROPPED),
            ("target", flag::KERNEL_DROPPED),
            ("", flag::ROOT_CHANGED),
        ] {
            fed.tell(path, flags);
            assert!(fed.asks(), "{path} {flags:#x}");
            assert!(!fed.asks(), "{path} {flags:#x} asked twice");
        }
        // Events joined above the root, or a name for it not thought of.
        let above = Event {
            path: Path::new("/"),
            flags: flag::MUST_SCAN_SUBDIRS,
        };
        fed.inbox().deliver(&mut std::iter::once(above));
        assert!(fed.asks());
        fs::remove_dir_all(&d).unwrap();
    }

    /// A save told by an event comes back as a change, a new directory is
    /// watched from the look that found it, and .gitignore's new rules hold
    /// from the look after its save.
    #[test]
    fn a_save_told_by_fsevents_is_a_change() {
        let d = project("fsevents-save", &[("src/main.rs", "fn main() {}")]);
        let mut fed = Fed::new(&d);
        fs::write(d.join("src/main.rs"), "fn main() { }").unwrap();
        fed.tell("src/main.rs", SAVED);
        let c = fed.w.next(POLL).expect("the save");
        assert_eq!(c.files, [d.join("src/main.rs")]);
        assert_eq!(fed.w.mode(), "events");

        // Before the look that finds it, a new directory's own event asks;
        // after it, the events of its files do.
        fed.tell("src/api/mod.rs", CREATED | SAVED);
        assert!(!fed.asks());
        fs::create_dir_all(d.join("src/api")).unwrap();
        fs::write(d.join("src/api/mod.rs"), "").unwrap();
        fed.tell("src/api", CREATED | DIR);
        let c = fed.w.next(POLL).expect("the new directory");
        assert_eq!(c.files, [d.join("src/api/mod.rs")]);
        fed.tell("src/api/mod.rs", SAVED);
        assert!(fed.asks());

        fs::write(d.join(".gitignore"), "/src/api\n").unwrap();
        fed.tell(".gitignore", CREATED | SAVED);
        assert!(fed.w.next(POLL).is_some());
        fed.tell("src/api/mod.rs", SAVED);
        assert!(!fed.asks());
        fs::remove_dir_all(&d).unwrap();
    }

    /// The event of a save comes some milliseconds after it: at the end of a
    /// build, whose result would be served, the files are asked.
    #[test]
    fn a_save_that_no_event_told_yet_is_noticed_when_asked_for_now() {
        let d = project("fsevents-late", &[("src/main.rs", "fn main() {}")]);
        let mut fed = Fed::new(&d);
        fs::write(d.join("src/main.rs"), "fn main() { }").unwrap();
        assert!(!fed.w.saved_since(false));
        assert!(fed.w.saved_since(true));
        fed.tell("src/main.rs", SAVED);
        assert!(fed.w.saved_since(false));
        let c = fed.w.look_now(&mut || {}).expect("the save");
        assert_eq!(c.files, [d.join("src/main.rs")]);
        assert!(!fed.w.saved_since(true));
        assert_eq!(fed.w.mode(), "events");
        fs::remove_dir_all(&d).unwrap();
    }

    /// FSEvents names files by their real paths, and the change is told by
    /// the path the project was given with.
    #[cfg(unix)]
    #[test]
    fn a_project_behind_a_link_is_matched_by_its_real_path() {
        let d = project("fsevents-link", &[("real/src/main.rs", "fn main() {}")]);
        std::os::unix::fs::symlink(d.join("real"), d.join("link")).unwrap();
        let mut fed = Fed::new(&d.join("link/"));
        assert!(fed.real.ends_with("real"), "{:?}", fed.real);
        fed.tell("target/debug/app", CREATED | SAVED);
        assert!(!fed.asks());
        fs::write(d.join("real/src/main.rs"), "fn main() { }").unwrap();
        fed.tell("src/main.rs", SAVED);
        let c = fed.w.next(POLL).expect("the save");
        assert_eq!(c.files, [d.join("link/src/main.rs")]);
        fs::remove_dir_all(&d).unwrap();
    }

    /// With FSEvents a file whose content no event said is complete is given
    /// longer to settle, until one does.
    #[test]
    fn a_file_no_event_called_complete_is_given_longer() {
        let d = project("fsevents-open", &[("a.rs", ""), ("b.rs", "")]);
        let mut fed = Fed::new(&d);
        let (a, b) = (d.join("a.rs"), d.join("b.rs"));
        assert_eq!(fed.source().quiet(), SETTLE_FSEVENTS);
        // Both saved and told: settled after the short time.
        fed.tell("a.rs", SAVED);
        fed.tell("b.rs", flag::ITEM_RENAMED | FILE);
        assert!(!fed.source().still_written(&[a.clone(), b.clone()]));
        assert_eq!(fed.source().quiet(), SETTLE_FSEVENTS);
        // What was said before the last look is not said of a later change.
        fed.tell("b.rs", CREATED | FILE);
        assert!(fed.source().still_written(&[a.clone(), b.clone()]));
        assert_eq!(fed.source().quiet(), SETTLE);
        fed.tell("a.rs", SAVED);
        assert!(fed.asks());
        assert_eq!(fed.source().quiet(), SETTLE, "b.rs is still open");
        fed.tell("b.rs", SAVED);
        assert!(fed.asks());
        assert_eq!(fed.source().quiet(), SETTLE_FSEVENTS);
        assert!(!fed.source().still_written(&[a.clone(), b.clone()]));
        assert!(!fed.source().still_written(&[]));
        // Said during a look that had passed the file: the next look finds it.
        fed.source().touched();
        fed.tell("a.rs", SAVED);
        assert!(!fed.source().still_written(&[]));
        fed.source().touched();
        assert!(!fed.source().still_written(std::slice::from_ref(&a)));
        // That look saw what was said before it, so it is not said of a change
        // after it.
        fed.tell("b.rs", SAVED);
        fed.source().touched();
        assert!(!fed.source().still_written(&[]));
        fed.source().touched();
        assert!(fed.source().still_written(&[b]));
        fs::remove_dir_all(&d).unwrap();
    }

    /// The files are looked at again for as long as one is still being
    /// written, and what each look found is in the change.
    #[test]
    fn a_change_waits_for_a_file_still_being_written() {
        struct Growing {
            file: PathBuf,
            writes: u32,
        }
        impl Source for Growing {
            fn read(&mut self, _: Duration) -> io::Result<bool> {
                Ok(true)
            }
            fn sync(
                &mut self,
                _: &BTreeSet<PathBuf>,
                _: Vec<(PathBuf, Ignore)>,
            ) -> Result<bool, String> {
                Ok(false)
            }
            fn touched(&mut self) -> Option<BTreeSet<PathBuf>> {
                None
            }
            fn quiet(&self) -> Duration {
                Duration::ZERO
            }
            fn was_due(&mut self, _: &[PathBuf]) -> bool {
                true
            }
            // The file grows after each of the first looks.
            fn still_written(&mut self, _: &[PathBuf]) -> bool {
                if self.writes == 0 {
                    return false;
                }
                self.writes -= 1;
                fs::write(&self.file, "x".repeat(10 - self.writes as usize)).unwrap();
                true
            }
        }
        let d = project("growing", &[("a.txt", "")]);
        let mut w = Watcher::polling(vec![d.clone()]);
        let file = d.join("a.txt");
        w.start_events(|_| {
            Ok(Some(Box::new(Growing {
                file: file.clone(),
                writes: 4,
            })))
        });
        fs::write(&file, "x").unwrap();
        fs::write(d.join("b.txt"), "x").unwrap();
        let looks = w.looks;
        let c = w.next(POLL).expect("a change");
        assert_eq!(c.files, [file.clone(), d.join("b.txt")]);
        assert_eq!(w.looks - looks, 5);
        // The last write was seen: nothing is left to tell.
        assert!(w.next(POLL).is_none());
        fs::remove_dir_all(&d).unwrap();
    }

    /// A directory made in one that is not watched yet raises no event: the
    /// look that finds it is not the last one, or the files written in it
    /// later would wait for the look every [`RESCAN`].
    #[test]
    fn every_directory_a_look_finds_is_watched() {
        struct Nesting {
            watched: Arc<Mutex<BTreeSet<PathBuf>>>,
            next: Vec<PathBuf>,
        }
        impl Source for Nesting {
            fn read(&mut self, _: Duration) -> io::Result<bool> {
                Ok(false)
            }
            fn sync(
                &mut self,
                dirs: &BTreeSet<PathBuf>,
                _: Vec<(PathBuf, Ignore)>,
            ) -> Result<bool, String> {
                // Another program makes the next one before these are watched.
                if let Some(dir) = self.next.pop() {
                    fs::create_dir(dir).unwrap();
                }
                let before = std::mem::replace(&mut *self.watched.lock().unwrap(), dirs.clone());
                Ok(!dirs.is_subset(&before))
            }
            fn touched(&mut self) -> Option<BTreeSet<PathBuf>> {
                None
            }
            fn quiet(&self) -> Duration {
                Duration::ZERO
            }
            fn still_written(&mut self, _: &[PathBuf]) -> bool {
                false
            }
            fn was_due(&mut self, _: &[PathBuf]) -> bool {
                true
            }
        }
        let d = project("nesting", &[("src/main.rs", "fn main() {}")]);
        let mut w = Watcher::polling(vec![d.clone()]);
        let watched = Arc::new(Mutex::new(BTreeSet::new()));
        w.start_events(|_| {
            Ok(Some(Box::new(Nesting {
                watched: watched.clone(),
                next: vec![d.join("src/a/b/c"), d.join("src/a/b"), d.join("src/a")],
            })))
        });
        assert!(d.join("src/a/b/c").is_dir());
        assert_eq!(*watched.lock().unwrap(), w.seen().dirs);
        fs::remove_dir_all(&d).unwrap();
    }

    /// Where events do not come, each save would wait for the look every
    /// [`RESCAN`]: after two of them the files are polled, and a note says
    /// so. One event in between is enough to go on.
    #[test]
    fn events_that_do_not_come_are_given_up() {
        let d = project("fsevents-silent", &[("a.rs", "")]);
        let mut fed = Fed::new(&d);
        let save = |text: &str| fs::write(d.join("a.rs"), text).unwrap();
        save("1");
        assert!(fed.rescan().is_some());
        save("22");
        fed.tell("a.rs", SAVED);
        assert!(fed.w.next(POLL).is_some());
        save("333");
        assert!(fed.rescan().is_some());
        assert_eq!(fed.w.mode(), "events", "{:?}", fed.w.take_notes());
        // A look that was asked for can come before the event does.
        save("4444");
        assert!(fed.w.look_now(&mut || {}).is_some());
        assert_eq!(fed.w.mode(), "events", "{:?}", fed.w.take_notes());
        fs::write(d.join("b.rs"), "1").unwrap();
        assert!(fed.rescan().is_some());
        assert_eq!(fed.w.mode(), "polling");
        assert_eq!(
            fed.w.take_notes(),
            ["the last 2 changes raised no file event: looking at the files every 50 to 250 ms"]
        );
        save("666666");
        assert_eq!(next_change(&mut fed.w).files, [d.join("a.rs")]);
        fs::remove_dir_all(&d).unwrap();
    }

    /// FSEvents tells of a file's content once it is closed. A long download
    /// or a log held open grows from look to look without an event, and that
    /// is no reason to give the events up.
    #[test]
    fn a_file_held_open_does_not_end_the_events() {
        let d = project("fsevents-held", &[("a.rs", "")]);
        let mut fed = Fed::new(&d);
        fs::write(d.join("video.mp4"), "").unwrap();
        fed.tell("video.mp4", CREATED | FILE);
        assert!(fed.w.next(POLL).is_some());
        for written in 1..5 {
            fs::write(d.join("video.mp4"), "x".repeat(written)).unwrap();
            assert!(fed.rescan().is_some());
            assert_eq!(fed.w.mode(), "events", "{:?}", fed.w.take_notes());
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// A panic while an event is taken, on the system's thread, ends the
    /// events and not the watching.
    #[test]
    fn a_panic_on_the_events_thread_falls_back_to_polling() {
        let d = project("fsevents-panic", &[("a.rs", "")]);
        let mut fed = Fed::new(&d);
        let inbox = fed.inbox();
        std::thread::spawn(move || {
            let mut events = std::iter::from_fn(|| panic!("a panic this test asks for"));
            inbox.deliver(&mut events);
        })
        .join()
        .unwrap_err();
        // The events after it are let go.
        fed.tell("a.rs", SAVED);
        fs::write(d.join("a.rs"), "// saved").unwrap();
        assert_eq!(next_change(&mut fed.w).files, [d.join("a.rs")]);
        assert_eq!(fed.w.mode(), "polling");
        let notes = fed.w.take_notes();
        assert!(notes[0].starts_with("file events stopped"), "{notes:?}");
        fs::remove_dir_all(&d).unwrap();
    }

    /// A stream says nothing of a directory put where its own was: a new one
    /// is started once there is one.
    #[test]
    fn a_root_put_back_gets_a_new_stream() {
        let d = project("fsevents-root", &[("src/a.rs", "")]);
        let mut fed = Fed::new(&d);
        fs::rename(&d, d.with_extension("old")).unwrap();
        fed.tell("", flag::ROOT_CHANGED);
        assert!(fed.w.next(POLL).is_some(), "every file is gone");
        assert_eq!(fed.streams.lock().unwrap().len(), 1);
        fs::create_dir_all(d.join("src")).unwrap();
        fs::write(d.join("src/a.rs"), "// new").unwrap();
        assert!(fed.rescan().is_some());
        assert_eq!(fed.streams.lock().unwrap().len(), 2);
        assert_eq!(fed.w.mode(), "events", "{:?}", fed.w.take_notes());
        fed.tell("src/a.rs", SAVED);
        assert!(fed.asks());
        fs::remove_dir_all(&d).unwrap();
        fs::remove_dir_all(d.with_extension("old")).unwrap();
    }

    /// A project with a package beside it, one inside it, and the workspace's
    /// `Cargo.toml`, a file: one stream over the outermost directories, each
    /// event by the rules of the root that has the file, and what lies beside
    /// a root that is a file asks for no look.
    #[test]
    fn fsevents_of_several_roots_go_to_the_one_that_looks() {
        let d = project(
            "fsevents-roots",
            &[
                ("app/.gitignore", "vendor/\n"),
                ("app/src/main.rs", ""),
                ("app/vendor/lib/src/lib.rs", ""),
                ("app/vendor/lib/.gitignore", "made/\n"),
                ("app/vendor/other/src/lib.rs", ""),
                ("shared/src/lib.rs", ""),
                ("ws/Cargo.toml", ""),
                ("ws/other/src/lib.rs", ""),
            ],
        );
        let roots = ["app", "app/vendor/lib", "shared", "ws/Cargo.toml"].map(|p| d.join(p));
        let mut fed = Fed::within(&d, &roots[0]);
        assert!(!fed.w.set_roots(roots.to_vec(), SystemTime::now()));
        let over = ["app", "shared", "ws"].map(|p| fed.real.join(p));
        assert_eq!(*fed.over.lock().unwrap(), over);
        fed.source().touched();
        for (path, root) in [
            ("app/src/main.rs", Some("app")),
            ("app/vendor/lib/src/lib.rs", Some("app/vendor/lib")),
            ("app/vendor/lib/made/x.rs", None),
            ("app/vendor/other/src/lib.rs", None),
            ("shared/src/lib.rs", Some("shared")),
            ("ws/Cargo.toml", Some("ws/Cargo.toml")),
            ("ws/other.txt", None),
            ("ws/other/src/lib.rs", None),
        ] {
            fed.tell(path, SAVED);
            assert_eq!(fed.asks(), root.is_some(), "{path}");
            let touched = fed.source().touched().expect("only some of the roots");
            let expected: BTreeSet<PathBuf> = root.iter().map(|r| d.join(r)).collect();
            assert_eq!(touched, expected, "{path}");
        }
        // The look at `app` alone leaves the package inside it be: its files
        // would be told as gone, and a save there not be seen any more.
        for file in [
            "shared/src/lib.rs",
            "ws/Cargo.toml",
            "app/src/main.rs",
            "app/vendor/lib/src/lib.rs",
        ] {
            fs::write(d.join(file), "// saved").unwrap();
            fed.tell(file, SAVED);
            let c = fed.w.next(POLL).expect("a save under one of the roots");
            assert_eq!(c.files, [d.join(file)]);
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// A stream cannot be given more directories: other roots get a new one,
    /// and so does a root that was not there when the stream began.
    #[test]
    fn other_roots_get_a_new_stream() {
        let d = project(
            "fsevents-more",
            &[("app/src/main.rs", ""), ("shared/lib.rs", "")],
        );
        let mut fed = Fed::within(&d, &d.join("app"));
        assert_eq!(*fed.over.lock().unwrap(), [fed.real.join("app")]);
        let roots = ["app", "shared", "gen/api"].map(|p| d.join(p));
        assert!(!fed.w.set_roots(roots.to_vec(), SystemTime::now()));
        let over = ["app", "shared"].map(|p| fed.real.join(p));
        assert_eq!(*fed.over.lock().unwrap(), over);
        assert_eq!(fed.streams.lock().unwrap().len(), 2);
        fed.tell("shared/lib.rs", SAVED);
        assert!(fed.asks());

        fs::create_dir_all(d.join("gen/api")).unwrap();
        fs::write(d.join("gen/api/lib.rs"), "").unwrap();
        assert!(fed.rescan().is_some());
        let over = ["app", "gen/api", "shared"].map(|p| fed.real.join(p));
        assert_eq!(*fed.over.lock().unwrap(), over);
        fed.asks();
        fed.tell("gen/api/lib.rs", SAVED);
        assert!(fed.asks());
        assert_eq!(fed.w.mode(), "events", "{:?}", fed.w.take_notes());

        // The same roots at the next looks: the same stream.
        let streams = fed.streams.lock().unwrap().len();
        fed.rescan();
        assert_eq!(fed.streams.lock().unwrap().len(), streams);
        fs::remove_dir_all(&d).unwrap();
    }

    /// Where no stream can be had the files are polled, and a note says why.
    #[test]
    fn a_stream_that_does_not_start_leaves_polling() {
        let d = project("fsevents-none", &[("a.rs", "")]);
        let mut w = Watcher::polling(vec![d.clone()]);
        w.start_events(|_| Err("no file events (a test)".into()));
        assert_eq!(w.mode(), "polling");
        assert_eq!(w.take_notes(), ["no file events (a test)"]);
        fs::write(d.join("a.rs"), "// saved").unwrap();
        assert_eq!(next_change(&mut w).files, [d.join("a.rs")]);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn only_files_no_service_reads_are_build_only() {
        let root = Path::new("/p");
        for rel in [
            "README.md",
            "docs/notes.md",
            "docs/guide/setup.md",
            "examples/basic/README.md",
            "src/main.rs",
            "src/api/users.rs",
            "build.rs",
            "Cargo.toml",
            "Cargo.lock",
            "tests/service.rs",
            "tests/recorded/users.json",
            "benches/b.rs",
            ".github/workflows/ci.yml",
            "Dockerfile",
            ".gitignore",
            ".env.example",
            "LICENSE-MIT",
        ] {
            assert!(build_only(root, &root.join(rel)), "{rel}");
        }
        for rel in [
            ".env",
            "static/index.html",
            "migrations/0002_add_age.sql",
            "config.toml",
            "templates/page.html",
            "proto/service.proto",
            "tests",
            "content/post.md",
            "templates/prompt.md",
            "static/about.md",
        ] {
            assert!(!build_only(root, &root.join(rel)), "{rel}");
        }
        // Outside the project: nothing is assumed.
        assert!(!build_only(root, Path::new("/elsewhere/README.md")));
    }

    #[test]
    fn gitignore_patterns_match_as_git_does() {
        let ig = Ignore::parse(
            "# comment\n\n/target\n*.log\nbuild/\ndocs/out\n**/cache\nvendor/**\n!keep.log\n\\#hash\ntmp[0-9]\n",
        );
        let yes = |p: &str, dir: bool| ig.ignores(Path::new(p), dir);
        assert!(yes("target", true));
        assert!(!yes("src/target", true), "anchored at the root");
        assert!(yes("a.log", false) && yes("src/deep/b.log", false));
        assert!(!yes("keep.log", false), "taken back by !");
        assert!(yes("build", true) && yes("src/build", true));
        assert!(!yes("build", false), "a trailing / is for directories");
        assert!(yes("docs/out", true) && !yes("x/docs/out", true));
        assert!(yes("cache", true) && yes("a/b/cache", true));
        assert!(yes("vendor/x", false) && yes("vendor/x/y.rs", false) && !yes("vendor", true));
        assert!(yes("#hash", false));
        assert!(yes("tmp3", false) && !yes("tmpx", false));
        assert!(!yes("src/main.rs", false));
        assert!(is_sqlite("shop.db") && is_sqlite("shop.db-wal") && is_sqlite("x.sqlite-shm"));
        assert!(!is_sqlite(".db") && !is_sqlite("db.rs") && !is_sqlite("schema.sql"));
    }
}
