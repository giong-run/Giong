//! What giong and its companion crates use of [`chain`](super), in a build
//! without `unstable-grants`: there are no grants, everything is allowed, and
//! a value is kept as it is. Nothing here may leave code behind.

use std::error::Error;
use std::ffi::OsString;
use std::fs::File;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::task::Waker;

use crate::companion::{plain, Opening};
use crate::error::Code;
use crate::executor::JoinError;

/// Whether a grant is in force, for what is done only to ask it.
#[inline(always)]
pub fn active() -> bool {
    false
}

/// Whether the grants in force allow connecting to `host` on `port`.
#[inline(always)]
pub fn check_name(_: &str, _: u16) -> io::Result<()> {
    Ok(())
}

/// [`check_name`], where what was not asked for can be done without.
#[inline(always)]
pub fn may_resolve(_: &str, _: u16) -> bool {
    true
}

/// Checks the use, for a name, of a connection that is open already.
#[inline(always)]
pub fn check_open(_: &str, _: u16, _: impl FnOnce() -> io::Result<SocketAddr>) -> io::Result<()> {
    Ok(())
}

/// [`check_open`], where another connection can be opened instead.
#[inline(always)]
pub fn may_use(_: &str, _: u16, _: impl FnOnce() -> io::Result<SocketAddr>) -> bool {
    true
}

/// Whether a name may lead to an address.
#[inline(always)]
pub fn may_lead(_: &str, _: u16, _: SocketAddr) -> bool {
    true
}

/// Of the addresses of a name, those it may lead to.
#[inline(always)]
pub fn check_leads(_: &str, _: u16, addrs: Vec<SocketAddr>) -> io::Result<Vec<SocketAddr>> {
    Ok(addrs)
}

/// Whether a grant in force has secrets.
#[inline(always)]
pub fn has_secrets() -> bool {
    false
}

