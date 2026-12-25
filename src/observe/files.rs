//! Files that are read again and again for as long as the process runs, also
//! once a sealed sandbox lets it open none: `sandbox::seal` opens them
//! before.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// What [`keep_file`] opened, by path.
static KEPT: Mutex<Vec<(PathBuf, File)>> = Mutex::new(Vec::new());

/// Opens `path` and keeps it open for [`open_file`] and [`read_file`], unless
/// that is done already or it cannot be opened. For what `sandbox::seal`
/// calls before it takes away the right to open files; not part of the API.
#[doc(hidden)]
pub fn keep_file(path: &Path) {
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    if kept.iter().any(|(at, _)| at == path) {
        return;
    }
    if let Ok(file) = File::open(path) {
        kept.push((path.to_path_buf(), file));
    }
}

/// Opens `path`, also in a sealed sandbox that lets no file be opened: there
/// it is another descriptor for the one [`keep_file`] opened. Those share a
/// file position and the text the kernel made for the last read at offset 0,
/// so read by offset (`read_at`), with a buffer that holds the whole at once.
/// For this workspace's crates; not part of the API.
#[doc(hidden)]
pub fn open_file(path: &Path) -> io::Result<File> {
    File::open(path).or_else(|e| kept(path, File::try_clone).unwrap_or(Err(e)))
}

/// Reads `path`, a file of a few KB in `/proc` or of a cgroup, also in a
/// sealed sandbox that lets no file be opened, when [`keep_file`] opened it.
/// For this workspace's crates; not part of the API.
#[doc(hidden)]
pub fn read_file(path: &Path) -> io::Result<String> {
    std::fs::read_to_string(path).or_else(|e| kept(path, read_at_once).unwrap_or(Err(e)))
}

/// What `f` makes of the file kept for `path`; `None` when there is none.
/// Others wait for it: what [`read_file`] reads is one text.
fn kept<T>(path: &Path, f: impl FnOnce(&File) -> io::Result<T>) -> Option<io::Result<T>> {
    let kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    let (_, file) = kept.iter().find(|(at, _)| at == path)?;
    Some(f(file))
}

/// The text of `file`, by one read at its start: there the kernel makes the
/// text anew, and gives as much of it as fits.
#[cfg(target_os = "linux")]
fn read_at_once(file: &File) -> io::Result<String> {
    use std::os::unix::fs::FileExt;
    let mut text = vec![0; 16 * 1024];
    loop {
        let n = file.read_at(&mut text, 0)?;
        if n < text.len() {
            text.truncate(n);
            let text = String::from_utf8(text);
            return text.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
        }
        text.resize(2 * n, 0);
    }
}

/// Only a sealed process on Linux cannot open its files.
#[cfg(not(target_os = "linux"))]
fn read_at_once(_: &File) -> io::Result<String> {
    Err(io::ErrorKind::Unsupported.into())
}

/// The process's descriptors, one entry each.
#[cfg(target_os = "linux")]
const FDS: &str = "/proc/self/fd";

/// Keeps what [`open_fds`] needs in a sealed process.
#[cfg(target_os = "linux")]
pub(super) fn keep_fds() {
    if counted_fds().is_none() {
        keep_file(Path::new(FDS));
    }
}

/// How many descriptors the process has open. For this workspace's crates;
/// not part of the API.
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn open_fds() -> Option<u64> {
    counted_fds().or_else(listed_fds)
}

/// The number as the size of [`FDS`]: the kernel counts them itself since
/// Linux 6.2 (the size was 0 before), without a look at each, and tells it
/// without an open.
#[cfg(target_os = "linux")]
fn counted_fds() -> Option<u64> {
    let size = std::fs::metadata(FDS).ok()?.len();
    (size > 0).then_some(size)
}

