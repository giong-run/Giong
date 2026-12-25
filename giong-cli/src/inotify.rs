//! Change events from the kernel (Linux inotify), so `giong dev` sees a
//! save when it happens instead of at its next look at the files.
//!
//! Only the system calls are here: what counts as a change, and what is
//! skipped, stays in `watch`, which looks at the files again after each
//! event (an event says where to look, never what changed).
//!
//! With `devsock`, `fsevents`, `noinherit`, `winproc` and `unixproc`, one of the six
//! modules of giong-cli that use `unsafe`; `[lints.rust] unsafe_code = "deny"`
//! keeps it to them.
#![allow(unsafe_code)]

use std::collections::HashMap;
use std::ffi::{CString, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What is asked of each watched directory: every way a file in it can
/// change, appear or go, and the directory itself going. Links to
/// directories are not followed, as the walk does not follow them.
const MASK: u32 = libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_CLOSE_WRITE
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF
    | libc::IN_ONLYDIR
    | libc::IN_DONT_FOLLOW
    | libc::IN_EXCL_UNLINK;

/// One event: `dir` is the watched directory (empty for an overflow),
/// `name` the entry in it the event is about, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Event {
    pub dir: PathBuf,
    pub name: Option<OsString>,
    pub mask: u32,
}

impl Event {
    /// The path the event is about.
    pub fn path(&self) -> PathBuf {
        match &self.name {
            Some(n) => self.dir.join(n),
            None => self.dir.clone(),
        }
    }

    /// The kernel's queue was full and events were lost: look at everything.
    pub fn overflow(&self) -> bool {
        self.mask & libc::IN_Q_OVERFLOW != 0
    }

    pub fn is_dir(&self) -> bool {
        self.mask & libc::IN_ISDIR != 0
    }

    /// A file was written to and may still be.
    pub fn modified(&self) -> bool {
        self.mask & libc::IN_MODIFY != 0
    }

    /// The file is complete: closed after writing, moved into place (an
    /// editor's atomic save), or gone.
    pub fn finished(&self) -> bool {
        self.mask
            & (libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO | libc::IN_MOVED_FROM | libc::IN_DELETE)
            != 0
    }
}

/// An inotify instance and the directories it watches.
pub(crate) struct Inotify {
    file: File,
    dirs: HashMap<i32, PathBuf>,
    wds: HashMap<PathBuf, i32>,
    buf: Vec<u8>,
}

