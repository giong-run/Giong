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
//! anything under a directory cargo marked as its own, what git ignores (but
//! `.env`), editors' swap files, and SQLite databases, which a running
//! service writes. A file that the last build read is watched all the same,
//! wherever it is ([`Alone`]).

#[cfg(any(target_os = "macos", test))]
use std::any::Any;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io;
use std::ops::Bound;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
#[cfg(any(target_os = "macos", test))]
use std::sync::{Condvar, Mutex, PoisonError};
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
/// How long after git's last step through a list of commits (a rebase) the
/// next one is waited for.
const GIT_STEP: Duration = Duration::from_millis(300);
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

impl Stamp {
    fn of(meta: &fs::Metadata) -> Stamp {
        Stamp {
            modified: meta.modified().ok(),
            len: meta.len(),
        }
    }
}

/// Every watched file and its stamp.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub files: BTreeMap<PathBuf, Stamp>,
    /// The directories looked into (the ones to watch for events).
    pub dirs: BTreeSet<PathBuf>,
    /// Those of them below a root that have a `.gitignore` of their own.
    with_rules: BTreeSet<PathBuf>,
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
/// kept inside this one ([`linked_worktree`]). The last two not for a root
/// itself (`is_root`).
fn skips_dir(path: &Path, is_root: bool, rules: &Rules) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    SKIP.contains(&name)
        || path.join("CACHEDIR.TAG").exists()
        || (!is_root && (rules.ignores(path, true) || linked_worktree(path)))
}

/// The most bytes of the files of one change whose content is remembered
/// ([`Watcher::same_again`]). A script of a front end or a web page is often
/// longer than all the code beside it, and these take some milliseconds.
const MAX_HELD: u64 = 16 << 20;

/// A fingerprint of what the file at `path` holds.
fn content(path: &Path) -> Option<u64> {
    use std::hash::Hasher;
    let bytes = fs::read(path).ok()?;
    let mut hash = std::hash::DefaultHasher::new();
    hash.write(&bytes);
    Some(hash.finish())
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
/// database, or a path git ignores (but `.env`, and but a root).
fn skips_file(path: &Path, is_root: bool, rules: &Rules) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let name = &*name;
    // Editors' swap, backup and auto-save files: Vim's (`.main.rs.swp`, then
    // `.swo` and so on while that is taken), Emacs' (`#main.rs#`, written
    // while one types) and Kate's; and what macOS' Finder leaves in a folder.
    let vims = name.starts_with('.')
        && matches!(name.rsplit_once(".sw"), Some((_, end)) if end.len() == 1);
    if vims
        || name.ends_with('~')
        || name.ends_with(".kate-swp")
        || name.starts_with(".#")
        || (name.starts_with('#') && name.ends_with('#'))
        || name == "4913"
        || name == ".DS_Store"
    {
        return true;
    }
    // A service's own data (#514): its SQLite database changes
    // while it runs, and a restart for that would write it again.
    if is_sqlite(name) {
        return true;
    }
    // `.env` is ignored by git but restarts the service on purpose.
    name != ".env" && !is_root && rules.ignores(path, false)
}

impl Snapshot {
    /// Looks at every file under `roots` (files or directories). Under a
    /// directory root, what git ignores is not looked at ([`Rules`]): the
    /// `.gitignore` files are read again each time, so an edit to one counts
    /// at once. Where one root is inside another, its files are looked at
    /// once, by the rules of the root that comes first. That one is the
    /// project, looked at whole; the others are packages it is built from,
    /// and a package inside such a one is another package: the build may not
    /// read it, and it is a root itself when it does ([`watched`]). A
    /// dependency at the top of a large workspace would otherwise bring all
    /// of it.
    pub fn take(roots: &[PathBuf]) -> Snapshot {
        let mut snap = Snapshot::default();
        for (i, root) in roots.iter().enumerate() {
            snap.add(roots, root, i == 0);
        }
        snap
    }

    /// Looks again at what is in `touched`, roots and single files, and keeps
    /// the others as they were seen. All of a root is looked at for a file
    /// that is new in it: where a file system takes no notice of case, a file
    /// renamed from `Api.rs` to `api.rs` is still found by its old name too.
    fn look_again(&mut self, roots: &[PathBuf], touched: &BTreeSet<PathBuf>) {
        let mut whole: BTreeSet<PathBuf> = BTreeSet::new();
        for path in touched {
            if roots.contains(path) {
                whole.insert(path.clone());
                continue;
            }
            // Not in a directory that is watched for a file of [`Alone`].
            let looked_into = path.parent().is_some_and(|d| self.dirs.contains(d));
            match fs::symlink_metadata(path) {
                Ok(meta) if meta.is_file() && looked_into => match self.files.get_mut(path) {
                    Some(stamp) => *stamp = Stamp::of(&meta),
                    None => whole.extend(deepest(roots, path).cloned()),
                },
                _ => {
                    self.files.remove(path);
                }
            }
        }
        // With a directory the roots inside it come and go, and nothing says so
        // of them.
        let inside = |r: &&PathBuf| whole.iter().any(|root| r.starts_with(root));
        let inside: Vec<PathBuf> = roots.iter().filter(inside).cloned().collect();
        whole.extend(inside);
        for root in &whole {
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
                self.with_rules.remove(&path);
            }
        }
        for (i, root) in roots.iter().enumerate() {
            if whole.contains(root) {
                self.add(roots, root, i == 0);
            }
        }
    }

    /// Whether a look at `roots` shows the file at `path`, or will once it is
    /// there: an editor may write a file by taking it away first. Not one that
    /// git ignores, as far as the `.gitignore` files that are there say.
    fn shows(&self, roots: &[PathBuf], path: &Path) -> bool {
        let Some(root) = deepest(roots, path).filter(|_| !self.truncated) else {
            return false;
        };
        let around = path.ancestors().skip(1);
        let dirs: Vec<&Path> = around.take_while(|d| d != root).collect();
        // What is there and was not looked into will not be, nor is a link.
        let nearest = dirs.iter().copied().find(|d| d.exists()).unwrap_or(root);
        if !self.dirs.contains(nearest)
            || fs::symlink_metadata(path).is_ok_and(|m| !m.is_file())
            || dirs.iter().any(|d| d.is_symlink())
        {
            return false;
        }
        let mut rules = Rules::of(root);
        for dir in dirs.into_iter().rev() {
            if skips_dir(dir, false, &rules) {
                return false;
            }
            rules.enter(dir);
        }
        !skips_file(path, false, &rules)
    }

    /// Looks at `root`, one of `roots`.
    fn add(&mut self, roots: &[PathBuf], root: &Path, whole: bool) {
        if !self.truncated {
            self.walk(roots, root, whole, true, &mut Rules::of(root));
        }
    }

    /// Forgets what is in `dir`, but for what one of `roots` in it has.
    fn leave_out(&mut self, roots: &[PathBuf], dir: &Path) {
        let stays =
            |p: &Path| !p.starts_with(dir) || deepest(roots, p).is_some_and(|r| r.starts_with(dir));
        self.files.retain(|p, _| stays(p));
        self.dirs.retain(|p| stays(p));
        self.with_rules.retain(|p| stays(p));
    }

    /// Looks again at the files known one by one ([`Alone`]).
    fn add_alone(&mut self, alone: &Alone) {
        for path in alone.files.keys() {
            // Through a link, as cargo reads it. (One that was not there may
            // come as a directory: [`Alone::moved`].) Of a link to a directory
            // only where it leads counts: that directory is a root.
            let there = fs::metadata(path).and_then(|meta| match meta.is_dir() {
                true => fs::symlink_metadata(path),
                false => Ok(meta),
            });
            match there {
                Ok(meta) if meta.is_file() || meta.is_dir() || meta.is_symlink() => {
                    self.files.insert(path.clone(), Stamp::of(&meta));
                }
                _ => {
                    self.files.remove(path);
                }
            }
        }
    }

    fn walk(
        &mut self,
        roots: &[PathBuf],
        path: &Path,
        whole: bool,
        is_root: bool,
        rules: &mut Rules,
    ) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if meta.is_dir() {
            // Another root's already.
            if self.dirs.contains(path) || skips_dir(path, is_root, rules) {
                return;
            }
            // Or one's that sees more of it.
            if !is_root && roots.iter().any(|r| r == path) && rules.empty(path) {
                return;
            }
            let Ok(entries) = fs::read_dir(path) else {
                return;
            };
            let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            if !whole && !is_root && children.iter().any(|c| c.ends_with("Cargo.toml")) {
                return;
            }
            self.dirs.insert(path.to_path_buf());
            children.sort();
            // The root's own is in `rules` already.
            let own = !is_root && children.binary_search(&path.join(".gitignore")).is_ok();
            if own {
                self.with_rules.insert(path.to_path_buf());
                rules.enter(path);
            }
            for c in children {
                if self.truncated {
                    break;
                }
                self.walk(roots, &c, whole, false, rules);
            }
            if own {
                rules.leave();
            }
        } else if meta.is_file() {
            if self.files.len() >= MAX_FILES {
                self.truncated = true;
                return;
            }
            if skips_file(path, is_root, rules) {
                return;
            }
            self.files.insert(path.to_path_buf(), Stamp::of(&meta));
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

    /// Whether `dir` was there: looked into, or with a file of [`Alone`].
    fn has_dir(&self, dir: &Path) -> bool {
        let from = (Bound::Included(dir), Bound::Unbounded);
        // In this order what is in a directory comes right after it.
        let mut next = self.files.range::<Path, _>(from);
        self.dirs.contains(dir) || next.next().is_some_and(|(p, _)| p.starts_with(dir))
    }

    /// Where a file came or went since `before` ([`Changes::places`]). `None`
    /// for one that only changed.
    fn place(&self, before: &Snapshot, path: &Path) -> Option<PathBuf> {
        if self.files.contains_key(path) == before.files.contains_key(path) {
            return None;
        }
        let mut around = path.ancestors().skip(1);
        let stays = around.find(|d| self.has_dir(d) && before.has_dir(d));
        stays.map(Path::to_path_buf)
    }
}

/// Whether a file that changed is one of `own`, which the project writes
/// itself: by its path, or by the `place` where it came or went
/// ([`Changes::places`]).
pub fn is_own(own: &BTreeSet<PathBuf>, path: &Path, place: Option<&PathBuf>) -> bool {
    own.contains(path) || place.is_some_and(|dir| own.contains(dir))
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

/// The patterns of one `.gitignore`, in the parts of git's syntax projects
/// use: `#` comments, `!` to take a path back, a trailing `/` for directories
/// only, a leading or inner `/` to anchor a pattern at the file's directory
/// (else it matches a name at any depth), and `*`, `?`, `**` and `[...]`.
/// The last pattern that matches decides, and nothing under an ignored
/// directory is looked at, as in git.
#[derive(Debug, Default)]
pub struct Ignore {
    rules: Vec<Rule>,
}

/// A name that only a pattern for every name matches.
const ANY_NAME: &str = "\u{1}\u{1}";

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

    /// Whether all that is in `rel`, a directory as in [`Ignore::says`], is
    /// ignored whatever its name (`dist/*`); `None` when no pattern is about
    /// that. Hidden files that keep the directory in git (`!dist/.gitkeep`) are
    /// none of it. (Any other that is taken back is: a file may name all that git
    /// has of a directory, with `*`, `!src/`, `!*.rs`.)
    fn empties(&self, rel: &Path) -> Option<bool> {
        let any = self.says(&rel.join(ANY_NAME), false)?;
        let takes_back = |rule: &Rule| {
            let (dir, name) = rule.glob.rsplit_once('/').unwrap_or(("", &rule.glob));
            let there = !rule.anchored || dir.contains('*') || Path::new(dir) == rel;
            rule.negated && there && !name.starts_with('.')
        };
        Some(any && !self.rules.iter().any(takes_back))
    }

    /// Takes out the patterns for every name in `rel` (`dist/*`), a directory as
    /// in [`Ignore::says`]; the directory of the file itself when it is empty.
    fn name_not_all(&mut self, rel: &Path) {
        self.rules
            .retain(|rule| rule.negated || !rule.hits(&rel.join(ANY_NAME), false));
    }

    /// Whether `rel`, a path relative to the directory of the file, is
    /// ignored; `None` when no pattern is about it.
    pub fn says(&self, rel: &Path, is_dir: bool) -> Option<bool> {
        let last = self.rules.iter().rev().find(|rule| rule.hits(rel, is_dir));
        last.map(|rule| !rule.negated)
    }
}

impl Rule {
    /// Whether it is about `rel` ([`Ignore::says`]).
    fn hits(&self, rel: &Path, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        let Some(rel) = rel.to_str() else {
            return false;
        };
        // Windows separates components with `\`; elsewhere it is part of a name.
        let rel = match cfg!(windows) {
            true => Cow::Owned(rel.replace('\\', "/")),
            false => Cow::Borrowed(rel),
        };
        let named = match self.anchored {
            true => &rel,
            false => rel.rsplit('/').next().unwrap_or(&rel),
        };
        glob(self.glob.as_bytes(), named.as_bytes())
    }
}

