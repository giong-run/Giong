//! Files on io_uring.
//!
//! Unlike sockets, regular files are never "ready" in the `epoll` sense, which
//! is why other runtimes send file I/O to a pool of blocking threads. With
//! io_uring it goes through the same ring as everything else: opens, reads,
//! writes and syncs are submitted and completed in the same batches as
//! network I/O, and the worker thread never blocks on the disk.
//!
//! On the epoll driver (see [`DriverKind`](crate::DriverKind)) these
//! operations run on a pool of blocking threads instead, with the same API
//! and the same cancellation rules.
//!
//! ```no_run
//! use giong::fs::{self, File};
//!
//! # async fn demo() -> std::io::Result<()> {
//! // Whole files.
//! fs::write("hello.txt", "xin chào").await?;
//! let text = fs::read("hello.txt").await?;
//! assert_eq!(text, "xin chào".as_bytes());
//!
//! // Reads and writes at an offset.
//! let file = File::options().read(true).write(true).open("hello.txt").await?;
//! let (res, _) = file.write_all_at("XIN", 0).await;
//! res?;
//! let (res, buf) = file.read_at(Vec::with_capacity(3), 0).await;
//! assert_eq!((res?, &buf[..]), (3, &b"XIN"[..]));
//! file.sync_all().await?;
//! file.close().await?;
//! fs::remove_file("hello.txt").await
//! # }
//! ```
//!
//! A [`File`] has no cursor: every read and write names its offset, so one
//! file can be shared by many tasks without them disturbing each other.
//!
//! A path that comes from outside (a request, an upload, a configuration
//! file) is opened through a [`Root`], which keeps it beneath one directory.
//!
//! [`read_dir`] lists a directory. It is the one operation here that does not
//! go through the ring, as io_uring cannot read directories; its
//! documentation says what that costs.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::io;
use std::marker::PhantomData;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::buf::{IoBuf, IoBufMut};
use crate::driver::Io;
use crate::error::{raise, Code};
#[cfg(feature = "unstable-grants")]
use crate::grant::Reach;
use crate::kbox::KernelBox;
use crate::op::Op;
use crate::runtime;
use crate::sys;

#[cfg(any(target_os = "macos", giong_libkqueue))]
mod whole;

fn os_err(res: i32) -> io::Error {
    io::Error::from_raw_os_error(-res)
}

/// `path` as a C string for the kernel, in a [`KernelBox`] so that the
/// pointer to it stays valid while the operation's resources move.
fn c_path(path: &Path) -> io::Result<KernelBox<CString>> {
    CString::new(path.as_os_str().as_bytes())
        .map(KernelBox::path)
        .map_err(|_| {
            raise(
                Code::InvalidPath,
                format!("the path {path:?} contains a NUL byte"),
                "remove the NUL byte; Linux paths cannot contain one.",
            )
        })
}

/// Runs an operation whose only resource is one path.
async fn path_op(path: KernelBox<CString>, io: Io) -> io::Result<i32> {
    sandbox_check(&io, path.get())?;
    #[cfg(feature = "unstable-grants")]
    if crate::grant::active() {
        if let Io::OpenAt { flags, mode, .. } = io {
            let (need, what) = open_need(flags);
            no_set_id(path.get(), flags, mode)?;
            // `None`: allowed by grants in audit mode only, opened as asked.
            if let Some(beneath) = grant_place(path.get(), open_reach(flags, need), what)? {
                let name = GrantName::new(path, beneath.rel)?;
                let (res, name) = grant_open(name, beneath.dir, flags, mode).await;
                return name.done(res, what);
            }
        } else {
            // Boxed, so that these operations stay the size they are.
            return Box::pin(grant_change(path, io)).await;
        }
    }
    // SAFETY: the operation's only pointer is to the path in its
    // `KernelBox`.
    let (res, _, _path) = unsafe { Op::new(io, path) }.await;
    if res < 0 {
        Err(os_err(res))
    } else {
        Ok(res)
    }
}

/// Checks an operation by path against the runtime's sandbox, if it has
/// one (see [`crate::sandbox`]). Out of line, so that the operations that
/// call it stay as they were.
#[inline(never)]
fn sandbox_check(io: &Io, path: &CStr) -> io::Result<()> {
    use crate::sandbox::Need;
    let (need, what) = match *io {
        Io::OpenAt { flags, .. } => open_need(flags),
        // An empty path is the descriptor itself (`File::metadata`).
        Io::Statx { .. } if path.is_empty() => return Ok(()),
        Io::Statx { .. } => (Need::Read, "read the metadata of"),
        Io::UnlinkAt { .. } => (Need::Write, "remove"),
        Io::MkDirAt { .. } => (Need::Write, "create the directory"),
        Io::RenameAt { .. } => (Need::Write, "rename"),
        _ => return Ok(()),
    };
    crate::sandbox::check(need, what, path)
}

/// Checks an operation by path against every capability grant in force,
/// and says where to make it (see [`crate::grant::place`]).
#[cfg(feature = "unstable-grants")]
#[inline(never)]
fn grant_place(
    path: &CStr,
    reach: Reach,
    what: &'static str,
) -> io::Result<Option<crate::grant::Beneath>> {
    let full = Path::new(OsStr::from_bytes(path.to_bytes()));
    crate::grant::place(full, reach, what)
}

/// What an open with `flags` reaches, which needs `need`.
#[cfg(feature = "unstable-grants")]
fn open_reach(flags: i32, need: crate::sandbox::Need) -> Reach {
    match need {
        crate::sandbox::Need::Write => Reach::Write,
        _ if flags & libc::O_DIRECTORY != 0 => Reach::List,
        _ => Reach::Read,
    }
}

/// Refuses, under a capability grant, to create a file at `path` whose `mode`
/// has the set-user-ID or set-group-ID bit: whoever starts it would run it with
/// the rights of the service, long after the work under the grant has ended.
#[cfg(feature = "unstable-grants")]
fn no_set_id(path: &CStr, flags: i32, mode: u32) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let nameless = flags & libc::O_TMPFILE == libc::O_TMPFILE;
    #[cfg(not(target_os = "linux"))]
    let nameless = false;
    if mode & 0o6000 == 0 || !nameless && flags & libc::O_CREAT == 0 {
        return Ok(());
    }
    crate::grant::refuse(
        "create",
        crate::grant::Target::Name(&path.to_string_lossy()),
        "its mode has the set-user-ID or the set-group-ID bit, with which it runs as the user or \
         the group of this process, whoever starts it",
        "create the file without them, and set them outside the grant if it needs them",
    )
}

/// A path under a capability grant, for an operation beneath a granted
/// directory.
#[cfg(feature = "unstable-grants")]
struct GrantName {
    /// Holds the relative path, from `offset` on: the end of the path as
    /// given (no copy), or a path of its own when the given one was relative
    /// or had `.` or `..` in it.
    name: KernelBox<CString>,
    offset: usize,
    /// The path as given, if that is not `name`.
    given: Option<KernelBox<CString>>,
}

#[cfg(feature = "unstable-grants")]
impl GrantName {
    /// `path`, whose place is at `rel` beneath a granted directory.
    fn new(path: KernelBox<CString>, rel: crate::grant::Rel) -> io::Result<Self> {
        Ok(match rel {
            crate::grant::Rel::Offset(offset) => GrantName {
                name: path,
                offset,
                given: None,
            },
            crate::grant::Rel::Owned(rel) => GrantName {
                name: c_path(&rel)?,
                offset: 0,
                given: Some(path),
            },
        })
    }

    /// The relative path as a C string: the end of one is one. Valid as long
    /// as `self` is, wherever it moves.
    fn c_ptr(&self) -> *const libc::c_char {
        // SAFETY: `offset` is at most the length of the C string, whose
        // bytes and NUL stay where they are in its `KernelBox`.
        unsafe { self.name.c_ptr().add(self.offset) }
    }

    fn bytes(&self) -> &[u8] {
        &self.name.get().to_bytes()[self.offset..]
    }

    /// The path as given.
    fn given(&self) -> &Path {
        let given = self.given.as_ref().unwrap_or(&self.name);
        Path::new(OsStr::from_bytes(given.get().to_bytes()))
    }

    /// The result `res` of doing `what` at this path.
    fn done(&self, res: i32, what: &'static str) -> io::Result<i32> {
        match res {
            0.. => Ok(res),
            _ => Err(grant_refusal(res, what, self.given())),
        }
    }
}

/// `res`, the kernel's refusal of `path` (as it was given) beneath a granted
/// directory, as an error: coded, and in the journal, when the path leads
/// out of the directory.
#[cfg(feature = "unstable-grants")]
#[cold]
fn grant_refusal(res: i32, what: &'static str, path: &Path) -> io::Error {
    match -res {
        libc::ELOOP => crate::grant::link_refused(what, path),
        libc::EXDEV => crate::grant::refused_after_all(
            what,
            path,
            "the path leaves the granted directory by a `..`",
            "write the path without `..`",
        ),
        _ => os_err(res),
    }
}

/// An open under a capability grant, made by the kernel beneath the
/// directory descriptor of the grant's rule, without following symbolic
/// links or a `..` out of it (as [`Root`] opens), so that a link planted in
/// the granted tree cannot lead out of it. Gives the descriptor, or a
/// negated error number, and the name back.
///
/// Cancel safe as [`OpenOptions::open`] is: the descriptor an open that was
/// dropped may still produce is closed.
#[cfg(feature = "unstable-grants")]
async fn grant_open(
    mut name: GrantName,
    dir: Arc<std::os::fd::OwnedFd>,
    flags: i32,
    mode: u32,
) -> (i32, GrantName) {
    let mut how = take_how(sys::open_how(flags, mode));
    let mut attempts = 1;
    loop {
        let io = Io::OpenBeneath {
            dir: std::os::fd::AsRawFd::as_raw_fd(&*dir),
            path: name.c_ptr(),
            how: how.as_ptr(),
        };
        // SAFETY: the operation's pointers are into the path and to `how`,
        // both in `KernelBox`es; the directory's descriptor goes with them,
        // so it stays open until the operation is done.
        let (res, _, back) = unsafe { Op::new(io, (name, how, dir.clone())) }.await;
        (name, how, _) = back;
        if res == -libc::EAGAIN && attempts < ROOT_ATTEMPTS {
            attempts += 1;
            continue;
        }
        give_how(how);
        return (res, name);
    }
}

/// The directory entry a path names, under a capability grant: the
/// directory that holds it, and its name there. An operation on it goes
/// through no link: the directory was opened beneath the granted one, and
/// the name is one component.
#[cfg(feature = "unstable-grants")]
struct Entry {
    dir: EntryDir,
    /// From its offset on, the component.
    name: GrantName,
}

#[cfg(feature = "unstable-grants")]
enum EntryDir {
    /// The whole path is the name: only grants in audit mode are in force.
    Working,
    /// The granted directory itself.
    Granted(Arc<std::os::fd::OwnedFd>),
    /// One beneath it, opened for the operation.
    Opened(File),
}

