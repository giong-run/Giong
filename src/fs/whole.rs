//! A whole file read or written in one job of the blocking pool.
//!
//! On the kqueue driver every file operation is a trip to a blocking thread
//! and back, two thread switches of some microseconds, around a system call
//! that takes less than one when the file is cached. An open, a read, a read
//! that finds the end and a close are then nearly all trips; here they are
//! one. (io_uring makes no trips, and epoll reads what is cached where it
//! is, see `driver::read_cached`; macOS has no such read.)

use std::ffi::CString;
use std::io;
use std::mem;
use std::os::fd::RawFd;
use std::path::Path;
use std::rc::Rc;

use super::{c_path, file_too_large, os_err, sandbox_check, File, OpenOptions};
use crate::buf::IoBuf;
use crate::driver::{BlockingJob, Io};
use crate::kbox::KernelBox;
use crate::op::Op;
use crate::sys;

/// The most a job reads. A file with more in it goes on operation by
/// operation, so that a read that is dropped stops soon, and does not hold
/// its thread and its memory to the end of a large file.
const MOST: usize = 1 << 20;

/// The job did all of it, and closed the file. Below every `-errno`.
const DONE: i32 = i32::MIN;
/// No memory for what the file holds (`Read::wanted` more bytes).
const NO_MEMORY: i32 = i32::MIN + 1;
/// A write took nothing.
const WROTE_NOTHING: i32 = i32::MIN + 2;

/// Whether this worker's driver runs file operations as jobs that this
/// module is for, and nothing in force needs them one by one: a recording
/// has every operation in it, and an open under a capability grant is made
/// beneath the granted directory on Linux (macOS checks the path).
pub(super) fn in_one_job() -> bool {
    #[cfg(feature = "unstable-record")]
    if crate::record::on() {
        return false;
    }
    #[cfg(all(feature = "unstable-grants", target_os = "linux"))]
    if crate::grant::active() {
        return false;
    }
    cfg!(target_os = "macos")
        || crate::runtime::with_worker(|w| w.driver_kind == crate::DriverKind::Kqueue)
}

/// What to open.
struct Target {
    path: CString,
    /// The directory it is beneath, and how (see `fs::Root`); otherwise the
    /// path is opened as it is, with `flags` and `mode`.
    beneath: Option<(RawFd, sys::OpenHow)>,
    flags: i32,
    mode: u32,
}

impl Target {
    /// Opens it; the descriptor or `-errno`. Blocks.
    fn open(&self) -> i32 {
        retry(|| {
            // SAFETY: the path is a C string; the directory is open for as
            // long as the operation's resources live (see `read_beneath`).
            unsafe {
                match &self.beneath {
                    Some((dir, how)) => sys::open_beneath(*dir, self.path.as_ptr(), how),
                    None => libc::openat(
                        libc::AT_FDCWD,
                        self.path.as_ptr(),
                        self.flags,
                        self.mode as libc::c_uint,
                    ) as isize,
                }
            }
        })
    }
}

fn retry(mut call: impl FnMut() -> isize) -> i32 {
    loop {
        let res = call();
        if res >= 0 {
            return res as i32;
        }
        let errno = io::Error::last_os_error().raw_os_error();
        if errno != Some(libc::EINTR) {
            return -errno.unwrap_or(libc::EIO);
        }
    }
}

/// An open descriptor of a job, closed when the job is done with it.
struct Fd(RawFd);

impl Fd {
    /// Hands the file to whoever waits for the job.
    fn keep(self) -> i32 {
        let fd = self.0;
        mem::forget(self);
        fd
    }

    /// Closes it: 0 or `-errno`.
    fn close(self) -> i32 {
        // Never retried: after EINTR the descriptor is gone.
        // SAFETY: the descriptor is ours and is closed once.
        match unsafe { libc::close(self.keep()) } {
            0 => 0,
            _ => -io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO),
        }
    }
}

impl Drop for Fd {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe { libc::close(self.0) };
    }
}

struct Read {
    target: Target,
    data: Vec<u8>,
    /// What there was no memory for ([`NO_MEMORY`]).
    wanted: usize,
}

impl Read {
    fn reserve(&mut self, more: usize) -> bool {
        self.wanted = more;
        self.data.try_reserve(more).is_ok()
    }
}

impl BlockingJob for Read {
    /// [`DONE`], or the descriptor of the open file if there is more to
    /// read than a job reads, or it has no offsets (a pipe): what was read
    /// is in `data`.
    fn run(&mut self) -> i32 {
        let fd = self.target.open();
        if fd < 0 {
            return fd;
        }
        let fd = Fd(fd);
        // SAFETY: all-zero is a valid `stat`, which `fstat` fills in.
        let mut st: libc::stat = unsafe { mem::zeroed() };
        // SAFETY: a valid pointer to a `stat`.
        let known = unsafe { libc::fstat(fd.0, &mut st) } == 0;
        // Only a hint, as in `read_all`.
        let size = if known { st.st_size.max(0) as u64 } else { 0 };
        if size >= MOST as u64 {
            return fd.keep();
        }
        // Room for one more byte: the read that takes the last ones comes
        // back short, and was the last.
        let size = size as usize;
        if !self.reserve(size + 1) {
            return NO_MEMORY;
        }
        loop {
            let have = self.data.len();
            if have == self.data.capacity() {
                if have >= MOST {
                    return fd.keep();
                }
                if !self.reserve(have.clamp(4096, MOST)) {
                    return NO_MEMORY;
                }
            }
            let room = self.data.capacity() - have;
            // SAFETY: `room` bytes of the vector's memory from `have` on.
            let n = retry(|| unsafe {
                sys::pread(fd.0, self.data.as_mut_ptr().add(have), room, have as u64)
            });
            if n == -libc::ESPIPE && have == 0 {
                return fd.keep();
            }
            if n < 0 {
                return n;
            }
            let n = n as usize;
            // SAFETY: the kernel wrote `n <= room` bytes there.
            unsafe { self.data.set_len(have + n) };
            if n == 0 || (n < room && have + n == size) {
                return DONE;
            }
        }
    }
}

