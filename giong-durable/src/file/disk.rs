//! Every call that changes the journal's files goes through here, so that
//! the tests can write down what was written, synced and renamed in which
//! order (the power-loss test builds what a crash leaves from that) and make
//! any of it fail. Outside the crate's own tests it is the calls alone.

use std::io;
use std::path::Path;
use std::rc::Rc;

use giong::fs::File;
use giong::IoBuf;

use super::hash::Key;

/// An open journal file, and what its records are checked with.
pub(super) struct LogFile {
    pub(super) file: File,
    pub(super) key: Key,
}

pub(super) struct Disk {
    /// The journal's lock file. It is let go when the last write is over, not
    /// when the journal is dropped: a write that was given up on may still
    /// reach the file, and must not land on what the next journal wrote.
    lock: Rc<Lock>,
    #[cfg(test)]
    pub(super) trace: std::cell::RefCell<Vec<Event>>,
    #[cfg(test)]
    pub(super) fail: std::cell::Cell<Option<Call>>,
    /// How many calls of the kind that fails work before that.
    #[cfg(test)]
    pub(super) spared: std::cell::Cell<usize>,
    /// The next call of this kind takes effect and never returns.
    #[cfg(test)]
    pub(super) hang: std::cell::Cell<Option<Call>>,
}

/// A journal's lock file, locked from here until this is dropped.
///
/// To close it would not be enough: a process that another thread is starting
/// at the moment has a copy of every descriptor until it runs its program, and
/// the lock would stay for as long as that copy is open. A journal opened in
/// that time would be told that the file is open in another.
pub(super) struct Lock(std::fs::File);

impl Lock {
    /// Opens `name` and locks it; `None` if another journal holds the lock.
    #[cfg(unix)]
    pub(super) fn take(options: &std::fs::OpenOptions, name: &Path) -> io::Result<Option<Lock>> {
        use std::os::fd::AsRawFd;
        let file = options.open(name)?;
        // SAFETY: `flock` on a descriptor this function owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let e = io::Error::last_os_error();
            return match e.kind() {
                io::ErrorKind::WouldBlock => Ok(None),
                _ => Err(e),
            };
        }
        Ok(Some(Lock(file)))
    }

    /// Opens `name` so that nobody else can while it is open; `None` if
    /// another journal has it open.
    #[cfg(windows)]
    pub(super) fn take(options: &std::fs::OpenOptions, name: &Path) -> io::Result<Option<Lock>> {
        use std::os::windows::fs::OpenOptionsExt;
        /// `ERROR_SHARING_VIOLATION`: open elsewhere, without sharing.
        const SHARING_VIOLATION: i32 = 32;
        match options.clone().share_mode(0).open(name) {
            Ok(file) => Ok(Some(Lock(file))),
            Err(e) if e.raw_os_error() == Some(SHARING_VIOLATION) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: `flock` on a descriptor this value owns.
            unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
        }
        // On Windows no other process gets a copy: handles are not inherited
        // unless they are asked for by name.
        #[cfg(windows)]
        let _ = &self.0;
    }
}

/// What happened to the files, in order. A file is named by its key.
#[cfg(test)]
#[derive(Clone, Debug)]
pub(super) enum Event {
    /// A write began: from here until the next sync any part of it may be on
    /// the disk.
    Write(Key, u64, Vec<u8>),
    /// All that was written to the file before is durable.
    Sync(Key),
    /// The path names this file, and after a crash this one or the one
    /// before.
    Rename(Key),
    /// After a crash too the path names the last file it was given to.
    SyncDir,
    /// The test's own mark: everything up to batch `n` was acknowledged.
    Acked(usize),
}

/// A call a test makes fail or hang.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Call {
    Write,
    Sync,
    Rename,
    /// A rename that took effect and answers with an error all the same.
    Renamed,
    SyncDir,
}

/// Bytes on their way to a file, and the lock they are written under. The
/// driver has this until the kernel is done with it, whatever became of the
/// future that waited.
struct Locked {
    bytes: Vec<u8>,
    _lock: Rc<Lock>,
}

// SAFETY: the bytes are those of the `Vec`, which is not touched before the
// value comes back.
unsafe impl IoBuf for Locked {
    fn as_ptr(&self) -> *const u8 {
        IoBuf::as_ptr(&self.bytes)
    }
    fn len(&self) -> usize {
        IoBuf::len(&self.bytes)
    }
}

impl Disk {
    pub(super) fn new(lock: Lock) -> Disk {
        Disk {
            lock: Rc::new(lock),
            #[cfg(test)]
            trace: Default::default(),
            #[cfg(test)]
            fail: Default::default(),
            #[cfg(test)]
            spared: Default::default(),
            #[cfg(test)]
            hang: Default::default(),
        }
    }

