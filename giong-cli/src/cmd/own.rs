//! Telling a save from what the project writes itself.
//!
//! A service may write a file of the project as it starts or ends (a log, a
//! pid file, the state it keeps), and a build script as it runs. That is a
//! change to build or start again for, which writes the file again: `giong
//! dev` would go on without end. No system says which process wrote a file,
//! so [`Own`] goes by when that was:
//!
//! - What was written in a [`Span`], while the service started or ended or a
//!   build script ran, may be the project's own work, and is built for all
//!   the same. What was written at any other time is a save.
//! - What keeps `giong dev` going is written in every span of a kind. A file
//!   that was written in [`OWN_AFTER`] of them in a row, with no save of any
//!   file in between, is the project's own. From then on it is left out when
//!   it is written in a span, and only then. `giong dev` says so once, and
//!   `giong dev status` and `wait` name it.
//! - From the fourth in a row on, the files are left alone for a while before
//!   they are built for: a little longer than it took from one time they were
//!   written to the next ([`WAIT`], [`LONGEST_WAIT`]). Whoever saves again and
//!   again while a slow service starts saves in that time too.
//! - The files that the build reads, and the settings, may only be the work of
//!   a build script: no service is taken for the one who writes its code. A
//!   directory that a build script asks for as a whole says nothing about the
//!   files in it.
//! - A build or a start that was given up for a change says nothing about who
//!   wrote what meanwhile. A start that hangs is one that somebody mends.
//!
//! A service can take all of its grace to end, when a page that is open in a
//! browser holds a connection, and somebody saves in that time. So only its
//! last words may be its work, those within [`LAST_WORDS`] of when it had
//! ended. Until that is known, what was written may be either. When it is
//! asked to end, the next one has just begun to serve, and both may have
//! something to write then ([`FIRST_WORDS`]). Somebody may save in such a
//! moment as well, and more often than in a start. That is why these need
//! more in a row ([`AFTER_WAIT`]), and so does a start once something was
//! written in the wait for it. A file that is known for the starts, and was
//! never written in these other moments, is still built for when it is saved
//! in the first ones, or after `giong dev wait` has said that a build serves.
//!
//! What this cannot tell from the work of a service is a program that saves
//! a file the build does not read each time as soon as the new build answers,
//! or like clockwork while an open page holds each build, or every so many
//! seconds, more than [`LONGEST_WAIT`] and less than a start takes. Its saves
//! are known for what they are, though, once `giong dev wait` has said that a
//! build serves. That is also why the last line of a service is not learned
//! while a program asks `giong dev wait` again and again from the first start
//! on. And what a service writes later than all that is a save:
//! `giong dev` says what to do about a file that comes the same time after
//! each start ([`LATER_AFTER`]).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::watch::{is_own, Changes, RESCAN};

/// In how many starts, or runs of the build scripts, in a row a file has to be
/// written before it is taken for the project's own.
const OWN_AFTER: usize = 5;
/// How many of them have to come after the first wait: starts and scripts, and
/// ends of builds. Somebody who saves every few seconds may do so just before
/// one ends each time, as each lives equally long. The waits put an end to
/// that, but only for the builds that were asked to end after them.
const AFTER_WAIT: [u32; 2] = [1, 4];
/// How long a change waits for a save at least and at most, when it may soon
/// be known for the project's work. (Each span after the first wait makes it a
/// second more.) A save in the [`FIRST_WORDS`] does not end the wait.
const WAIT: Duration = Duration::from_secs(5);
const LONGEST_WAIT: Duration = Duration::from_secs(12);
/// How long before it has ended a service writes what it has to say about that.
const LAST_WORDS: Duration = Duration::from_secs(1);
/// How long after a build began to serve, and the one before was asked to end,
/// each of them writes what it has to say about that. With 2 s, one in sixty of
/// the ways to save that the tests go through is taken for the service.
const FIRST_WORDS: Duration = Duration::from_millis(1500);
/// A file that was written later than all of the above, but so many times the
/// same time after a start, give or take, may be the service's.
pub const LATER_AFTER: u32 = 8;
const LATER_WITHIN: Duration = Duration::from_millis(500);
/// How far the clock of a file system may run behind the system's.
const BEHIND: Duration = Duration::from_millis(20);
/// The spans kept: all of a row, though each start in it may have been given up
/// a few times and each build has scripts. What was written in one that is gone
/// would be a save.
const KEPT: usize = 256;

/// What `giong dev` ran in a [`Span`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum What {
    /// The scripts of a build.
    Script,
    Start,
    /// The first moments of a build that serves, in which the one before is
    /// asked to end.
    First,
    /// All the time that it took to end.
    End,
}

/// A time in which something that `giong dev` runs may have written files.
#[derive(Debug)]
struct Span {
    what: What,
    from: SystemTime,
    /// When it was last seen to go on, and when it was over.
    seen: SystemTime,
    to: Option<SystemTime>,
    given_up: bool,
}

/// Whether a file was written by what ran in a span.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Wrote {
    No,
    /// Not known before the build has ended.
    Open,
    Maybe,
}

/// How long a row of spans is that a file was written in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Count {
    Short,
    /// Long enough to leave the files alone for a while, and how many of the
    /// spans came after the first time.
    Long(u32),
    Enough,
}

impl Span {
    /// Whether it went on at `at`. For a file that the build reads (`code`)
    /// only the build scripts did.
    fn has(&self, at: SystemTime, code: bool) -> bool {
        let may = !code || self.what == What::Script;
        may && self.from <= at && self.to.map_or(true, |to| at <= to)
    }

    /// Whether what was written at `at` may be its work.
    fn wrote(&self, at: SystemTime, code: bool) -> Wrote {
        let late = self.what != What::End || self.seen <= at + LAST_WORDS;
        match self.to {
            _ if !late || !self.has(at, code) => Wrote::No,
            None => Wrote::Open,
            Some(_) => Wrote::Maybe,
        }
    }
}

/// What to do about a change.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Sorted {
    /// The files to build or to start again for.
    pub files: Vec<PathBuf>,
    /// Whether one of them is a save for sure.
    pub saved: bool,
    /// How long to wait for a save before that.
    pub wait: Option<Duration>,
    /// What is the project's own from now on: files, and directories in
    /// which files with other names come and go.
    pub learned: BTreeSet<PathBuf>,
    /// What has changed some time after each of the last [`LATER_AFTER`]
    /// starts, how long, and is a save all the same.
    pub later: Vec<(PathBuf, Duration)>,
}

/// What was written some time after a start, and after how many of them.
#[derive(Debug)]
struct Later {
    starts: u32,
    last: SystemTime,
    /// The least and the most time that was.
    after: [Duration; 2],
    /// Whether it was said ([`Sorted::later`]).
    told: bool,
}