struct Write {
    target: Target,
    from: *const u8,
    len: usize,
}

// SAFETY: `from` points at a buffer that belongs to the operation, which
// nothing else uses until the job has reported.
unsafe impl Send for Write {}

impl BlockingJob for Write {
    /// [`DONE`], or the descriptor of the open file, nothing written, if it
    /// has no offsets (a pipe, a terminal).
    fn run(&mut self) -> i32 {
        let fd = self.target.open();
        if fd < 0 {
            return fd;
        }
        let fd = Fd(fd);
        let mut done = 0;
        while done < self.len {
            let len = (self.len - done).min(1 << 30);
            // SAFETY: `done < self.len`, the length of the buffer.
            let n = retry(|| unsafe { sys::pwrite(fd.0, self.from.add(done), len, done as u64) });
            match n {
                n if n == -libc::ESPIPE && done == 0 => return fd.keep(),
                0 => return WROTE_NOTHING,
                n if n < 0 => return n,
                n => done += n as usize,
            }
        }
        match fd.close() {
            0 => DONE,
            e => e,
        }
    }
}

/// Runs `job`; `with` stays alive until it is done.
async fn run<J: BlockingJob + 'static, T: 'static>(job: J, with: T) -> (i32, KernelBox<J>, T) {
    let job = KernelBox::new(job);
    let io = Io::Blocking { job: job.as_ptr() };
    // SAFETY: the operation's pointer is to the job, in its `KernelBox`, and
    // what the job points at is in `with`.
    let (res, _, (job, with)) = unsafe { Op::new(io, (job, with)) }.await;
    (res, job, with)
}

/// What a read has so far: all of it, or the file for the rest.
pub(super) type Got = (Vec<u8>, Option<File>);

async fn read_target<T: 'static>(target: Target, with: T) -> io::Result<Got> {
    let job = Read {
        target,
        data: Vec::new(),
        wanted: 0,
    };
    let (res, job, _with) = run(job, with).await;
    // SAFETY: the job is done, and nothing else has a pointer to it.
    let job = unsafe { &mut *job.as_ptr() };
    let data = mem::take(&mut job.data);
    match res {
        DONE => Ok((data, None)),
        NO_MEMORY => Err(file_too_large(data.len(), job.wanted)),
        fd if fd >= 0 => Ok((data, Some(File::from_fd(fd)))),
        e => Err(os_err(e)),
    }
}

/// Opens and reads the file at `path`.
pub(super) async fn read(path: &Path) -> io::Result<Got> {
    let target = target(path, &OpenOptions::new().read(true))?;
    read_target(target, ()).await
}

/// Opens and reads `path` beneath `dir`, opened with `flags` (see
/// `Root::open_beneath`, which has checked the path).
pub(super) async fn read_beneath(dir: Rc<File>, path: CString, flags: i32) -> io::Result<Got> {
    let target = Target {
        path,
        beneath: Some((dir.fd, sys::open_how(flags, 0))),
        flags,
        mode: 0,
    };
    // The directory goes with the job, so that it stays open until then.
    read_target(target, dir).await
}

/// Creates or empties the file at `path` and writes `data` to it. The file
/// and the data come back if that is still to do.
pub(super) async fn write<B: IoBuf>(path: &Path, data: B) -> io::Result<Option<(File, B)>> {
    let target = target(
        path,
        &OpenOptions::new().write(true).create(true).truncate(true),
    )?;
    let job = Write {
        target,
        from: data.as_ptr(),
        len: data.len(),
    };
    let (res, _job, data) = run(job, data).await;
    match res {
        DONE => Ok(None),
        WROTE_NOTHING => Err(io::ErrorKind::WriteZero.into()),
        fd if fd >= 0 => Ok(Some((File::from_fd(fd), data))),
        e => Err(os_err(e)),
    }
}

/// `path` to be opened with `options`, once the sandbox and the grants in
/// force allow it.
fn target(path: &Path, options: &OpenOptions) -> io::Result<Target> {
    let path = c_path(path)?;
    let (flags, mode) = (options.flags()?, options.mode);
    let io = Io::OpenAt {
        path: path.c_ptr(),
        flags,
        mode,
    };
    sandbox_check(&io, path.get())?;
    Ok(Target {
        path: path.get().clone(),
        beneath: None,
        flags,
        mode,
    })
}