#[cfg(feature = "unstable-grants")]
impl Entry {
    /// The entry `path` names, whose place is `beneath`, to do `what` to it.
    ///
    /// Cancel safe: it changes nothing, and the descriptor of an open
    /// that was dropped is closed.
    async fn open(
        path: KernelBox<CString>,
        beneath: Option<crate::grant::Beneath>,
        what: &'static str,
    ) -> io::Result<Self> {
        use crate::grant::{Beneath, Rel};
        let Some(Beneath { dir, rel }) = beneath else {
            return Ok(Entry {
                dir: EntryDir::Working,
                name: GrantName::new(path, Rel::Offset(0))?,
            });
        };
        let mut name = GrantName::new(path, rel)?;
        let (parent, start) = split_entry(name.bytes());
        let parent = match parent {
            b"" => None,
            p => Some(c_path(Path::new(OsStr::from_bytes(p)))?),
        };
        name.offset += start;
        // macOS follows a link whose name has a slash after it. Without
        // the slash the kernel still says what is no directory, except to
        // a rename.
        #[cfg(not(target_os = "linux"))]
        {
            let entry = name.bytes();
            let len = entry.iter().rposition(|&b| b != b'/').map_or(0, |i| i + 1);
            if len < entry.len() {
                let bare = c_path(Path::new(OsStr::from_bytes(&entry[..len])))?;
                let slashed = std::mem::replace(&mut name.name, bare);
                name.given.get_or_insert(slashed);
                name.offset = 0;
            }
        }
        let dir = match parent {
            None => EntryDir::Granted(dir),
            Some(parent) => {
                let parent = GrantName::new(parent, Rel::Offset(0))?;
                let (res, _) = grant_open(parent, dir, sys::DIR_FLAGS, 0).await;
                EntryDir::Opened(File::from_fd(name.done(res, what)?))
            }
        };
        Ok(Entry { dir, name })
    }

    /// The directory for an operation, open as long as `self` is.
    fn dir(&self) -> RawFd {
        match &self.dir {
            EntryDir::Working => libc::AT_FDCWD,
            EntryDir::Granted(fd) => fd.as_raw_fd(),
            EntryDir::Opened(file) => file.fd,
        }
    }

    /// The name for an operation, valid as long as `self` is, wherever it
    /// moves.
    fn name(&self) -> *const libc::c_char {
        self.name.c_ptr()
    }
}

/// `rel` (relative, not empty) split before its last component: the
/// directory that holds it (empty when that is the one `rel` is relative
/// to), and where the component starts. The slashes after it stay with it.
#[cfg(feature = "unstable-grants")]
fn split_entry(rel: &[u8]) -> (&[u8], usize) {
    let end = |b: &[u8]| b.iter().rposition(|&c| c != b'/').map_or(0, |i| i + 1);
    let start = rel[..end(rel)]
        .iter()
        .rposition(|&c| c == b'/')
        .map_or(0, |i| i + 1);
    (&rel[..end(&rel[..start])], start)
}

/// Opens `path` beneath `dir` without following links, as [`grant_open`]
/// does, but blocking: for what is done while a grant is built, or beside a
/// system call that blocks itself. An error is what [`grant_refusal`] takes.
#[cfg(feature = "unstable-grants")]
fn open_now(
    dir: &std::os::fd::OwnedFd,
    path: *const libc::c_char,
    flags: i32,
    mode: u32,
) -> Result<std::os::fd::OwnedFd, i32> {
    let how = sys::open_how(flags, mode);
    for _ in 0..ROOT_ATTEMPTS {
        // SAFETY: a valid C string, and the directory is open.
        let fd = unsafe { sys::open_beneath(dir.as_raw_fd(), path, &how) };
        if fd >= 0 {
            // SAFETY: the open just returned it, and nothing else has it.
            return Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as RawFd) });
        }
        let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if errno != libc::EAGAIN {
            return Err(-errno);
        }
    }
    Err(-libc::EAGAIN)
}

/// Opens the directory `dir`, an absolute path, for a rule of a grant: where
/// its place is under the grants around that, or from the root. No link is
/// followed, and an error is that of the kernel. Blocking.
#[cfg(feature = "unstable-grants")]
pub(crate) fn open_granted(
    dir: &Path,
    place: Option<crate::grant::Beneath>,
) -> io::Result<std::os::fd::OwnedFd> {
    let place = place.map_or_else(|| from_root(dir), Ok)?;
    let name = GrantName::new(c_path(dir)?, place.rel)?;
    open_now(&place.dir, name.c_ptr(), sys::DIR_FLAGS, 0).map_err(os_err)
}

/// Opens `path`, whose place is `beneath` (see [`crate::grant::place`]), with
/// `flags`. Blocking, as those below, which all tell a refusal to do `what` to
/// the path `given`.
#[cfg(feature = "unstable-grants")]
pub(crate) fn open_placed(
    beneath: crate::grant::Beneath,
    path: &Path,
    given: &Path,
    flags: i32,
    mode: u32,
    what: &'static str,
) -> io::Result<std::os::fd::OwnedFd> {
    let name = GrantName::new(c_path(path)?, beneath.rel)?;
    let opened = open_now(&beneath.dir, name.c_ptr(), flags, mode);
    opened.map_err(|res| grant_refusal(res, what, given))
}

/// Creates the directory `plain`, whose place is `beneath`, with those
/// missing on the way, as `std::fs::create_dir_all` does, and opens it: each
/// is made in the one before it, by name. `plain` has no `..` in it (see
/// [`crate::grant::lexical`]).
#[cfg(all(feature = "unstable-grants", feature = "unstable-record"))]
pub(crate) fn create_dirs_placed(
    beneath: crate::grant::Beneath,
    plain: &Path,
    given: &Path,
    what: &'static str,
) -> io::Result<Arc<std::os::fd::OwnedFd>> {
    let path = GrantName::new(c_path(plain)?, beneath.rel)?;
    let mut at = beneath.dir;
    let names = path.bytes().split(|&b| b == b'/');
    for name in names.filter(|n| !matches!(*n, b"" | b".")) {
        let name = c_path(Path::new(OsStr::from_bytes(name)))?;
        // SAFETY: a valid C string, and the directory is open.
        if unsafe { libc::mkdirat(at.as_raw_fd(), name.c_ptr(), 0o777) } < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(e);
            }
        }
        let next = open_now(&at, name.c_ptr(), sys::DIR_FLAGS, 0);
        at = Arc::new(next.map_err(|res| grant_refusal(res, what, given))?);
    }
    Ok(at)
}

/// Creates the file `name`, or empties it, in the open directory `dir`,
/// without following a link of that name.
#[cfg(all(feature = "unstable-grants", feature = "unstable-record"))]
pub(crate) fn create_in(
    dir: &std::os::fd::OwnedFd,
    name: &OsStr,
    given: &Path,
    what: &'static str,
) -> io::Result<std::fs::File> {
    let name = c_path(Path::new(name))?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC;
    let opened = open_now(dir, name.c_ptr(), flags, 0o666);
    let file = opened.map_err(|res| grant_refusal(res, what, given))?;
    Ok(file.into())
}

/// The directory entry `beneath` names, for a system call that takes no
/// directory: the directory, opened beneath the granted one without
/// following links, and the name there. `path` is the path that was given to
/// [`crate::grant::place`].
#[cfg(feature = "unstable-grants")]
pub(crate) fn entry_beneath(
    beneath: crate::grant::Beneath,
    path: &Path,
    given: &Path,
    what: &'static str,
) -> io::Result<(Arc<std::os::fd::OwnedFd>, CString)> {
    let c_string = |bytes: &[u8]| c_path(Path::new(OsStr::from_bytes(bytes)));
    let path = GrantName::new(c_path(path)?, beneath.rel)?;
    let (parent, start) = split_entry(path.bytes());
    let entry = c_string(&path.bytes()[start..])?.get().clone();
    if parent.is_empty() {
        return Ok((beneath.dir, entry));
    }
    let parent = c_string(parent)?;
    let dir = open_now(&beneath.dir, parent.c_ptr(), sys::DIR_FLAGS, 0);
    let dir = dir.map_err(|res| grant_refusal(res, what, given))?;
    Ok((Arc::new(dir), entry))
}

/// An entry of a directory that is held open, for the calls of
/// [`crate::grant::EntryAt`]: each is made in that directory, without a path
/// that leads there and without following a link of the entry's name. Blocking.
#[cfg(feature = "unstable-grants")]
pub(crate) struct HeldEntry<'a> {
    pub(crate) dir: &'a std::os::fd::OwnedFd,
    pub(crate) name: &'a OsStr,
    /// The path that was given, and what is done to it: for a refusal.
    pub(crate) given: &'a Path,
    pub(crate) what: &'static str,
}

