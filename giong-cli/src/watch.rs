//! Watching a project for changes.
//!
//! On Linux the kernel says when something in a watched directory changes
//! (inotify, `src/inotify.rs`); elsewhere, and where events cannot be
//! trusted or had (a network file system, the inotify watch limit used up,
//! `GIONG_DEV_WATCH=poll`), the files' modification times and lengths are
//! looked at every [`POLL`]. Either way the answer comes from the same look at
//! the files ([`Snapshot`]): an event only says when to look, and with events
//! everything is also looked at every [`RESCAN`], in case one was missed.
//!
//! Build output, version control and dependency folders are skipped, as is
//! anything under a directory cargo marked as its own, what the project's
//! `.gitignore` ignores (but `.env`), editors' swap files, and SQLite
//! databases, which a running service writes.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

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

/// How often the files are looked at without events, and the longest
/// [`Watcher::next`] waits before giving control back.
pub const POLL: Duration = Duration::from_millis(250);
/// How long the files must stay unchanged before a build starts (an editor
/// saving several files, a formatter running after a save), while a file
/// may still be being written: always when polling, which cannot tell.
pub const SETTLE: Duration = Duration::from_millis(120);
/// The same once every file written to was closed or moved into place (the
/// events say so): enough for the next file of an editor's "save all" or
/// a formatter's next write to come.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))] // events are Linux only
pub const SETTLE_CLOSED: Duration = Duration::from_millis(30);
/// The same when the caller gives a build up for a newer save
/// ([`Watcher::hurry`], [`Watcher::saved_since`]): a build may then start
/// before the last file of a "save all" is there. Not zero: a file written
/// again within one tick of the file system's clock, to the same length,
/// would look the same as before.
pub const SETTLE_HURRY: Duration = Duration::from_millis(10);
/// The longest a change waits for the files to settle.
pub const MAX_SETTLE: Duration = Duration::from_secs(2);
/// How often a wait for a change asks whether to give up
/// ([`Watcher::next_until`]).
pub const SLICE: Duration = Duration::from_millis(25);
/// With events, how often everything is looked at anyway.
pub const RESCAN: Duration = Duration::from_secs(2);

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
    /// file is read again each time, so an edit to it counts at once.
    pub fn take(roots: &[PathBuf]) -> Snapshot {
        let mut snap = Snapshot::default();
        for root in roots {
            let ignore = Ignore::read(root);
            snap.walk(root, root, &ignore);
        }
        snap
    }

    fn walk(&mut self, root: &Path, path: &Path, ignore: &Ignore) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        let rel = path
            .strip_prefix(root)
            .ok()
            .filter(|r| !r.as_os_str().is_empty());
        if meta.is_dir() {
            if skips_dir(path, rel, ignore) {
                return;
            }
            let Ok(entries) = fs::read_dir(path) else {
                return;
            };
            self.dirs.insert(path.to_path_buf());
            let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            children.sort();
            for c in children {
                if self.truncated {
                    return;
                }
                self.walk(root, &c, ignore);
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

    /// Files added, removed or changed since `before`.
    pub fn changed_since(&self, before: &Snapshot) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for (path, stamp) in &self.files {
            if before.files.get(path) != Some(stamp) {
                out.push(path.clone());
            }
        }
        for path in before.files.keys() {
            if !self.files.contains_key(path) {
                out.push(path.clone());
            }
        }
        out.sort();
        out.dedup();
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

/// What changed, once the files settled.
#[derive(Debug)]
pub struct Changes {
    /// Files added, removed or changed, sorted.
    pub files: Vec<PathBuf>,
    /// When the change was first seen.
    pub seen_at: Instant,
}

/// Watches the files under some roots and says what changed.
pub struct Watcher {
    roots: Vec<PathBuf>,
    seen: Snapshot,
    #[cfg(target_os = "linux")]
    events: Option<Events>,
    notes: Vec<String>,
    /// See [`Watcher::hurry`].
    hurry: bool,
    /// When [`Watcher::saved_since`] last looked at the files, polling.
    looked: Instant,
}

impl Watcher {
    /// Looks at the files once and starts watching them: with events where
    /// the system has them (Linux), unless `GIONG_DEV_WATCH=poll`.
    pub fn new(roots: Vec<PathBuf>) -> Watcher {
        let seen = Snapshot::take(&roots);
        #[allow(unused_mut)]
        let mut w = Watcher {
            roots,
            seen,
            #[cfg(target_os = "linux")]
            events: None,
            notes: Vec::new(),
            hurry: false,
            looked: Instant::now(),
        };
        let poll = std::env::var("GIONG_DEV_WATCH").is_ok_and(|v| v == "poll");
        #[cfg(target_os = "linux")]
        if !poll {
            w.start_events();
        }
        #[cfg(not(target_os = "linux"))]
        let _ = poll;
        w
    }

    /// Polling only, whatever the system has (the tests of both ways).
    #[cfg(test)]
    fn polling(roots: Vec<PathBuf>) -> Watcher {
        let seen = Snapshot::take(&roots);
        Watcher {
            roots,
            seen,
            #[cfg(target_os = "linux")]
            events: None,
            notes: Vec::new(),
            hurry: false,
            looked: Instant::now(),
        }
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
    /// Polling looks at the files once in [`POLL`], unless `now`.
    pub fn saved_since(&mut self, now: bool) -> bool {
        #[cfg(target_os = "linux")]
        if self.events.is_some() {
            if !self.read_events(Duration::ZERO) {
                return false;
            }
            let files = self.scan();
            return self.differs(&files);
        }
        if !now && self.looked.elapsed() < POLL {
            return false;
        }
        let files = Snapshot::take(&self.roots);
        self.looked = Instant::now();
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

    /// `events` or `polling`.
    pub fn mode(&self) -> &'static str {
        #[cfg(target_os = "linux")]
        if self.events.is_some() {
            return "events";
        }
        "polling"
    }

    /// What the watcher has to say since the last call: why it polls.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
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
        #[cfg(target_os = "linux")]
        if self.events.is_some() {
            return self.next_event_forced(wait, seen, false, interrupt);
        }
        // Waits in slices, then looks.
        let until = Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            std::thread::sleep(left.min(SLICE));
            if interrupt() {
                return None;
            }
        }
        self.next_poll(Duration::ZERO, seen)
    }

    /// [`Watcher::next_with`] without waiting for an event or the next
    /// poll: looks at every file at once (`giong dev wait` asked), then, as
    /// `next_with`, waits for a change it finds to settle.
    pub fn look_now(&mut self, seen: &mut dyn FnMut()) -> Option<Changes> {
        #[cfg(target_os = "linux")]
        if self.events.is_some() {
            return self.next_event_forced(Duration::ZERO, seen, true, &mut || false);
        }
        self.next_poll(Duration::ZERO, seen)
    }

    fn next_poll(&mut self, wait: Duration, seen: &mut dyn FnMut()) -> Option<Changes> {
        std::thread::sleep(wait);
        let now = Snapshot::take(&self.roots);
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
            let again = Snapshot::take(&self.roots);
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
        changed.sort();
        changed.dedup();
        self.seen = settled;
        Some(Changes {
            files: changed,
            seen_at,
        })
    }
}

/// The kernel's events (Linux) and what they need: the rules to skip what
/// is not watched, and which files may still be being written.
#[cfg(target_os = "linux")]
struct Events {
    ino: crate::inotify::Inotify,
    ignores: Vec<(PathBuf, Ignore)>,
    writing: std::collections::HashSet<PathBuf>,
    last_scan: Instant,
}

#[cfg(target_os = "linux")]
impl Events {
    /// Reads the events that come within `wait`: whether one of them may be
    /// a change (not a skipped file).
    fn read(&mut self, wait: Duration) -> std::io::Result<bool> {
        let mut relevant = false;
        for e in self.ino.read(wait)? {
            if e.overflow() {
                // Events were lost: look at everything.
                self.writing.clear();
                relevant = true;
                continue;
            }
            let path = e.path();
            if !self.counts(&e, &path) {
                continue;
            }
            relevant = true;
            if e.finished() {
                self.writing.remove(&path);
            } else if e.modified() && self.writing.len() < 1024 {
                self.writing.insert(path);
            }
        }
        Ok(relevant)
    }

    /// Whether an event is about something watched.
    fn counts(&self, e: &crate::inotify::Event, path: &Path) -> bool {
        let Some(name) = e.name.as_deref() else {
            // The watched directory itself moved or went.
            return true;
        };
        let Some((root, ignore)) = self.ignores.iter().find(|(r, _)| path.starts_with(r)) else {
            return true;
        };
        let rel = path.strip_prefix(root).ok();
        if e.is_dir() {
            return !skips_dir(path, rel, ignore);
        }
        !skips_file(&name.to_string_lossy(), rel, ignore)
    }

    /// Watches exactly `dirs`: whether a directory was added (its files may
    /// have been written before it was watched). Fails when no more
    /// watches can be had.
    fn sync(&mut self, dirs: &BTreeSet<PathBuf>) -> std::io::Result<bool> {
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
                Err(e) if e.raw_os_error() == Some(libc::ENOSPC) => return Err(e),
                // Gone since the walk, or not readable: the walk skips it too.
                Err(_) => {}
            }
        }
        Ok(added)
    }
}