/// The number by a list of [`FDS`].
#[cfg(target_os = "linux")]
fn listed_fds() -> Option<u64> {
    let path = Path::new(FDS);
    // `.`, `..` and, when it is open for this list alone, the directory.
    let (names, not_open) = match File::open(path) {
        Ok(dir) => (names(&dir).ok()?, 3),
        Err(_) => (kept(path, names)?.ok()?, 2),
    };
    // Fewer when the thread the process began with has ended: its directory
    // is empty from then on.
    (names >= 3).then(|| names - not_open)
}

/// How many names the directory `dir` has, `.` and `..` among them. Moves its
/// position, so one caller at a time.
#[cfg(target_os = "linux")]
fn names(mut dir: &File) -> io::Result<u64> {
    use std::io::{Seek, SeekFrom};
    use std::os::fd::AsRawFd;

    dir.seek(SeekFrom::Start(0))?;
    let mut names = 0;
    let mut batch = Vec::with_capacity(8 * 1024);
    while crate::sys::read_dir_batch(&mut Default::default(), dir.as_raw_fd(), &mut batch)? > 0 {
        let mut rest = &batch[..];
        // The length of a `linux_dirent64` is its bytes 16 and 17.
        while let Some(len) = rest.get(16..18) {
            names += 1;
            rest = &rest[usize::from(u16::from_ne_bytes([len[0], len[1]]))..];
        }
    }
    Ok(names)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// Runs the test `name` again in a process of its own, where no other
    /// test starts a thread or opens a descriptor. True in that process.
    fn alone(name: &str) -> bool {
        const CHILD: &str = "GIONG_TEST_KEPT_FILES_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("observe::files::tests::{name}")])
            .args(["--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let ran = String::from_utf8_lossy(&out.stdout).contains("1 passed");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && ran, "{err}");
        false
    }

    #[test]
    #[cfg_attr(miri, ignore = "starts a process")]
    fn descriptors_are_counted_and_listed_alike() {
        if !alone("descriptors_are_counted_and_listed_alike") {
            return;
        }
        let path = Path::new(FDS);
        let few = open_fds().unwrap();
        // More than one batch.
        let open = || File::open("/dev/null").unwrap();
        let more: Vec<_> = (0..400).map(|_| open()).collect();
        assert_eq!(open_fds(), Some(few + 400));
        assert_eq!(listed_fds(), Some(few + 400));
        // The descriptor that is kept counts. Each list of it is whole, also
        // when several are made at once.
        keep_file(path);
        assert_eq!(open_fds(), Some(few + 401));
        assert_eq!(listed_fds(), Some(few + 401));
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..200 {
                        let names = kept(path, names).unwrap().unwrap();
                        assert_eq!(names, few + 401 + 2);
                    }
                });
            }
        });
        drop(more);
        assert_eq!(kept(path, names).unwrap().unwrap(), few + 1 + 2);
        assert_eq!(open_fds(), Some(few + 1));
    }

    #[test]
    #[cfg_attr(miri, ignore = "starts a process")]
    fn a_kept_file_is_read_whole_and_anew() {
        if !alone("a_kept_file_is_read_whole_and_anew") {
            return;
        }
        let path = Path::new("/proc/self/status");
        keep_file(path);
        let threads = |text: &str| -> u32 {
            let line = text.lines().find_map(|l| l.strip_prefix("Threads:"));
            line.unwrap().trim().parse().unwrap()
        };
        let read = || kept(path, read_at_once).unwrap().unwrap();
        let before = read();
        assert_eq!(
            before.lines().count(),
            read_file(path).unwrap().lines().count()
        );
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || ended.recv());
        assert_eq!(threads(&read()), threads(&before) + 1);
        drop(end);
        let _ = thread.join().unwrap();
        // Of any length.
        let long = std::env::temp_dir().join(format!("giong-kept-{}", std::process::id()));
        for len in [0, 16 * 1024 - 1, 16 * 1024, 100_000] {
            let text = "x".repeat(len);
            std::fs::write(&long, &text).unwrap();
            assert!(read_at_once(&File::open(&long).unwrap()).unwrap() == text);
        }
        std::fs::remove_file(&long).unwrap();
    }
}