#[cfg(feature = "unstable-grants")]
impl HeldEntry<'_> {
    /// Makes a system call with the directory and the name.
    fn call(&self, f: impl Fn(RawFd, *const libc::c_char) -> i32) -> io::Result<()> {
        let name = c_path(Path::new(self.name))?;
        match f(self.dir.as_raw_fd(), name.c_ptr()) {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub(crate) fn open(&self, flags: i32, mode: u32) -> io::Result<std::fs::File> {
        let name = c_path(Path::new(self.name))?;
        let opened = open_now(self.dir, name.c_ptr(), flags, mode);
        let file = opened.map_err(|res| grant_refusal(res, self.what, self.given))?;
        Ok(file.into())
    }

    pub(crate) fn remove(&self) -> io::Result<()> {
        // SAFETY: a valid C string, and the directory is open.
        self.call(|dir, name| unsafe { libc::unlinkat(dir, name, 0) })
    }

    pub(crate) fn make_dir(&self, mode: u32) -> io::Result<()> {
        // SAFETY: a valid C string, and the directory is open.
        self.call(|dir, name| unsafe { libc::mkdirat(dir, name, mode as libc::mode_t) })
    }

    pub(crate) fn rename(&self, to: &HeldEntry<'_>) -> io::Result<()> {
        let new = c_path(Path::new(to.name))?;
        let new_dir = to.dir.as_raw_fd();
        // SAFETY: valid C strings, and both directories are open.
        self.call(|dir, name| unsafe { libc::renameat(dir, name, new_dir, new.c_ptr()) })
    }

    pub(crate) fn exists(&self) -> io::Result<bool> {
        // SAFETY: all zeros is a valid `stat`.
        let mut stat: libc::stat = unsafe { mem::zeroed() };
        let out: *mut libc::stat = &mut stat;
        // SAFETY: a valid C string, `stat` is writable, and the directory is
        // open.
        let look = |dir, name| unsafe { libc::fstatat(dir, name, out, libc::AT_SYMLINK_NOFOLLOW) };
        match self.call(look) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The directory, to read or to sync: `dir` may be open for neither.
    pub(crate) fn directory(&self) -> io::Result<std::fs::File> {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        let dir = open_now(self.dir, c".".as_ptr(), flags, 0).map_err(os_err)?;
        Ok(dir.into())
    }

    pub(crate) fn names(&self) -> io::Result<Vec<OsString>> {
        let dir = self.directory()?;
        let mut state = sys::DirState::default();
        let mut batch = Vec::with_capacity(DIR_BATCH);
        let mut names = Vec::new();
        while sys::read_dir_batch(&mut state, dir.as_raw_fd(), &mut batch)? > 0 {
            let mut at = 0;
            while let Some((record, next)) = DirRecord::read(&batch, at) {
                if !matches!(record.name, b"." | b"..") {
                    names.push(OsString::from_vec(record.name.to_vec()));
                }
                at = next;
            }
        }
        Ok(names)
    }
}

/// The place of `path`, an absolute one, in the whole file system: for a
/// path a capability grant names itself, instead of a directory above it.
#[cfg(feature = "unstable-grants")]
fn from_root(path: &Path) -> io::Result<crate::grant::Beneath> {
    let root = c_path(Path::new("/"))?;
    // SAFETY: a valid C string; the descriptor returned is ours.
    let fd = unsafe { libc::open(root.c_ptr(), sys::DIR_FLAGS) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the open just returned it, and nothing else has it.
    let dir = Arc::new(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
    let slashes = path.as_os_str().as_bytes().iter();
    let rel = crate::grant::Rel::Offset(slashes.take_while(|&&b| b == b'/').count());
    Ok(crate::grant::Beneath { dir, rel })
}

/// The socket file at `path`, an absolute one, to connect to, without a
/// right to read it: a name for it that nothing renames. No link is followed.
/// `given` is the path as it was given.
#[cfg(all(target_os = "linux", feature = "unstable-grants"))]
pub(crate) fn open_socket(path: &Path, given: &Path) -> io::Result<std::os::fd::OwnedFd> {
    let flags = libc::O_PATH | libc::O_CLOEXEC;
    open_placed(from_root(path)?, path, given, flags, 0, "connect to")
}

/// Refuses to connect to a link at `path`, an absolute one, or through one
/// on the way to it. `given` is the path as it was given.
#[cfg(all(unix, not(target_os = "linux"), feature = "unstable-grants"))]
pub(crate) fn no_link_at(path: &Path, given: &Path) -> io::Result<()> {
    const WHAT: &str = "connect to";
    let (dir, name) = entry_beneath(from_root(path)?, path, given, WHAT)?;
    // SAFETY: all-zero is a valid stat buffer (plain integers).
    let mut out: sys::StatBuf = unsafe { mem::zeroed() };
    let flags = libc::AT_SYMLINK_NOFOLLOW;
    // SAFETY: a valid C string and a valid place for the result.
    let res = unsafe {
        sys::stat_at(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags,
            sys::STAT_MASK,
            &mut out,
        )
    };
    if res < 0 {
        return Err(io::Error::last_os_error());
    }
    if sys::stat_fields(&out).1 & sys::mode::S_IFMT == sys::mode::S_IFLNK {
        return Err(grant_refusal(-libc::ELOOP, WHAT, given));
    }
    Ok(())
}

/// Which file or directory `open` is: its device and inode. No other has them
/// while it is open.
#[cfg(feature = "unstable-grants")]
pub(crate) fn which(open: &std::os::fd::OwnedFd) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let there = std::fs::File::from(open.try_clone()?).metadata()?;
    Ok((there.dev(), there.ino()))
}

/// [`which`] directory `rel` is beneath the open directory `dir`, by a path
/// that goes through no link; `None` if there is none. Blocking.
#[cfg(feature = "unstable-grants")]
pub(crate) fn which_beneath(dir: &std::os::fd::OwnedFd, rel: &Path) -> Option<(u64, u64)> {
    let rel = c_path(rel).ok()?;
    let there = open_now(dir, rel.c_ptr(), sys::DIR_FLAGS, 0).ok()?;
    which(&there).ok()
}

/// `path` leads to the open directory `dir`, links followed. Blocking.
#[cfg(feature = "unstable-grants")]
pub(crate) fn is_at(dir: &std::os::fd::OwnedFd, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (which(dir), std::fs::metadata(path)) {
        (Ok(held), Ok(there)) => held == (there.dev(), there.ino()),
        _ => false,
    }
}

/// A removal or a new directory under a capability grant, made by name in
/// the directory that holds it (see [`Entry`]).
///
/// Not cancel safe, as what it stands for ([`remove_file`],
/// [`create_dir`]): dropped, it may have been done.
#[cfg(feature = "unstable-grants")]
async fn grant_change(path: KernelBox<CString>, io: Io) -> io::Result<i32> {
    // A granted directory that exists may be "created" (`mkdir -p` does,
    // and the kernel says it exists); it cannot be removed.
    let (reach, what) = match io {
        Io::UnlinkAt { .. } => (Reach::Entry, "remove"),
        _ => (Reach::Write, "create the directory"),
    };
    let place = grant_place(path.get(), reach, what)?;
    #[cfg(not(target_os = "linux"))]
    if matches!(io, Io::UnlinkAt { flags: 0, .. }) && path.get().to_bytes().ends_with(b"/") {
        return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
    }
    let at = Entry::open(path, place, what).await?;
    let (dir, path) = (at.dir(), at.name());
    let io = match io {
        Io::UnlinkAt { flags, .. } => Io::UnlinkAt { dir, path, flags },
        Io::MkDirAt { mode, .. } => Io::MkDirAt { dir, path, mode },
        _ => unreachable!("only removals and new directories are made here"),
    };
    // SAFETY: the operation's pointer is into the entry's name, in a
    // `KernelBox`; the entry goes with it, and keeps the directory open
    // until the operation is done.
    let (res, _, _at) = unsafe { Op::new(io, at) }.await;
    if res < 0 {
        Err(os_err(res))
    } else {
        Ok(res)
    }
}

/// [`rename`] under a capability grant: both ends must be granted, and each
/// is an entry of its directory (see [`Entry`]).
///
/// Not cancel safe, as [`rename`].
#[cfg(feature = "unstable-grants")]
async fn grant_rename(from: KernelBox<CString>, to: KernelBox<CString>) -> io::Result<()> {
    const WHAT: [&str; 2] = ["rename", "rename to"];
    let from_place = grant_place(from.get(), Reach::Entry, WHAT[0])?;
    let to_place = grant_place(to.get(), Reach::Entry, WHAT[1])?;
    let ends = (
        Entry::open(from, from_place, WHAT[0]).await?,
        Entry::open(to, to_place, WHAT[1]).await?,
    );
    let io = Io::RenameAt {
        from_dir: ends.0.dir(),
        from: ends.0.name(),
        to_dir: ends.1.dir(),
        to: ends.1.name(),
    };
    // SAFETY: as in `grant_change`, for both entries.
    let (res, _, _ends) = unsafe { Op::new(io, ends) }.await;
    if res < 0 {
        Err(os_err(res))
    } else {
        Ok(())
    }
}

/// [`metadata`] (`follow`) and [`symlink_metadata`] under a capability
/// grant: of what the path names beneath the granted directory. A link at
/// its end is refused where it would be followed, as every link is.
///
/// Cancel safe: it changes nothing.
#[cfg(feature = "unstable-grants")]
async fn grant_metadata(path: KernelBox<CString>, follow: bool) -> io::Result<Metadata> {
    use crate::sandbox::Need;
    const WHAT: &str = "read the metadata of";
    crate::sandbox::check(Need::Read, WHAT, path.get())?;
    let reach = if follow { Reach::Read } else { Reach::Look };
    let Some(beneath) = grant_place(path.get(), reach, WHAT)? else {
        let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
        return statx(libc::AT_FDCWD, path, flags).await;
    };
    let name = GrantName::new(path, beneath.rel)?;
    // Linux has no stat with `RESOLVE_BENEATH`: an `O_PATH` open, then a
    // stat of what it opened, which is a link only where asked for.
    #[cfg(target_os = "linux")]
    {
        let link = if follow { 0 } else { libc::O_NOFOLLOW };
        let flags = libc::O_PATH | libc::O_CLOEXEC | link;
        let (res, name) = grant_open(name, beneath.dir, flags, 0).await;
        File::from_fd(name.done(res, WHAT)?).metadata().await
    }
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: all-zero is a valid stat buffer (plain integers).
        let out: KernelBox<sys::StatBuf> = KernelBox::new(unsafe { mem::zeroed() });
        let io = Io::Statx {
            dir: beneath.dir.as_raw_fd(),
            path: name.c_ptr(),
            // Refuses a link on the way, and describes one at the end.
            flags: sys::AT_SYMLINK_NOFOLLOW_ANY,
            mask: sys::STAT_MASK,
            out: out.as_ptr(),
        };
        // SAFETY: the path and the output are in `KernelBox`es; the
        // directory goes with them, open until the operation is done.
        let (res, _, (name, out, _dir)) = unsafe { Op::new(io, (name, out, beneath.dir)) }.await;
        name.done(res, WHAT)?;
        let meta = Metadata::of(out.get());
        if follow && meta.is_symlink() {
            name.done(-libc::ELOOP, WHAT)?;
        }
        Ok(meta)
    }
}

#[cfg(feature = "unstable-grants")]
thread_local! {
    /// `open_how`s of finished opens under a grant, for the next ones: an
    /// open then costs no allocation for it.
    static HOWS: std::cell::RefCell<Vec<KernelBox<sys::OpenHow>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// A `KernelBox` holding `how`: a spare one when the thread has one.
#[cfg(feature = "unstable-grants")]
fn take_how(how: sys::OpenHow) -> KernelBox<sys::OpenHow> {
    match HOWS.try_with(|h| h.borrow_mut().pop()).ok().flatten() {
        Some(b) => {
            // SAFETY: a spare box belongs to no operation (it was given
            // back once its open was done), so nothing else reads it.
            unsafe { b.as_ptr().write(how) };
            b
        }
        None => KernelBox::new(how),
    }
}

/// Keeps `how` (its operation is done) for the next open, up to a few.
#[cfg(feature = "unstable-grants")]
fn give_how(how: KernelBox<sys::OpenHow>) {
    let _ = HOWS.try_with(|h| {
        let mut h = h.borrow_mut();
        if h.len() < 8 {
            h.push(how);
        }
    });
}

/// What an open with `flags` needs from the sandbox, and its name.
fn open_need(flags: i32) -> (crate::sandbox::Need, &'static str) {
    match crate::sandbox::Need::of_open(flags) {
        crate::sandbox::Need::Read => (crate::sandbox::Need::Read, "open"),
        crate::sandbox::Need::Write => (crate::sandbox::Need::Write, "open for writing"),
    }
}

/// How a file is opened; see [`File::options`].
///
/// The options are those of [`std::fs::OpenOptions`].
#[derive(Clone, Debug)]
pub struct OpenOptions {
    read: bool,
    write: bool,
    append: bool,
    truncate: bool,
    create: bool,
    create_new: bool,
    mode: u32,
    custom_flags: i32,
}

impl OpenOptions {
    /// All options off; permissions `0o666` (before the umask) for new files.
    pub fn new() -> Self {
        Self {
            read: false,
            write: false,
            append: false,
            truncate: false,
            create: false,
            create_new: false,
            mode: 0o666,
            custom_flags: 0,
        }
    }

    /// Open for reading.
    pub fn read(mut self, read: bool) -> Self {
        self.read = read;
        self
    }

    /// Open for writing.
    pub fn write(mut self, write: bool) -> Self {
        self.write = write;
        self
    }

    /// Every write goes to the end of the file, whatever offset it names.
    pub fn append(mut self, append: bool) -> Self {
        self.append = append;
        self
    }

    /// Cut the file to length zero when opening it.
    pub fn truncate(mut self, truncate: bool) -> Self {
        self.truncate = truncate;
        self
    }

    /// Create the file if it does not exist.
    pub fn create(mut self, create: bool) -> Self {
        self.create = create;
        self
    }

    /// Create the file, failing if it already exists.
    pub fn create_new(mut self, create_new: bool) -> Self {
        self.create_new = create_new;
        self
    }

    /// Permission bits for a newly created file.
    pub fn mode(mut self, mode: u32) -> Self {
        self.mode = mode;
        self
    }

    /// Extra `open(2)` flags, for example `libc::O_DIRECT`. The access mode
    /// bits (`O_RDONLY`, `O_WRONLY`, `O_RDWR`) are ignored: they come from
    /// [`read`](Self::read), [`write`](Self::write) and
    /// [`append`](Self::append), as in the standard library.
    pub fn custom_flags(mut self, flags: i32) -> Self {
        self.custom_flags = flags;
        self
    }

    fn flags(&self) -> io::Result<i32> {
        let access = match (self.read, self.write, self.append) {
            (true, false, false) => libc::O_RDONLY,
            (false, true, false) => libc::O_WRONLY,
            (true, true, false) => libc::O_RDWR,
            (false, _, true) => libc::O_WRONLY | libc::O_APPEND,
            (true, _, true) => libc::O_RDWR | libc::O_APPEND,
            (false, false, false) => {
                return Err(invalid_options(
                    "the open options ask for neither read, write nor append access",
                    "add .read(true), .write(true) or .append(true)",
                ))
            }
        };
        let writable = self.write || self.append;
        if !writable && (self.truncate || self.create || self.create_new) {
            let what = if self.truncate {
                "truncate"
            } else if self.create_new {
                "create_new"
            } else {
                "create"
            };
            return Err(invalid_options(
                format!("the open options ask for {what} without write access"),
                format!("add .write(true) (or .append(true)), or remove .{what}(true)"),
            ));
        }
        if self.append && self.truncate && !self.create_new {
            return Err(invalid_options(
                "the open options ask for both append and truncate",
                "to empty the file and then append, open it with .write(true).truncate(true) \
                 and write in order; to keep what it has, remove .truncate(true)",
            ));
        }
        let creation = match (self.create, self.truncate, self.create_new) {
            (_, _, true) => libc::O_CREAT | libc::O_EXCL,
            (false, false, false) => 0,
            (true, false, false) => libc::O_CREAT,
            (false, true, false) => libc::O_TRUNC,
            (true, true, false) => libc::O_CREAT | libc::O_TRUNC,
        };
        // The access mode comes from read/write/append alone, as in the
        // standard library: custom flags cannot turn a read-only open into a
        // writable one. Only the two access bits are cleared: musl's
        // `O_ACCMODE` also holds `O_PATH` (as `O_SEARCH`), and masking with
        // it dropped `O_PATH` from the custom flags there.
        Ok(access | creation | libc::O_CLOEXEC | (self.custom_flags & !ACCESS_BITS))
    }

    /// Opens `path` with these options.
    ///
    /// If the future is dropped once the open has started, the descriptor
    /// it may still produce is closed. What the open did to the file stays
    /// done: a dropped `create` or `truncate` may have created or emptied
    /// the file, in any runtime.
    ///
    /// Not cancel safe when the options create or truncate (see above); cancel
    /// safe otherwise: a dropped open leaves no descriptor behind.
    pub async fn open<P: AsRef<Path>>(&self, path: P) -> io::Result<File> {
        let flags = self.flags()?;
        let path = c_path(path.as_ref())?;
        let io = Io::OpenAt {
            path: path.c_ptr(),
            flags,
            mode: self.mode,
        };
        let fd = path_op(path, io).await?;
        Ok(File::from_fd(fd))
    }

    /// Opens `path` beneath `root` with these options, refusing a path
    /// that could lead out of it (see [`Root`]).
    ///
    /// Cancel safe as [`open`](Self::open) is.
    pub async fn open_in<P: AsRef<Path>>(&self, root: &Root, path: P) -> io::Result<File> {
        let flags = self.flags()?;
        let fd = root.open_beneath(path.as_ref(), flags, self.mode).await?;
        Ok(File::from_fd(fd))
    }
}

/// The bits of `open(2)` flags that pick the access mode (`O_RDONLY` is 0):
/// `O_ACCMODE` on glibc, while musl's `O_ACCMODE` also holds `O_PATH`.
const ACCESS_BITS: i32 = libc::O_WRONLY | libc::O_RDWR;

impl Default for OpenOptions {
    fn default() -> Self {
        Self::new()
    }
}

/// Refuses an offset Linux cannot take. io_uring reads `u64::MAX` (-1) as
/// "the file's current position", so without this check such an offset would
/// read or write wherever the descriptor's position happens to be on
/// io_uring, and fail with `EINVAL` on epoll.
#[cold]
fn invalid_options(
    message: impl Into<std::borrow::Cow<'static, str>>,
    fix: impl Into<std::borrow::Cow<'static, str>>,
) -> io::Error {
    raise(Code::InvalidOpenOptions, message, fix)
}

fn check_offset(offset: u64) -> io::Result<()> {
    if offset > i64::MAX as u64 {
        return Err(offset_out_of_range(offset));
    }
    Ok(())
}

#[cold]
fn offset_out_of_range(offset: u64) -> io::Error {
    raise(
        Code::OffsetOutOfRange,
        format!(
            "file offset {offset} is above {}, the largest Linux has",
            i64::MAX
        ),
        "check the arithmetic that computed the offset for a wrap-around. To write at the end \
         of a file, open it with OpenOptions::append(true).",
    )
}

/// An open file.
///
/// All methods take `&self` and name the offset they work at, so a file can
/// be shared (e.g. in an `Rc`) by any number of tasks.
///
/// On Windows, dropping a file that was written to returns before the file
/// is closed: the close waits for the disk, so it runs on a blocking thread.
/// Until it has run, Windows may refuse to rename or remove the file or its
/// directory, or to open it without sharing. Await [`File::close`] first,
/// as when a temporary file you wrote is renamed over another.
pub struct File {
    fd: RawFd,
    _not_send: PhantomData<*const ()>,
}

impl File {
    /// Opens an existing file for reading.
    ///
    /// Cancel safe: if the future is dropped, the descriptor the open may still
    /// produce is closed, and nothing else changes.
    pub async fn open<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        OpenOptions::new().read(true).open(path).await
    }

    /// Opens a file for writing, creating it if needed and emptying it if it
    /// exists.
    ///
    /// Not cancel safe: if the future is dropped, the file may have been
    /// created or emptied (the descriptor is closed either way).
    pub async fn create<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .await
    }

    /// Options for opening a file in any other way.
    pub fn options() -> OpenOptions {
        OpenOptions::new()
    }

    /// Wraps a file opened by the standard library.
    pub fn from_std(file: std::fs::File) -> Self {
        Self::from_fd(file.into_raw_fd())
    }

    fn from_fd(fd: RawFd) -> Self {
        Self {
            fd,
            _not_send: PhantomData,
        }
    }

    /// Reads at `offset` into `buf` (from its start, up to its capacity),
    /// returning the buffer with its length set to the bytes read. `Ok(0)`
    /// means `offset` is at or past the end of the file.
    ///
    /// Like `read(2)`, this may return fewer bytes than there is room for.
    ///
    /// Dropping the future is harmless for a regular file. If the descriptor
    /// is a pipe or a device, a read that is dropped while in flight may
    /// still take data that arrives before the kernel has processed the
    /// cancellation, and that data is lost.
    ///
    /// Fails with `GIONG-E0202` if `offset` is above `i64::MAX`, the largest
    /// file offset Linux has.
    ///
    /// Cancel safe for a regular file, as said above; not for a pipe or a
    /// device.
    pub async fn read_at<B: IoBufMut>(&self, mut buf: B, offset: u64) -> (io::Result<usize>, B) {
        if let Err(e) = check_offset(offset) {
            return (Err(e), buf);
        }
        let len = buf.capacity().min(u32::MAX as usize) as u32;
        // From the page cache at once when it is there (see `read_cached`).
        if let Some(res) = crate::driver::read_cached(self.fd, buf.as_mut_ptr(), len, offset) {
            // SAFETY: the kernel wrote `res` bytes at the start of the buffer.
            unsafe { buf.set_init(res as usize) };
            return (Ok(res as usize), buf);
        }
        let io = Io::Read {
            fd: self.fd,
            buf: buf.as_mut_ptr(),
            len,
            offset,
        };
        // SAFETY: an `IoBufMut`'s bytes stay put when it moves.
        let (res, _, mut buf) = unsafe { Op::new(io, buf) }.await;
        if res < 0 {
            return (Err(os_err(res)), buf);
        }
        // SAFETY: the kernel wrote `res` bytes at the start of the buffer.
        unsafe { buf.set_init(res as usize) };
        (Ok(res as usize), buf)
    }

    /// Writes some bytes of `buf` at `offset`, returning how many were
    /// written.
    ///
    /// Fails with `GIONG-E0202` if `offset` is above `i64::MAX`, the largest
    /// file offset Linux has.
    ///
    /// Not cancel safe: if the future is dropped, some bytes may have been
    /// written without the caller learning how many.
    pub async fn write_at<B: IoBuf>(&self, buf: B, offset: u64) -> (io::Result<usize>, B) {
        self.write_from(buf, 0, offset).await
    }

    /// Writes all of `buf` at `offset`. The buffer is handed back so it can be
    /// reused.
    ///
    /// Not cancel safe: if the future is dropped, part of the data may have
    /// been written.
    pub async fn write_all_at<B: IoBuf>(&self, mut buf: B, offset: u64) -> (io::Result<()>, B) {
        let mut written = 0;
        while written < buf.len() {
            let Some(at) = offset.checked_add(written as u64) else {
                return (Err(offset_out_of_range(offset)), buf);
            };
            let (res, b) = self.write_from(buf, written, at).await;
            buf = b;
            match res {
                Ok(0) => return (Err(io::ErrorKind::WriteZero.into()), buf),
                Ok(n) => written += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return (Err(e), buf),
            }
        }
        (Ok(()), buf)
    }

    async fn write_from<B: IoBuf>(
        &self,
        buf: B,
        skip: usize,
        offset: u64,
    ) -> (io::Result<usize>, B) {
        debug_assert!(skip <= buf.len());
        if let Err(e) = check_offset(offset) {
            return (Err(e), buf);
        }
        let len = (buf.len() - skip).min(u32::MAX as usize) as u32;
        // SAFETY: `skip <= len`, so the pointer stays within the buffer.
        let ptr = unsafe { buf.as_ptr().add(skip) };
        let io = Io::Write {
            fd: self.fd,
            buf: ptr,
            len,
            offset,
        };
        // SAFETY: `ptr` points into `buf`, an `IoBuf`, whose bytes stay put
        // when it moves.
        let (res, _, buf) = unsafe { Op::new(io, buf) }.await;
        if res < 0 {
            (Err(os_err(res)), buf)
        } else {
            (Ok(res as usize), buf)
        }
    }

    /// Flushes data and metadata to the storage device (`fsync`).
    ///
    /// Cancel safe: if the future is dropped, the flush may or may not have
    /// happened, and calling again does it.
    pub async fn sync_all(&self) -> io::Result<()> {
        self.fsync(false).await
    }

    /// Flushes data, and only the metadata needed to read it back
    /// (`fdatasync`).
    ///
    /// Cancel safe, like [`sync_all`](Self::sync_all).
    pub async fn sync_data(&self) -> io::Result<()> {
        self.fsync(true).await
    }

    /// Reserves disk space for the bytes `offset..offset + len`
    /// (`fallocate`), so that writing there later cannot fail for lack of
    /// space. A shorter file grows to `offset + len`, and the new bytes read
    /// as zeros; data already in the file is not touched.
    ///
    /// A `len` of 0 does nothing (`fallocate` itself would refuse it). A
    /// range that ends above `i64::MAX` is refused with
    /// [`OffsetOutOfRange`](crate::error::Code::OffsetOutOfRange).
    ///
    /// Fails with `Unsupported` on a filesystem without `fallocate` (some
    /// network filesystems).
    ///
    /// # Platform
    ///
    /// On macOS (`F_PREALLOCATE`) only the part past the end of the file is
    /// reserved: holes inside a sparse file stay holes, and writing into
    /// them can still fail for lack of space. The file is grown in a
    /// separate step, so a write past `offset + len` that runs at the same
    /// time can be cut off: do not race the two there.
    ///
    /// Cancel safe: if the future is dropped, the space may or may not have
    /// been reserved, and calling again reserves it.
    pub async fn allocate(&self, offset: u64, len: u64) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        if offset
            .checked_add(len)
            .map_or(true, |end| end > i64::MAX as u64)
        {
            return Err(raise(
                Code::OffsetOutOfRange,
                format!(
                    "the {len} bytes at file offset {offset} end above {}, the largest offset \
                     Linux has",
                    i64::MAX
                ),
                "check the arithmetic that computed the offset and the length for a \
                 wrap-around",
            ));
        }
        let io = Io::Fallocate {
            fd: self.fd,
            offset,
            len,
        };
        // SAFETY: the operation has no pointers.
        let (res, _, ()) = unsafe { Op::new(io, ()) }.await;
        match res {
            0.. => Ok(()),
            // The kind is set here, as older standard libraries leave
            // EOPNOTSUPP uncategorised; the OS error is kept inside.
            res if -res == crate::sys::errno::EOPNOTSUPP || -res == crate::sys::errno::ENOTSUP => {
                Err(io::Error::new(io::ErrorKind::Unsupported, os_err(res)))
            }
            res => Err(os_err(res)),
        }
    }

    async fn fsync(&self, datasync: bool) -> io::Result<()> {
        let io = Io::Fsync {
            fd: self.fd,
            datasync,
        };
        // SAFETY: the operation has no pointers.
        let (res, _, ()) = unsafe { Op::new(io, ()) }.await;
        if res < 0 {
            Err(os_err(res))
        } else {
            Ok(())
        }
    }

    /// Size, type and modification time of the file.
    ///
    /// Cancel safe: it changes nothing.
    pub async fn metadata(&self) -> io::Result<Metadata> {
        // An empty path with AT_EMPTY_PATH means "the descriptor itself".
        statx(
            self.fd,
            KernelBox::path(CString::default()),
            crate::sys::AT_EMPTY_PATH,
        )
        .await
    }

    /// The size of the file in bytes, read with a plain `fstat` (a system
    /// call that does not wait for the disk). [`metadata`](Self::metadata)
    /// returns the same number, together with everything else, through the
    /// ring.
    pub fn len(&self) -> io::Result<u64> {
        let len = || {
            // SAFETY: borrows the descriptor for the duration of the call;
            // the `ManuallyDrop` keeps the temporary `std::fs::File` from
            // closing it.
            let file = mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(self.fd) });
            Ok(file.metadata()?.len())
        };
        #[cfg(feature = "unstable-record")]
        return crate::record::value(crate::record::VALUE_FILE_LEN, len);
        #[cfg(not(feature = "unstable-record"))]
        len()
    }

    /// `true` if the file is empty.
    pub fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Closes the file and reports the result. Dropping a `File` closes it
    /// too, but cannot report an error.
    ///
    /// Cancel safe for the descriptor, not for the result: the close is never
    /// cancelled. If the future is dropped, before or after it was first
    /// polled, the descriptor is still closed exactly once, on both drivers;
    /// only the error, if any, is lost. Await it to the end to see the error.
    ///
    /// On Windows, the file is closed when this returns, while dropping a
    /// file that was written to closes it later, on a blocking thread (see
    /// [`File`]): await this before renaming, removing or reopening a file
    /// you wrote.
    pub async fn close(self) -> io::Result<()> {
        let fd = self.fd;
        // ThreadSanitizer keeps track of descriptors, but cannot see a close
        // that goes through the ring (see `Driver::close_fd`). The epoll
        // driver's close is a close(2) it sees.
        #[cfg(giong_tsan)]
        if runtime::driver_kind() == crate::DriverKind::IoUring {
            mem::forget(self);
            // Queued operations on `fd` go to the kernel first, or they could
            // act on whatever gets this number next.
            runtime::with_worker(|w| w.driver.borrow_mut().submit_queued());
            // SAFETY: the descriptor is ours and is closed exactly once.
            return if unsafe { libc::close(fd) } < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            };
        }
        let res = crate::op::close(Io::Close { fd }, self).await;
        if res < 0 {
            Err(os_err(res))
        } else {
            Ok(())
        }
    }
}