#[cfg(target_os = "linux")]
impl Watcher {
    fn start_events(&mut self) {
        if !self.roots.iter().all(|r| r.is_dir()) {
            return;
        }
        for root in &self.roots {
            if let Some(fs) = crate::inotify::network_filesystem(root) {
                self.notes.push(format!(
                    "{} is on {fs}, where a change made on another machine raises no event: \
                     looking at the files every {} ms",
                    root.display(),
                    POLL.as_millis()
                ));
                return;
            }
        }
        let ino = match crate::inotify::Inotify::new() {
            Ok(ino) => ino,
            Err(e) => {
                self.notes.push(format!(
                    "no file events ({e}; fs.inotify.max_user_instances?): looking at the files \
                     every {} ms",
                    POLL.as_millis()
                ));
                return;
            }
        };
        self.events = Some(Events {
            ino,
            ignores: Vec::new(),
            writing: Default::default(),
            last_scan: Instant::now(),
        });
        // Watches every directory, then looks again: a file written before
        // its directory was watched raised no event.
        let snap = self.scan();
        if self.events.is_some() {
            self.seen = snap;
        }
    }

    /// Looks at the files, and watches the directories found.
    fn scan(&mut self) -> Snapshot {
        let mut snap = Snapshot::take(&self.roots);
        let Some(ev) = self.events.as_mut() else {
            return snap;
        };
        ev.ignores = self
            .roots
            .iter()
            .map(|r| (r.clone(), Ignore::read(r)))
            .collect();
        match ev.sync(&snap.dirs) {
            Ok(true) => snap = Snapshot::take(&self.roots),
            Ok(false) => {}
            Err(e) => {
                let dirs = snap.dirs.len();
                self.fall_back(format!(
                    "the inotify watches are used up ({e}; {dirs} directories to watch here): \
                     looking at the files every {} ms instead. To see changes at once, raise \
                     the limit: sudo sysctl fs.inotify.max_user_watches=524288",
                    POLL.as_millis()
                ));
            }
        }
        if let Some(ev) = self.events.as_mut() {
            ev.last_scan = Instant::now();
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
        match ev.read(wait) {
            Ok(relevant) => relevant,
            Err(e) => {
                self.fall_back(format!(
                    "file events stopped ({e}): looking at the files every {} ms",
                    POLL.as_millis()
                ));
                true
            }
        }
    }

    /// The next change by the kernel's events; `force` looks at the files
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
                .map_or(true, |ev| ev.last_scan.elapsed() >= RESCAN);
        if !relevant && !rescan {
            return None;
        }
        let seen_at = Instant::now();
        let first = self.scan();
        let mut changed = first.changed_since(&self.seen);
        if changed.is_empty() {
            return None;
        }
        seen();
        // Until no event for a moment: a short one once every file written
        // was closed, a longer one while one may still be being written.
        let deadline = seen_at + MAX_SETTLE;
        let mut last = Instant::now();
        loop {
            let Some(ev) = self.events.as_ref() else {
                // Fell back to polling: wait as polling does.
                std::thread::sleep(SETTLE);
                break;
            };
            let quiet = match (ev.writing.is_empty(), self.may_hurry(&changed)) {
                (true, true) => SETTLE_HURRY,
                (true, false) => SETTLE_CLOSED,
                (false, _) => SETTLE,
            };
            let until = (last + quiet).min(deadline);
            let now = Instant::now();
            if now >= until {
                break;
            }
            if self.read_events(until - now) {
                last = Instant::now();
            }
        }
        let settled = self.scan();
        changed.extend(settled.changed_since(&first));
        changed.sort();
        changed.dedup();
        self.seen = settled;
        Some(Changes {
            files: changed,
            seen_at,
        })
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
            if events && cfg!(target_os = "linux") && std::env::var_os("GIONG_DEV_WATCH").is_none()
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
            let c = w.next_until(Duration::from_secs(30), &mut || {}, &mut || {
                asked += 1;
                asked == 3
            });
            assert!(c.is_none());
            assert_eq!(asked, 3);
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{:?}",
                start.elapsed()
            );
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