/// The code of the refusal that an error is or comes from.
#[inline(always)]
pub fn refusal_code(_: &(dyn Error + 'static)) -> Option<Code> {
    None
}

/// The refusal that an error comes from: there are none.
#[derive(Clone)]
pub struct KeptRefusal;

impl KeptRefusal {
    /// No refusal.
    pub const NONE: Self = KeptRefusal;

    /// Drops `e`, which is none.
    #[inline(always)]
    pub fn of(_: impl Into<Box<dyn Error + Send + Sync>>) -> Self {
        KeptRefusal
    }

    /// Nothing.
    #[inline(always)]
    pub fn source(&self) -> Option<&(dyn Error + 'static)> {
        None
    }
}

/// The address a connection goes to, for [`check_open`]: nobody asks for it.
pub struct OpenTo;

impl OpenTo {
    /// Does not ask the socket.
    #[inline(always)]
    pub fn new(_: impl FnOnce() -> io::Result<SocketAddr>) -> Self {
        OpenTo
    }

    /// Not known.
    #[inline(always)]
    pub fn addr(&self) -> io::Result<SocketAddr> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// What the grants in force know of an address.
pub struct KnownAddr;

impl KnownAddr {
    /// Nothing.
    #[inline(always)]
    pub fn new(_: IpAddr) -> Self {
        KnownAddr
    }

    /// Tells nobody.
    #[inline(always)]
    pub fn renew(&self) {}
}

/// A result nobody took yet, dropped as it is.
pub(crate) struct Untaken<T>(T);

impl<T> Untaken<T> {
    #[inline(always)]
    pub(crate) fn new(value: T) -> Self {
        Self(value)
    }

    #[inline(always)]
    pub(crate) fn into_inner(self) -> T {
        self.0
    }
}

impl<T> Untaken<Result<T, JoinError>> {
    /// The result, for whoever awaits it.
    #[inline(always)]
    pub(crate) fn into_result(self) -> Result<T, JoinError> {
        self.0
    }
}

/// A clone of `waker` for giong or a companion crate to keep, and to call
/// from elsewhere.
#[inline(always)]
pub fn kept_waker(waker: &Waker) -> Waker {
    waker.clone()
}

/// Whether `stored`, made by [`kept_waker`], wakes what `waker` does.
#[inline(always)]
#[allow(clippy::disallowed_methods)] // there are no grants
pub fn wakes_same(stored: &Waker, waker: &Waker) -> bool {
    stored.will_wake(waker)
}

/// What tells wakers made by [`kept_waker`] apart, for a list in which each is
/// to be there once.
pub fn waker_key(stored: &Waker) -> [*const (); 3] {
    let (data, vtable) = crate::companion::words(stored);
    [data, vtable.cast(), std::ptr::null()]
}

/// The grants an object was made under.
#[derive(Clone)]
pub struct MadeUnder;

impl MadeUnder {
    /// Those in force now.
    #[inline(always)]
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        MadeUnder
    }

    /// `fut` under these grants alone.
    #[inline(always)]
    pub fn run<F: Future>(&self, fut: F) -> impl Future<Output = F::Output> {
        fut
    }

    /// Whether `other` are the same grants.
    #[inline(always)]
    pub fn same(&self, _: &Self) -> bool {
        true
    }

    /// Calls `f` under these grants alone.
    #[inline(always)]
    pub fn call<R>(&self, f: impl FnOnce() -> R) -> R {
        f()
    }

    /// Calls `f` under these grants alone, for somebody else.
    #[inline(always)]
    pub(crate) fn attempt<R>(&self, f: impl FnOnce() -> R) -> Option<R> {
        Some(f())
    }
}

/// Opens the file a path leads to, if a grant is in force.
#[inline(always)]
pub fn granted_file(_: &Path) -> io::Result<Option<File>> {
    Ok(None)
}

/// An entry of a directory, for calls that take a path.
#[derive(Clone, Debug)]
pub struct EntryAt(PathBuf);

impl EntryAt {
    /// The entry `path` names.
    #[inline(always)]
    pub fn new(path: &Path, _: &'static str) -> io::Result<Self> {
        Ok(Self(path.to_path_buf()))
    }

    /// The path as it was given.
    #[inline(always)]
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The path in the directory it was led to.
    #[inline(always)]
    pub fn real(&self) -> &Path {
        &self.0
    }

    /// The entry named as `path` is, in the same directory.
    pub fn beside(&self, path: &Path) -> Self {
        Self(self.0.with_file_name(path.file_name().unwrap_or_default()))
    }

    /// Opens the entry.
    #[inline(always)]
    pub fn open(&self, how: Opening) -> io::Result<File> {
        plain::open(&self.0, how, false)
    }

    /// Removes the file.
    #[inline(always)]
    pub fn remove(&self) -> io::Result<()> {
        std::fs::remove_file(&self.0)
    }

    /// Creates the directory, not those above it.
    #[inline(always)]
    pub fn make_dir(&self, mode: u32) -> io::Result<()> {
        plain::make_dir(&self.0, mode)
    }

    /// Renames it to `to`, over what is there.
    #[inline(always)]
    pub fn rename(&self, to: &Self) -> io::Result<()> {
        std::fs::rename(&self.0, &to.0)
    }

    /// Whether something is there.
    #[inline(always)]
    pub fn exists(&self) -> io::Result<bool> {
        self.0.try_exists()
    }

    /// Makes durable what was created or renamed in the directory it is in.
    #[inline(always)]
    pub fn sync_dir(&self) -> io::Result<()> {
        plain::sync_dir(&self.0)
    }

    /// The names of what is in the directory it is in.
    #[inline(always)]
    pub fn names(&self) -> io::Result<Vec<OsString>> {
        plain::names(&self.0)
    }

    /// Whether the directory is held open.
    #[inline(always)]
    pub fn held(&self) -> bool {
        false
    }

    /// Calls `f` with a path to use for the entry.
    #[inline(always)]
    pub fn with<R>(&self, f: impl FnOnce(&Path) -> io::Result<R>) -> io::Result<R> {
        f(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a companion crate keeps in its own types for the grants makes
    /// them no larger where there are none.
    #[test]
    fn what_is_kept_for_the_grants_has_no_size() {
        assert_eq!(size_of::<(KeptRefusal, KnownAddr, MadeUnder, OpenTo)>(), 0);
    }
}