impl AsRawFd for File {
    fn as_raw_fd(&self) -> RawFd {
        self.fd
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let fd = self.fd;
        // Through the current worker's ring, or directly if there is none.
        let closed = runtime::try_with_worker(|w| match w.driver.try_borrow_mut() {
            Ok(mut driver) => driver.close_fd(fd),
            Err(_) => w.defer_close(fd),
        })
        .is_some();
        if !closed {
            // SAFETY: the descriptor is ours and is closed exactly once.
            unsafe { libc::close(fd) };
        }
    }
}

impl std::fmt::Debug for File {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("File").field("fd", &self.fd).finish()
    }
}

/// A directory that paths are opened beneath, and never outside of.
///
/// A path from a request, an upload or a configuration file can hold `..`,
/// start with `/`, or reach a symbolic link someone placed in the
/// directory: joined to the directory and opened, it can lead anywhere on
/// the machine. A `Root` opens paths relative to the directory it holds
/// open and refuses, with `GIONG-E0205`, any path that is absolute, has a
/// `..` component, or goes through a symbolic link (wherever the link
/// points). The kernel checks during the open itself, so nothing can swap
/// a directory for a link between a check and the open, as it can with a
/// check made beforehand:
///
/// - On Linux, `openat2(2)` with `RESOLVE_BENEATH`, `RESOLVE_NO_SYMLINKS`
///   and `RESOLVE_NO_MAGICLINKS`, as an io_uring operation on the io_uring
///   driver. Where a seccomp filter hides `openat2` from the epoll driver's
///   threads, the path is opened one component at a time with
///   `O_NOFOLLOW`, which refuses the same paths.
/// - On macOS, `openat(2)` with `O_NOFOLLOW_ANY` (macOS 11).
/// - On Windows, each component is opened without following reparse
///   points, and symbolic links and junctions are refused.
///
/// ```no_run
/// use giong::fs::Root;
///
/// # async fn demo(request_path: &str) -> std::io::Result<()> {
/// let public = Root::new("public").await?;
/// // "css/site.css" opens; "../.env", "/etc/passwd" and a link to either
/// // are refused.
/// let file = public.open(request_path).await?;
/// # Ok(())
/// # }
/// ```
///
/// The directory itself may be reached through a link (`Root::new`
/// follows links like any open): only what is beneath it is checked.
/// Like a [`File`], a `Root` belongs to the worker that opened it; opening
/// one in each worker costs one open.
pub struct Root {
    /// The directory, opened with `O_PATH` on Linux (no read access needed).
    /// Each open beneath it holds a reference until the open is done, so a
    /// root dropped meanwhile does not close it: the kernel looks the
    /// descriptor up when the open runs, and the number could by then name
    /// another directory.
    dir: Rc<File>,
    path: PathBuf,
    /// `path` made absolute when the root was opened, if it was relative:
    /// what a capability grant checks, whatever the process's directory is
    /// by then.
    #[cfg(feature = "unstable-grants")]
    absolute: Option<PathBuf>,
}