/// The result of a call that returns -1 on failure.
fn check(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

impl Inotify {
    /// A new instance, non-blocking and closed on exec. Fails with EMFILE
    /// when the user's instances (`fs.inotify.max_user_instances`) are used up.
    pub fn new() -> io::Result<Inotify> {
        // SAFETY: no pointers.
        let fd = check(unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) })?;
        // SAFETY: a new descriptor the call returned, owned from here on.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Inotify {
            file: File::from(fd),
            dirs: HashMap::new(),
            wds: HashMap::new(),
            buf: vec![0; 64 * 1024],
        })
    }

    /// Watches `dir`. ENOSPC means the user's watches
    /// (`fs.inotify.max_user_watches`) are used up.
    pub fn add(&mut self, dir: &Path) -> io::Result<()> {
        let c = CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a NUL in the path"))?;
        // SAFETY: a NUL-terminated path that outlives the call.
        let wd =
            check(unsafe { libc::inotify_add_watch(self.file.as_raw_fd(), c.as_ptr(), MASK) })?;
        // The same directory under another name (it was moved): the
        // kernel gives the watch it has.
        if let Some(old) = self.dirs.insert(wd, dir.to_path_buf()) {
            if old != dir {
                self.wds.remove(&old);
            }
        }
        self.wds.insert(dir.to_path_buf(), wd);
        Ok(())
    }

    /// Stops watching `dir`.
    pub fn remove(&mut self, dir: &Path) {
        if let Some(wd) = self.wds.remove(dir) {
            self.dirs.remove(&wd);
            // SAFETY: no pointers. A watch the kernel already dropped (its
            // directory was deleted) fails with EINVAL, which is fine.
            unsafe { libc::inotify_rm_watch(self.file.as_raw_fd(), wd) };
        }
    }

    /// Stops watching `dir` and what is below it, because it was moved: the
    /// kernel's watches went with it. Whatever is at these paths now is
    /// another directory, which would otherwise count as watched and raise
    /// no event.
    fn forget(&mut self, dir: &Path) {
        let below = self.wds.keys().filter(|d| d.starts_with(dir));
        for d in below.cloned().collect::<Vec<_>>() {
            self.remove(&d);
        }
    }

    /// Whether `dir` is watched.
    pub fn watches(&self, dir: &Path) -> bool {
        self.wds.contains_key(dir)
    }

    /// The watched directories.
    pub fn watched(&self) -> impl Iterator<Item = &PathBuf> {
        self.wds.keys()
    }

    /// The events that came within `timeout` (none when it passed first),
    /// all those already queued once one has.
    pub fn read(&mut self, timeout: Duration) -> io::Result<Vec<Event>> {
        let mut pfd = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        // SAFETY: one pollfd, and the count of one.
        match check(unsafe { libc::poll(&mut pfd, 1, ms) }) {
            Ok(0) => return Ok(Vec::new()),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(Vec::new()),
            Err(e) => return Err(e),
        }
        let mut events = Vec::new();
        loop {
            let n = match self.file.read(&mut self.buf) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n == 0 {
                break;
            }
            for (wd, mask, name) in parse(&self.buf[..n]) {
                let dir = if wd == -1 {
                    PathBuf::new()
                } else {
                    match self.dirs.get(&wd) {
                        Some(d) => d.clone(),
                        // A watch removed since the event was queued.
                        None => continue,
                    }
                };
                if mask & libc::IN_IGNORED != 0 {
                    // The kernel dropped the watch: its directory is gone.
                    if let Some(d) = self.dirs.remove(&wd) {
                        if self.wds.get(&d) == Some(&wd) {
                            self.wds.remove(&d);
                        }
                    }
                }
                if mask & libc::IN_MOVE_SELF != 0 {
                    self.forget(&dir);
                }
                events.push(Event { dir, name, mask });
            }
        }
        Ok(events)
    }
}

/// The events in `buf`: each a 16-byte header (watch, mask, cookie, length
/// of the name) and the name, padded with NULs.
fn parse(buf: &[u8]) -> Vec<(i32, u32, Option<OsString>)> {
    let word = |at: usize| -> [u8; 4] { buf[at..at + 4].try_into().expect("4 bytes") };
    let mut out = Vec::new();
    let mut at = 0;
    while at + 16 <= buf.len() {
        let wd = i32::from_ne_bytes(word(at));
        let mask = u32::from_ne_bytes(word(at + 4));
        let len = u32::from_ne_bytes(word(at + 12)) as usize;
        let end = (at + 16 + len).min(buf.len());
        let raw = &buf[at + 16..end];
        let raw = &raw[..raw.iter().position(|&b| b == 0).unwrap_or(raw.len())];
        let name = (!raw.is_empty()).then(|| OsString::from_vec(raw.to_vec()));
        out.push((wd, mask, name));
        at = end;
    }
    out
}

