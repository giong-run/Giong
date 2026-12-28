//! Files that are read again and again for as long as the process runs, also
//! once a sealed sandbox lets it open none: `sandbox::seal` opens them
//! before.
//!
//! They are figures of the process and its machine ([`is_figure`]). A
//! capability grant has no rule for those, and needs none: a server that
//! starts under one goes by them. For any other path the grant is asked, as
//! [`fs::read`](crate::fs::read) asks it, since that is one the caller chose.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// What [`keep_file`] opened, by path.
static KEPT: Mutex<Vec<(PathBuf, File)>> = Mutex::new(Vec::new());

/// Opens `path` and keeps it open for [`open_file`] and [`read_file`], unless
/// that is done already or it cannot be opened. For what `sandbox::seal`
/// calls before it takes away the right to open files; not part of the API.
/// Under a grant it keeps figures only: what is kept is open to every grant.
#[doc(hidden)]
pub fn keep_file(path: &Path) {
    if crate::companion::active() && !is_figure(path, own_cgroups).unwrap_or(false) {
        return;
    }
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
    if let Some(file) = granted(path)? {
        return Ok(file);
    }
    File::open(path).or_else(|e| kept(path, File::try_clone).unwrap_or(Err(e)))
}

/// Reads `path`, a file of a few KB in `/proc` or of a cgroup, also in a
/// sealed sandbox that lets no file be opened, when [`keep_file`] opened it.
/// For this workspace's crates; not part of the API.
#[doc(hidden)]
pub fn read_file(path: &Path) -> io::Result<String> {
    if let Some(mut file) = granted(path)? {
        let mut text = String::new();
        return file.read_to_string(&mut text).map(|_| text);
    }
    read_ours(path)
}

/// [`read_file`] of one of giong's own.
fn read_ours(path: &Path) -> io::Result<String> {
    std::fs::read_to_string(path).or_else(|e| kept(path, read_at_once).unwrap_or(Err(e)))
}

/// The file at `path`, opened as the grants in force have it; `None` where
/// they need not be asked, or there are none.
fn granted(path: &Path) -> io::Result<Option<File>> {
    // Those kept first: a sandbox that has them hides the others.
    if !crate::companion::active()
        || kept(path, |_| Ok(())).is_some()
        || is_figure(path, own_cgroups)?
    {
        return Ok(None);
    }
    crate::companion::granted_file(path)
}

/// `/proc/self/cgroup`: the cgroups that this process is in.
const OWN_CGROUPS: &str = "/proc/self/cgroup";

fn own_cgroups() -> io::Result<String> {
    read_ours(OWN_CGROUPS.as_ref())
}