/// How many times an open beneath a directory is tried when `openat2` answers
/// `EAGAIN`: it may for a path with `..` when any rename on the machine raced
/// with the lookup. [`Root`] refuses such a path before it asks, so only an
/// open under a capability grant meets it. 16 times were not enough beside
/// programs that rename all the time.
const ROOT_ATTEMPTS: u32 = 128;

impl Root {
    /// Opens the directory `dir` as a root.
    ///
    /// Cancel safe: if the future is dropped, the descriptor the open may
    /// still produce is closed, and nothing else changes.
    pub async fn new<P: AsRef<Path>>(dir: P) -> io::Result<Self> {
        let dir = dir.as_ref();
        let path = c_path(dir)?;
        #[cfg(feature = "unstable-grants")]
        let absolute = match dir.is_absolute() {
            true => None,
            false => std::env::current_dir().ok().map(|cwd| cwd.join(dir)),
        };
        // Under a grant, the directory of that path is the one to open:
        // another thread may have changed the process's since.
        #[cfg(feature = "unstable-grants")]
        let path = match &absolute {
            Some(absolute) if crate::grant::active() => c_path(absolute)?,
            _ => path,
        };
        let io = Io::OpenAt {
            path: path.c_ptr(),
            flags: sys::DIR_FLAGS,
            mode: 0,
        };
        let fd = path_op(path, io).await?;
        Ok(Self {
            dir: Rc::new(File::from_fd(fd)),
            path: dir.to_path_buf(),
            #[cfg(feature = "unstable-grants")]
            absolute,
        })
    }