/// What the project writes itself, and what may be so.
#[derive(Debug, Default)]
pub struct Own {
    /// The latest last.
    spans: VecDeque<Span>,
    /// When `giong dev wait` was last told that a build serves.
    answered: Option<SystemTime>,
    /// When each file was written since the last save, and for a directory
    /// when files came into it or went from it.
    written: BTreeMap<PathBuf, BTreeSet<SystemTime>>,
    /// How long the changes since then wait, once one had to, and when that one
    /// was made: the next are further apart for the wait alone.
    wait: Option<(SystemTime, Duration)>,
    /// See [`Sorted::later`].
    later: BTreeMap<PathBuf, Later>,
    named: BTreeSet<PathBuf>,
    own: BTreeSet<PathBuf>,
    /// Those of them that are written in the first moments of a build too, and
    /// in the last of one. The others may be saved as soon as a build serves.
    first: BTreeSet<PathBuf>,
    last: BTreeSet<PathBuf>,
}

impl Own {
    /// See [`Sorted::learned`].
    pub fn named(&self) -> &BTreeSet<PathBuf> {
        &self.named
    }

    /// These, and the files that came into one of the directories: such a
    /// file is known by its path when it is written again.
    pub fn files(&self) -> &BTreeSet<PathBuf> {
        &self.own
    }

    fn span(&mut self, what: What, from: SystemTime, to: Option<SystemTime>, given_up: bool) {
        self.spans.push_back(Span {
            what,
            from,
            seen: to.unwrap_or(from),
            to,
            given_up,
        });
        if self.spans.len() > KEPT {
            // One that goes on is needed until it has ended.
            let over = self.spans.iter().position(|s| s.to.is_some());
            over.and_then(|i| self.spans.remove(i));
        }
    }

    /// The last script of a build that began at `from` ran until `to`.
    pub fn scripts_ran(&mut self, from: SystemTime, to: SystemTime, given_up: bool) {
        self.span(What::Script, from, Some(to), given_up);
    }

    /// A start that began at `from` is over.
    pub fn started(&mut self, from: SystemTime, given_up: bool) {
        self.start(from - BEHIND, SystemTime::now(), given_up);
    }

    fn start(&mut self, from: SystemTime, to: SystemTime, given_up: bool) {
        self.span(What::Start, from, Some(to), given_up);
        if !given_up {
            self.span(What::First, to, Some(to + FIRST_WORDS), false);
        }
    }

    /// A build is asked to end: the time by which [`Own::ends`] knows it.
    pub fn asked_to_end(&mut self) -> SystemTime {
        let from = SystemTime::now() - BEHIND;
        self.span(What::End, from, None, false);
        from
    }

    /// The build that was asked to end at `asked` still `lives`, or not.
    pub fn ends(&mut self, asked: SystemTime, lives: bool) {
        let now = SystemTime::now();
        for span in self.spans.iter_mut().filter(|s| s.from == asked) {
            match lives {
                true => span.seen = now,
                false => span.to = Some(now),
            }
        }
    }

    /// A build that nobody asked to was found to have ended.
    pub fn ended(&mut self) {
        let now = SystemTime::now();
        self.span(What::End, now - LAST_WORDS, Some(now), false);
    }

    /// `giong dev wait` is told now that a build serves.
    pub fn answered(&mut self) {
        self.answered = Some(SystemTime::now());
    }

    /// Whether `giong dev wait` was told between `from` and `at` that a build
    /// serves. What is written then is known to be written after the look at
    /// the files that this took.
    fn told(&self, from: SystemTime, at: SystemTime) -> bool {
        self.answered.is_some_and(|a| from <= a && a <= at)
    }

    /// Whether what was written at `at` may be the project's work.
    fn wrote(&self, at: SystemTime, code: bool) -> Wrote {
        let spans = self.spans.iter().filter(|s| !self.told(s.from, at));
        spans.map(|s| s.wrote(at, code)).max().unwrap_or(Wrote::No)
    }

    /// When the files of `changes` went that are gone, which no system says:
    /// with the last one written, or when there is none, in the span that was
    /// over just before the change was told.
    fn went(&self, changes: &Changes) -> SystemTime {
        let written = changes.written.values().flatten().max().copied();
        let told = SystemTime::now() - changes.seen_at.elapsed();
        let over = self.spans.iter().filter_map(|s| s.to);
        let over = over.filter(|to| *to <= told && told <= *to + RESCAN);
        let over = over.filter(|to| !self.told(*to, told)).max();
        written.or(over).unwrap_or(told)
    }