/// The kind of file system `path` is on, when it is one whose files can
/// change on another machine (or in another kernel) without an event here:
/// NFS, SMB, 9p (WSL's Windows drives), FUSE (sshfs, Docker Desktop's
/// shares), Ceph, AFS, Coda.
pub(crate) fn network_filesystem(path: &Path) -> Option<&'static str> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: an all-zero `statfs` is a valid value.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: a NUL-terminated path and a `statfs` to fill, both outliving
    // the call.
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    // The field's type differs between architectures; every magic number
    // fits in 32 bits.
    #[allow(clippy::unnecessary_cast)]
    let magic = st.f_type as u32;
    match magic {
        0x6969 => Some("NFS"),
        0x517b | 0xff53_4d42 | 0xfe53_4d42 => Some("SMB"),
        0x0102_1997 => Some("9p"),
        0x6573_5546 => Some("FUSE"),
        0x00c3_6400 => Some("Ceph"),
        0x5346_414f => Some("AFS"),
        0x7375_7245 => Some("Coda"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::time::Instant;

    fn events_until(
        ino: &mut Inotify,
        what: &str,
        mut done: impl FnMut(&[Event]) -> bool,
    ) -> Vec<Event> {
        let mut all = Vec::new();
        let start = Instant::now();
        while !done(&all) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "no event for {what}: {all:?}"
            );
            all.extend(ino.read(Duration::from_millis(100)).unwrap());
        }
        all
    }

    #[test]
    fn a_write_a_rename_and_a_new_directory_raise_events() {
        let d = std::env::temp_dir().join(format!("giong-cli-inotify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let mut ino = Inotify::new().unwrap();
        ino.add(&d).unwrap();
        assert!(ino.watches(&d));
        // Nothing yet: the wait times out.
        assert!(ino.read(Duration::from_millis(20)).unwrap().is_empty());

        std::fs::write(d.join("main.rs"), "fn main() {}").unwrap();
        let ev = events_until(&mut ino, "a write", |e| {
            e.iter()
                .any(|e| e.finished() && e.name.as_deref() == Some(OsStr::new("main.rs")))
        });
        assert!(ev.iter().any(|e| e.modified()), "{ev:?}");
        assert!(ev.iter().all(|e| e.dir == d), "{ev:?}");

        // An editor's atomic save: written aside, then renamed over.
        std::fs::write(d.join(".main.rs.tmp"), "fn main() { }").unwrap();
        std::fs::rename(d.join(".main.rs.tmp"), d.join("main.rs")).unwrap();
        events_until(&mut ino, "a rename", |e| {
            e.iter().any(|e| {
                e.mask & libc::IN_MOVED_TO != 0 && e.path() == d.join("main.rs") && e.finished()
            })
        });

        std::fs::create_dir(d.join("sub")).unwrap();
        events_until(&mut ino, "a new directory", |e| {
            e.iter().any(|e| e.is_dir() && e.path() == d.join("sub"))
        });

        // A watched directory that goes: the kernel drops its watch.
        ino.add(&d.join("sub")).unwrap();
        std::fs::remove_dir(d.join("sub")).unwrap();
        let start = Instant::now();
        while ino.watches(&d.join("sub")) {
            assert!(start.elapsed() < Duration::from_secs(10));
            ino.read(Duration::from_millis(100)).unwrap();
        }
        assert!(ino.watches(&d));

        // One that is moved away: neither it nor what was in it counts as
        // watched, so that what is put in its place is.
        std::fs::create_dir_all(d.join("api/v1")).unwrap();
        ino.add(&d.join("api")).unwrap();
        ino.add(&d.join("api/v1")).unwrap();
        std::fs::rename(d.join("api"), d.join("old")).unwrap();
        events_until(&mut ino, "a move", |e| {
            e.iter()
                .any(|e| e.name.is_none() && e.path() == d.join("api"))
        });
        assert!(!ino.watches(&d.join("api")) && !ino.watches(&d.join("api/v1")));
        assert!(ino.watches(&d));

        // A directory no longer watched raises nothing.
        ino.remove(&d);
        assert!(!ino.watches(&d) && ino.watched().next().is_none());
        std::fs::write(d.join("main.rs"), "x").unwrap();
        assert!(ino.read(Duration::from_millis(50)).unwrap().is_empty());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn events_are_parsed_with_and_without_names() {
        let mut buf = Vec::new();
        for (wd, mask, name) in [
            (3i32, libc::IN_MODIFY, &b"lib.rs\0\0"[..]),
            (-1, libc::IN_Q_OVERFLOW, &b""[..]),
        ] {
            buf.extend(wd.to_ne_bytes());
            buf.extend(mask.to_ne_bytes());
            buf.extend(0u32.to_ne_bytes());
            buf.extend((name.len() as u32).to_ne_bytes());
            buf.extend(name);
        }
        assert_eq!(
            parse(&buf),
            [
                (3, libc::IN_MODIFY, Some(OsString::from("lib.rs"))),
                (-1, libc::IN_Q_OVERFLOW, None),
            ]
        );
        // A truncated buffer stops at what is complete.
        assert_eq!(parse(&buf[..10]), []);
    }

    #[test]
    fn a_local_directory_is_not_a_network_file_system() {
        // The temporary directory of a test machine is local (tmpfs, ext4,
        // overlayfs...); a path that does not exist says nothing.
        assert_eq!(network_filesystem(&std::env::temp_dir()), None);
        assert_eq!(network_filesystem(Path::new("/no/such/path")), None);
    }
}