    /// Opens the file at `path` beneath the root for reading.
    ///
    /// Cancel safe: if the future is dropped, the descriptor the open may
    /// still produce is closed, and nothing else changes.
    pub async fn open<P: AsRef<Path>>(&self, path: P) -> io::Result<File> {
        OpenOptions::new().read(true).open_in(self, path).await
    }

    /// Opens the file at `path` beneath the root for writing, creating it
    /// if needed and emptying it if it exists.
    ///
    /// Not cancel safe: if the future is dropped, the file may have been
    /// created or emptied (the descriptor is closed either way).
    pub async fn create<P: AsRef<Path>>(&self, path: P) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open_in(self, path)
            .await
    }

    /// Reads the whole file at `path` beneath the root, as [`read`] does.
    ///
    /// Cancel safe for a regular file: if the future is dropped, nothing
    /// changes and the file is closed.
    pub async fn read<P: AsRef<Path>>(&self, path: P) -> io::Result<Vec<u8>> {
        #[cfg(any(target_os = "macos", giong_libkqueue))]
        if whole::in_one_job() {
            let path = path.as_ref();
            let flags = OpenOptions::new().read(true).flags()?;
            let name = self.allowed(path, flags, 0)?.get().clone();
            match whole::read_beneath(Rc::clone(&self.dir), name, flags).await {
                Ok((data, None)) => return Ok(data),
                Ok((data, Some(file))) => return read_all(file, data).await,
                // Something was renamed on the way: `open_beneath` tries
                // again.
                Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => {}
                Err(e) => return Err(self.refused(path, e)),
            }
        }
        read_all(self.open(path).await?, Vec::new()).await
    }

    /// Size, type and modification time of what is at `path` beneath the
    /// root. A symbolic link there is refused, as everywhere under a root.
    ///
    /// Cancel safe: it changes nothing.
    pub async fn metadata<P: AsRef<Path>>(&self, path: P) -> io::Result<Metadata> {
        let path = path.as_ref();
        #[cfg(target_os = "linux")]
        {
            // Linux has no stat with `RESOLVE_BENEATH`: an `O_PATH` open
            // beneath the root, then a stat of what it opened.
            let fd = self
                .open_beneath(path, libc::O_PATH | libc::O_CLOEXEC, 0)
                .await?;
            File::from_fd(fd).metadata().await
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.check(path)?;
            #[cfg(feature = "unstable-grants")]
            if crate::grant::active() {
                crate::grant::ask(&crate::grant::Asked::Path {
                    path: &self.absolute.as_ref().unwrap_or(&self.path).join(path),
                    reach: Reach::Read,
                    what: "read the metadata of",
                })?;
            }
            let meta = statx(self.dir.fd, c_path(path)?, sys::AT_SYMLINK_NOFOLLOW_ANY)
                .await
                .map_err(|e| self.refused(path, e))?;
            // `AT_SYMLINK_NOFOLLOW_ANY` refuses a link on the way but, like
            // `AT_SYMLINK_NOFOLLOW`, describes one at the end of the path.
            if meta.is_symlink() {
                return Err(self.outside(path, "goes through a symbolic link"));
            }
            Ok(meta)
        }
    }

    /// Opens the directory at `path` beneath this root as a root of its
    /// own, for paths beneath it.
    ///
    /// Cancel safe: if the future is dropped, the descriptor the open may
    /// still produce is closed, and nothing else changes.
    pub async fn open_root<P: AsRef<Path>>(&self, path: P) -> io::Result<Root> {
        let path = path.as_ref();
        let fd = self.open_beneath(path, sys::DIR_FLAGS, 0).await?;
        Ok(Root {
            dir: Rc::new(File::from_fd(fd)),
            path: self.path.join(path),
            #[cfg(feature = "unstable-grants")]
            absolute: self.absolute.as_ref().map(|a| a.join(path)),
        })
    }

    /// The directory's path, as given to [`new`](Self::new) (joined with
    /// the path given to [`open_root`](Self::open_root)).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Refuses, before asking the kernel, an absolute path and one with a
    /// `..` component.
    fn check(&self, path: &Path) -> io::Result<()> {
        use std::path::Component;
        for part in path.components() {
            match part {
                Component::RootDir => return Err(self.outside(path, "is absolute")),
                Component::ParentDir => return Err(self.outside(path, "has a .. component")),
                _ => {}
            }
        }
        Ok(())
    }

    /// `path` for the kernel, if it may be opened with `flags` and `mode`
    /// beneath the root: by its form, the runtime's sandbox and the grants in force.
    fn allowed(&self, path: &Path, flags: i32, _mode: u32) -> io::Result<KernelBox<CString>> {
        self.check(path)?;
        let name = c_path(path)?;
        let (need, what) = open_need(flags);
        #[cfg(feature = "unstable-grants")]
        let dir = self.absolute.as_ref().unwrap_or(&self.path);
        #[cfg(feature = "unstable-grants")]
        crate::sandbox::check_beneath(need, what, dir, name.get())?;
        #[cfg(not(feature = "unstable-grants"))]
        crate::sandbox::check(need, what, name.get())?;
        #[cfg(feature = "unstable-grants")]
        if crate::grant::active() {
            no_set_id(name.get(), flags, _mode)?;
            crate::grant::ask(&crate::grant::Asked::Path {
                path: &dir.join(path),
                reach: open_reach(flags, need),
                what,
            })?;
        }
        Ok(name)
    }

    /// The descriptor of what is at `path` beneath the root, opened with
    /// `flags` and `mode`.
    async fn open_beneath(&self, path: &Path, flags: i32, mode: u32) -> io::Result<RawFd> {
        let mut name = self.allowed(path, flags, mode)?;
        let mut how = KernelBox::new(sys::open_how(flags, mode));
        let mut attempts = 1;
        loop {
            let io = Io::OpenBeneath {
                dir: self.dir.fd,
                path: name.c_ptr(),
                how: how.as_ptr(),
            };
            // SAFETY: the operation's pointers are to the path and to `how`,
            // both in `KernelBox`es. The directory goes with them, so that it
            // stays open until the operation is done even if the root and
            // this future are dropped.
            let (res, _, back) = unsafe { Op::new(io, (name, how, Rc::clone(&self.dir))) }.await;
            (name, how, _) = back;
            if res >= 0 {
                return Ok(res);
            }
            if res == -libc::EAGAIN && attempts < ROOT_ATTEMPTS {
                attempts += 1;
                continue;
            }
            return Err(self.refused(path, os_err(res)));
        }
    }

    /// `e` as `GIONG-E0205` when the kernel refused the path as leading out
    /// of the root.
    fn refused(&self, path: &Path, e: io::Error) -> io::Error {
        match e.raw_os_error() {
            Some(libc::ELOOP) => self.outside(path, "goes through a symbolic link"),
            Some(libc::EXDEV) => self.outside(path, "leads outside the directory"),
            _ => e,
        }
    }

    #[cold]
    fn outside(&self, path: &Path, why: &str) -> io::Error {
        raise(
            Code::OutsideRoot,
            format!(
                "the path {path:?} {why}, so it is not opened beneath the root {:?}",
                self.path
            ),
            "give a path relative to the root, without .. and without symbolic links on the \
             way; to open files in a directory a link leads to, open a Root on that directory",
        )
    }
}

impl std::fmt::Debug for Root {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Root")
            .field("path", &self.path)
            .field("fd", &self.dir.fd)
            .finish()
    }
}

/// What [`metadata`] and [`File::metadata`] report about a file.
#[derive(Clone, Debug)]
pub struct Metadata {
    len: u64,
    mode: u32,
    modified: SystemTime,
}

impl Metadata {
    #[inline]
    fn of(stat: &sys::StatBuf) -> Self {
        let (len, mode, mtime_sec, mtime_nsec) = sys::stat_fields(stat);
        let since_epoch = Duration::new(mtime_sec.unsigned_abs(), mtime_nsec);
        let modified = if mtime_sec >= 0 {
            SystemTime::UNIX_EPOCH + since_epoch
        } else {
            SystemTime::UNIX_EPOCH - Duration::from_secs(mtime_sec.unsigned_abs())
                + Duration::from_nanos(mtime_nsec.into())
        };
        Self {
            len,
            mode,
            modified,
        }
    }

    /// Size in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// `true` for an empty file.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// `true` for a regular file.
    pub fn is_file(&self) -> bool {
        self.file_type().is_file()
    }

    /// `true` for a directory.
    pub fn is_dir(&self) -> bool {
        self.file_type().is_dir()
    }

    /// `true` for a symbolic link (only reported by [`symlink_metadata`]).
    pub fn is_symlink(&self) -> bool {
        self.file_type().is_symlink()
    }

    /// The type of the file.
    pub fn file_type(&self) -> FileType {
        FileType(self.mode & sys::mode::S_IFMT)
    }

    /// File type and permission bits, as in `st_mode`.
    pub fn mode(&self) -> u32 {
        self.mode
    }

    /// When the contents were last modified.
    pub fn modified(&self) -> SystemTime {
        self.modified
    }
}

async fn statx(dir: RawFd, path: KernelBox<CString>, flags: i32) -> io::Result<Metadata> {
    // SAFETY: all-zero is a valid stat buffer (plain integers).
    let out: KernelBox<sys::StatBuf> = KernelBox::new(unsafe { mem::zeroed() });
    let mask = sys::STAT_MASK;
    let io = Io::Statx {
        dir,
        path: path.c_ptr(),
        flags,
        mask,
        out: out.as_ptr(),
    };
    sandbox_check(&io, path.get())?;
    // SAFETY: the path and the output are in `KernelBox`es.
    let (res, _, (_path, out)) = unsafe { Op::new(io, (path, out)) }.await;
    if res < 0 {
        return Err(os_err(res));
    }
    Ok(Metadata::of(out.get()))
}

/// Size, type and modification time of the file at `path`, following
/// symbolic links.
///
/// Cancel safe: it changes nothing.
pub async fn metadata<P: AsRef<Path>>(path: P) -> io::Result<Metadata> {
    #[cfg(feature = "unstable-grants")]
    if crate::grant::active() {
        return Box::pin(grant_metadata(c_path(path.as_ref())?, true)).await;
    }
    statx(libc::AT_FDCWD, c_path(path.as_ref())?, 0).await
}

/// Like [`metadata`], but describes a symbolic link itself instead of what it
/// points at.
///
/// Cancel safe: it changes nothing.
pub async fn symlink_metadata<P: AsRef<Path>>(path: P) -> io::Result<Metadata> {
    #[cfg(feature = "unstable-grants")]
    if crate::grant::active() {
        return Box::pin(grant_metadata(c_path(path.as_ref())?, false)).await;
    }
    statx(
        libc::AT_FDCWD,
        c_path(path.as_ref())?,
        libc::AT_SYMLINK_NOFOLLOW,
    )
    .await
}

/// Reads a whole file.
///
/// Cancel safe for a regular file: if the future is dropped, nothing changes
/// and the file is closed.
pub async fn read<P: AsRef<Path>>(path: P) -> io::Result<Vec<u8>> {
    #[cfg(any(target_os = "macos", giong_libkqueue))]
    if whole::in_one_job() {
        let (data, rest) = whole::read(path.as_ref()).await?;
        return match rest {
            None => Ok(data),
            Some(file) => read_all(file, data).await,
        };
    }
    read_all(File::open(path).await?, Vec::new()).await
}

