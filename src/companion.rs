//! For giong's companion crates, and not part of the API.
//!
//! What giong or one of them keeps for the work of a program and may call or
//! drop when no task runs: a result nobody took yet, a waker. Work under a
//! capability grant keeps its grant there too. And what a companion crate
//! opens files, binds sockets and uses connections with on behalf of that
//! work.
//!
//! Everything here is in every build of giong, so that a companion crate asks
//! the grants whether or not it has a feature for them. With
//! `unstable-grants` it comes from `src/grant/chain.rs`, and without from
//! `src/grant/without.rs`, where it does nothing. What can be asked with
//! [`giong::grant::check`](crate::grant::check) is asked with it.

use std::mem::ManuallyDrop;
use std::task::{RawWaker, RawWakerVTable, Waker};

#[cfg(feature = "unstable-grants")]
use crate::grant::chain as grants;
#[cfg(not(feature = "unstable-grants"))]
use crate::grant::without as grants;

pub(crate) use grants::Untaken;
pub use grants::{
    active, check_leads, check_name, check_open, granted_file, has_secrets, kept_waker, may_lead,
    may_resolve, may_use, refusal_code, waker_key, wakes_same, EntryAt, KeptRefusal, KnownAddr,
    MadeUnder, OpenTo,
};

impl std::fmt::Debug for MadeUnder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MadeUnder")
    }
}

/// The text of `source` for the message of an error around it that has `code`,
/// which says its code and the page about it by itself: of a refusal those are
/// the same ones again.
pub fn cause(code: crate::error::Code, source: &std::io::Error) -> String {
    let text = source.to_string();
    let inner = text.strip_prefix(&format!("{code}: ")).unwrap_or(&text);
    let page = format!(" See {}", code.url());
    inner.strip_suffix(&page).unwrap_or(inner).to_owned()
}

/// How [`EntryAt::open`] opens a file.
#[derive(Clone, Copy, Debug)]
pub struct Opening {
    pub read: bool,
    pub write: bool,
    /// Only with `write`.
    pub create: Create,
    /// The mode of the file if this creates it, less the umask. Unix only.
    pub mode: u32,
    /// Nobody else can open the file while it is open here. Windows only.
    pub alone: bool,
}

/// What [`Opening`] does about a file that is not there, or is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Create {
    Never,
    IfMissing,
    /// It fails if there is one.
    New,
}

impl Opening {
    /// A file that is there, to read.
    pub const READ: Self = Self {
        read: true,
        write: false,
        create: Create::Never,
        mode: 0,
        alone: false,
    };

    /// A file that is there, to write.
    pub const WRITE: Self = Self {
        read: false,
        write: true,
        ..Self::READ
    };

    fn options(self) -> std::fs::OpenOptions {
        let mut options = std::fs::OpenOptions::new();
        options.read(self.read).write(self.write).truncate(false);
        options.create(self.create == Create::IfMissing);
        options.create_new(self.create == Create::New);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, self.mode);
        #[cfg(windows)]
        if self.alone {
            std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
        }
        options
    }

    /// The flags of the same open for `openat(2)`.
    #[cfg(all(unix, feature = "unstable-grants"))]
    pub(crate) fn flags(self) -> i32 {
        let access = match (self.read, self.write) {
            (true, true) => libc::O_RDWR,
            (false, true) => libc::O_WRONLY,
            _ => libc::O_RDONLY,
        };
        let create = match self.create {
            Create::Never => 0,
            Create::IfMissing => libc::O_CREAT,
            Create::New => libc::O_CREAT | libc::O_EXCL,
        };
        access | create | libc::O_CLOEXEC
    }
}

/// What [`EntryAt`] does where it holds no directory open: by path, with the
/// standard library.
pub(crate) mod plain {
    use std::ffi::OsString;
    use std::fs;
    use std::io;
    use std::path::Path;

    use super::Opening;