    /// A copy of the lock's descriptor, as a process has it that another
    /// thread is starting at the moment.
    #[cfg(all(test, unix))]
    pub(super) fn copy_of_lock(&self) -> std::fs::File {
        self.lock.0.try_clone().unwrap()
    }

    /// Whether a write that nobody waits for any longer may still reach a
    /// file.
    pub(super) fn is_writing(&self) -> bool {
        Rc::strong_count(&self.lock) > 1
    }

    #[cfg(test)]
    fn event(&self, e: Event) {
        self.trace.borrow_mut().push(e);
    }

    /// Fails the call once if the test asked for it.
    #[cfg(test)]
    fn fault(&self, call: Call) -> io::Result<()> {
        if self.fail.get() == Some(call) {
            if let Some(left) = self.spared.get().checked_sub(1) {
                self.spared.set(left);
                return Ok(());
            }
            self.fail.set(None);
            return Err(io::Error::other("a fault of the test"));
        }
        Ok(())
    }

    /// Hangs after the call took effect if the test asked for it.
    #[cfg(test)]
    async fn hangs(&self, call: Call) {
        if self.hang.get() == Some(call) {
            self.hang.set(None);
            std::future::pending::<()>().await;
        }
    }

    /// Writes all of `buf` at `off` and hands it back.
    pub(super) async fn write(
        &self,
        f: &LogFile,
        buf: Vec<u8>,
        off: u64,
    ) -> (io::Result<()>, Vec<u8>) {
        #[cfg(test)]
        {
            if let Err(e) = self.fault(Call::Write) {
                return (Err(e), buf);
            }
            self.event(Event::Write(f.key, off, buf.clone()));
        }
        let buf = Locked {
            bytes: buf,
            _lock: self.lock.clone(),
        };
        let (res, buf) = f.file.write_all_at(buf, off).await;
        #[cfg(test)]
        self.hangs(Call::Write).await;
        (res, buf.bytes)
    }

    /// `fdatasync`.
    pub(super) async fn sync_data(&self, f: &LogFile) -> io::Result<()> {
        #[cfg(test)]
        self.fault(Call::Sync)?;
        f.file.sync_data().await?;
        #[cfg(test)]
        {
            self.event(Event::Sync(f.key));
            self.hangs(Call::Sync).await;
        }
        Ok(())
    }

    /// `fsync`.
    pub(super) async fn sync_all(&self, f: &LogFile) -> io::Result<()> {
        #[cfg(test)]
        self.fault(Call::Sync)?;
        f.file.sync_all().await?;
        #[cfg(test)]
        {
            self.event(Event::Sync(f.key));
            self.hangs(Call::Sync).await;
        }
        Ok(())
    }

    /// Gives `f`, now at `from`, the name `to`.
    pub(super) async fn rename(&self, f: &LogFile, from: &Path, to: &Path) -> io::Result<()> {
        #[cfg(not(test))]
        let _ = f;
        #[cfg(test)]
        self.fault(Call::Rename)?;
        giong::fs::rename(from, to).await?;
        #[cfg(test)]
        {
            self.event(Event::Rename(f.key));
            self.fault(Call::Renamed)?;
            self.hangs(Call::Rename).await;
        }
        Ok(())
    }

    /// Makes the directory entry of `path` durable, after a rename.
    pub(super) async fn sync_dir(&self, path: &Path) -> io::Result<()> {
        #[cfg(test)]
        self.fault(Call::SyncDir)?;
        // Windows has no call for it.
        #[cfg(unix)]
        File::open(directory(path)).await?.sync_all().await?;
        #[cfg(not(unix))]
        let _ = path;
        #[cfg(test)]
        {
            self.event(Event::SyncDir);
            self.hangs(Call::SyncDir).await;
        }
        Ok(())
    }

    /// [`write`](Self::write), for `open`, which is not async.
    pub(super) fn write_now(
        &self,
        mut f: &std::fs::File,
        key: Key,
        buf: &[u8],
        off: u64,
    ) -> io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        #[cfg(not(test))]
        let _ = key;
        #[cfg(test)]
        self.event(Event::Write(key, off, buf.to_vec()));
        f.seek(SeekFrom::Start(off))?;
        f.write_all(buf)
    }

    /// Makes the file and its name durable, for `open`, which is not async.
    pub(super) fn sync_now(&self, f: &std::fs::File, key: Key, path: &Path) -> io::Result<()> {
        #[cfg(not(test))]
        let _ = key;
        f.sync_all()?;
        #[cfg(unix)]
        std::fs::File::open(directory(path))?.sync_all()?;
        #[cfg(not(unix))]
        let _ = path;
        #[cfg(test)]
        {
            self.event(Event::Sync(key));
            self.event(Event::SyncDir);
        }
        Ok(())
    }
}

/// The directory `path` is in.
#[cfg(unix)]
fn directory(path: &Path) -> &Path {
    match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    }
}