/// The whole of `file`, of which `data` is the start (mostly nothing yet).
async fn read_all(file: File, mut data: Vec<u8>) -> io::Result<Vec<u8>> {
    // The size is only a hint: files in /proc report 0, and a file may grow
    // while it is being read.
    // Read with a plain `fstat` (see `File::len`): one system call instead
    // of a trip through the ring for a number that is only a hint.
    let hint = file.len().unwrap_or(0) as usize;
    // Every allocation is fallible: a file that claims more than memory
    // holds (a sparse disk image, a core dump) gives an error, not an
    // abort of the whole process.
    let room = hint.saturating_add(1).saturating_sub(data.len());
    reserve(&mut data, room)?;
    let mut chunk = Vec::new();
    loop {
        if data.len() == data.capacity() {
            let more = data.capacity().clamp(4096, 1 << 20);
            reserve(&mut data, more)?;
        }
        // Read straight into the result while it is empty (the common case
        // of one read for the whole file), into a scratch buffer afterwards.
        if data.is_empty() {
            let (res, buf) = file.read_at(data, 0).await;
            data = buf;
            if res? == 0 {
                return Ok(data);
            }
        } else {
            chunk.clear();
            let room = (data.capacity() - data.len()).min(1 << 20);
            reserve(&mut chunk, room)?;
            let (res, buf) = file.read_at(chunk, data.len() as u64).await;
            chunk = buf;
            if res? == 0 {
                return Ok(data);
            }
            reserve(&mut data, chunk.len())?;
            data.extend_from_slice(&chunk);
        }
    }
}

/// `Vec::try_reserve`, failing with [`Code::FileTooLarge`].
fn reserve(v: &mut Vec<u8>, additional: usize) -> io::Result<()> {
    v.try_reserve(additional)
        .map_err(|_| file_too_large(v.len(), additional))
}

#[cold]
fn file_too_large(have: usize, more: usize) -> io::Error {
    raise(
        Code::FileTooLarge,
        format!(
            "fs::read could not allocate {} more bytes (after {have}) to hold the whole file",
            more
        ),
        "read the file in pieces with File::read_at, or check its length (File::len) before \
         reading it whole; a sparse file can claim far more than it holds",
    )
}

/// Writes `data` to `path`, creating the file or replacing its contents.
///
/// The data is not synced to the storage device; open the file yourself and
/// call [`File::sync_all`] where that matters.
///
/// Not cancel safe: if the future is dropped, the file may have been created or
/// emptied and only part of `data` written.
pub async fn write<P: AsRef<Path>, B: IoBuf>(path: P, data: B) -> io::Result<()> {
    #[cfg(any(target_os = "macos", giong_libkqueue))]
    if whole::in_one_job() {
        return match whole::write(path.as_ref(), data).await? {
            None => Ok(()),
            Some((file, data)) => {
                file.write_all_at(data, 0).await.0?;
                file.close().await
            }
        };
    }
    let file = File::create(path).await?;
    file.write_all_at(data, 0).await.0?;
    file.close().await
}

/// Removes a file.
///
/// Not cancel safe: if the future is dropped, the file may have been removed,
/// and calling again then fails with `NotFound`.
pub async fn remove_file<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = c_path(path.as_ref())?;
    let io = Io::UnlinkAt {
        dir: libc::AT_FDCWD,
        path: path.c_ptr(),
        flags: 0,
    };
    path_op(path, io).await.map(drop)
}

/// Removes an empty directory.
///
/// Not cancel safe, like [`remove_file`].
pub async fn remove_dir<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = c_path(path.as_ref())?;
    let io = Io::UnlinkAt {
        dir: libc::AT_FDCWD,
        path: path.c_ptr(),
        flags: libc::AT_REMOVEDIR,
    };
    path_op(path, io).await.map(drop)
}

/// Creates a directory (permissions `0o777` before the umask).
///
/// Not cancel safe: if the future is dropped, the directory may have been
/// created, and calling again then fails with `AlreadyExists`.
pub async fn create_dir<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = c_path(path.as_ref())?;
    let io = Io::MkDirAt {
        dir: libc::AT_FDCWD,
        path: path.c_ptr(),
        mode: 0o777,
    };
    path_op(path, io).await.map(drop)
}

/// Renames a file or directory, replacing `to` if it exists.
///
/// Not cancel safe: if the future is dropped, the rename may have happened, and
/// calling again then fails with `NotFound`.
pub async fn rename<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> io::Result<()> {
    let paths = (c_path(from.as_ref())?, c_path(to.as_ref())?);
    let io = Io::RenameAt {
        from_dir: libc::AT_FDCWD,
        from: paths.0.c_ptr(),
        to_dir: libc::AT_FDCWD,
        to: paths.1.c_ptr(),
    };
    sandbox_check(&io, paths.0.get())?;
    // An effect manifest may allow the one end and not the other. Without
    // one a sandbox says the same of both.
    #[cfg(feature = "unstable-grants")]
    {
        crate::sandbox::check(crate::sandbox::Need::Write, "rename to", paths.1.get())?;
        if crate::grant::active() {
            return Box::pin(grant_rename(paths.0, paths.1)).await;
        }
    }
    // SAFETY: both paths are in `KernelBox`es.
    let (res, _, _paths) = unsafe { Op::new(io, paths) }.await;
    if res < 0 {
        Err(os_err(res))
    } else {
        Ok(())
    }
}

/// What kind of file an entry is: a regular file, a directory, a symbolic
/// link, or something else (a socket, a pipe, a device).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileType(u32);

impl FileType {
    /// `true` for a regular file.
    pub fn is_file(&self) -> bool {
        self.0 == sys::mode::S_IFREG
    }

    /// `true` for a directory.
    pub fn is_dir(&self) -> bool {
        self.0 == sys::mode::S_IFDIR
    }

    /// `true` for a symbolic link.
    pub fn is_symlink(&self) -> bool {
        self.0 == sys::mode::S_IFLNK
    }

    /// The type as the `S_IFMT` bits of `st_mode` (`S_IFREG`, `S_IFDIR`, ...).
    pub fn mode(&self) -> u32 {
        self.0
    }

    /// The type a directory entry reports, if the filesystem reports one.
    fn from_dirent(d_type: u8) -> Option<Self> {
        let mode = match d_type {
            libc::DT_REG => sys::mode::S_IFREG,
            libc::DT_DIR => sys::mode::S_IFDIR,
            libc::DT_LNK => sys::mode::S_IFLNK,
            libc::DT_FIFO => sys::mode::S_IFIFO,
            libc::DT_SOCK => sys::mode::S_IFSOCK,
            libc::DT_CHR => sys::mode::S_IFCHR,
            libc::DT_BLK => sys::mode::S_IFBLK,
            _ => return None,
        };
        Some(Self(mode))
    }
}

/// How many bytes of entries one `getdents64` call may return. A call holds
/// up the worker for a time that grows with the entries it returns: at 8 KiB,
/// some tens of microseconds on a local disk, four times less than at 32 KiB,
/// for a whole listing a few percent slower.
const DIR_BATCH: usize = 8 * 1024;

/// A batch read on the worker that takes this long (a cold disk, a slow
/// filesystem this list took for local) sends the batches after it to the
/// blocking lane.
#[cfg(target_os = "linux")]
const SLOW_DIR_BATCH: Duration = Duration::from_millis(1);

/// Lists the entries of a directory, without `.` and `..`, in the order the
/// filesystem keeps them.
///
/// ```no_run
/// # async fn demo() -> std::io::Result<()> {
/// let mut dir = giong::fs::read_dir("/etc").await?;
/// while let Some(entry) = dir.next_entry().await? {
///     if entry.file_type().await?.is_file() {
///         println!("{}", entry.path().display());
///     }
/// }
/// # Ok(())
/// # }
/// ```
///
/// The directory is opened through the ring, but io_uring has no operation
/// that reads a directory. So each batch of entries (8 KiB of them, about a
/// hundred names) is read with a direct `getdents64` system call on the
/// worker thread, and the task yields between batches. On a local
/// filesystem with the directory cached, a batch takes some tens of
/// microseconds.
///
/// On Linux, a directory on a network or FUSE filesystem (NFS, SMB, 9p,
/// Ceph, FUSE, or any filesystem giong does not know as local) is read on
/// the blocking lane ([`spawn_blocking`](crate::spawn_blocking)) instead,
/// where a batch that takes a round trip, or hangs with its server, holds up
/// one blocking thread and not the worker. So is the rest of a directory
/// once one batch took a millisecond or more on the worker (a cold disk).
///
/// Cancel safe: if the future is dropped, nothing changes and the directory is
/// closed.
pub async fn read_dir<P: AsRef<Path>>(path: P) -> io::Result<ReadDir> {
    let path = path.as_ref();
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(path)
        .await?;
    #[cfg(target_os = "linux")]
    let off_worker = if sys::on_local_fs(dir.fd) {
        None
    } else {
        Some(OffWorker::new(dir.fd)?)
    };
    Ok(ReadDir {
        dir,
        path: Arc::from(path),
        buf: Vec::new(),
        pos: 0,
        yield_first: false,
        done: false,
        state: sys::DirState::default(),
        #[cfg(target_os = "linux")]
        off_worker,
    })
}

/// A directory whose batches are read on the blocking lane.
#[cfg(target_os = "linux")]
struct OffWorker {
    /// A duplicate of the directory's descriptor, which shares its position:
    /// a batch still running when the `ReadDir` is dropped reads through it,
    /// never through a closed (or reused) number.
    fd: Arc<std::os::fd::OwnedFd>,
    /// The batch being read: kept across a dropped `next_entry`, so that its
    /// entries are not lost.
    pending: Option<crate::lane::BlockingHandle<io::Result<Vec<u8>>>>,
    /// Each batch is there at the first look.
    #[cfg(test)]
    at_once: bool,
}

#[cfg(target_os = "linux")]
impl OffWorker {
    fn new(fd: RawFd) -> io::Result<Self> {
        // SAFETY: `fd` is open for the duration of the call.
        let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
        Ok(Self {
            fd: Arc::new(fd),
            pending: None,
            #[cfg(test)]
            at_once: false,
        })
    }
}

/// The entries of a directory; see [`read_dir`].
pub struct ReadDir {
    dir: File,
    path: Arc<Path>,
    /// The last batch of `linux_dirent64` records.
    buf: Vec<u8>,
    /// Where the next record starts in `buf`.
    pos: usize,
    /// Yield before reading the next batch.
    yield_first: bool,
    /// The last batch was empty: the end of the directory.
    done: bool,
    /// What the system keeps between batches (a directory stream on macOS).
    state: sys::DirState,
    /// Set when the batches are read on the blocking lane.
    #[cfg(target_os = "linux")]
    off_worker: Option<OffWorker>,
}