/// Whether `path` is one of the files that giong and its crates tell the
/// state of this process and its machine from. An error where that cannot be
/// told for the moment, when no descriptor is left to read `own` with: a grant
/// that is asked instead refuses the file, which looks like one that is not
/// for this process at all.
fn is_figure(path: &Path, own: impl FnOnce() -> io::Result<String>) -> io::Result<bool> {
    const FIGURES: [&str; 6] = [
        "/proc/meminfo",
        OWN_CGROUPS,
        "/proc/self/limits",
        "/proc/self/stat",
        "/proc/self/status",
        "/proc/uptime",
    ];
    // By the text: `/proc/self/./stat` is equal to `/proc/self/stat` as a
    // path, and as good.
    if FIGURES.iter().any(|figure| Path::new(figure) == path) {
        return Ok(true);
    }
    if !path.starts_with(CGROUPS) {
        return Ok(false);
    }
    match own() {
        Ok(own) => Ok(is_of_own_cgroup(path, &own)),
        // In no cgroup, as on every system but Linux.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Where the cgroup file systems are mounted.
const CGROUPS: &str = "/sys/fs/cgroup";

/// Whether `path` is a limit, or what is used of it, of a cgroup that the
/// process whose `/proc/self/cgroup` reads `own` is in: its own or one above.
fn is_of_own_cgroup(path: &Path, own: &str) -> bool {
    const NAMES: [&str; 11] = [
        "cpu.cfs_period_us",
        "cpu.cfs_quota_us",
        "cpu.max",
        "memory.current",
        "memory.high",
        "memory.limit_in_bytes",
        "memory.max",
        "memory.stat",
        "memory.usage_in_bytes",
        "pids.current",
        "pids.max",
    ];
    let name = path.file_name().and_then(|name| name.to_str());
    let (Some(dir), Some(true)) = (path.parent(), name.map(|name| NAMES.contains(&name))) else {
        return false;
    };
    // `own` may have `/../` in it, outside of the process's cgroup namespace.
    if dir.components().any(|part| part == Component::ParentDir) {
        return false;
    }
    own.lines().any(|line| {
        let mut fields = line.splitn(3, ':').skip(1);
        let (Some(controllers), Some(cgroup)) = (fields.next(), fields.next()) else {
            return false;
        };
        // Version 1 has a mount for each controller, or for a few together,
        // and version 2 one for all.
        let one = controllers.split(',').filter(|one| !one.is_empty());
        let mounts = one.chain([controllers]);
        mounts
            .map(|mount| Path::new(CGROUPS).join(mount))
            .any(|mount| {
                let own = mount.join(cgroup.trim_start_matches('/'));
                dir.starts_with(&mount) && own.starts_with(dir)
            })
    })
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

    /// What a grant leaves to [`read_file`] is beneath the mounts, whatever a
    /// cgroup is called.
    #[test]
    fn a_figure_of_a_cgroup_is_of_the_process() {
        let is = |path: &str, own| is_of_own_cgroup(&Path::new(CGROUPS).join(path), own);
        for own in ["0::/", "0::/a.slice/b\n", "0::/../../../srv/b\n"] {
            assert!(is("memory.max", own), "{own:?}");
            assert!(!is("cgroup.procs", own));
            assert!(!is("c.slice/memory.max", own));
            assert!(!is("../../../srv/b/memory.max", own));
            assert!(!is("../../../srv/memory.max", own));
            assert!(!is("", own));
        }
        let own = "0::/a.slice/b\n";
        assert!(is("a.slice/memory.stat", own) && is("a.slice/b/pids.max", own));
        assert!(!is("a.slice/b/c/memory.max", own) && !is("a/memory.max", own));
        // Version 1, by the mount of the line and by that of one controller.
        let own = "4:memory:/x\n3:cpu,cpuacct:/y/z\n";
        assert!(is("memory/x/memory.stat", own) && is("memory/memory.stat", own));
        assert!(is("cpu/y/cpu.cfs_quota_us", own) && is("cpu,cpuacct/y/z/cpu.cfs_period_us", own));
        assert!(!is("memory.max", own) && !is("memory/y/memory.stat", own));
        assert!(!is("pids/x/pids.max", own));
        assert!(!is_of_own_cgroup("/srv/memory.max".as_ref(), own));
    }

    /// With no descriptor left to read which cgroups are the process's, the
    /// error is that one, for whoever then tries again, and not the refusal of
    /// a grant.
    #[test]
    fn a_figure_that_cannot_be_told_from_other_files_is_an_error() {
        let own = |own: Result<&'static str, i32>| {
            move || own.map(String::from).map_err(io::Error::from_raw_os_error)
        };
        let of_cgroup = Path::new(CGROUPS).join("a/memory.max");
        assert!(is_figure(&of_cgroup, own(Ok("0::/a"))).unwrap());
        assert!(!is_figure(&of_cgroup, own(Ok("0::/b"))).unwrap());
        let e = is_figure(&of_cgroup, own(Err(24))).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(24));
        // A system without cgroups has none of the process's own.
        assert!(!is_figure(&of_cgroup, own(Err(2))).unwrap());
        for (path, figure) in [(OWN_CGROUPS, true), ("/etc/passwd", false)] {
            assert_eq!(is_figure(path.as_ref(), own(Err(24))).unwrap(), figure);
        }
    }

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