/// The `.gitignore` files that hold in a root, each with its directory, the
/// outermost first: that of the root, those above it up to the top of its
/// repository, and those of the directories below it. The one nearest to a
/// path that has a pattern about it decides, as in git. A front end inside
/// the project brings its own (`web/.gitignore` names `dist`), and so do
/// caches, with a `*` for all they hold.
#[derive(Debug, Default)]
struct Rules(Vec<(PathBuf, Ignore)>);

impl Rules {
    /// Those of `root` and above it.
    fn of(root: &Path) -> Rules {
        let mut rules = Rules::default();
        let top = root.ancestors().position(|d| d.join(".git").exists());
        let above: Vec<&Path> = root.ancestors().take(top.unwrap_or(0) + 1).collect();
        for dir in above.into_iter().rev() {
            // A root that git ignores as a whole is watched all the same,
            // and what ignores it says nothing of what is in it (a home
            // directory kept in git, with `*` in its .gitignore).
            if rules.ignores(dir, true) {
                rules.0.clear();
            }
            rules.enter(dir);
        }
        // Nor does a pattern for all there is in it, in its own file or in one
        // above. What else these name holds: the log beside it, which the
        // service writes.
        if rules.empty(root) {
            for (dir, ignore) in &mut rules.0 {
                if let Ok(rel) = root.strip_prefix(dir) {
                    ignore.name_not_all(rel);
                }
            }
        }
        rules
    }

    /// Those that hold in the directory at `path` in `root`, but for its own.
    fn to(root: &Path, path: &Path) -> Rules {
        let mut rules = Rules::of(root);
        let around = path.ancestors().skip(1);
        let dirs: Vec<&Path> = around.take_while(|d| *d != root).collect();
        for dir in dirs.into_iter().rev() {
            rules.enter(dir);
        }
        rules
    }

    /// Adds the file of `dir`, a directory inside the last one.
    fn enter(&mut self, dir: &Path) {
        self.0.push((dir.to_path_buf(), Ignore::read(dir)));
    }

    /// Takes the last one away.
    fn leave(&mut self) {
        self.0.pop();
    }

    /// Whether git ignores all that is in `dir` ([`Ignore::empties`]), whose own
    /// file is read when it is not here yet.
    fn empty(&self, dir: &Path) -> bool {
        let entered = self.0.last().is_some_and(|(last, _)| last == dir);
        let own = (!entered).then(|| Ignore::read(dir).empties(Path::new("")));
        let says = |(d, ignore): &(PathBuf, Ignore)| ignore.empties(dir.strip_prefix(d).ok()?);
        let above = || self.0.iter().rev().filter_map(says).next();
        own.flatten().or_else(above).unwrap_or(false)
    }

    fn ignores(&self, path: &Path, is_dir: bool) -> bool {
        let nearest_first = self.0.iter().rev();
        nearest_first
            .filter_map(|(dir, ignore)| ignore.says(path.strip_prefix(dir).ok()?, is_dir))
            .next()
            .unwrap_or(false)
    }
}

/// Whether git ignores the file at `path`, or the directory or all that is in
/// it, by the `.gitignore` files of the repository around it.
fn git_ignores(path: &Path, is_dir: bool) -> bool {
    let around: Vec<&Path> = path.ancestors().skip(1).collect();
    let top = around.iter().position(|d| d.join(".git").exists());
    let mut rules = Rules::default();
    for dir in around.into_iter().take(top.unwrap_or(0) + 1).rev() {
        if rules.ignores(dir, true) {
            return true;
        }
        rules.enter(dir);
    }
    rules.ignores(path, is_dir) || (is_dir && rules.empty(path))
}

/// Files that a build read and that a look at the roots does not come to: one
/// outside every root (`include_str!("../../shared/a.sql")`), behind a link,
/// or ignored by git (a front end's `dist`, embedded in the binary). They are
/// known one by one, from cargo's own list ([`crate::build::files_read`]).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Alone {
    /// The path a file is known by, and its real one, which events name.
    files: BTreeMap<PathBuf, PathBuf>,
    /// The real paths, and the directories they are in, up to the topmost.
    ways: HashSet<PathBuf>,
    /// The real paths of those that were not there when the build ended: a
    /// root may show such a file once it is.
    away: BTreeSet<PathBuf>,
    /// The roots that are here because the build read them where git ignores
    /// them: a build script that makes the output of a front end asks to run
    /// again for its directory, so that a deleted one is made again. And those
    /// of `files` that git ignores and that no root is around: the front end
    /// may be beside the service.
    made: BTreeSet<PathBuf>,
}

impl Alone {
    /// Whether one of `files` is a link that leads elsewhere now, or has come:
    /// what is to be watched, and how, has to be found out again.
    pub fn moved(&self, files: &[PathBuf]) -> bool {
        let came = |real: &PathBuf| self.away.contains(real) && real.exists();
        let leads = |real: &PathBuf, f: &PathBuf| resolved(f) != *real || came(real);
        let moved = |f: &PathBuf| self.files.get(f).is_some_and(|real| leads(real, f));
        files.iter().any(moved)
    }

    /// Keeps of `before` that git ignores what is in those of `roots` that stay
    /// though nothing is there now: a script that makes one takes it away first,
    /// and the build may fail between the two.
    pub fn still_made(&mut self, before: &Alone, roots: &[PathBuf]) {
        let made = roots.iter().filter(|r| before.made.contains(*r));
        self.made.extend(made.cloned());
    }

    fn new(files: BTreeMap<PathBuf, PathBuf>) -> Alone {
        let ways = files.values().flat_map(|real| real.ancestors());
        let ways = ways.map(Path::to_path_buf).collect();
        let away = files.values().filter(|real| !real.exists());
        Alone {
            away: away.cloned().collect(),
            files,
            ways,
            made: BTreeSet::new(),
        }
    }

    /// The directories whose events tell of the files: the one each is in,
    /// or the nearest that is there while that one is not (a front end's
    /// build that empties `dist` first).
    fn holders(&self) -> BTreeSet<PathBuf> {
        let dirs: BTreeSet<&Path> = self.files.values().filter_map(|f| f.parent()).collect();
        let there = |d: &Path| d.ancestors().find(|d| d.is_dir()).map(Path::to_path_buf);
        dirs.into_iter().filter_map(there).collect()
    }

    /// Whether an event about `path` is about one of the files, or about a
    /// directory on the way to one, which may have come or gone.
    #[cfg(any(target_os = "linux", target_os = "macos", test))]
    fn counts(&self, path: &Path) -> bool {
        self.ways.contains(path)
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
///
/// `read` is what the build read besides. A directory (a build script's
/// `rerun-if-changed=../proto`) is a root too when no other one has it, and
/// the files that no root has are given beside the roots.
pub fn watched<'a>(
    project: &Path,
    packages: impl IntoIterator<Item = &'a PathBuf>,
    read: &BTreeSet<PathBuf>,
) -> (Vec<PathBuf>, Alone) {
    let mut roots = vec![project.to_path_buf()];
    let mut snap = Snapshot::take(&roots);
    // In this order a directory comes before the ones inside it.
    let packages: BTreeSet<PathBuf> = packages.into_iter().map(|p| resolved(p)).collect();
    for dir in packages {
        // Past the limit nothing more would be looked at.
        if snap.truncated {
            break;
        }
        if kept_empty(&snap, &roots, &dir) {
            snap.leave_out(&roots, &dir);
        }
        // A directory that is not there yet counts once it is made.
        let covered =
            snap.dirs.contains(&dir) || (!dir.exists() && roots.iter().any(|r| dir.starts_with(r)));
        if covered {
            continue;
        }
        let mut above = manifests_above(&dir);
        above.retain(|m| !snap.files.contains_key(m) && !roots.contains(m));
        snap.add(&roots, &dir, false);
        roots.push(dir);
        roots.extend(above);
    }
    let mut files = BTreeMap::new();
    let mut made = BTreeSet::new();
    for path in read {
        let has = |snap: &Snapshot, p: &Path| snap.files.contains_key(p) || snap.dirs.contains(p);
        if kept_empty(&snap, &roots, path) {
            snap.leave_out(&roots, path);
        } else if has(&snap, path) {
            continue;
        }
        let real = resolved(path);
        // (Behind a link.)
        if kept_empty(&snap, &roots, &real) {
            snap.leave_out(&roots, &real);
        }
        if path.is_symlink() && real.is_dir() {
            // It may come to lead elsewhere.
            files.insert(path.clone(), real.clone());
        }
        // A database that the build has a copy of is still one that a
        // running service may write.
        let name = real.file_name().unwrap_or_default().to_string_lossy();
        if has(&snap, &real) || is_sqlite(&name) {
            continue;
        }
        if !real.is_dir() {
            // One behind a link is known by the path the code has for it. One
            // that is away may come as a file that a root shows, but also as a
            // directory, a link, or with a `.gitignore` of its own beside it.
            if deepest(&roots, &real).is_none() && git_ignores(&real, false) {
                made.insert(path.clone());
            }
            files.insert(path.clone(), real);
        } else if !project.starts_with(&real) {
            // (One around the project may be all of a large repository.)
            snap.add(&roots, &real, false);
            if snap.dirs.contains(&real) {
                if deepest(&roots, &real).is_some() || git_ignores(&real, true) {
                    made.insert(real.clone());
                }
                roots.push(real);
            }
        }
    }
    let mut alone = Alone::new(files);
    alone.made = made;
    (roots, alone)
}

/// Whether git keeps `dir` as an empty directory (`dist/*` and
/// `!dist/.gitkeep`), or the tool that makes what is in it leaves a `.gitignore`
/// there ([`Ignore::empties`]): a look at `roots` goes into it, and does not show
/// what comes to be in it.
fn kept_empty(snap: &Snapshot, roots: &[PathBuf], dir: &Path) -> bool {
    snap.dirs.contains(dir)
        && !roots.iter().any(|root| root == dir)
        && deepest(roots, dir).is_some_and(|root| Rules::to(root, dir).empty(dir))
}

/// A path with its symbolic links followed, which the walk does not do. Only
/// made [`plain`] on Windows, where the result is a `\\?\` path that no other
/// path here starts with.
pub fn resolved(path: &Path) -> PathBuf {
    if cfg!(windows) {
        return plain(path);
    }
    fs::canonicalize(path).unwrap_or_else(|_| plain(path))
}

/// A path without its `.` and `..` parts, as cargo writes it: `/p/app/../shared`
/// is `/p/shared`.
pub fn plain(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            part => out.push(part),
        }
    }
    out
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
        .any(|c| matches!(c, Component::Normal(_)));
    if !named {
        return path.display().to_string();
    }
    let up = dir.components().count() - common;
    let out: PathBuf = std::iter::repeat(Component::ParentDir)
        .take(up)
        .chain(path.components().skip(common))
        .collect();
    out.display().to_string()
}

/// Where git keeps what it is doing in the checkout around `dir`: its
/// `.git`, or the folder that a linked worktree's names.
fn git_dir(dir: &Path) -> Option<PathBuf> {
    let git = dir
        .ancestors()
        .map(|d| d.join(".git"))
        .find(|g| g.exists())?;
    if git.is_dir() {
        return Some(git);
    }
    let text = fs::read_to_string(&git).ok()?;
    Some(git.parent()?.join(text.strip_prefix("gitdir:")?.trim()))
}

/// Whether git is changing the files right now: it holds the lock of its
/// index while it writes them (a checkout, a stash, a merge), and lets go of
/// it for a moment between the commits of a rebase, whose folder each of them
/// writes to. A build in the middle would be one of files nobody asked for.
/// Neither counts once it is old: a git that was killed leaves its lock, one
/// that asks for a commit message holds it, and a rebase that stopped at a
/// conflict waits for the person, who wants to see what builds.
fn git_works(git: &Path) -> bool {
    let within = |name: &str, limit: Duration| {
        let written = fs::metadata(git.join(name)).and_then(|m| m.modified());
        // A file system's clock may be a little ahead.
        written.is_ok_and(|at| match SystemTime::now().duration_since(at) {
            Ok(age) => age < limit,
            Err(ahead) => ahead.duration() < limit,
        })
    };
    within("index.lock", MAX_SETTLE)
        || ["rebase-merge", "rebase-apply", "sequencer"]
            .iter()
            .any(|name| within(name, GIT_STEP))
}

/// What changed, once the files settled.
#[derive(Debug)]
pub struct Changes {
    /// Files added, removed or changed, sorted.
    pub files: Vec<PathBuf>,
    /// For each that was added or removed, the nearest directory around it
    /// that was there before and still is.
    pub places: BTreeMap<PathBuf, PathBuf>,
    /// For each that is there, when it was written: more than once when a
    /// look came between two writes.
    pub written: BTreeMap<PathBuf, BTreeSet<SystemTime>>,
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

/// What a look goes over ([`Watcher::scan`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Look {
    All,
    /// What had an event since the last look.
    Told,
    /// That, and each file the last build read: where events come some time
    /// after a save, whether there was one is asked of the files. All of them
    /// took 50 ms after each build of a project with a path dependency on a
    /// repository of some thousand files (macOS, M4).
    Read,
}