impl ReadDir {
    /// The next entry, or `None` when there are no more.
    ///
    /// Cancel safe: if the future is dropped, no entry is lost.
    pub async fn next_entry(&mut self) -> io::Result<Option<DirEntry>> {
        loop {
            while let Some(entry) = self.parse() {
                if let Some(entry) = entry {
                    return Ok(Some(entry));
                }
            }
            if self.done {
                return Ok(None);
            }
            if mem::take(&mut self.yield_first) {
                // Between batches, let other tasks and the ring run. If this
                // future is dropped here, the next call reads on without
                // yielding again, so even a zero timeout makes progress.
                crate::yield_now().await;
            }
            #[cfg(target_os = "linux")]
            if self.off_worker.is_some() {
                self.read_batch_off_worker().await?;
                continue;
            }
            self.read_batch()?;
        }
    }

    /// Reads the next batch on the blocking lane, and waits for it.
    #[cfg(target_os = "linux")]
    async fn read_batch_off_worker(&mut self) -> io::Result<()> {
        let off = self.off_worker.as_mut().expect("reading off the worker");
        if off.pending.is_none() {
            let fd = off.fd.clone();
            let mut buf = mem::take(&mut self.buf);
            let batch = crate::spawn_blocking(move || {
                buf.clear();
                buf.reserve(DIR_BATCH);
                let mut state = sys::DirState::default();
                sys::read_dir_batch(&mut state, fd.as_raw_fd(), &mut buf).map(|_| buf)
            });
            #[cfg(test)]
            while off.at_once && !batch.is_finished() {
                std::thread::yield_now();
            }
            off.pending = Some(batch);
            // The batch may be there at the first look, and so may the next
            // ones: other tasks run in between all the same. If this future
            // is dropped here, the next call waits for the batch.
            crate::yield_now().await;
        }
        let res = off.pending.as_mut().expect("a batch is being read").await;
        off.pending = None;
        let buf = res.map_err(|e| {
            io::Error::other(format!(
                "a batch of entries of {} was not read: {e}",
                self.path.display()
            ))
        })??;
        self.done = buf.is_empty();
        self.buf = buf;
        self.pos = 0;
        Ok(())
    }

    /// Reads the next record of the batch and moves past it. `None` at the
    /// end of the batch; `Some(None)` for `.` and `..`.
    fn parse(&mut self) -> Option<Option<DirEntry>> {
        let (record, next) = DirRecord::read(&self.buf, self.pos)?;
        let entry = (record.name != b"." && record.name != b"..").then(|| DirEntry {
            dir: self.path.clone(),
            name: OsString::from_vec(record.name.to_vec()),
            ino: record.ino,
            file_type: FileType::from_dirent(record.d_type),
        });
        self.pos = next;
        Some(entry)
    }

    fn read_batch(&mut self) -> io::Result<()> {
        self.buf.clear();
        self.buf.reserve(DIR_BATCH);
        #[cfg(target_os = "linux")]
        let start = std::time::Instant::now();
        let n = sys::read_dir_batch(&mut self.state, self.dir.fd, &mut self.buf)?;
        self.pos = 0;
        self.yield_first = true;
        self.done = n == 0;
        #[cfg(target_os = "linux")]
        if !self.done && start.elapsed() >= SLOW_DIR_BATCH {
            // A failed `dup` only keeps the batches on the worker.
            self.off_worker = OffWorker::new(self.dir.fd).ok();
        }
        Ok(())
    }
}

/// One record of a batch that [`sys::read_dir_batch`] read.
struct DirRecord<'a> {
    ino: u64,
    d_type: u8,
    name: &'a [u8],
}

impl<'a> DirRecord<'a> {
    /// The record at `pos`, and where the next one is. `None` at the end.
    fn read(batch: &'a [u8], pos: usize) -> Option<(Self, usize)> {
        // struct linux_dirent64 { u64 d_ino; i64 d_off; u16 d_reclen;
        //                         u8 d_type; char d_name[]; }
        let record = batch.get(pos..)?;
        let field = |at: usize, len: usize| record.get(at..at + len);
        let ino = u64::from_ne_bytes(field(0, 8)?.try_into().ok()?);
        let reclen = u16::from_ne_bytes(field(16, 2)?.try_into().ok()?) as usize;
        let d_type = *record.get(18)?;
        let name = record.get(19..reclen)?;
        let name = &name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())];
        Some((Self { ino, d_type, name }, pos + reclen))
    }
}

impl std::fmt::Debug for ReadDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadDir").field("path", &self.path).finish()
    }
}

/// One entry of a directory, from [`ReadDir::next_entry`].
#[derive(Clone, Debug)]
pub struct DirEntry {
    dir: Arc<Path>,
    name: OsString,
    ino: u64,
    /// `None` if the filesystem did not say (`DT_UNKNOWN`).
    file_type: Option<FileType>,
}

impl DirEntry {
    /// The entry's name, without the directory.
    pub fn file_name(&self) -> &OsStr {
        &self.name
    }

    /// The directory given to [`read_dir`] joined with the entry's name.
    pub fn path(&self) -> PathBuf {
        self.dir.join(&self.name)
    }

    /// The inode number.
    pub fn ino(&self) -> u64 {
        self.ino
    }

    /// The type of the entry itself (a symbolic link is not followed). Most
    /// filesystems report it with the name, so no system call is needed; for
    /// the others it is looked up through the ring.
    ///
    /// Cancel safe: it changes nothing.
    pub async fn file_type(&self) -> io::Result<FileType> {
        match self.file_type {
            Some(file_type) => Ok(file_type),
            None => Ok(self.metadata().await?.file_type()),
        }
    }

    /// Metadata of the entry itself, like [`symlink_metadata`] on
    /// [`path`](Self::path).
    ///
    /// Cancel safe: it changes nothing.
    pub async fn metadata(&self) -> io::Result<Metadata> {
        symlink_metadata(self.path()).await
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::future::Future;

    /// Custom flags lose their access bits and nothing else, whatever the
    /// C library: musl's `O_ACCMODE` holds `O_PATH`, which a mask with it
    /// dropped.
    #[test]
    fn custom_flags_keep_every_bit_but_the_access_mode() {
        let flags = |custom: i32| {
            OpenOptions::new()
                .read(true)
                .custom_flags(custom)
                .flags()
                .unwrap()
        };
        #[cfg(target_os = "linux")]
        assert_eq!(flags(libc::O_PATH) & libc::O_PATH, libc::O_PATH);
        let extra = libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_NOCTTY;
        assert_eq!(flags(extra) & extra, extra);
        // A custom access mode is ignored: the open stays read-only.
        assert_eq!(flags(libc::O_RDWR) & ACCESS_BITS, libc::O_RDONLY);
        assert_eq!(flags(libc::O_WRONLY) & ACCESS_BITS, libc::O_RDONLY);
    }

    fn names_in(dir: &Path, off_worker: bool, cancel_every: usize) -> Vec<OsString> {
        let dir = dir.to_owned();
        crate::block_on(async move {
            let mut rd = read_dir(&dir).await.unwrap();
            if off_worker {
                rd.off_worker = Some(OffWorker::new(rd.dir.fd).unwrap());
            }
            let mut names = Vec::new();
            let mut polls = 0usize;
            loop {
                polls += 1;
                // Drops some calls after one poll, mid-batch on the blocking
                // lane: no entry may be lost.
                if cancel_every != 0 && polls % cancel_every == 0 {
                    let mut next = std::pin::pin!(rd.next_entry());
                    struct Noop;
                    impl std::task::Wake for Noop {
                        fn wake(self: Arc<Self>) {}
                    }
                    let waker = std::task::Waker::from(Arc::new(Noop));
                    let mut cx = std::task::Context::from_waker(&waker);
                    if let std::task::Poll::Ready(entry) = next.as_mut().poll(&mut cx) {
                        match entry.unwrap() {
                            Some(e) => names.push(e.file_name().to_owned()),
                            None => break,
                        }
                    }
                    continue;
                }
                match rd.next_entry().await.unwrap() {
                    Some(e) => names.push(e.file_name().to_owned()),
                    None => break,
                }
            }
            names.sort();
            names
        })
    }

    /// A directory read on the blocking lane lists the same entries as one
    /// read on the worker, also when calls are dropped while a batch runs.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no fstatfs or getdents64")]
    fn a_directory_read_off_the_worker_lists_every_entry_once() {
        let dir = std::env::temp_dir().join(format!("giong-read-dir-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        for i in 0..1500 {
            std::fs::write(dir.join(format!("entry-with-a-longish-name-{i:05}")), b"").unwrap();
        }
        let on = names_in(&dir, false, 0);
        assert_eq!(on.len(), 1500);
        assert_eq!(names_in(&dir, true, 0), on);
        assert_eq!(names_in(&dir, true, 3), on);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Between the batches that the blocking lane reads other tasks run, also
    /// when each batch is there at the first look.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no fstatfs or getdents64")]
    fn a_directory_read_off_the_worker_does_not_hold_up_others() {
        let dir = std::env::temp_dir().join(format!("giong-read-dir-gap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        for i in 0..1500 {
            std::fs::write(dir.join(format!("entry-with-a-longish-name-{i:05}")), b"").unwrap();
        }
        let path = dir.clone();
        crate::block_on(async move {
            let ticks = std::rc::Rc::new(std::cell::Cell::new(0));
            let ticker = crate::spawn({
                let ticks = ticks.clone();
                async move {
                    loop {
                        ticks.set(ticks.get() + 1);
                        crate::yield_now().await;
                    }
                }
            });
            let mut listing = read_dir(&path).await.unwrap();
            let mut off_worker = OffWorker::new(listing.dir.fd).unwrap();
            off_worker.at_once = true;
            listing.off_worker = Some(off_worker);
            let (before, mut batches, mut at) = (ticks.get(), 0, usize::MAX);
            while listing.next_entry().await.unwrap().is_some() {
                batches += usize::from(listing.pos <= at);
                at = listing.pos;
            }
            let ran = ticks.get() - before;
            assert!(batches > 5 && ran >= batches, "{ran} of {batches}");
            ticker.abort();
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn local_and_network_filesystems() {
        assert!(sys::is_local_fs_magic(0xEF53)); // ext4
        assert!(sys::is_local_fs_magic(0x0102_1994)); // tmpfs
        assert!(sys::is_local_fs_magic(0x794C_7630)); // overlayfs
        assert!(!sys::is_local_fs_magic(0x6969)); // NFS
        assert!(!sys::is_local_fs_magic(0xFF53_4D42)); // CIFS
        assert!(!sys::is_local_fs_magic(0xFE53_4D42)); // SMB2
        assert!(!sys::is_local_fs_magic(0x6573_5546)); // FUSE
        assert!(!sys::is_local_fs_magic(0x0102_1997)); // 9p
        assert!(!sys::is_local_fs_magic(0x00C3_6400)); // Ceph
        assert!(!sys::is_local_fs_magic(0)); // unknown
    }
}