    /// What to do about `changes`. `code` says of which files no service is
    /// the author.
    pub fn sort(&mut self, changes: &Changes, code: &dyn Fn(&Path) -> bool) -> Sorted {
        let went = BTreeSet::from([self.went(changes)]);
        // The clock may have been set back since.
        self.wait = self.wait.filter(|(from, _)| *from <= SystemTime::now());
        // New names each time are new entries each time.
        let oldest = self.spans.front().map(|s| s.from);
        self.later.retain(|_, later| Some(later.last) >= oldest);
        let mut sorted = Sorted::default();
        let mut save = None;
        for path in &changes.files {
            let (code, place) = (code(path), self.place(changes, path));
            let times = changes.written.get(path).unwrap_or(&went);
            let has = |at: &SystemTime| self.has(path, place.as_ref(), *at, code);
            if is_own(&self.own, path, place.as_ref()) && times.iter().all(has) {
                // Known by its path when it is written again.
                for own in [&mut self.own, &mut self.first, &mut self.last] {
                    own.extend(is_own(own, path, place.as_ref()).then(|| path.clone()));
                }
                continue;
            }
            sorted.files.push(path.clone());
            let wrote = |at: &&SystemTime| self.wrote(**at, code);
            let saves = times.iter().filter(|at| wrote(at) == Wrote::No);
            save = save.max(saves.max().copied());
            let later = times.iter().find(|at| !code && wrote(at) != Wrote::Maybe);
            // A file is known by its path, and by its directory when the next
            // one has another name.
            let known = self.own.contains(path) || !self.written.contains_key(path);
            let names = [Some(path.clone()), place.filter(|_| known)];
            let names: Vec<PathBuf> = names.into_iter().flatten().collect();
            if let Some(at) = later {
                sorted.later.extend(self.is_later(path, *at));
            }
            for name in names {
                self.written.entry(name).or_default().extend(times);
            }
        }
        sorted.saved = save.is_some();
        // What was written while a build ended may have turned out to be a
        // save by now.
        let before = self.written.values().flatten();
        let saves = before.filter(|at| self.wrote(**at, false) == Wrote::No);
        if let Some(save) = save.max(saves.max().copied()) {
            self.written.retain(|_, times| {
                times.retain(|at| *at > save);
                !times.is_empty()
            });
            self.wait = None;
        }
        let mut files = std::mem::take(&mut sorted.files);
        files.retain(|path| {
            let names = [self.place(changes, path), Some(path.clone())];
            let rows = names
                .into_iter()
                .flatten()
                .map(|name| (self.row(&name), name));
            let Some((row, name)) = rows.max_by_key(|(row, _)| *row) else {
                return true;
            };
            if let Count::Long(after) = row {
                // Another time each time: else saves that come every so many
                // seconds may fall at the same moment of each round.
                let wait = self
                    .wait
                    .map_or_else(|| self.pause(&name), |(_, wait)| wait);
                let wait = wait + Duration::from_secs(after.into());
                sorted.wait = sorted.wait.max(Some(wait));
            }
            if row == Count::Enough {
                // For a directory, what a file that came into it was written
                // at besides. One that was there all along may be a person's.
                let came = self.written.get(&name);
                let new = |(p, at): &(&PathBuf, &BTreeSet<SystemTime>)| {
                    let below = **p != name && p.starts_with(&name);
                    below && came.is_some_and(|came| !came.is_disjoint(at))
                };
                let files = || self.written.iter().filter(new).map(|(p, _)| p);
                let also = |what| {
                    let one = |name: &Path| self.has_one(what, name);
                    self.row_of(what, &name) > Count::Short || one(&name) || files().any(|p| one(p))
                };
                let (first, last) = (also(What::First), also(What::End));
                for (also, own) in [(first, &mut self.first), (last, &mut self.last)] {
                    own.extend([&name, path].into_iter().filter(|_| also).cloned());
                }
                self.own.insert(path.clone());
                sorted.learned.insert(name);
            }
            row != Count::Enough
        });
        sorted.files = files;
        // What each build may have written as it ended is known in the end: no
        // advice is needed.
        let mut late = std::mem::take(&mut sorted.later);
        late.retain(|(name, _)| self.row(name) == Count::Short);
        for (name, _) in &late {
            self.later.entry(name.clone()).and_modify(|l| l.told = true);
        }
        sorted.later = late;
        let last = went.last().copied();
        self.wait = self.wait.or(last.zip(sorted.wait));
        self.written
            .retain(|name, _| !sorted.learned.contains(name));
        self.own.extend(sorted.learned.iter().cloned());
        self.named.extend(sorted.learned.iter().cloned());
        sorted
    }

    /// The directory that `path` came into or went from, or the one that is
    /// known for its files and into which it came before.
    fn place(&self, changes: &Changes, path: &Path) -> Option<PathBuf> {
        let mut above = path.ancestors().skip(1);
        let known = || above.find_map(|dir| self.named.get(dir));
        let known = self.own.contains(path).then(known).flatten();
        changes.places.get(path).or(known).cloned()
    }

    /// Whether `name` was written in the last or the first moments of a build
    /// (`what`) and at no other time that would explain it as well. A file that
    /// is known for the starts has no row of these yet, but one of them is seen
    /// by itself, in the wait before the last start.
    fn has_one(&self, what: What, name: &Path) -> bool {
        self.written.get(name).into_iter().flatten().any(|at| {
            let may = |s: &Span| s.wrote(*at, false) == Wrote::Maybe;
            let by = |what| self.spans.iter().any(|s| s.what == what && may(s));
            let starts = by(What::Script) || by(What::Start);
            by(what) && !starts && (what == What::End || !by(What::End))
        })
    }

    /// Whether what one of the project's own files held at `at` is its work.
    fn has(&self, path: &Path, place: Option<&PathBuf>, at: SystemTime, code: bool) -> bool {
        let first = is_own(&self.first, path, place);
        let last = is_own(&self.last, path, place);
        self.spans.iter().any(|s| {
            let may = match s.what {
                What::Script | What::Start => true,
                What::First => first,
                What::End => last || !self.told(s.from, at),
            };
            may && s.has(at, code)
        })
    }

    /// Counts `path`, which was written at `at`, some time after the last start,
    /// and the directory of a file that is new. See [`Sorted::later`].
    fn is_later(&mut self, path: &Path, at: SystemTime) -> Vec<(PathBuf, Duration)> {
        let starts = self.spans.iter().rev();
        let starts = starts.filter(|s| s.what == What::Start && !s.given_up);
        let start = starts.filter_map(|s| s.to).find(|to| *to <= at);
        // Whoever was told that the build serves saves after that.
        let start = start.filter(|to| !self.told(*to, at));
        let dir = path.parent().filter(|_| !self.later.contains_key(path));
        let mut often = vec![];
        for name in [Some(path), dir].into_iter().flatten() {
            let Some(last) = start else {
                self.later.remove(name);
                continue;
            };
            let after = at.duration_since(last).unwrap_or_default();
            let first = Later {
                starts: 0,
                last: SystemTime::UNIX_EPOCH,
                after: [after; 2],
                told: false,
            };
            let later = self.later.entry(name.to_path_buf()).or_insert(first);
            if later.last == last {
                continue;
            }
            let [least, most] = later.after;
            let both = [least.min(after), most.max(after)];
            let same = both[1] - both[0] <= LATER_WITHIN;
            *later = match same {
                true => Later {
                    starts: later.starts + 1,
                    last,
                    after: both,
                    told: later.told,
                },
                false => Later {
                    starts: 1,
                    last,
                    after: [after; 2],
                    told: false,
                },
            };
            let tell = later.starts >= LATER_AFTER && !later.told;
            often.extend(tell.then(|| (name.to_path_buf(), after)));
        }
        often
    }

    /// How long to wait for the next save of `name`, if its times are saves.
    fn pause(&self, name: &Path) -> Duration {
        let times = || self.written.get(name).into_iter().flatten();
        let pauses = times().zip(times().skip(1));
        let pauses = pauses.filter_map(|(one, next)| next.duration_since(*one).ok());
        let longest = pauses.max().unwrap_or_default().as_secs() + 4;
        Duration::from_secs(longest).clamp(WAIT, LONGEST_WAIT)
    }

    /// The longest row of spans of one kind, up to the last one, that `name`
    /// was written in.
    fn row(&self, name: &Path) -> Count {
        let kinds = [What::Script, What::Start, What::First, What::End];
        let rows = kinds.map(|what| self.row_of(what, name));
        rows.into_iter().max().unwrap_or(Count::Short)
    }