/// Watches the files under some roots and says what changed.
pub struct Watcher {
    roots: Vec<PathBuf>,
    alone: Arc<Alone>,
    /// See [`git_dir`], of the project.
    git: Option<PathBuf>,
    seen: Snapshot,
    /// What the files of the last changes held ([`Watcher::same_again`]).
    held: BTreeMap<PathBuf, u64>,
    /// A change was seen and not told: the next wait looks at once.
    untold: bool,
    /// When the files that changed and were not told were written, as far as
    /// [`Watcher::saved_since`] saw it. The next save hides the one before.
    written: BTreeMap<PathBuf, BTreeSet<SystemTime>>,
    /// The files that the last build read, as far as it is known, and those
    /// that the service writes itself ([`Watcher::know`]).
    read: BTreeSet<PathBuf>,
    own: BTreeSet<PathBuf>,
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
            git: roots.first().and_then(|project| git_dir(project)),
            roots,
            alone: Arc::default(),
            seen: Snapshot::default(),
            held: BTreeMap::new(),
            untold: false,
            written: BTreeMap::new(),
            read: BTreeSet::new(),
            own: BTreeSet::new(),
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

    /// Takes note of the files that a build read, and of those that the
    /// project writes itself ([`is_own`]): a write of one of these is no save
    /// that a build or a start is given up for.
    pub fn know(&mut self, read: &BTreeSet<PathBuf>, own: &BTreeSet<PathBuf>) {
        self.read.clone_from(read);
        self.own.clone_from(own);
    }

    /// Whether a file was saved since the last change told, without telling
    /// which: the next [`Watcher::look_now`] does. For a caller that builds.
    /// `Cargo.lock` does not count, which cargo itself writes during a build,
    /// nor does what else the build may make ([`Watcher::made`]).
    /// Polling looks at the files no more often than it does otherwise
    /// ([`pause_after`]), unless `now`; so do events that come some time after
    /// the save.
    pub fn saved_since(&mut self, now: bool) -> bool {
        if self.events.is_some() {
            let told = self.read_events(Duration::ZERO);
            let late = self.events.as_ref().is_some_and(|ev| ev.source.late());
            if !told && !(now && late) {
                // A look before this one may have found a save, whose events
                // are read: a build that no save ends asks as well.
                let known = self.events.as_ref().and_then(|ev| ev.known.as_ref());
                return self.untold && known.is_some_and(|files| self.differs(files));
            }
            // (The event of cargo's own `Cargo.lock` may be there, and the one
            // of a save not yet.)
            let files = self.scan(if now && late { Look::Read } else { Look::Told });
            self.same_again(&files);
            self.note_times(&files);
            // The events are read: nothing else would ask for the next look.
            self.untold = files.files != self.seen.files;
            return self.differs(&files);
        }
        if !now && self.looked_at.elapsed() < pause_after(self.look_took) {
            return false;
        }
        let files = self.look();
        self.same_again(&files);
        self.note_times(&files);
        self.differs(&files)
    }

    /// Keeps when the files that changed were written ([`Changes::written`]).
    fn note_times(&mut self, now: &Snapshot) {
        for path in now.changed_since(&self.seen) {
            if let Some(at) = now.files.get(&path).and_then(|stamp| stamp.modified) {
                self.written.entry(path).or_default().insert(at);
            }
        }
    }

    /// Takes as seen the files that were written since the last change was
    /// told and hold what they held then. The build of that change writes
    /// them: a build script that generates code into `src/` runs again at
    /// each build, since its own output is newer than its last run, and each
    /// build would be followed by another one without end. (A save without a
    /// change made between two builds does start one: whoever follows the
    /// events after a save gets `ready`.)
    fn same_again(&mut self, now: &Snapshot) {
        if self.held.is_empty() {
            return;
        }
        for path in now.changed_since(&self.seen) {
            let Some(held) = self.held.get(&path).copied() else {
                continue;
            };
            match now.files.get(&path) {
                Some(stamp) if content(&path) == Some(held) => {
                    self.seen.files.insert(path, *stamp);
                }
                // The build may have read this, so a save that takes it back
                // is a change too.
                _ => {
                    self.held.remove(&path);
                }
            }
        }
    }

    /// The build is over: a file that is written from now on is a change
    /// whatever it holds. The service may read, as it starts, a save that is
    /// taken back before the next look.
    pub fn build_over(&mut self) {
        self.held.clear();
    }

    fn differs(&self, now: &Snapshot) -> bool {
        let changed = now.changed_since(&self.seen);
        let own = |p: &Path| is_own(&self.own, p, now.place(&self.seen, p).as_ref());
        changed
            .iter()
            .any(|p| !is_lock(p) && !self.made_as(now, p) && !own(p))
    }

    /// Whether the build may make the file at `path` itself: it reads it, and
    /// git ignores it (a front end's `dist`). A build given up because its
    /// script writes there would start the front end's build from the
    /// beginning.
    pub fn made(&self, path: &Path) -> bool {
        self.made_as(&self.seen, path)
    }

    /// [`Watcher::made`], by what a look found. One that was away when the
    /// build ended, and that a root shows now, is a file like any other. (Not
    /// one that was there: what ignored it may have gone with it, as when a
    /// script empties the directory that has the `.gitignore`.)
    fn made_as(&self, look: &Snapshot, path: &Path) -> bool {
        let root = deepest(&self.roots, path);
        if self.alone.made.contains(path) || root.is_some_and(|r| self.alone.made.contains(r)) {
            return true;
        }
        let Some((real, root)) = self.alone.files.get(path).zip(root) else {
            return false;
        };
        let shown = self.alone.away.contains(real) && look.shows(&self.roots, path);
        // (A link to a directory is no file that a build makes.)
        real.starts_with(resolved(root)) && !shown && !look.dirs.contains(real)
    }

    /// The files as they were last seen.
    pub fn seen(&self) -> &Snapshot {
        &self.seen
    }

    /// Takes `Cargo.lock` as it is now as seen, and nothing else: the first
    /// build may have written it, and a save made meanwhile is still told.
    pub fn lock_seen(&mut self) {
        let now = Snapshot::take(&self.roots);
        for path in now.changed_since(&self.seen) {
            if let (true, Some(stamp)) = (is_lock(&path), now.files.get(&path)) {
                self.seen.files.insert(path, *stamp);
            }
        }
    }

    /// Whether the way to one of `changed` may be another one now, so that
    /// what to watch has to be found out again: one that was away has come, a
    /// link leads elsewhere, git ignores what no look shows any more, or one
    /// that the build read, a directory around it too, is gone, and may come back
    /// as either.
    pub fn moved(&self, changed: &[PathBuf]) -> bool {
        let gone = |p: &Path| self.read.contains(p) && !p.exists();
        let hidden = |p: &PathBuf| {
            !self.seen.files.contains_key(p) && (p.exists() || p.ancestors().any(gone))
        };
        self.alone.moved(changed) || changed.iter().any(hidden)
    }

    /// Of `paths`, those that are not watched, whether as a root, one by one,
    /// or in a root that shows what is in them.
    pub fn without(&self, paths: &[PathBuf]) -> Vec<PathBuf> {
        let dir =
            |p: &PathBuf| self.seen.dirs.contains(p) && !kept_empty(&self.seen, &self.roots, p);
        let seen = |p: &PathBuf| self.seen.files.contains_key(p) || dir(p);
        let has = |p: &PathBuf| self.roots.contains(p) || self.alone.files.contains_key(p);
        let not = paths.iter().filter(|p| !seen(p) && !has(p));
        not.cloned().collect()
    }

    /// What is watched, the project first.
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// The files watched one by one, besides the roots.
    pub fn alone(&self) -> &Alone {
        &self.alone
    }

    /// The roots, then the files watched one by one: but for a link to a root,
    /// and for one that is away and that a root shows once it is back, which
    /// tell nobody anything.
    pub fn watched(&self) -> Vec<PathBuf> {
        let back = |p: &Path, real: &PathBuf| {
            self.alone.away.contains(real) && self.seen.shows(&self.roots, p)
        };
        let files = self.alone.files.iter();
        let files = files.filter(|(p, real)| !self.roots.contains(real) && !back(p, real));
        let files = files.map(|(p, _)| p);
        self.roots.iter().chain(files).cloned().collect()
    }

    /// Watches `roots`, and the files in `alone`, from now on ([`watched`]).
    /// What was seen of what stays is kept, so a change there that was not
    /// told yet still is. What is new, a file or all under a root, counts as
    /// seen, but for the files written at `since` or later: when the build
    /// that read them began, by the clock of the file system. Such a file may
    /// be newer than what the build read, so the next look tells it as a
    /// change. True when there is one.
    pub fn set_roots(&mut self, roots: Vec<PathBuf>, alone: Alone, since: SystemTime) -> bool {
        let before = std::mem::replace(&mut self.roots, roots);
        let had = std::mem::replace(&mut self.alone, Arc::new(alone));
        if self.events.is_some() {
            let added = self.roots.iter().filter(|r| !before.contains(r));
            if let Some(why) = added.filter_map(|r| on_a_network(r)).next() {
                self.fall_back(why);
            }
        }
        let now = self.scan(Look::All);
        let (roots, alone) = (&self.roots, &self.alone.files);
        let mut files = std::mem::take(&mut self.seen.files);
        // One that is not there now is gone, unless it is only not watched
        // any more.
        files.retain(|p, _| {
            let stays = if had.files.contains_key(p) {
                alone.contains_key(p)
            } else {
                deepest(&before, p).is_some_and(|r| roots.contains(r))
            };
            stays || now.files.contains_key(p)
        });
        for (path, stamp) in &now.files {
            let new = if alone.contains_key(path) {
                !had.files.contains_key(path)
            } else {
                deepest(roots, path).is_some_and(|r| !before.contains(r))
            };
            let read = stamp.modified.map_or(true, |at| at < since);
            if new && read && !files.contains_key(path) {
                files.insert(path.clone(), *stamp);
            }
        }
        self.seen = Snapshot {
            files,
            ..now.clone()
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
        let mut snap = Snapshot::take(&self.roots);
        snap.add_alone(&self.alone);
        self.looked_at = Instant::now();
        self.look_took = self.looked_at - start;
        #[cfg(test)]
        {
            self.looks += 1;
        }
        snap
    }

    /// Looks at what is in `touched` and takes the rest as it is in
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
        snap.add_alone(&self.alone);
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
        if std::mem::take(&mut self.untold) {
            if let Some(changes) = self.look_now(seen) {
                return Some(changes);
            }
        }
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
            if (quiet && !self.git_works()) || Instant::now() > deadline {
                break;
            }
        }
        Some(self.changes(changed, settled, seen_at))
    }

    /// `files` changed up to `settled`, which is what was seen from now on.
    fn changes(&mut self, mut files: Vec<PathBuf>, settled: Snapshot, seen_at: Instant) -> Changes {
        files.sort();
        files.dedup();
        self.note_times(&settled);
        let mut written = std::mem::take(&mut self.written);
        written.retain(|p, _| settled.files.contains_key(p));
        let before = std::mem::replace(&mut self.seen, settled);
        let place = |p: &PathBuf| Some((p.clone(), self.seen.place(&before, p)?));
        let places = files.iter().filter_map(place).collect();
        self.held.clear();
        let mut left = MAX_HELD;
        for path in &files {
            let len = self.seen.files.get(path).map(|stamp| stamp.len);
            if let Some(rest) = len.and_then(|len| left.checked_sub(len)) {
                left = rest;
                self.held.extend(Some(path.clone()).zip(content(path)));
            }
        }
        Changes {
            files,
            places,
            written,
            seen_at,
        }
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
        let snap = self.scan(Look::All);
        if self.events.is_some() {
            self.seen = snap;
        }
    }

    /// Looks at the files `what` names, and watches the directories found.
    /// What was made in a new directory before it was watched raised no
    /// event: the files are looked at again, until a look finds no directory
    /// the one before it did not ([`MAX_AGAIN`] times at most).
    fn scan(&mut self, what: Look) -> Snapshot {
        let Some(ev) = self.events.as_mut() else {
            return self.look();
        };
        let known = ev.known.take();
        let mut known = known.filter(|k| what != Look::All && !k.truncated);
        let mut touched = ev.source.touched().filter(|_| known.is_some());
        if let (Look::Read, Some(k), Some(t)) = (what, &known, &mut touched) {
            let before = t.len();
            let read = self.read.iter().filter(|p| k.files.contains_key(*p));
            t.extend(read.cloned());
            // Not known, or by other names than those here.
            if t.len() == before {
                (known, touched) = (None, None);
            }
        }
        let partly = touched.is_some();
        let mut snap = self.look_from(known, touched.as_ref());
        for _ in 0..MAX_AGAIN {
            let Some(ev) = self.events.as_mut() else {
                return snap;
            };
            let mut ignores: Vec<(PathBuf, Rules)> = self
                .roots
                .iter()
                .map(|r| (r.clone(), Rules::of(r)))
                .collect();
            // In this order a directory comes before the ones inside it.
            for dir in &snap.with_rules {
                let root = deepest(&self.roots, dir);
                if let Some((_, rules)) = ignores.iter_mut().find(|(r, _)| Some(r) == root) {
                    rules.enter(dir);
                }
            }
            // A root that is a file, or is not there yet, has its events in
            // the directory that holds it.
            let mut beside: Vec<PathBuf> = self
                .roots
                .iter()
                .filter(|r| !snap.dirs.contains(*r))
                .filter_map(|r| holder(r).map(Path::to_path_buf))
                .collect();
            beside.extend(self.alone.holders());
            let mut dirs = std::borrow::Cow::Borrowed(&snap.dirs);
            if !beside.is_empty() {
                dirs.to_mut().extend(beside);
            }
            match ev.source.sync(&dirs, ignores, &self.alone) {
                Ok(true) => {}
                Ok(false) => break,
                Err(why) => {
                    self.fall_back(why);
                    return snap;
                }
            }
            // All of a root that has a new directory.
            touched = touched.map(|t| {
                let root = |p: &PathBuf| deepest(&self.roots, p).unwrap_or(p).clone();
                t.iter().map(root).collect()
            });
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
        let mut last = self.scan(if rescan { Look::All } else { Look::Told });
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
            let look = self.scan(Look::Told);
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
            let mut until = (last + quiet).min(deadline);
            let now = Instant::now();
            if now >= until {
                if now >= deadline || !self.git_works() {
                    return heard;
                }
                until = now + SETTLE_HURRY;
            }
            if self.read_events(until - now) {
                heard = true;
                last = Instant::now();
            }
        }
    }

    /// See [`git_works`].
    fn git_works(&self) -> bool {
        self.git.as_deref().is_some_and(git_works)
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
    /// What the last look saw: the next one is only at what had an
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

    /// What the events read since the last call are about: single files, and
    /// roots where a directory came or went, or another file that decides
    /// what is looked at ([`decides`]). In a project of 20,000 files the look
    /// after a save is then at one of them. `None` when the events do not
    /// say, or some were lost: anything may have changed.
    fn touched(&mut self) -> Option<BTreeSet<PathBuf>>;

    /// Watches exactly `dirs`, the directories the last look found, for the
    /// roots in `ignores` (the project's first) with what each ignores, and
    /// for the files in `alone`: whether a directory was added (its files may
    /// have been written before it was watched). Fails, with the note to
    /// show, when events cannot be had any more.
    fn sync(
        &mut self,
        dirs: &BTreeSet<PathBuf>,
        ignores: Vec<(PathBuf, Rules)>,
        alone: &Arc<Alone>,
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
/// change: not when the look at the files would skip it.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn entry_counts(path: &Path, is_dir: bool, rules: &Rules) -> bool {
    if is_dir {
        !skips_dir(path, false, rules)
    } else {
        !skips_file(path, false, rules)
    }
}

fn is_lock(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == "Cargo.lock")
}