    /// Under a grant (`held`, on Windows) the entry itself is opened, not what
    /// a link leads to.
    pub(crate) fn open(path: &Path, how: Opening, held: bool) -> io::Result<fs::File> {
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut options = how.options();
        #[cfg(windows)]
        if held {
            // FILE_FLAG_OPEN_REPARSE_POINT
            std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x0020_0000);
        }
        #[cfg(not(windows))]
        let _ = held;
        options.open(path)
    }

    pub(crate) fn make_dir(path: &Path, mode: u32) -> io::Result<()> {
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, mode);
        #[cfg(not(unix))]
        let _ = mode;
        builder.create(path)
    }

    fn directory(path: &Path) -> &Path {
        match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        }
    }

    /// Windows has no such call.
    pub(crate) fn sync_dir(path: &Path) -> io::Result<()> {
        #[cfg(unix)]
        fs::File::open(directory(path))?.sync_all()?;
        #[cfg(not(unix))]
        let _ = path;
        Ok(())
    }

    pub(crate) fn names(path: &Path) -> io::Result<Vec<OsString>> {
        let entries = fs::read_dir(directory(path))?;
        entries.map(|entry| Ok(entry?.file_name())).collect()
    }
}

/// A value with code of the work that made it, given to something that other
/// work drives: the bytes to send on a connection, or a connection with that
/// work's configuration. Its destructor runs under the grants of that work,
/// and so does what is done with it through [`Kept::with`]. A panic of the
/// destructor ends there: who drops it serves others too. (What nobody has
/// taken yet of the work's own, and whose panic goes on, is an `Untaken`.)
pub struct Kept<T> {
    /// Dropped by hand, under `grants`.
    value: ManuallyDrop<T>,
    grants: MadeUnder,
}

impl<T> Kept<T> {
    /// `value`, with the grants in force now.
    #[inline(always)]
    pub fn new(value: T) -> Self {
        Self::under(value, MadeUnder::new())
    }

    /// `value`, which came out of this one, with the same grants.
    #[inline(always)]
    pub fn beside<U>(&self, value: U) -> Kept<U> {
        Kept::under(value, self.grants.clone())
    }

    /// What `f` makes of the value, with the same grants, under which it runs.
    #[inline(always)]
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Kept<U> {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: each is moved out once, and `this` neither used after nor
        // dropped.
        let (value, grants) = unsafe {
            let value = ManuallyDrop::take(&mut this.value);
            (value, std::ptr::read(&this.grants))
        };
        let value = grants.call(|| f(value));
        Kept::under(value, grants)
    }

    /// `value`, with `grants`: those of the work whose code is in it.
    #[inline(always)]
    pub fn under(value: T, grants: MadeUnder) -> Self {
        Kept {
            value: ManuallyDrop::new(value),
            grants,
        }
    }

    /// Calls `f` with the value, under its grants alone: for whatever may
    /// call code that came with the value.
    #[inline(always)]
    pub fn with<R>(&mut self, f: impl FnOnce(&mut T) -> R) -> R {
        let value = &mut *self.value;
        self.grants.call(|| f(value))
    }

    /// The value, for a call that neither runs nor drops anything that came
    /// with it, under the grants of the caller: what a connection counts, a
    /// stream to open. [`with`](Self::with) is for all others.
    #[inline(always)]
    pub fn plain(&mut self) -> &mut T {
        &mut self.value
    }

    /// [`with`](Self::with) for somebody the work that made the value has
    /// nothing to do with: `None` when code of granted work panicked, which
    /// ends here.
    #[inline(always)]
    pub(crate) fn attempt<R>(&mut self, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        let value = &mut *self.value;
        self.grants.attempt(|| f(value))
    }
}

impl<T: Clone> Clone for Kept<T> {
    #[inline(always)]
    fn clone(&self) -> Self {
        self.beside(self.grants.call(|| T::clone(&self.value)))
    }
}