    fn row_of(&self, what: What, name: &Path) -> Count {
        let Some(times) = self.written.get(name) else {
            return Count::Short;
        };
        let has = |s: &Span, wrote| times.iter().any(|at| s.wrote(*at, false) == wrote);
        let waited = |at: SystemTime| self.wait.is_some_and(|(from, _)| from < at);
        // What was written after a wait had begun, in no start and not at once
        // when a build was asked to end, may be a save, also when one that had
        // been open for long ended then.
        let short = |s: &&Span| s.what != What::End;
        let mut later = times.iter().filter(|at| waited(**at));
        let saved = later.any(|at| !self.spans.iter().filter(short).any(|s| s.has(*at, false)));
        let [starts, ends] = AFTER_WAIT;
        let enough = match what {
            What::Script | What::Start if !saved => starts,
            _ => ends,
        };
        let spans = || self.spans.iter().rev().filter(|s| s.what == what);
        // One that is not over yet is only a reason to wait.
        let open = spans().any(|s| has(s, Wrote::Open));
        let over = spans().filter(|s| s.to.is_some() && !s.given_up);
        let over = over.take_while(|s| has(s, Wrote::Maybe));
        let over: Vec<bool> = over.map(|s| waited(s.from + BEHIND)).collect();
        let after = over.iter().map(|waited| u32::from(*waited)).sum();
        match over.len() {
            n if after >= enough && n >= OWN_AFTER - 1 + enough as usize => Count::Enough,
            n if n + usize::from(open) >= OWN_AFTER - 1 => Count::Long(after),
            _ => Count::Short,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// A project in which builds and saves follow one another by a clock of
    /// the test's own, in seconds.
    #[derive(Default)]
    struct Row {
        own: Own,
        saved: bool,
        wait: Option<Duration>,
        later: Vec<(PathBuf, Duration)>,
    }

    /// What comes of a change: the files to build for, whether that waits,
    /// and what is the project's own from then on.
    type Told = (Vec<String>, bool, Vec<String>);

    fn at(seconds: f64) -> SystemTime {
        // In the past, as the times are that files have.
        SystemTime::UNIX_EPOCH + Duration::from_secs_f64(1_000_000.0 + seconds)
    }

    fn path(file: &str) -> PathBuf {
        Path::new("project").join(file)
    }

    fn list(files: &[&str]) -> Vec<String> {
        files.iter().map(|f| f.to_string()).collect()
    }

    fn built(files: &[&str]) -> Told {
        (list(files), false, vec![])
    }

    impl Row {
        fn start(&mut self, from: f64, to: f64) {
            self.own.start(at(from), at(to), false);
        }

        /// A build that is asked to end, was last seen to live at `lived`,
        /// and had ended by `to`.
        fn end(&mut self, from: f64, lived: f64, to: Option<f64>) {
            self.own
                .spans
                .retain(|s| s.from != at(from) || s.what != What::End);
            self.own.span(What::End, at(from), to.map(at), false);
            self.own.spans.back_mut().unwrap().seen = at(lived);
        }

        /// A change of `files`: when each was written, not at all when it is
        /// gone, and the directory it came into or went from.
        fn told(&mut self, files: &[(&str, &[f64], Option<&str>)]) -> Told {
            let written = files.iter().filter(|(_, times, _)| !times.is_empty());
            let written = written.map(|(f, times, _)| (path(f), times.iter().map(|t| at(*t))));
            let places = files.iter();
            let places = places.filter_map(|(f, _, dir)| Some((path(f), path((*dir)?))));
            let changes = Changes {
                files: files.iter().map(|(f, ..)| path(f)).collect(),
                places: places.collect(),
                written: written.map(|(f, times)| (f, times.collect())).collect(),
                seen_at: Instant::now(),
            };
            let code = |p: &Path| p.extension().is_some_and(|e| e == "rs");
            let sorted = self.own.sort(&changes, &code);
            (self.saved, self.wait) = (sorted.saved, sorted.wait);
            self.later.extend(sorted.later);
            let shown = |p: &PathBuf| {
                let rel = p.strip_prefix("project").unwrap();
                rel.display().to_string().replace('\\', "/")
            };
            (
                sorted.files.iter().map(shown).collect(),
                sorted.wait.is_some(),
                sorted.learned.iter().map(shown).collect(),
            )
        }
    }

    /// A log that the service writes at each start: built for four times, the
    /// last one after a wait, and then left out, but for a save at any other
    /// time.
    #[test]
    fn what_each_start_writes_is_left_out_after_a_wait() {
        let mut row = Row::default();
        for start in 0..5 {
            let from = f64::from(start) * 10.0;
            row.start(from, from + 1.0);
            let want = match start {
                0..=2 => built(&["app.log"]),
                3 => (list(&["app.log"]), true, vec![]),
                _ => (vec![], false, list(&["app.log"])),
            };
            let told = row.told(&[("app.log", &[from + 0.7], None)]);
            assert_eq!(told, want, "start {start}");
        }
        row.start(50.0, 51.0);
        assert_eq!(row.told(&[("app.log", &[50.7], None)]), built(&[]));
        // With a page that somebody saved meanwhile: that one counts.
        let both: [(_, &[f64], _); 2] = [("app.log", &[50.7], None), ("page.html", &[50.9], None)];
        assert_eq!(row.told(&both), built(&["page.html"]));
        // Also as soon as the build serves, when the service has not written
        // there at that time.
        for save in [51.2, 55.0] {
            assert_eq!(row.told(&[("app.log", &[save], None)]), built(&["app.log"]));
        }
    }

    /// The same for one that has more to say once it serves: no save then can
    /// be told from that, and any later one can.
    #[test]
    fn what_each_build_writes_as_it_begins_to_serve_is_left_out_too() {
        let mut row = Row::default();
        let mut known = vec![];
        for start in 0..12 {
            let from = f64::from(start) * 20.0;
            row.start(from, from + 1.0);
            let (files, _, own) = row.told(&[("app.log", &[from + 0.7, from + 1.3], None)]);
            assert_eq!(files.is_empty(), start >= 4, "start {start}");
            known.extend(own);
        }
        assert_eq!(known, list(&["app.log"]));
        assert_eq!(row.told(&[("app.log", &[222.0], None)]), built(&[]));
        assert_eq!(
            row.told(&[("app.log", &[222.8], None)]),
            built(&["app.log"])
        );
    }

    /// Who writes the file in [`runs`].
    #[derive(Clone, Copy, Debug)]
    enum Writer {
        /// Somebody who saves it every so many ticks.
        Person(u32),
        /// The service: so many ticks after it was started, and with the last
        /// words of the builds of which this is true.
        Service(Option<u32>, fn(usize) -> bool),
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Doing {
        Nothing,
        Waits,
        Builds,
        Starts,
    }

    /// The ticks of the clock in [`runs`] in a second.
    const TICKS: u32 = 10;

    /// Which of the starts the tests below look at. All of them, but for
    /// ThreadSanitizer: it has nothing to find in one thread that counts, and
    /// takes 14 times as long for it.
    const EVERY: usize = if cfg!(giong_tsan) { 5 } else { 1 };

    /// What `giong dev` does in so many minutes about a file that `writer`
    /// writes, while a start takes `start` ticks and a build `end` to end: a
    /// change gives up a start that has gone on for a second, and the next one
    /// may take twice as long before that. Says what it does at last, how often
    /// it waited, and whether the file is known for the project's own.
    fn runs(
        writer: Writer,
        start: u32,
        end: u32,
        scripts: bool,
        minutes: u32,
    ) -> (Doing, u32, bool) {
        let time = |tick: u32| f64::from(tick) / f64::from(TICKS);
        let (mut row, mut ending) = (Row::default(), vec![]);
        let (mut doing, mut since, mut takes) = (Doing::Builds, 0, 4);
        let (mut limit, mut waits, mut writes) = (TICKS, 0, vec![]);
        let mut begun = None;
        for now in 1..minutes * 60 * TICKS {
            let starts = doing == Doing::Starts;
            let wrote = match writer {
                Writer::Person(pause) => now % pause == 0,
                Writer::Service(at, last_words) => {
                    let mut ending = ending.iter().enumerate();
                    at.zip(begun).is_some_and(|(at, begun)| now == begun + at)
                        || ending.any(|(n, asked)| now == asked + end && last_words(n))
                }
            };
            writes.extend(wrote.then(|| time(now)));
            let over = now >= since + takes;
            let long = starts && !over && now >= since + limit;
            let given_up = long && !writes.is_empty() && row.own.named().is_empty();
            if starts && !over && !given_up {
                continue;
            }
            let mut next = doing;
            if starts {
                row.own.start(at(time(since)), at(time(now)), given_up);
                limit = if given_up { limit * 2 } else { TICKS };
                next = Doing::Nothing;
            } else if over {
                if doing == Doing::Builds && scripts {
                    // (What a build is for was written before it began.)
                    let ran = (at(time(since + 1)), at(time(now)));
                    row.own.scripts_ran(ran.0, ran.1, false);
                }
                next = match doing {
                    Doing::Waits => Doing::Builds,
                    Doing::Builds => Doing::Starts,
                    doing => doing,
                };
            }
            let mut again = false;
            if !writes.is_empty() {
                for asked in ending.iter().filter(|asked| **asked + end + 200 > now) {
                    let to = asked + end;
                    let over = (to <= now).then(|| time(to));
                    row.end(time(*asked), time(now.min(to)), over);
                }
                let (files, wait, _) = row.told(&[("file", &writes, None)]);
                writes.clear();
                next = match doing {
                    _ if files.is_empty() => next,
                    Doing::Waits if !row.saved => next,
                    _ if wait && !given_up => Doing::Waits,
                    _ => Doing::Builds,
                };
                again = !files.is_empty() && next == Doing::Builds;
            }
            if starts && !given_up {
                ending.push(now);
            }
            if next != doing || again {
                (doing, since) = (next, now);
                match doing {
                    Doing::Starts => begun = Some(now),
                    _ if given_up => begun = None,
                    _ => {}
                }
                takes = match doing {
                    Doing::Nothing => u32::MAX - now,
                    Doing::Waits => row.wait.unwrap().as_secs() as u32 * TICKS,
                    Doing::Builds => 4,
                    Doing::Starts => start,
                };
                waits += u32::from(doing == Doing::Waits);
            }
        }
        (doing, waits, !row.own.named().is_empty())
    }

    /// However often each save falls into a start, or comes just before a
    /// build ends that an open page kept, the next one falls into the wait for
    /// it: nobody is taken for the service.
    #[test]
    fn a_page_saved_again_and_again_is_always_built_for() {
        let mut waits = 0;
        // With a page open that keeps each build for 10 s, a few that save
        // like clockwork for minutes are mistaken all the same.
        for (end, may) in [(1, 0), (15, 0), (100, 5)] {
            let mut mistaken = vec![];
            for pause in (5..95).step_by(5) {
                for start in (5..150).step_by(5 * EVERY) {
                    let (_, waited, known) = runs(Writer::Person(pause), start, end, false, 5);
                    mistaken.extend(known.then_some((pause, start)));
                    waits += waited;
                }
            }
            assert!(mistaken.len() <= may, "an end of {end}: {mistaken:?}");
        }
        assert!(waits > 0);
    }

    /// Whatever a service writes itself, and however long it takes for that,
    /// it is not started again for ever: also when it has something to say
    /// only as one of the builds ends, and when a build script runs each time.
    #[test]
    fn a_service_that_writes_is_known_in_the_end() {
        let last_words: [fn(usize) -> bool; 3] = [|_| false, |_| true, |build| build == 3];
        for (says, last) in last_words.into_iter().enumerate() {
            for end in [1, 15, 40, 100] {
                for start in (10..150).step_by(10 * EVERY) {
                    for (first, scripts) in [(true, false), (true, true), (false, true)] {
                        if !first && says != 1 {
                            continue;
                        }
                        let writer = Writer::Service(first.then_some(start / 2), last);
                        let (doing, _, known) = runs(writer, start, end, scripts, 15);
                        let done = (doing, known) == (Doing::Nothing, true);
                        assert!(done, "{first} {says} {scripts} {start} {end}: {doing:?}");
                    }
                }
            }
        }
    }

    /// What a service writes some time after it has started is a save, and it
    /// is started again for each. That is told once, after so many starts, and
    /// with the directory of files that have another name each time. A save
    /// that comes at another time each time says nothing, nor does one made
    /// after `giong dev wait` was told that the build serves.
    #[test]
    fn a_file_that_comes_the_same_time_after_each_start_is_told_of_once() {
        // Seconds after the start, how much more after each second one, a
        // start without it, and whether somebody asked first.
        for (after, more, but, asks, told) in [
            (2.0, 0.0, 99, false, true),
            (30.0, 0.4, 99, false, true),
            (2.0, 0.0, 5, false, true),
            (2.0, 0.7, 99, false, false),
            (2.0, 0.0, 99, true, false),
        ] {
            let mut row = Row::default();
            for start in 0..12 {
                let from = f64::from(start) * 50.0;
                row.start(from, from + 1.0);
                row.end(from + 1.0, from + 1.1, Some(from + 1.1));
                row.own.answered = asks.then(|| at(from + 1.2));
                if start == but {
                    row.told(&[("page.html", &[from + 3.0], None)]);
                    continue;
                }
                let line = [from + 1.0 + after + f64::from(start % 2) * more];
                let new = format!("logs/{start}.log");
                row.told(&[("app.log", &line, None), (&new, &line, Some("logs"))]);
                // Once more after the same start, which is no other one.
                row.told(&[(&new, &[line[0] + 9.0], None)]);
            }
            let names: Vec<_> = row.later.iter().map(|(name, _)| name.clone()).collect();
            let want = [path("app.log"), path("logs")];
            let want = if told { &want[..] } else { &[] };
            assert_eq!(names, want, "{after} {more} {but} {asks}");
        }
    }

    /// A new log for each start, known by its directory, with a line that comes
    /// late: the directory is told of. The line may be written while the next
    /// start is under way already.
    #[test]
    fn a_late_line_in_a_new_log_for_each_start_is_told_of() {
        let mut row = Row::default();
        for start in 0..KEPT {
            let from = start as f64 * 10.0;
            let new = format!("logs/{start}.log");
            row.start(from, from + 1.0);
            row.told(&[(&new, &[from + 0.5], Some("logs"))]);
            if start % 2 == 1 {
                row.start(from + 4.1, from + 4.2);
            }
            row.told(&[(&new, &[from + 4.0], None)]);
        }
        let names: Vec<_> = row.later.iter().map(|(name, _)| name.clone()).collect();
        assert_eq!(names, [path("logs")]);
        // Nothing is kept of the first ones.
        assert!(row.own.later.len() < KEPT / 2);
    }

    /// A log with a new name for each start, and with two more lines in it
    /// that come later, each a change to start again for: known with the first
    /// line, as one log for all the starts is.
    #[test]
    fn a_new_log_with_more_lines_as_the_build_serves_is_known_too() {
        let (mut row, mut since) = (Row::default(), 0);
        for start in 0..30 {
            let from = f64::from(start) * 20.0;
            let new = format!("logs/{start}.log");
            row.start(from, from + 1.0);
            let one = row.told(&[(&new, &[from + 0.5], Some("logs"))]).0;
            let two = row.told(&[(&new, &[from + 1.6], None)]).0;
            let three = row.told(&[(&new, &[from + 2.3], None)]).0;
            since = match (one.len(), two.len(), three.len()) {
                (0, 0, 0) => since,
                _ => start + 1,
            };
        }
        assert_eq!(since, 4);
    }

    /// A log that each start writes to, and each build as it ends: known for
    /// both at the fifth start, though only three have ended by then. Nobody
    /// has it started again once `giong dev wait` was told that it serves.
    #[test]
    fn a_log_of_starts_and_ends_is_known_for_both_at_once() {
        let mut row = Row::default();
        for start in 0..12 {
            let from = f64::from(start) * 10.0;
            row.start(from, from + 1.0);
            let told = row.told(&[("app.log", &[from + 0.5], None)]);
            assert_eq!(told.0.is_empty(), start >= 4, "start {start}");
            if start > 0 {
                row.own.answered = (start > 4).then(|| at(from + 1.05));
                row.end(from + 1.0, from + 1.1, None);
                let told = row.told(&[("app.log", &[from + 1.1], None)]);
                assert_eq!(told.0.is_empty(), start >= 4, "end {start}");
                row.end(from + 1.0, from + 1.2, Some(from + 1.2));
            }
        }
    }

    /// The same with a new log for each start, also in a directory of its own:
    /// the directory is known for the starts, and what each of its files was
    /// written at besides counts for it.
    #[test]
    fn a_new_log_for_each_start_is_known_for_its_last_line_too() {
        for log in ["logs/#.log", "logs/#/app.log"] {
            let mut row = Row::default();
            for start in 0..12 {
                let from = f64::from(start) * 10.0;
                let name = |n: i32| log.replace('#', &n.to_string());
                let (old, new) = (name(start - 1), name(start));
                row.start(from, from + 1.0);
                let told = row.told(&[(&new, &[from + 0.5], Some("logs"))]);
                assert_eq!(told.0.is_empty(), start >= 4, "{log}: start {start}");
                if start > 0 {
                    row.own.answered = (start > 4).then(|| at(from + 1.05));
                    row.end(from + 1.0, from + 1.1, None);
                    let told = row.told(&[(&old, &[from + 1.1], None)]);
                    // The one before the start that made the directory known is
                    // not known itself.
                    assert_eq!(told.0.is_empty(), start > 4, "{log}: end {start}");
                    row.end(from + 1.0, from + 1.2, Some(from + 1.2));
                }
            }
            // Somebody who saves another file there then is still heard.
            let told = row.told(&[("logs/README", &[111.15], None)]);
            assert_eq!(told, built(&["logs/README"]), "{log}");
        }
    }

    /// What was saved in a file that had been there all along says nothing of
    /// the files that the service makes beside it.
    #[test]
    fn a_save_beside_new_files_is_not_what_they_are_known_for() {
        let mut row = Row::default();
        for start in 0..5 {
            let from = f64::from(start) * 10.0;
            row.start(from, from + 1.0);
            let new = format!("data/{start}.json");
            let told = row.told(&[(&new, &[from + 0.5], Some("data"))]);
            assert_eq!(told.0.is_empty(), start == 4, "start {start}");
            if start == 2 {
                // So early that it may be the service's work.
                let told = row.told(&[("data/page.html", &[from + 2.0], None)]);
                assert_eq!(told.0, ["data/page.html"]);
                assert!(!row.saved);
            }
        }
        row.start(50.0, 51.0);
        row.own.answered = Some(at(51.05));
        let told = row.told(&[("data/new.html", &[52.0], Some("data"))]);
        assert_eq!(told, built(&["data/new.html"]));
        assert!(row.saved);
    }

    /// The same for one that the service writes to as it starts and once more
    /// when it serves, while an agent saves a page and asks each time: a line
    /// that comes after the answer is no save by the time the log is known.
    #[test]
    fn a_log_is_known_for_the_line_after_the_answer_too() {
        let mut row = Row::default();
        for start in 0..12 {
            let from = f64::from(start) * 20.0;
            row.start(from, from + 1.0);
            row.end(from + 1.0, from + 1.1, Some(from + 1.1));
            let told = row.told(&[("app.log", &[from + 0.5], None)]);
            assert_eq!(told.0.is_empty(), start >= 4, "start {start}");
            row.own.answered = (start > 4).then(|| at(from + 1.05));
            let told = row.told(&[("app.log", &[from + 1.5], None)]);
            assert_eq!(told.0.is_empty(), start >= 4, "serves {start}");
        }
    }

    /// A state that the service writes as it starts, saved by hand right after
    /// `giong dev wait` has said that it serves. The build before ended just
    /// then, or still does.
    #[test]
    fn a_save_right_after_the_answer_is_built_for() {
        for ends in [true, false] {
            let mut row = Row::default();
            for start in 0..12 {
                let from = f64::from(start) * 10.0;
                row.start(from, from + 1.0);
                let told = row.told(&[("state.json", &[from + 0.5], None)]);
                row.end(from + 1.0, from + 1.3, ends.then_some(from + 1.3));
                if start < 5 {
                    continue;
                }
                assert_eq!(told, built(&[]), "{ends} {start}");
                row.own.answered = Some(at(from + 1.1));
                let told = row.told(&[("state.json", &[from + 1.2], None)]);
                assert_eq!(told.0, list(&["state.json"]), "{ends} {start}");
            }
        }
    }

    /// Somebody mends a service that hangs as it starts, and each save gives
    /// up the start it falls into. Neither its code nor what it reads is
    /// taken for the work of the service, and no save waits.
    #[test]
    fn whoever_mends_a_start_that_hangs_is_not_taken_for_the_service() {
        for (file, given_up) in [("main.rs", true), ("main.rs", false), ("app.toml", true)] {
            let mut row = Row::default();
            for start in 0..20 {
                let from = f64::from(start) * 20.0;
                let to = Some(at(from + 20.0));
                row.own.span(What::Start, at(from), to, given_up);
                let told = row.told(&[(file, &[from + 19.9], None)]);
                assert_eq!(told, built(&[file]), "start {start}");
            }
        }
        // A build script does write code.
        let mut row = Row::default();
        for build in 0..5 {
            let from = f64::from(build) * 10.0;
            row.own.scripts_ran(at(from), at(from + 1.0), false);
            let (files, ..) = row.told(&[("made.rs", &[from + 0.5], None)]);
            assert_eq!(files.is_empty(), build == 4, "build {build}");
        }
    }

    /// A slow service that writes a log gives up its own starts by that, and
    /// what was given up neither counts nor ends the row.
    #[test]
    fn a_start_that_was_given_up_says_nothing() {
        let mut row = Row::default();
        for start in 0..10 {
            let from = f64::from(start) * 10.0;
            let given_up = start % 2 == 0;
            row.own
                .span(What::Start, at(from), Some(at(from + 2.0)), given_up);
            // The log is not there yet when somebody else gives one up.
            let wrote: &[f64] = if start == 4 { &[] } else { &[from + 0.1] };
            if !wrote.is_empty() {
                let (files, ..) = row.told(&[("app.log", wrote, None)]);
                assert_eq!(files.is_empty(), start == 9, "start {start}");
            }
        }
    }

    /// Files with another name each time are known by the directory they come
    /// into, and one whose name stays by its name, though it comes and goes.
    #[test]
    fn files_that_come_and_go_are_known_by_where_or_by_name() {
        let mut row = Row::default();
        for start in 0..5 {
            let from = f64::from(start) * 10.0;
            row.start(from, from + 1.5);
            let (old, new) = (
                format!("logs/{start}.log"),
                format!("logs/{}.log", start + 1),
            );
            let wrote: &[f64] = &[from + 0.5];
            // Nobody but a person makes the notes, once.
            let files = [
                (&*new, wrote, Some("logs")),
                (&*old, &[], Some("logs")),
                ("app.pid", wrote, Some("")),
                ("notes.md", wrote, Some("")),
            ];
            let some = if start == 4 { &files } else { &files[..3] };
            let (files, _, own) = row.told(some);
            if start == 4 {
                assert_eq!(files, ["notes.md"]);
                assert_eq!(own, ["app.pid", "logs"]);
            } else {
                assert_eq!(own, list(&[]), "start {start}");
            }
        }
        // One that was there all the time is no such file, and one that came
        // is known when only its last line is written.
        row.start(50.0, 51.5);
        let files: [(_, &[f64], _); 2] = [
            ("logs/6.log", &[50.5], Some("logs")),
            ("logs/README", &[50.5], None),
        ];
        assert_eq!(row.told(&files).0, ["logs/README"]);
        row.end(51.5, 51.6, Some(51.7));
        assert_eq!(row.told(&[("logs/6.log", &[51.6], None)]), built(&[]));
        assert_eq!(
            row.own.named().iter().collect::<Vec<_>>(),
            [&path("app.pid"), &path("logs")]
        );
    }

    /// What is written each time besides keeps its count when one file is
    /// known: here the directory is new at the first start, so that the count
    /// for it begins at the second.
    #[test]
    fn a_file_that_is_known_leaves_the_others_their_count() {
        let mut row = Row::default();
        for start in 0..6 {
            let from = f64::from(start) * 10.0;
            row.start(from, from + 1.0);
            let new = format!("logs/{start}.log");
            let wrote: &[f64] = &[from + 0.5];
            let place = if start == 0 { "" } else { "logs" };
            let (files, _, own) = row.told(&[("app.pid", wrote, None), (&new, wrote, Some(place))]);
            match start {
                4 => assert_eq!((files, own), (vec![new], list(&["app.pid"]))),
                5 => assert_eq!((files, own), (vec![], list(&["logs"]))),
                _ => assert_eq!((files.len(), own), (2, vec![]), "start {start}"),
            }
        }
    }

    /// Only the removal is told of a pid file, which the build before takes
    /// away as it ends. A removal at another time is a change.
    #[test]
    fn a_file_that_only_goes_is_judged_by_when_that_was_told() {
        let mut row = Row::default();
        for end in 0..8 {
            let asked = row.own.asked_to_end();
            row.own.ends(asked, false);
            let (files, wait, own) = row.told(&[("app.pid", &[], Some(""))]);
            assert_eq!(files.is_empty(), end == 7, "end {end}");
            assert_eq!(wait, (3..7).contains(&end), "end {end}");
            assert_eq!(own.is_empty(), end != 7, "end {end}");
        }
        row.own.spans.clear();
        row.start(0.0, 1.5);
        let told = row.told(&[("app.pid", &[], Some(""))]);
        assert_eq!(told, built(&["app.pid"]));
    }

    /// A program that saves as soon as the new build answers falls into each
    /// start with it. Nothing counts once `giong dev wait` had its answer.
    #[test]
    fn a_save_that_follows_an_answer_is_a_save() {
        let mut row = Row::default();
        for start in 0..20 {
            let from = f64::from(start) * 10.0;
            row.start(from, from + 1.0);
            row.end(from + 1.0, from + 1.3, Some(from + 1.4));
            row.own.answered = Some(at(from + 1.1));
            let told = row.told(&[("page.html", &[from + 1.2], None)]);
            assert_eq!(told, built(&["page.html"]), "start {start}");
        }
    }

    /// The next save hides when the one before was made, but not from a look
    /// that came between the two: one that a build noticed ends the row,
    /// though the last one fell into the start.
    #[test]
    fn a_save_that_was_only_noticed_ends_the_row() {
        let mut row = Row::default();
        for start in 0..20 {
            let from = f64::from(start) * 10.0;
            row.start(from, from + 1.0);
            let noticed = [from - 2.0, from + 0.5];
            let times = if start % 3 == 2 {
                &noticed[..]
            } else {
                &noticed[1..]
            };
            let told = row.told(&[("page.html", times, None)]);
            assert_eq!(told, built(&["page.html"]), "start {start}");
        }
    }

    /// A service that takes long to end writes its last words then: they
    /// count, also when another one was asked to end meanwhile and will do the
    /// same. What was told before the build had ended is only a reason to
    /// wait: it may still be a save. Once the file is known, all that is
    /// written to it in that time is left out.
    #[test]
    fn last_words_count_however_long_the_end_took() {
        // The wait is no wait for the builds that were asked to end before it.
        for (apart, known) in [(10.0, 8), (3.0, 9)] {
            let mut row = Row::default();
            for end in 0..=known {
                let from = f64::from(end) * apart;
                row.end(from, from + 5.0, None);
                if apart < 5.0 {
                    row.end(from + apart, from + 5.0, None);
                }
                let (files, wait, _) = row.told(&[("app.log", &[from + 5.0], None)]);
                assert_eq!(files.is_empty(), end == known, "end {end}");
                assert_eq!(wait, (3..known).contains(&end), "end {end}");
                row.end(from, from + 5.4, Some(from + 5.6));
            }
            row.end(100.0, 103.0, None);
            assert_eq!(row.told(&[("app.log", &[102.0], None)]), built(&[]));
        }
    }

    /// The same line comes the same time after each start, and at first only
    /// that is known. No advice is given about a file that is known for the
    /// service's own right after, and one that each build writes long before
    /// its end is told of.
    #[test]
    fn the_last_words_of_a_long_end_need_no_advice() {
        for (ends, known) in [(1.8, true), (6.0, false)] {
            let mut row = Row::default();
            for start in 0..12 {
                let from = f64::from(start) * 20.0;
                row.start(from, from + 0.3);
                row.end(from + 0.3, from + 1.9, None);
                let told = row.told(&[("app.log", &[from + 1.9], None)]);
                assert_eq!(told.0.is_empty(), known && start >= 8, "start {start}");
                row.end(from + 0.3, from + 0.3 + ends, Some(from + 0.4 + ends));
            }
            let names: Vec<_> = row.later.iter().map(|(name, _)| name.clone()).collect();
            let want: &[PathBuf] = if known { &[] } else { &[path("app.log")] };
            assert_eq!(names, want, "an end of {ends} s");
        }
    }

    /// A page that is open in a browser may hold a connection that keeps each
    /// build from ending, for as long as its grace. Whoever saves in all that
    /// time saves, and the formatter that writes the file once more right
    /// after, into the start for the save, is not taken for the service.
    #[test]
    fn a_save_while_an_open_connection_keeps_a_build_is_a_save() {
        let mut row = Row::default();
        for save in 0..20 {
            let from = f64::from(save) * 8.0;
            // The build before was asked to end after the save before.
            row.end(from - 7.0, from, None);
            let told = row.told(&[("page.html", &[from], None)]);
            assert_eq!(told, built(&["page.html"]), "save {save}");
            row.start(from + 0.1, from + 0.8);
            row.end(from - 7.0, from + 0.9, None);
            let told = row.told(&[("page.html", &[from + 0.4], None)]);
            assert_eq!(told, built(&["page.html"]), "save {save}");
            row.end(from - 7.0, from + 2.9, Some(from + 3.0));
        }
    }

    /// Somebody saves every 5 s while such a page is open, so that a build
    /// ends right after each save, the one asked to two saves before. Nothing
    /// is left out, with or without a formatter that writes into each start.
    #[test]
    fn a_build_that_ends_after_each_save_did_not_write_it() {
        // Each build lives for 10 s after it was asked to end.
        let saved = |row: &mut Row, builds: &[f64], at: f64| {
            for build in builds.iter().filter(|b| **b + 20.0 > at) {
                let to = build + 10.0;
                row.end(*build, at.min(to), Some(to).filter(|to| *to <= at));
            }
            let (files, wait, own) = row.told(&[("page.html", &[at], None)]);
            assert_eq!((files, own), (list(&["page.html"]), vec![]), "at {at}");
            wait
        };
        for formats in [false, true] {
            let (mut row, mut builds, mut waits) = (Row::default(), vec![], 0);
            for save in 0..60 {
                let at = f64::from(save) * 5.0;
                let wait = saved(&mut row, &builds, at);
                waits += u32::from(wait);
                let start = at + if wait { 3.1 } else { 0.1 };
                row.start(start, start + 0.7);
                builds.push(start + 0.7);
                if formats {
                    saved(&mut row, &builds, at + 0.4);
                }
            }
            assert!(waits > 0);
        }
    }

    /// Somebody saves while old builds end, each time just before one of them
    /// does, and a formatter follows into the start for that. The start for
    /// what the formatter wrote has no save in it: what each start writes is
    /// something else.
    #[test]
    fn what_one_start_did_not_write_is_not_what_each_of_them_writes() {
        let mut row = Row::default();
        for save in 0..20 {
            let from = f64::from(save) * 10.0;
            row.end(from - 9.0, from + 0.1, Some(from + 0.2));
            let told = row.told(&[("page.html", &[from], None)]);
            assert_eq!(told.2, list(&[]), "save {save}");
            row.start(from + 0.1, from + 0.8);
            let told = row.told(&[("page.html", &[from + 0.5], None)]);
            assert_eq!(told, built(&["page.html"]), "save {save}");
            row.start(from + 0.9, from + 1.6);
            row.end(from + 1.6, from + 5.0, Some(from + 5.1));
        }
    }

    /// The times are those of the system's clock: what is written while a
    /// build ends is in its span, and what comes after that is not.
    #[test]
    fn a_span_goes_on_until_the_end_and_is_kept_until_then() {
        let mut own = Own::default();
        let asked = own.asked_to_end();
        let ours = |own: &Own, at, code| own.wrote(at, code) == Wrote::Maybe;
        let wrote = |own: &Own, code| own.wrote(SystemTime::now(), code);
        assert_eq!(wrote(&own, false), Wrote::Open);
        // Nothing that the build reads: another one serves by then.
        assert_eq!(wrote(&own, true), Wrote::No);
        for _ in 0..KEPT * 2 {
            own.ended();
        }
        assert_eq!(own.spans.len(), KEPT);
        own.ends(asked, true);
        assert_eq!(own.spans[0].from, asked);
        assert_eq!(own.spans[0].to, None);
        own.ends(asked, false);
        assert!(own.spans[0].to.is_some());
        let hour = Duration::from_secs(3600);
        assert!(!ours(&own, SystemTime::now() + hour, false));
        // One that ended by itself: the second before.
        own.spans.clear();
        own.ended();
        let now = SystemTime::now();
        assert!(ours(&own, now - LAST_WORDS / 2, false));
        assert!(!ours(&own, now - LAST_WORDS * 2, false));
    }
}