/// Whether the file at `path` decides what else is looked at: which files are
/// ignored, or that a directory is cargo's, another package or a checkout of
/// its own.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn decides(path: &Path) -> bool {
    let names = [".gitignore", "CACHEDIR.TAG", "Cargo.toml", ".git"];
    path.file_name()
        .is_some_and(|n| names.iter().any(|name| n == *name))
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
    ignores: Vec<(PathBuf, Rules)>,
    alone: Arc<Alone>,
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
        alone: Arc::default(),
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
        let (root, rules) = self
            .ignores
            .iter()
            .filter(|(r, _)| path.starts_with(r))
            .max_by_key(|(r, _)| r.components().count())?;
        (path == root || entry_counts(path, e.is_dir(), rules)).then(|| root.clone())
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
            let root = self.root_of(&e, &path);
            if root.is_none() && !self.alone.counts(&path) {
                continue;
            }
            relevant = true;
            if let (Some(touched), Some(root)) = (&mut self.touched, root) {
                let all = e.is_dir() || decides(&path);
                touched.insert(if all { root } else { path.clone() });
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
        ignores: Vec<(PathBuf, Rules)>,
        alone: &Arc<Alone>,
    ) -> Result<bool, String> {
        self.ignores = ignores;
        self.alone = alone.clone();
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
    alone: Arc<Alone>,
    /// The real paths of the directories the stream is over ([`holder`],
    /// [`Alone::holders`]).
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
    rules: Rules,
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
        if self.alone.counts(e.path) {
            self.relevant = true;
            let known = self.alone.files.iter().filter(|(_, real)| *real == e.path);
            if e.finished() && !e.is_dir() && self.finished.len() < MAX_TOLD {
                self.finished.extend(known.map(|(path, _)| path.clone()));
            }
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
        if !self.counts(e, &root.rules) {
            return;
        }
        self.relevant = true;
        if e.finished() && !e.is_dir() && self.finished.len() < MAX_TOLD {
            self.finished.insert(under(&root.path, rel));
        }
        if let Some(touched) = &mut self.touched {
            let all = e.is_dir() || decides(e.path);
            touched.insert(if all {
                root.path.clone()
            } else {
                under(&root.path, rel)
            });
        }
    }

    /// Whether an event is about something watched. One stream tells of
    /// everything below the root, so an entry counts only in a directory the
    /// last look went into, which are those inotify would watch: nothing
    /// under a skipped directory does, however deep. A directory made since
    /// then raised an event in the one that holds it, and the look for that
    /// event finds what is in it.
    fn counts(&self, e: &Event<'_>, rules: &Rules) -> bool {
        if e.is_dir() && self.dirs.contains(e.path) {
            return true;
        }
        if self.roots.iter().any(|r| r.real == e.path) {
            return true;
        }
        e.path.parent().is_some_and(|d| self.dirs.contains(d))
            && entry_counts(e.path, e.is_dir(), rules)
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
        let (inbox, stream) = FsEvents::connect(roots, &Arc::default(), &start)?;
        Ok(FsEvents {
            start,
            inbox,
            stream,
            finished: HashSet::new(),
            writing: HashSet::new(),
            untold: HashSet::new(),
        })
    }

    /// The directories a stream has to be over for `roots` and `alone` as
    /// they are now.
    fn wants(roots: &[PathBuf], alone: &Alone) -> Vec<PathBuf> {
        let real = |r: &PathBuf| fs::canonicalize(holder(r)?).ok();
        let roots = roots.iter().filter_map(real);
        outermost(roots.chain(alone.holders()).collect())
    }

    /// A new stream over `roots` and `alone`, and the inbox it delivers to.
    fn connect(
        roots: &[PathBuf],
        alone: &Arc<Alone>,
        start: &StartStream,
    ) -> io::Result<(Arc<Inbox>, Box<dyn Any + Send>)> {
        let mut heard = Heard {
            alone: alone.clone(),
            over: alone.holders().into_iter().collect(),
            ..Heard::default()
        };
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
                rules: Rules::default(),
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
        ignores: Vec<(PathBuf, Rules)>,
        alone: &Arc<Alone>,
    ) -> Result<bool, String> {
        let stopped = |e: io::Error| format!("file events stopped ({e}): {}", polling_rate());
        let roots: Vec<PathBuf> = ignores.iter().map(|(root, _)| root.clone()).collect();
        let (over, lost) = {
            let heard = self.inbox.heard.lock().map_err(|e| stopped(panicked(e)))?;
            let known: Vec<&PathBuf> = heard.roots.iter().map(|r| &r.path).collect();
            // (There may be no directory yet that has the events of one.)
            let new = |r: &PathBuf| !known.contains(&r) && holder(r).is_some();
            let others = roots.iter().any(new) || known.iter().any(|r| !roots.contains(r));
            (heard.over.clone(), heard.root_changed || others)
        };
        let there = roots.first().is_some_and(|project| project.is_dir());
        if there && (lost || over != FsEvents::wants(&roots, alone)) {
            // Other roots, or another directory at the path of one, of which
            // the old stream says nothing, or by the rules of another root.
            // (Its lock is let go of above: dropping the old stream waits for a
            // callback that wants it.)
            (self.inbox, self.stream) =
                FsEvents::connect(&roots, alone, &self.start).map_err(&stopped)?;
        }
        let mut heard = self.inbox.heard.lock().map_err(|e| stopped(panicked(e)))?;
        heard.alone = alone.clone();
        for (path, mut rules) in ignores {
            if let Some(root) = heard.roots.iter_mut().find(|r| r.path == path) {
                // The events name real paths.
                for (dir, _) in &mut rules.0 {
                    *dir = match dir.strip_prefix(&path) {
                        Ok(rel) => under(&root.real, rel),
                        Err(_) => resolved(dir),
                    };
                }
                root.rules = rules;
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

    /// The roots for `packages`, when the build reads nothing else.
    fn roots<'a>(project: &Path, packages: impl IntoIterator<Item = &'a PathBuf>) -> Vec<PathBuf> {
        watched(project, packages, &BTreeSet::new()).0
    }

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
        for noise in [
            ".main.rs.swo",
            ".main.rs.kate-swp",
            "#main.rs#",
            ".DS_Store",
        ] {
            fs::write(d.join("src").join(noise), "x").unwrap();
        }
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
            // (Each save is of another length: the clock of a file system may
            // tick more slowly than these come.)
            fs::write(d.join("src/lib.rs"), format!("// saved, {mode}")).unwrap();
            assert!(w.saved_since(true), "{mode}");
            let told = w.look_now(&mut || {}).expect("a change");
            assert_eq!(
                told.files,
                [d.join("Cargo.lock"), d.join("src/lib.rs")],
                "{mode}"
            );
            assert!(!w.saved_since(true), "{mode}");
            // The first build writes `Cargo.lock`, and a save lands meanwhile.
            fs::write(d.join("Cargo.lock"), format!("# first, {mode}")).unwrap();
            fs::write(d.join("src/lib.rs"), format!("// saved again, {mode}")).unwrap();
            w.lock_seen();
            let told = w.look_now(&mut || {}).expect("a change");
            assert_eq!(told.files, [d.join("src/lib.rs")], "{mode}");
        }
        let _ = fs::remove_dir_all(&d);
    }

    /// A build that no save ends asks all the same, and throws the answer
    /// away: the start after it is still told of the save.
    #[test]
    fn a_save_that_a_build_noticed_is_no_less_there_for_the_start() {
        let d = tree("noticed", &["src/lib.rs"]);
        for (n, new) in [Watcher::new, Watcher::polling].into_iter().enumerate() {
            let mut w = new(vec![d.clone()]);
            let mode = w.mode();
            fs::write(d.join("src/lib.rs"), "// saved\n".repeat(n + 1)).unwrap();
            let still = |w: &mut Watcher| {
                let start = Instant::now();
                while !w.saved_since(false) {
                    assert!(start.elapsed() < Duration::from_secs(10), "{mode}");
                    std::thread::sleep(SLICE);
                }
            };
            still(&mut w);
            still(&mut w);
            assert!(w.look_now(&mut || {}).is_some(), "{mode}");
            assert!(!w.saved_since(true), "{mode}");
            assert!(!w.saved_since(false), "{mode}");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// A build script that makes the output of a front end may ask to run
    /// again for its whole directory, which git ignores. What it writes there
    /// ends no build, and is still told; a save in a directory that is only
    /// read does end one.
    #[test]
    fn a_directory_that_the_build_makes_and_reads_ends_no_build() {
        let d = tree(
            "makes-reads",
            &["app/src/main.rs", "app/web/dist/a.js", "proto/x.proto"],
        );
        let app = d.join("app");
        fs::write(app.join(".gitignore"), "dist\n").unwrap();
        let read = ["src/main.rs", "web/dist", "../proto"];
        let read = read.iter().map(|p| app.join(p)).collect();
        for (n, new) in [Watcher::new, Watcher::polling].into_iter().enumerate() {
            let (roots, alone) = watched(&app, [&app], &read);
            let mut w = new(vec![app.clone()]);
            let mode = w.mode();
            let later = SystemTime::now() + Duration::from_secs(3600);
            w.set_roots(roots, alone, later);
            fs::write(app.join("web/dist/a.js"), "made\n".repeat(n + 1)).unwrap();
            assert!(!w.saved_since(true), "{mode}");
            fs::write(d.join("proto/x.proto"), "saved\n".repeat(n + 1)).unwrap();
            assert!(w.saved_since(true), "{mode}");
            let told = w.look_now(&mut || {}).expect("both");
            let both = [
                app.join("web/dist/a.js"),
                plain(&app.join("../proto/x.proto")),
            ];
            assert_eq!(told.files, both, "{mode}");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// What the build read may be away when it ends. Coming back it is told,
    /// and as a directory it is one to look into from then on.
    #[test]
    fn what_the_build_read_and_is_away_is_told_when_it_comes() {
        let d = tree("away", &["app/src/main.rs"]);
        let app = d.join("app");
        fs::write(app.join(".gitignore"), "dist\n").unwrap();
        let read = ["dist/index.html", "../proto"].map(|p| plain(&app.join(p)));
        let read = BTreeSet::from(read);
        for new in [Watcher::new, Watcher::polling] {
            let (roots, alone) = watched(&app, [&app], &read);
            assert_eq!(roots, [&*app]);
            let mut w = new(vec![app.clone()]);
            let later = SystemTime::now() + Duration::from_secs(3600);
            w.set_roots(roots, alone, later);
            fs::create_dir_all(app.join("dist")).unwrap();
            fs::write(app.join("dist/index.html"), "again").unwrap();
            let told = next_change(&mut w).files;
            assert_eq!(told, [app.join("dist/index.html")], "{}", w.mode());
            assert!(w.alone().moved(&told));
            fs::create_dir_all(d.join("proto")).unwrap();
            let told = next_change(&mut w).files;
            assert_eq!(told, [d.join("proto")], "{}", w.mode());
            assert!(w.alone().moved(&told));
            let (roots, _) = watched(&app, [&app], &read);
            assert_eq!(roots, [app.clone(), d.join("proto")]);
            fs::remove_dir_all(app.join("dist")).unwrap();
            fs::remove_dir_all(d.join("proto")).unwrap();
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// However it comes: as a directory that git ignores, or ignores all of,
    /// with a `.gitignore` of its own, as a link, or behind one.
    #[cfg(unix)]
    #[test]
    fn what_was_away_is_told_whatever_it_comes_as() {
        use std::os::unix::fs::symlink;
        for new in [Watcher::new, Watcher::polling] {
            let d = tree("comes-as", &["app/src/main.rs", "shared/a.toml"]);
            let app = d.join("app");
            fs::write(app.join(".gitignore"), "dist/\nout/*\n").unwrap();
            symlink("../front", app.join("linked")).unwrap();
            let read = ["dist", "out", "pkg/a.wasm", "a.toml", "linked/index.html"];
            let read = read.iter().map(|p| app.join(p)).collect();
            let mut w = new(vec![app.clone()]);
            let mode = w.mode();
            let later = SystemTime::now() + Duration::from_secs(3600);
            for (comes, told) in [
                ("app/dist/index.html", "app/dist"),
                ("app/out/index.html", "app/out"),
                ("app/pkg/a.wasm", "app/pkg/a.wasm"),
                ("app/a.toml", "app/a.toml"),
                ("front/index.html", "app/linked/index.html"),
            ] {
                let (roots, alone) = watched(&app, [&app], &read);
                w.set_roots(roots, alone, later);
                let file = d.join(comes);
                let dir = file.parent().unwrap();
                let _ = fs::create_dir(dir);
                match told {
                    "app/a.toml" => symlink("../shared/a.toml", &file).unwrap(),
                    "app/pkg/a.wasm" => fs::write(dir.join(".gitignore"), "*\n").unwrap(),
                    _ => {}
                }
                if !file.exists() {
                    fs::write(&file, "made").unwrap();
                }
                let files = next_change(&mut w).files;
                assert_eq!(files, [d.join(told)], "{mode}");
                assert!(w.alone().moved(&files), "{mode}: {told}");
                // Where it is now is what is watched next.
                let (roots, alone) = watched(&app, [&app], &read);
                w.set_roots(roots, alone, later);
                let real = fs::canonicalize(&file).unwrap();
                fs::write(real, "another").unwrap();
                let files = next_change(&mut w).files;
                let known = if told.contains("linked") || told.contains("app/a.toml") {
                    told
                } else {
                    comes
                };
                assert_eq!(files, [d.join(known)], "{mode}");
            }
            fs::remove_dir_all(&d).unwrap();
        }
    }

    /// Git keeps a directory for the output of a front end by ignoring all that
    /// is in it (`dist/*`), and some tools leave such a `.gitignore` in what they
    /// make. A look at the project goes into it and shows nothing; when the
    /// build reads it, it is watched like one that git ignores.
    #[test]
    fn a_directory_that_git_keeps_empty_is_watched_when_the_build_reads_it() {
        let d = tree(
            "kept-empty",
            &[
                "app/src/main.rs",
                "app/web/dist/.gitkeep",
                "app/web/dist/index.html",
                "app/pkg/a.wasm",
                "app/config/default.toml",
            ],
        );
        let app = d.join("app");
        let rules = "web/dist/*\n!web/dist/.gitkeep\nconfig/*\n!config/default.toml\n";
        fs::write(app.join(".gitignore"), rules).unwrap();
        fs::write(app.join("pkg/.gitignore"), "*\n").unwrap();
        let read = ["src", "web/dist", "pkg", "config"];
        let read = read.iter().map(|p| app.join(p)).collect();
        let want = [app.clone(), app.join("pkg"), app.join("web/dist")];
        for (n, new) in [Watcher::new, Watcher::polling].into_iter().enumerate() {
            let (roots, alone) = watched(&app, [&app], &read);
            assert_eq!(roots, want);
            let mut w = new(vec![app.clone()]);
            let mode = w.mode();
            let later = SystemTime::now() + Duration::from_secs(3600);
            assert!(!w.set_roots(roots, alone, later));
            for file in ["pkg/a.wasm", "web/dist/index.html", "web/dist/new.js"] {
                fs::write(app.join(file), "made\n".repeat(n + 1)).unwrap();
                assert!(!w.saved_since(true), "{mode}: {file}");
                assert_eq!(next_change(&mut w).files, [app.join(file)], "{mode}");
            }
            for file in ["config/default.toml", "src/main.rs"] {
                fs::write(app.join(file), "saved\n".repeat(n + 1)).unwrap();
                assert!(w.saved_since(true), "{mode}: {file}");
                assert_eq!(next_change(&mut w).files, [app.join(file)], "{mode}");
            }
            fs::write(app.join("config/local.toml"), "not read alone").unwrap();
            assert!(w.look_now(&mut || {}).is_none(), "{mode}");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// Also when the build reads it by the name of a link.
    #[cfg(unix)]
    #[test]
    fn a_directory_that_git_keeps_empty_is_watched_behind_a_link() {
        let d = tree("empty-link", &["src/main.rs", "web/dist/.gitkeep"]);
        fs::write(d.join(".gitignore"), "web/dist/*\n!web/dist/.gitkeep\n").unwrap();
        std::os::unix::fs::symlink("web/dist", d.join("assets")).unwrap();
        let read = BTreeSet::from([d.join("assets")]);
        for new in [Watcher::new, Watcher::polling] {
            let (roots, alone) = watched(&d, [&d], &read);
            assert_eq!(roots, [d.clone(), d.join("web/dist")]);
            let mut w = new(vec![d.clone()]);
            w.set_roots(roots, alone, SystemTime::now() + Duration::from_secs(3600));
            let file = d.join("web/dist").join(w.mode());
            fs::write(&file, "made").unwrap();
            assert_eq!(next_change(&mut w).files, [file], "{}", w.mode());
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// One change, not one for the project and another for what is in it, with
    /// a build and a start for each.
    #[test]
    fn a_root_goes_and_comes_with_the_directory_around_it() {
        for rules in ["web/dist/*\n!web/dist/.gitkeep\n", "web/dist/\n"] {
            for new in [Watcher::new, Watcher::polling] {
                let files = ["web/a.json", "web/dist/.gitkeep", "web/dist/index.html"];
                let d = tree(
                    "around",
                    &files
                        .map(|f| ["app/", f].concat())
                        .each_ref()
                        .map(|f| &f[..]),
                );
                let app = d.join("app");
                fs::write(app.join(".gitignore"), rules).unwrap();
                let read = BTreeSet::from([app.join("web/dist")]);
                let (roots, alone) = watched(&app, [&app], &read);
                assert_eq!(roots, [app.clone(), app.join("web/dist")]);
                let mut w = new(vec![app.clone()]);
                let mode = w.mode();
                w.set_roots(roots, alone, SystemTime::now() + Duration::from_secs(3600));
                let all = files.map(|f| app.join(f));
                fs::rename(app.join("web"), d.join("web")).unwrap();
                assert_eq!(next_change(&mut w).files, all, "{mode}");
                fs::rename(d.join("web"), app.join("web")).unwrap();
                assert_eq!(next_change(&mut w).files, all, "{mode}");
                fs::remove_dir_all(&d).unwrap();
            }
        }
    }

    /// What the build read may go with nothing in its place yet.
    #[cfg(unix)]
    #[test]
    fn what_the_build_read_and_is_deleted_is_told_whatever_it_comes_back_as() {
        for new in [Watcher::new, Watcher::polling] {
            let d = tree(
                "deleted",
                &["app/src/main.rs", "app/b.toml", "app/conf/a.toml"],
            );
            let app = d.join("app");
            let read = ["src/main.rs", "b.toml", "conf/a.toml"]
                .map(|p| app.join(p))
                .into();
            let mut w = new(vec![app.clone()]);
            let mode = w.mode();
            let look = |w: &mut Watcher| {
                let (roots, alone) = watched(&app, [&app], &read);
                w.know(&read, &BTreeSet::new());
                w.set_roots(roots, alone, SystemTime::now() + Duration::from_secs(3600));
            };
            look(&mut w);
            for (gone, file) in [("b.toml", "b.toml"), ("conf", "conf/a.toml")] {
                fs::rename(app.join(gone), d.join(gone)).unwrap();
                let files = next_change(&mut w).files;
                assert_eq!(files, [app.join(file)], "{mode}");
                assert!(w.moved(&files), "{mode}: {file}");
                look(&mut w);
                if gone == "conf" {
                    fs::write(d.join("conf/.gitignore"), "*\n").unwrap();
                    fs::rename(d.join("conf"), app.join("conf")).unwrap();
                } else {
                    std::os::unix::fs::symlink("../b.toml", app.join("b.toml")).unwrap();
                }
                let files = next_change(&mut w).files;
                assert!(files.contains(&app.join(file)), "{mode}: {files:?}");
            }
            // What no build read may go for good.
            fs::write(app.join("notes.txt"), "").unwrap();
            let files = next_change(&mut w).files;
            assert!(!w.moved(&files), "{mode}");
            fs::remove_file(app.join("notes.txt")).unwrap();
            let files = next_change(&mut w).files;
            assert!(!w.moved(&files), "{mode}");
            fs::remove_dir_all(&d).unwrap();
        }
    }

    /// What is only looked into, and shows nothing of what is in it, is not
    /// watched.
    #[test]
    fn a_directory_that_git_keeps_empty_is_one_that_is_left() {
        let d = tree(
            "left",
            &["src/main.rs", "web/dist/.gitkeep", "gen/Cargo.toml"],
        );
        fs::write(d.join(".gitignore"), "web/dist/*\n!web/dist/.gitkeep\n").unwrap();
        fs::write(d.join("gen/.gitignore"), "*\n").unwrap();
        let w = Watcher::polling(vec![d.clone()]);
        let had = [d.clone(), d.join("gen"), d.join("src"), d.join("web/dist")];
        assert_eq!(w.without(&had), [d.join("gen"), d.join("web/dist")]);
        fs::remove_dir_all(&d).unwrap();
    }

    /// A service may write into a directory that a build script asks for. What
    /// `.gitignore` names there by its own name is no change, or the service
    /// would be started again without end.
    #[test]
    fn what_git_ignores_by_name_in_a_directory_that_it_keeps_empty_is_no_change() {
        let d = tree("named", &["src/main.rs", "data/.gitkeep"]);
        fs::create_dir(d.join(".git")).unwrap();
        let rules = "data/*\n!data/.gitkeep\ndata/cache.json\n*.log\n";
        fs::write(d.join(".gitignore"), rules).unwrap();
        let read = BTreeSet::from([d.join("data")]);
        for new in [Watcher::new, Watcher::polling] {
            let (roots, alone) = watched(&d, [&d], &read);
            assert_eq!(roots, [d.clone(), d.join("data")]);
            let mut w = new(vec![d.clone()]);
            w.set_roots(roots, alone, SystemTime::now() + Duration::from_secs(3600));
            for own in ["data/cache.json", "data/access.log"] {
                fs::write(d.join(own), w.mode()).unwrap();
            }
            let file = d.join("data/other.json");
            fs::write(&file, "").unwrap();
            assert_eq!(next_change(&mut w).files, [&*file], "{}", w.mode());
            // Emptied once more, it would be as it was on Windows.
            fs::remove_file(&file).unwrap();
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// A package in such a directory is watched as before: a save there ends a
    /// build that runs, which what is made beside it does not.
    #[test]
    fn a_package_in_a_directory_that_git_keeps_empty_is_still_one() {
        let files = [
            "Cargo.toml",
            "src/main.rs",
            "web/.gitkeep",
            "web/wasm/Cargo.toml",
            "web/wasm/src/lib.rs",
        ];
        for rules in [
            "web/*\n!web/.gitkeep\n",
            "web/*\n!web/.gitkeep\n!web/wasm\n",
            "*\n!*/\n!*.rs\n!*.toml\n",
        ] {
            let d = tree("package-in", &files);
            fs::write(d.join(".gitignore"), rules).unwrap();
            let read = ["web", "web/wasm/src/lib.rs", "src/main.rs"];
            let read = read.map(|p| d.join(p)).into();
            let packages = [d.clone(), d.join("web/wasm")];
            for new in [Watcher::new, Watcher::polling] {
                let (roots, alone) = watched(&d, &packages, &read);
                assert!(alone.files.is_empty(), "{rules}: {alone:?}");
                let mut w = new(vec![d.clone()]);
                let mode = w.mode();
                w.set_roots(roots, alone, SystemTime::now() + Duration::from_secs(3600));
                for file in ["web/wasm/Cargo.toml", "web/wasm/src/lib.rs"] {
                    fs::write(d.join(file), mode).unwrap();
                    assert!(w.saved_since(true), "{mode}: {file} with {rules}");
                    assert_eq!(next_change(&mut w).files, [d.join(file)], "{mode}: {rules}");
                }
            }
            fs::remove_dir_all(&d).unwrap();
        }
    }

    /// The front end may be beside the service, in a directory that no root is
    /// around: what the build makes there ends no build either.
    #[test]
    fn what_the_build_makes_beside_the_project_ends_no_build() {
        for rules in ["dist\n", "dist/*\n!dist/.gitkeep\n"] {
            let files = ["server/src/main.rs", "web/app.ts", "web/dist/a.js"];
            let d = tree("beside", &files);
            fs::create_dir(d.join(".git")).unwrap();
            fs::write(d.join("web/.gitignore"), rules).unwrap();
            let project = d.join("server");
            for (asked, new) in [
                ("web/dist", Watcher::new as fn(_) -> _),
                ("web/dist/a.js", Watcher::new),
                ("web/dist", Watcher::polling),
                ("web/dist/a.js", Watcher::polling),
            ] {
                let read = [asked, "web/app.ts"].map(|p| d.join(p)).into();
                let (roots, alone) = watched(&project, [&project], &read);
                let mut w: Watcher = new(vec![project.clone()]);
                let mode = w.mode();
                w.set_roots(roots, alone, SystemTime::now() + Duration::from_secs(3600));
                for (file, saved) in [("web/dist/a.js", false), ("web/app.ts", true)] {
                    fs::write(d.join(file), format!("{asked}{mode}")).unwrap();
                    assert_eq!(w.saved_since(true), saved, "{mode}: {file}, {asked}");
                    assert_eq!(next_change(&mut w).files, [d.join(file)], "{mode}: {asked}");
                }
            }
            fs::remove_dir_all(&d).unwrap();
        }
    }

    /// The script takes the directory away first, and the build may fail there.
    /// What the next one makes ends no build either.
    #[test]
    fn what_a_build_makes_again_after_a_failed_one_ends_no_build() {
        for (rules, new) in [
            ("web/dist\n", Watcher::new as fn(_) -> Watcher),
            ("web/dist/*\n!web/dist/.gitkeep\n", Watcher::polling),
        ] {
            let d = tree("again", &["src/main.rs", "web/dist/a.js"]);
            fs::write(d.join(".gitignore"), rules).unwrap();
            let read = BTreeSet::from([d.join("web/dist"), d.join("web/dist/a.js")]);
            let later = SystemTime::now() + Duration::from_secs(3600);
            let mut w = new(vec![d.clone()]);
            let mode = w.mode();
            let (roots, alone) = watched(&d, [&d], &read);
            let had = roots.clone();
            w.set_roots(roots, alone, later);
            fs::remove_dir_all(d.join("web/dist")).unwrap();
            next_change(&mut w);
            let (_, mut alone) = watched(&d, [&d], &read);
            alone.still_made(w.alone(), &had);
            w.set_roots(had, alone, later);
            fs::create_dir(d.join("web/dist")).unwrap();
            fs::write(d.join("web/dist/a.js"), "again").unwrap();
            fs::write(d.join("web/dist/b.js"), "new").unwrap();
            assert!(!w.saved_since(true), "{mode}: {rules}");
            let files = next_change(&mut w).files;
            assert!(
                files.contains(&d.join("web/dist/b.js")),
                "{mode}: {files:?}"
            );
            fs::remove_dir_all(&d).unwrap();
        }
    }

    /// A build script asks for a directory by the name of a link, which comes
    /// to lead elsewhere; or the directory goes, and comes back as a link.
    #[cfg(unix)]
    #[test]
    fn a_directory_that_the_build_reads_may_become_another() {
        use std::os::unix::fs::symlink;
        for new in [Watcher::new, Watcher::polling] {
            let d = tree("leads", &["app/src/main.rs", "v1/a.txt", "v2/a.txt"]);
            let app = d.join("app");
            let conf = app.join("conf");
            let read = BTreeSet::from([app.join("src/main.rs"), conf.clone()]);
            symlink("../v1", &conf).unwrap();
            let mut w = new(vec![app.clone()]);
            let mode = w.mode();
            let look = |w: &mut Watcher| {
                let (roots, alone) = watched(&app, [&app], &read);
                w.know(&read, &BTreeSet::new());
                w.set_roots(roots, alone, SystemTime::now() + Duration::from_secs(3600));
            };
            look(&mut w);
            assert_eq!(w.watched(), [app.clone(), d.join("v1")], "{mode}");
            // Not what is new in it, which is told by itself.
            fs::write(d.join("v1/b.txt"), "").unwrap();
            assert_eq!(next_change(&mut w).files, [d.join("v1/b.txt")], "{mode}");
            symlink("../v2", app.join("new")).unwrap();
            fs::rename(app.join("new"), &conf).unwrap();
            assert!(w.saved_since(true), "{mode}");
            let files = next_change(&mut w).files;
            assert_eq!(files, std::slice::from_ref(&conf), "{mode}");
            assert!(w.moved(&files), "{mode}");
            look(&mut w);
            assert_eq!(w.watched(), [app.clone(), d.join("v2")], "{mode}");
            fs::write(d.join("v2/a.txt"), "saved").unwrap();
            assert_eq!(next_change(&mut w).files, [d.join("v2/a.txt")], "{mode}");

            fs::remove_file(&conf).unwrap();
            fs::rename(d.join("v1"), &conf).unwrap();
            let files = next_change(&mut w).files;
            assert!(w.moved(&files), "{mode}: {files:?}");
            look(&mut w);
            assert_eq!(w.watched(), std::slice::from_ref(&app), "{mode}");
            fs::rename(&conf, d.join("v3")).unwrap();
            let files = next_change(&mut w).files;
            assert!(w.moved(&files), "{mode}: {files:?}");
            look(&mut w);
            symlink("../v3", &conf).unwrap();
            let files = next_change(&mut w).files;
            assert!(w.moved(&files), "{mode}: {files:?}");
            look(&mut w);
            assert_eq!(w.watched(), [app.clone(), d.join("v3")], "{mode}");
            fs::remove_dir_all(&d).unwrap();
        }
    }

    /// Nothing is said of a module that goes and comes in a directory that is
    /// watched all along.
    #[test]
    fn a_module_that_goes_is_no_news_of_what_is_watched() {
        let d = tree("module", &["src/main.rs", "src/old.rs"]);
        let read = BTreeSet::from([d.join("src/main.rs"), d.join("src/old.rs")]);
        let mut w = Watcher::polling(vec![d.clone()]);
        fs::rename(d.join("src/old.rs"), d.join("src/new.rs")).unwrap();
        next_change(&mut w);
        for read in [read, BTreeSet::from([d.join("src/main.rs")])] {
            let (roots, alone) = watched(&d, [&d], &read);
            w.set_roots(roots, alone, SystemTime::now() + Duration::from_secs(3600));
            assert_eq!(w.watched(), std::slice::from_ref(&d));
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// A build script may empty the directory it makes first, and with it goes
    /// the `.gitignore` in there that says that it is not the user's.
    #[test]
    fn a_directory_that_the_build_empties_with_its_gitignore_ends_no_build() {
        for new in [Watcher::new, Watcher::polling] {
            let d = tree("empties", &["src/main.rs", "pkg/a.wasm"]);
            fs::write(d.join("pkg/.gitignore"), "*\n").unwrap();
            let read = BTreeSet::from([d.join("src/main.rs"), d.join("pkg/a.wasm")]);
            let mut w = new(vec![d.clone()]);
            let mode = w.mode();
            let (roots, alone) = watched(&d, [&d], &read);
            let later = SystemTime::now() + Duration::from_secs(3600);
            w.set_roots(roots, alone, later);
            fs::remove_dir_all(d.join("pkg")).unwrap();
            assert!(!w.saved_since(true), "{mode}");
            assert!(w.made(&d.join("pkg/a.wasm")), "{mode}");
            fs::write(d.join("src/main.rs"), "saved").unwrap();
            assert!(w.saved_since(true), "{mode}");
            fs::remove_dir_all(&d).unwrap();
        }
    }

    /// A package that git does not keep is one that the service is built from
    /// all the same: what is in it is seen, not only what cargo names.
    #[test]
    fn a_package_that_git_keeps_empty_is_watched() {
        for (around, own) in [("", "*\n"), ("gen/*\n!gen/.gitkeep\n", "")] {
            let d = tree(
                "empty-package",
                &[
                    "src/main.rs",
                    "gen/.gitkeep",
                    "gen/Cargo.toml",
                    "gen/src/lib.rs",
                ],
            );
            fs::write(d.join(".gitignore"), around).unwrap();
            fs::write(d.join("gen/.gitignore"), own).unwrap();
            for new in [Watcher::new, Watcher::polling] {
                let read = BTreeSet::from([d.join("gen/src/lib.rs")]);
                let (roots, alone) = watched(&d, [&d, &d.join("gen")], &read);
                assert_eq!(roots, [d.clone(), d.join("gen")], "{around}");
                assert!(alone.files.is_empty());
                let mut w = new(vec![d.clone()]);
                let later = SystemTime::now() + Duration::from_secs(3600);
                assert!(!w.set_roots(roots, alone, later));
                for file in ["gen/Cargo.toml", "gen/src/new.rs"] {
                    fs::write(d.join(file), format!("# {}", w.mode())).unwrap();
                    assert!(w.saved_since(true), "{file}: {}", w.mode());
                    assert_eq!(next_change(&mut w).files, [d.join(file)], "{}", w.mode());
                }
            }
            fs::remove_dir_all(&d).unwrap();
        }
    }

    /// What the build read and a root showed is watched on its own once git
    /// ignores it, or a link stands in its place. And one that was away is not
    /// called unwatched when it comes.
    #[cfg(unix)]
    #[test]
    fn a_file_that_a_root_shows_no_more_asks_what_to_watch() {
        for new in [Watcher::new, Watcher::polling] {
            let d = tree(
                "shown-no-more",
                &[
                    "app/src/main.rs",
                    "app/conf/a.toml",
                    "app/b.toml",
                    "shared.toml",
                ],
            );
            let app = d.join("app");
            let read = ["src/main.rs", "conf/a.toml", "b.toml", ".env"];
            let read = read.iter().map(|p| app.join(p)).collect();
            let later = SystemTime::now() + Duration::from_secs(3600);
            let mut w = new(vec![app.clone()]);
            let mode = w.mode();
            let look = |w: &mut Watcher| {
                let (roots, alone) = watched(&app, [&app], &read);
                w.set_roots(roots, alone, later);
            };
            look(&mut w);
            // (Of the `.env` that the root shows once it is there nothing is said.)
            assert_eq!(w.watched(), std::slice::from_ref(&app));
            fs::write(app.join("src/main.rs"), "saved").unwrap();
            let files = next_change(&mut w).files;
            assert!(!w.moved(&files), "{mode}");

            fs::write(app.join("conf/.gitignore"), "*\n").unwrap();
            let files = next_change(&mut w).files;
            assert!(
                files.contains(&app.join("conf/a.toml")),
                "{mode}: {files:?}"
            );
            assert!(w.moved(&files), "{mode}");
            look(&mut w);
            fs::write(app.join("conf/a.toml"), "saved").unwrap();
            assert_eq!(
                next_change(&mut w).files,
                [app.join("conf/a.toml")],
                "{mode}"
            );

            fs::remove_file(app.join("b.toml")).unwrap();
            std::os::unix::fs::symlink("../shared.toml", app.join("b.toml")).unwrap();
            let files = next_change(&mut w).files;
            assert!(w.moved(&files), "{mode}");
            look(&mut w);
            fs::write(d.join("shared.toml"), "saved").unwrap();
            assert_eq!(next_change(&mut w).files, [app.join("b.toml")], "{mode}");

            let had = w.watched();
            fs::write(app.join(".env"), "A=1").unwrap();
            let files = next_change(&mut w).files;
            assert!(w.moved(&files), "{mode}");
            look(&mut w);
            assert!(!w.watched().contains(&app.join(".env")), "{mode}");
            assert_eq!(w.without(&had), [] as [PathBuf; 0], "{mode}");
            assert_eq!(w.without(&[d.join("shared.toml")]), [d.join("shared.toml")]);
            fs::remove_dir_all(&d).unwrap();
        }
    }

    /// A project that is to stay out of every repository, by a `*` in its own
    /// `.gitignore`, is watched like any other. One that names what git keeps
    /// is watched by that.
    #[test]
    fn a_project_that_git_ignores_all_of_is_watched() {
        let d = tree("all-ignored", &["Cargo.toml", "src/main.rs", "notes.txt"]);
        let files = |rules: &str| {
            fs::write(d.join(".gitignore"), rules).unwrap();
            let snap = Snapshot::take(std::slice::from_ref(&d));
            snap.files
                .contains_key(&d.join("src/main.rs"))
                .then(|| snap.files.contains_key(&d.join("notes.txt")))
        };
        assert_eq!(files("*\n"), Some(true));
        assert_eq!(files("*\n!.gitignore\n"), Some(true));
        assert_eq!(files("*\n!*/\n!*.rs\n"), Some(false));
        assert_eq!(files("*\n!src\n!src/main.rs\n"), Some(false));
        // What else its own file names is what it names on purpose: the log of
        // the service would start it again without end.
        assert_eq!(files("*\nnotes.txt\n"), Some(false));
        assert_eq!(files("/*\n**\nnotes.txt\n"), Some(false));
        fs::remove_dir_all(&d).unwrap();
    }

    /// Nor does a `*` in the project's own file take back what the files around
    /// it say.
    #[test]
    fn a_project_that_ignores_all_of_itself_has_the_rules_around_it() {
        let files = ["src/main.rs", "service.log", "data/a.json", "web/dist/a.js"];
        let d = tree(
            "all-around",
            &files
                .map(|f| format!("app/{f}"))
                .each_ref()
                .map(|f| f.as_str()),
        );
        fs::create_dir(d.join(".git")).unwrap();
        let app = d.join("app");
        let shown = |around: &str, own: &str| {
            fs::write(d.join(".gitignore"), around).unwrap();
            fs::write(app.join(".gitignore"), own).unwrap();
            let snap = Snapshot::take(std::slice::from_ref(&app));
            files.map(|f| snap.files.contains_key(&app.join(f)))
        };
        let code_and_front_end = [true, false, false, true];
        assert_eq!(shown("*.log\ndata/\n", "*\n"), code_and_front_end);
        assert_eq!(shown("*.log\n", "*\ndata/\n"), code_and_front_end);
        assert_eq!(
            shown("", "*\n*.log\ndata/\nweb/dist/\n"),
            [true, false, false, false]
        );
        // Those that ignore the project itself say nothing of what is in it.
        for around in ["app/\n*.log\n", "*\n"] {
            assert_eq!(
                shown(around, "data/\n"),
                [true, true, false, true],
                "{around}"
            );
        }
        // Nor what ignores all that is in it, but what else they name holds.
        for (around, own) in [
            ("app/*\n*.log\n", "data/\n"),
            ("app/*\n*.log\n", "*\ndata/\n"),
        ] {
            assert_eq!(shown(around, own), code_and_front_end, "{around}, {own}");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_directory_all_of_which_is_ignored() {
        let dist = |rules: &str| Ignore::parse(rules).empties(Path::new("web/dist"));
        for (rules, all) in [
            ("web/dist/*", Some(true)),
            ("/web/dist/**", Some(true)),
            ("*", Some(true)),
            ("web/dist/*\n!web/dist/.gitkeep\n!docs/a.md", Some(true)),
            ("web/dist/*\n!web/dist/robots.txt", Some(false)),
            ("web/dist/*\n!*.txt", Some(false)),
            ("web/dist/*\n!web/**/robots.txt", Some(false)),
            ("web/dist/*\n!web/dist/*", Some(false)),
            ("web/dist/*.js\n*.map\nd*", None),
            ("docs/*", None),
        ] {
            assert_eq!(dist(rules), all, "{rules}");
        }
    }

    /// A build script may ask to run again for a file that is not there yet, and
    /// an editor may take one away as it saves it. Once it is there the root
    /// shows it, and a save of it ends a build like any other: nothing says
    /// that the build makes it.
    #[test]
    fn a_file_that_comes_is_one_like_the_others() {
        let d = tree("come", &["src/main.rs"]);
        let main = d.join("src/main.rs");
        let late = d.join("web/new/override.css");
        fs::write(d.join(".gitignore"), "dist\n").unwrap();
        let ignored = [d.join("dist/a.js"), d.join("web/new/dist/b.js")];
        let read = [main.clone(), late.clone()]
            .into_iter()
            .chain(ignored.clone());
        let read: BTreeSet<PathBuf> = read.collect();
        let later = SystemTime::now() + Duration::from_secs(3600);
        for new in [Watcher::new, Watcher::polling] {
            let mut w = new(vec![d.clone()]);
            let mode = w.mode();
            fs::remove_file(&main).unwrap();
            let (roots, alone) = watched(&d, [&d], &read);
            w.set_roots(roots, alone, later);
            assert_eq!(next_change(&mut w).files, [&*main], "{mode}");
            fs::create_dir_all(late.parent().unwrap()).unwrap();
            for (file, text) in [(&main, "fn main() {}"), (&late, "one"), (&late, "another")] {
                fs::write(file, text).unwrap();
                assert!(w.saved_since(true), "{mode}: {}", file.display());
                assert_eq!(next_change(&mut w).files, [&**file], "{mode}");
            }
            fs::create_dir_all(d.join("dist")).unwrap();
            fs::write(&ignored[0], "made").unwrap();
            assert!(!w.saved_since(true), "{mode}");
            assert_eq!(next_change(&mut w).files, [&*ignored[0]], "{mode}");
            fs::remove_dir_all(d.join("web")).unwrap();
            fs::remove_dir_all(d.join("dist")).unwrap();
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// A file that comes or goes is told with the nearest directory that was
    /// there all the time: in a new one, the one that is around both.
    #[test]
    fn a_file_that_comes_or_goes_is_told_with_its_place() {
        let d = tree("places", &["logs/1.log", "logs/keep", "src/main.rs"]);
        let mut w = Watcher::polling(vec![d.clone()]);
        fs::remove_file(d.join("logs/1.log")).unwrap();
        fs::write(d.join("logs/2.log"), "").unwrap();
        fs::create_dir_all(d.join("out/7/js")).unwrap();
        fs::write(d.join("out/7/js/a.js"), "").unwrap();
        fs::write(d.join("src/main.rs"), "saved").unwrap();
        let told = w.look_now(&mut || {}).expect("a change");
        let want = [
            ("logs/1.log", "logs"),
            ("logs/2.log", "logs"),
            ("out/7/js/a.js", ""),
        ];
        // (With the separators of the system, and none at the end.)
        let path = |p: &str| d.join(p).components().collect::<PathBuf>();
        let want = want.map(|(file, place)| (path(file), path(place)));
        assert_eq!(told.places, BTreeMap::from(want));
        assert_eq!(told.files.len(), 4);
        let own = BTreeSet::from([d.join("logs")]);
        let is = |p: &PathBuf| is_own(&own, p, told.places.get(p));
        let own: Vec<_> = told.files.iter().filter(|p| is(p)).collect();
        assert_eq!(own, [&d.join("logs/1.log"), &d.join("logs/2.log")]);
        // One that was there is not known by its directory.
        fs::write(d.join("logs/keep"), "saved").unwrap();
        let told = w.look_now(&mut || {}).expect("a change");
        assert_eq!(told.places, BTreeMap::new());
        fs::remove_dir_all(&d).unwrap();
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

    /// The `.gitignore` of a directory below the root holds there and wins
    /// over the ones above it, and so do those of the repository around the
    /// root, unless they ignore the root itself.
    #[test]
    fn every_gitignore_of_the_repository_holds() {
        let d = tree(
            "gitignores",
            &[
                "repo/.git/HEAD",
                "repo/api/src/main.rs",
                "repo/api/out.log",
                "repo/api/keep.log",
                "repo/api/web/app.js",
                "repo/api/web/dist/app.js",
                "repo/api/web/sub/dist/app.js",
                "repo/api/web/app.log",
                "repo/api/dist/index.html",
                "repo/api/.cache/x",
                "repo/hidden/src/lib.rs",
                "repo/hidden/out.log",
            ],
        );
        fs::write(d.join("repo/.gitignore"), "*.log\n/hidden\n/api/keep\n").unwrap();
        fs::write(d.join("repo/api/.gitignore"), "!keep.log\n").unwrap();
        fs::write(d.join("repo/api/web/.gitignore"), "dist\n!app.log\n").unwrap();
        fs::write(d.join("repo/api/.cache/.gitignore"), "*\n").unwrap();
        let api = d.join("repo/api");
        let files = |root: &Path| -> Vec<String> {
            let snap = Snapshot::take(&[root.to_path_buf()]);
            let rel = |p: &PathBuf| relative(root, p).replace('\\', "/");
            snap.files.keys().map(rel).collect()
        };
        let want = [
            ".gitignore",
            "dist/index.html",
            "keep.log",
            "src/main.rs",
            "web/.gitignore",
            "web/app.js",
            "web/app.log",
        ];
        assert_eq!(files(&api), want);
        // An event about a file is judged as the look judges it.
        let mut w = Watcher::new(vec![api.clone()]);
        if w.mode() == "events" {
            while w.read_events(Duration::ZERO) {}
            fs::write(api.join("other.log"), "x").unwrap();
            fs::write(api.join("web/other.js"), "x").unwrap();
            assert_eq!(next_change(&mut w).files, [api.join("web/other.js")]);
        }
        // All of it is ignored: that says nothing of what is in it.
        assert_eq!(files(&d.join("repo/hidden")), ["out.log", "src/lib.rs"]);
        fs::remove_dir_all(&d).unwrap();
    }

    /// While git writes the files, or goes through the commits of a rebase, a
    /// change waits for the end of it. A lock that a killed git left, and a
    /// rebase that stopped at a conflict, hold nothing up.
    #[test]
    fn a_change_waits_for_git_to_be_done() {
        let d = tree("git-works", &["app/src/a.rs", "app/.git/HEAD", "main/x"]);
        let app = d.join("app");
        let git = git_dir(&app.join("src")).unwrap();
        assert_eq!(git, app.join(".git"));
        assert!(!git_works(&git));
        let long_ago = SystemTime::now() - Duration::from_secs(3600);
        let made = Instant::now();
        fs::create_dir_all(git.join("rebase-merge")).unwrap();
        assert!(git_works(&git) || made.elapsed() > GIT_STEP / 2);
        // Old, as after a stop at a conflict. (Windows opens no directory.)
        #[cfg(unix)]
        {
            let folder = fs::File::open(git.join("rebase-merge")).unwrap();
            folder.set_modified(long_ago).unwrap();
            assert!(!git_works(&git));
        }
        fs::remove_dir_all(git.join("rebase-merge")).unwrap();
        fs::write(git.join("index.lock"), "").unwrap();
        assert!(git_works(&git));

        for new in [Watcher::new, Watcher::polling] {
            let mut w = new(vec![app.clone()]);
            fs::write(git.join("index.lock"), "").unwrap();
            fs::write(app.join("src/a.rs"), w.mode()).unwrap();
            let start = Instant::now();
            let lock = git.join("index.lock");
            let done = lock.clone();
            let git = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                fs::remove_file(&done).unwrap();
            });
            assert_eq!(next_change(&mut w).files, [app.join("src/a.rs")]);
            // It is waited for no longer than for any other change.
            assert!(!lock.exists() || start.elapsed() >= MAX_SETTLE);
            git.join().unwrap();
        }
        let lock = fs::File::create(git.join("index.lock")).unwrap();
        lock.set_modified(long_ago).unwrap();
        drop(lock);
        assert!(!git_works(&git));

        // In a linked worktree git keeps them in the repository's own folder.
        fs::write(d.join("main/.git"), "gitdir: ../app/.git/worktrees/main\n").unwrap();
        assert_eq!(
            git_dir(&d.join("main")),
            Some(d.join("main/../app/.git/worktrees/main"))
        );
        fs::remove_dir_all(&d).unwrap();
    }

    /// What a build writes again with the same content is no change while it
    /// builds. With another content it is one, and so is a save without a
    /// change between two builds, which is answered with `ready`.
    #[test]
    fn a_file_a_build_writes_again_is_no_change() {
        let d = tree("same-again", &["src/main.rs", "src/made.rs"]);
        let made = d.join("src/made.rs");
        // Another time than the write before had, whatever the file system's
        // clock says.
        let mut hour = 0;
        let mut write = |text: &str| {
            fs::write(&made, text).unwrap();
            hour += 1;
            let at = SystemTime::now() - Duration::from_secs(3600 * hour);
            let file = fs::File::options().write(true).open(&made).unwrap();
            file.set_modified(at).unwrap();
        };
        for new in [Watcher::new, Watcher::polling] {
            let mut w = new(vec![d.clone()]);
            let mode = w.mode();
            write("// one");
            assert_eq!(next_change(&mut w).files, [d.join("src/made.rs")]);
            write("// one");
            assert!(!w.saved_since(true), "{mode}");
            assert!(w.look_now(&mut || {}).is_none(), "{mode}");
            write("// two");
            assert!(w.saved_since(true), "{mode}");
            assert!(w.look_now(&mut || {}).is_some(), "{mode}");
            // A save that is taken back while the build runs: the build may
            // have read it.
            write("// three");
            assert!(w.saved_since(true), "{mode}");
            write("// two");
            assert!(w.saved_since(true), "{mode}");
            assert_eq!(next_change(&mut w).files, [d.join("src/made.rs")]);
            write("// three");
            assert_eq!(next_change(&mut w).files, [d.join("src/made.rs")]);
            // As long as what a front end's build makes of its scripts.
            let long = "// four\n".repeat(100_000);
            write(&long);
            assert_eq!(next_change(&mut w).files, [d.join("src/made.rs")]);
            write(&long);
            assert!(!w.saved_since(true), "{mode}");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    /// Files known one by one, because the build read them where no look
    /// comes to: outside, behind a link, ignored by git. Each is seen when it
    /// changes, also when its directory goes and comes back, and nothing
    /// beside it is.
    #[cfg(unix)]
    #[test]
    fn files_the_build_read_are_watched_where_they_are() {
        for events in [true, false] {
            let d = tree(
                &format!("alone-{events}"),
                &[
                    "app/src/main.rs",
                    "app/dist/index.html",
                    "app/dist/other.js",
                    "common/c.rs",
                    "shared/a.sql",
                    "shared/b.sql",
                    "proto/x.proto",
                    "target/out.rs",
                ],
            );
            let app = d.join("app");
            fs::write(app.join(".gitignore"), "dist\n").unwrap();
            std::os::unix::fs::symlink("../../common", app.join("src/common")).unwrap();
            let read = [
                "src/main.rs",
                "../shared/a.sql",
                "../shared/gone.sql",
                "src/common/c.rs",
                "dist/index.html",
                "dist/seed.db",
                "../proto",
                "..",
            ];
            let read = read.iter().map(|p| plain(&app.join(p))).collect();
            let (roots, alone) = watched(&app, [&app], &read);
            assert_eq!(roots, [app.clone(), d.join("proto")]);
            let files: Vec<_> = alone.files.keys().cloned().collect();
            let want = [
                app.join("dist/index.html"),
                app.join("src/common/c.rs"),
                d.join("shared/a.sql"),
                d.join("shared/gone.sql"),
            ];
            assert_eq!(files, want);

            let mut w = if events {
                Watcher::new(vec![app.clone()])
            } else {
                Watcher::polling(vec![app.clone()])
            };
            let mode = w.mode();
            let later = SystemTime::now() + Duration::from_secs(3600);
            assert!(!w.set_roots(roots.clone(), alone, later));
            for (save, told) in [
                ("shared/a.sql", "shared/a.sql"),
                ("shared/gone.sql", "shared/gone.sql"),
                ("common/c.rs", "app/src/common/c.rs"),
                ("app/dist/index.html", "app/dist/index.html"),
                ("proto/x.proto", "proto/x.proto"),
                ("app/src/main.rs", "app/src/main.rs"),
            ] {
                fs::write(d.join(save), "saved").unwrap();
                assert_eq!(next_change(&mut w).files, [d.join(told)], "{mode}");
            }
            fs::write(d.join("shared/b.sql"), "saved").unwrap();
            fs::write(d.join("app/dist/other.js"), "saved").unwrap();
            assert!(w.look_now(&mut || {}).is_none(), "{mode}");
            // Three times: changes without an event would end the events.
            for i in 0..3 {
                fs::remove_dir_all(app.join("dist")).unwrap();
                assert_eq!(next_change(&mut w).files, [app.join("dist/index.html")]);
                fs::create_dir_all(app.join("dist")).unwrap();
                fs::write(app.join("dist/index.html"), format!("again {i}")).unwrap();
                assert_eq!(next_change(&mut w).files, [app.join("dist/index.html")]);
            }
            assert_eq!(w.mode(), mode, "{:?}", w.take_notes());
            // A link that leads elsewhere is to be followed again.
            let linked = [app.join("src/common/c.rs"), d.join("shared/a.sql")];
            assert!(!w.alone().moved(&linked));
            fs::remove_file(app.join("src/common")).unwrap();
            std::os::unix::fs::symlink("../../proto", app.join("src/common")).unwrap();
            assert!(w.alone().moved(&linked));

            // The next build reads less: what it leaves out is not told as
            // gone, and what is kept is as it was seen.
            fs::write(d.join("shared/a.sql"), "not told yet").unwrap();
            let read = BTreeSet::from([d.join("shared/a.sql")]);
            let (roots, alone) = watched(&app, [&app], &read);
            assert!(w.set_roots(roots, alone, later));
            let c = w.look_now(&mut || {}).expect("the save before");
            assert_eq!(c.files, [d.join("shared/a.sql")], "{mode}");
            fs::remove_dir_all(&d).unwrap();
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
            assert!(w.set_roots(roots.to_vec(), Alone::default(), began));
            assert_eq!(w.mode(), mode, "{:?}", w.take_notes());
            assert_eq!(w.roots(), roots);
            let c = w.look_now(&mut || {}).expect("the two changes");
            assert_eq!(c.files, [d.join("app/a.rs"), d.join("shared/new.rs")]);
            assert!(!w.set_roots(roots.to_vec(), Alone::default(), began));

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
            assert!(!w.set_roots(app, Alone::default(), began));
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

        // The look is at the one file an event names, however many there
        // are, and at all of them after one about a directory.
        fed.source().touched();
        fs::write(d.join("src/main.rs"), "fn main() {  }").unwrap();
        fs::write(d.join("src/api/mod.rs"), "// saved").unwrap();
        fed.tell("src/main.rs", SAVED);
        let c = fed.w.next(POLL).expect("the save that was told");
        assert_eq!(c.files, [d.join("src/main.rs")]);
        fed.tell("src/api", DIR);
        let c = fed.w.next(POLL).expect("the other one");
        assert_eq!(c.files, [d.join("src/api/mod.rs")]);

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

    /// Only the files that the build read are asked then, once they are
    /// known: another one saved meanwhile is told by its event, and so is one
    /// that the service writes itself, which no build is given up for.
    #[test]
    fn a_late_look_is_at_what_the_build_read() {
        let d = project(
            "fsevents-read",
            &[
                ("src/main.rs", "fn main() {}"),
                ("notes.md", ""),
                ("app.log", ""),
                ("Cargo.lock", ""),
            ],
        );
        let mut fed = Fed::new(&d);
        let read: BTreeSet<PathBuf> = [d.join("src/main.rs"), d.join("gone.sql")].into();
        fed.w.know(&read, &[d.join("app.log")].into());
        fs::write(d.join("notes.md"), "saved").unwrap();
        assert!(!fed.w.saved_since(true));
        // An event of another file says nothing about these.
        fs::write(d.join("Cargo.lock"), "# built").unwrap();
        fs::write(d.join("src/main.rs"), "fn main() { }").unwrap();
        fed.tell("Cargo.lock", SAVED);
        assert!(fed.w.saved_since(true));
        fed.tell("src/main.rs", SAVED);
        fed.tell("notes.md", SAVED);
        let c = fed.w.look_now(&mut || {}).expect("the saves");
        let told = ["Cargo.lock", "notes.md", "src/main.rs"].map(|f| d.join(f));
        assert_eq!(c.files, told);

        fs::write(d.join("app.log"), "started").unwrap();
        fed.tell("app.log", SAVED);
        assert!(!fed.w.saved_since(true));
        // Whether that is a change is for the caller to say.
        let c = fed.w.next(Duration::ZERO).expect("the log");
        assert_eq!(c.files, [d.join("app.log")]);

        // Of files that are not among the watched ones nothing is known.
        fed.w.know(&[d.join("gone.sql")].into(), &BTreeSet::new());
        fs::write(d.join("notes.md"), "again").unwrap();
        assert!(fed.w.saved_since(true));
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

    /// A file known one by one is told by the path it is known by when the
    /// event names its real one, and an event about a directory on the way to
    /// it asks for a look.
    #[cfg(unix)]
    #[test]
    fn fsevents_tell_of_files_known_one_by_one() {
        let d = project(
            "fsevents-alone",
            &[
                ("app/.gitignore", "dist\n"),
                ("app/src/main.rs", ""),
                ("app/dist/index.html", ""),
                ("common/c.rs", ""),
            ],
        );
        let app = d.join("app");
        std::os::unix::fs::symlink("../../common", app.join("src/common")).unwrap();
        let mut fed = Fed::within(&d, &app);
        fed.asks();
        fed.tell("app/dist/index.html", SAVED);
        assert!(!fed.asks(), "nobody reads it yet");
        let read = ["src/common/c.rs", "dist/index.html"].map(|p| app.join(p));
        let (roots, alone) = watched(&app, [&app], &BTreeSet::from(read));
        let later = SystemTime::now() + Duration::from_secs(3600);
        assert!(!fed.w.set_roots(roots, alone, later));
        assert_eq!(
            *fed.over.lock().unwrap(),
            ["app", "common"].map(|p| fed.real.join(p))
        );
        fed.asks();
        for (event, flags) in [
            ("app/dist/other.js", SAVED),
            ("common/other.rs", SAVED),
            ("common/deep/c.rs", SAVED),
        ] {
            fed.tell(event, flags);
            // One beside it may ask for a look, which finds nothing.
            assert!(fed.w.next(Duration::ZERO).is_none(), "{event}");
        }
        for (event, flags) in [
            ("app/dist", CREATED | DIR),
            ("app/dist", flag::MUST_SCAN_SUBDIRS),
            ("common", flag::ITEM_RENAMED | DIR),
        ] {
            fed.tell(event, flags);
            assert!(fed.asks(), "{event}");
        }
        fs::write(d.join("common/c.rs"), "// saved").unwrap();
        fed.tell("common/c.rs", SAVED);
        let c = fed.w.next(POLL).expect("the save");
        assert_eq!(c.files, [app.join("src/common/c.rs")]);
        // Known to be complete by the path the look knows.
        fed.tell("common/c.rs", SAVED);
        assert!(!fed.source().still_written(&c.files));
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
                _: Vec<(PathBuf, Rules)>,
                _: &Arc<Alone>,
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
                _: Vec<(PathBuf, Rules)>,
                _: &Arc<Alone>,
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
        assert!(!fed
            .w
            .set_roots(roots.to_vec(), Alone::default(), SystemTime::now()));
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
            let of: BTreeSet<_> = touched.iter().filter_map(|p| deepest(&roots, p)).collect();
            assert_eq!(of, expected.iter().collect(), "{path}");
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
        assert!(!fed
            .w
            .set_roots(roots.to_vec(), Alone::default(), SystemTime::now()));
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

    /// A root inside another needs no other stream, but its own rules: the
    /// ones around it ignore all that is in it.
    #[test]
    fn a_root_that_git_keeps_empty_has_its_events() {
        let d = project(
            "fsevents-empty",
            &[
                (".gitignore", "web/dist/*\n!web/dist/.gitkeep\n"),
                ("src/main.rs", ""),
                ("web/dist/.gitkeep", ""),
                ("web/dist/index.html", ""),
            ],
        );
        // As cargo names a project. macOS has its temporary files behind a link.
        let d = resolved(&d);
        let mut fed = Fed::new(&d);
        fed.tell("web/dist/index.html", SAVED);
        assert!(!fed.asks());
        let read = BTreeSet::from([d.join("web/dist")]);
        let (roots, alone) = watched(&d, [&d], &read);
        assert_eq!(roots, [d.clone(), d.join("web/dist")]);
        assert!(!fed.w.set_roots(roots, alone, SystemTime::now()));
        assert_eq!(*fed.over.lock().unwrap(), [fed.real.clone()]);
        fed.asks();
        for (path, flags) in [
            ("web/dist/index.html", SAVED),
            ("web/dist/new.js", CREATED | SAVED),
            ("src/main.rs", SAVED),
        ] {
            fed.tell(path, flags);
            assert!(fed.asks(), "{path}");
        }
        // It may go, and come again: the same stream.
        let index = d.join("web/dist/index.html");
        let streams = fed.streams.lock().unwrap().len();
        fs::remove_dir_all(d.join("web/dist")).unwrap();
        fed.tell("web/dist", flag::ITEM_REMOVED | DIR);
        assert!(next_change(&mut fed.w).files.contains(&index));
        fs::create_dir(d.join("web/dist")).unwrap();
        fs::write(&index, "made").unwrap();
        fed.tell("web/dist", CREATED | DIR);
        assert_eq!(next_change(&mut fed.w).files, std::slice::from_ref(&index));
        // Or with the directory around it, which is all that is told then.
        let away = d.with_extension("away");
        for (from, to) in [(d.join("web"), away.clone()), (away, d.join("web"))] {
            fs::rename(from, to).unwrap();
            fed.tell("web", flag::ITEM_RENAMED | DIR);
            assert_eq!(next_change(&mut fed.w).files, std::slice::from_ref(&index));
        }
        assert_eq!(fed.w.mode(), "events", "{:?}", fed.w.take_notes());
        assert_eq!(fed.streams.lock().unwrap().len(), streams);

        // The build reads it no more.
        assert!(!fed
            .w
            .set_roots(vec![d.clone()], Alone::default(), SystemTime::now()));
        fed.asks();
        fed.tell("web/dist/index.html", SAVED);
        assert!(!fed.asks());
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
        let yes = |p: &str, dir: bool| ig.says(Path::new(p), dir) == Some(true);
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