impl<T> Drop for Kept<T> {
    #[inline(always)]
    fn drop(&mut self) {
        let value = &mut self.value;
        // SAFETY: dropped once, here, and not used after.
        self.grants.attempt(|| unsafe { ManuallyDrop::drop(value) });
    }
}

impl<T> std::ops::Deref for Kept<T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T: AsRef<[u8]>> AsRef<[u8]> for Kept<T> {
    #[inline(always)]
    fn as_ref(&self) -> &[u8] {
        (*self.value).as_ref()
    }
}

/// `value`, for something that other work drives to keep and to drop: as it
/// is, or made of a [`Kept`] one by `wrap` if a grant is in force, so that a
/// destructor in it runs under that grant. For `bytes::Bytes`, `wrap` is
/// `Bytes::from_owner`.
#[inline(always)]
pub fn kept_value<T>(value: T, wrap: impl FnOnce(Kept<T>) -> T) -> T {
    #[cfg(feature = "unstable-grants")]
    if crate::grant::active() {
        return wrap(Kept::new(value));
    }
    let _ = wrap;
    value
}

/// The two words of a waker, its data and its vtable. (`Waker::data` and
/// `Waker::vtable` need Rust 1.83, giong 1.80.)
pub(crate) fn words(waker: &Waker) -> (*const (), *const RawWakerVTable) {
    const { assert!(size_of::<Waker>() == 2 * size_of::<*const ()>()) };
    let read = |w: &Waker| {
        // SAFETY: a waker is its data pointer and its reference to a vtable
        // (the size above leaves room for nothing else, and none for
        // padding), read here in the order they lie in as two pointers.
        unsafe { std::mem::transmute_copy::<Waker, [*const (); 2]>(w) }
    };
    // Which of the two comes first is the compiler's choice: a waker with
    // no data tells.
    // SAFETY: never used or dropped, so its vtable is never called.
    let probe = ManuallyDrop::new(unsafe {
        let vtable = &crate::executor::TASK_WAKER;
        Waker::from_raw(RawWaker::new(std::ptr::null(), vtable))
    });
    match (read(&probe), read(waker)) {
        ([first, _], [data, vtable]) if first.is_null() => (data, vtable.cast()),
        (_, [vtable, data]) => (data, vtable.cast()),
    }
}

/// `std::fs::read`, of a file the capability grants in force allow reading.
pub fn read_granted(path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    let Some(mut file) = granted_file(path)? else {
        return std::fs::read(path);
    };
    let mut data = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut data)?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::rc::Rc;

    use super::*;

    #[test]
    fn what_is_made_of_a_kept_value_is_dropped_once() {
        let value = Rc::new(());
        let kept = Kept::new(value.clone()).map(|v| (v, "beside".to_owned()));
        assert_eq!((Rc::strong_count(&value), &*kept.1), (2, "beside"));
        drop(kept);
        assert_eq!(Rc::strong_count(&value), 1);

        let kept = Kept::new(value.clone());
        let panics = || kept.map(|_value| -> u8 { panic!("as the test asks") });
        assert!(catch_unwind(AssertUnwindSafe(panics)).is_err());
        assert_eq!(Rc::strong_count(&value), 1);
    }

    #[cfg(feature = "unstable-grants")]
    #[cfg_attr(miri, ignore = "starts a runtime")]
    #[test]
    fn what_is_made_of_a_kept_value_has_its_grants() {
        use crate::grant::{check, Effect, Grant};

        let refused = || check(Effect::connect(([127, 0, 0, 1], 1).into())).is_err();
        let nothing = Grant::builder("nothing").build().unwrap();
        let kept = crate::block_on(nothing.scope(|| async { Kept::new(()) }));
        assert!(!refused());
        let mut kept = kept.map(|()| refused());
        assert!(*kept, "made under them");
        assert!(kept.with(|_| refused()), "and kept with them");
        assert!(!refused());
    }
}
