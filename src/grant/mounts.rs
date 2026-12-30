//! Which directories a directory or a file is in, at each place where it is
//! mounted. Work that may write to one of them can change it, or lead a path
//! through it elsewhere. By their paths that cannot be told: one directory can
//! be mounted at two places (`mount --bind`, the volumes of containers), and a
//! single file as well. So they are told apart by device and inode.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// What is mounted where. (macOS mounts no directory twice.)
#[derive(Default)]
pub(crate) struct Mounts {
    #[cfg(target_os = "linux")]
    table: Vec<Mount>,
}

/// A line of the mount table: the directory or file `root` of the file system
/// `on`, of the kind and from the source `what`, is at the path `at`.
#[cfg(target_os = "linux")]
struct Mount {
    id: Vec<u8>,
    on: Vec<u8>,
    root: PathBuf,
    at: PathBuf,
    what: Option<(Vec<u8>, Vec<u8>)>,
}

#[cfg(target_os = "linux")]
impl Mount {
    /// Both can be of one file system. By its device, and where one of them is
    /// not the whole of it, by what it is: for a single file gVisor's table has
    /// the device of the file, which is another one in an overlay.
    fn beside(&self, other: &Self) -> bool {
        let part = [self, other].iter().any(|m| m.root != Path::new("/"));
        self.on == other.on || (part && self.what.is_some() && self.what == other.what)
    }
}

type Id = (u64, u64);

/// The directories that a directory or a file is in, each by device and inode
/// and with the path of the latter beneath it.
pub(crate) struct Holders {
    of: Option<Id>,
    each: Vec<(Id, PathBuf)>,
}

impl Holders {
    /// One of them, or the directory itself, is `at`.
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn has(&self, at: Id) -> bool {
        self.each.iter().any(|(id, _)| *id == at)
    }

    /// It is in the one that is `at` and has the path `dir`: what is mounted
    /// in that one by another path is not. Blocking.
    pub(crate) fn within(&self, at: Id, dir: &Path) -> bool {
        let same = |beneath: &Path| self.of.is_some() && which(&under(dir, beneath)) == self.of;
        let mut each = self.each.iter();
        each.any(|(id, beneath)| *id == at && same(beneath))
    }
}

/// The device and inode of what is at `path`, a link if one is.
fn which(path: &Path) -> Option<Id> {
    let there = std::fs::symlink_metadata(path).ok()?;
    Some((there.dev(), there.ino()))
}

/// `beneath` in `dir`, or `dir` itself: with a slash at the end it is no path
/// of a file.
fn under(dir: &Path, beneath: &Path) -> PathBuf {
    match beneath.as_os_str().is_empty() {
        true => dir.to_owned(),
        false => dir.join(beneath),
    }
}

impl Mounts {
    /// `None` where the table cannot be read, as without `/proc`. Blocking.
    #[cfg(target_os = "linux")]
    pub(crate) fn now() -> Option<Self> {
        let table = std::fs::read(super::paths::MOUNTS).ok()?;
        Some(Self::read(&table))
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn now() -> Option<Self> {
        Some(Self::default())
    }

    /// `36 35 98:0 /root /at rw,noatime master:1 - ext3 /dev/sda1 rw`
    #[cfg(target_os = "linux")]
    fn read(table: &[u8]) -> Self {
        let lines = table.split(|&b| b == b'\n').filter_map(|line| {
            let mut words = line.split(|&b| b == b' ');
            Some(Mount {
                id: words.next()?.to_vec(),
                on: words.nth(1)?.to_vec(),
                root: super::paths::unescaped(words.next()?).into(),
                at: super::paths::unescaped(words.next()?).into(),
                what: words
                    .position(|w| w == b"-")
                    .and_then(|_| Some((words.next()?.to_vec(), words.next()?.to_vec()))),
            })
        });
        Self {
            table: lines.collect(),
        }
    }

    /// The other paths of what has the path `path` in the mount `id`, and maybe
    /// paths of other files. `None` if the table does not have that mount.
    #[cfg(target_os = "linux")]
    fn others(&self, id: &[u8], path: &Path) -> Option<Vec<PathBuf>> {
        let mount = self.table.iter().find(|m| m.id == id)?;
        let there = under(&mount.root, path.strip_prefix(&mount.at).ok()?);
        let others = self.table.iter().filter(|m| m.id != id && m.beside(mount));
        let others = others.filter_map(|m| Some(under(&m.at, there.strip_prefix(&m.root).ok()?)));
        let mut others: Vec<_> = others.collect();
        // In a `chroot` the table has no line for `/`. Then nothing says which
        // part of `there` leads to it, so each could be the rest: who asks
        // looks what is at such a path.
        let top = Path::new("/");
        if !self.table.iter().any(|m| m.at == top) {
            let rest = |up: &Path| Some(under(top, there.strip_prefix(up).ok()?));
            others.extend(there.ancestors().skip(1).filter_map(rest));
        }
        Some(others)
    }

    /// The directories that what is at `path` is in, a path without links.
    /// Blocking.
    pub(crate) fn holders(&self, path: &Path) -> Holders {
        let mut each = Vec::new();
        let mut look = |path: &Path| {
            each.extend(path.ancestors().filter_map(|up| {
                let beneath = path.strip_prefix(up).unwrap_or(path);
                Some((which(up)?, beneath.to_owned()))
            }));
        };
        look(path);
        #[cfg(target_os = "linux")]
        if let Some(others) = mount_of(path).and_then(|id| self.others(&id, path)) {
            others.iter().for_each(|path| look(path));
        }
        Holders {
            of: which(path),
            each,
        }
    }
}

/// The mount that `path` is in, by its number in the table. Blocking.
#[cfg(target_os = "linux")]
fn mount_of(path: &Path) -> Option<Vec<u8>> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // Not through `custom_flags` of the standard library, which takes `O_PATH`
    // for a part of the access mode on musl and leaves it out: a socket could
    // not be opened then, and a FIFO would wait for its other end.
    let flags = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: the path ends in a NUL.
    let open = match unsafe { libc::open(path.as_ptr(), flags) } {
        -1 => return None,
        // SAFETY: the descriptor is new and nobody else has it.
        fd => unsafe { OwnedFd::from_raw_fd(fd) },
    };
    let info = std::fs::read(format!("/proc/thread-self/fdinfo/{}", open.as_raw_fd())).ok()?;
    let mut lines = info.split(|&b| b == b'\n');
    let id = lines.find_map(|line| line.strip_prefix(b"mnt_id:"))?;
    Some(id.trim_ascii().to_vec())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// The mount of a file is known whatever kind of file it is.
    #[test]
    #[cfg_attr(miri, ignore = "Miri has no mkfifo")]
    fn a_socket_and_a_fifo_have_the_mount_of_their_directory() {
        let dir = std::env::temp_dir().join(format!("giong-mount-of-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (socket, fifo) = (dir.join("socket"), dir.join("fifo"));
        let _listening = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let made = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the path ends in a NUL.
        assert_eq!(unsafe { libc::mkfifo(made.as_ptr(), 0o600) }, 0);
        let of = mount_of(&dir);
        assert!(of.is_some());
        assert_eq!(mount_of(&socket), of);
        assert_eq!(mount_of(&fifo), of);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_other_paths_are_those_of_its_file_system() {
        let mounts = Mounts::read(
            b"\
            22 1 254:0 / / rw,relatime shared:1 - ext4 /dev/vda rw\n\
            23 22 254:0 /data /mnt rw - ext4 /dev/vda rw\n\
            24 22 254:0 /data/x /srv/a\\040b rw - ext4 /dev/vda rw\n\
            25 22 0:25 / /data/tmp rw - tmpfs none rw\n\
            26 22 0:25 /in /run rw - tmpfs none rw\n\
            27 22 254:0 /data/x/tool /opt/tool ro - ext4 /dev/vda rw\n",
        );
        for (id, dir, others) in [
            ("22", "/data", Some(&["/mnt"][..])),
            ("22", "/data/y", Some(&["/mnt/y"])),
            ("22", "/data/x/y", Some(&["/mnt/x/y", "/srv/a b/y"])),
            ("22", "/database", Some(&[])),
            ("23", "/mnt/x", Some(&["/data/x", "/srv/a b"])),
            ("24", "/srv/a b/y", Some(&["/data/x/y", "/mnt/x/y"])),
            // Not where another file system has that path.
            ("25", "/data/tmp", Some(&[])),
            ("25", "/data/tmp/in/app", Some(&["/run/app"])),
            ("26", "/run", Some(&["/data/tmp/in"])),
            // A single file.
            (
                "27",
                "/opt/tool",
                Some(&["/data/x/tool", "/mnt/x/tool", "/srv/a b/tool"]),
            ),
            (
                "22",
                "/data/x/tool",
                Some(&["/mnt/x/tool", "/srv/a b/tool", "/opt/tool"]),
            ),
            // Mounts that the table does not have, and paths not in them.
            ("9", "/data", None),
            ("23", "/data", None),
        ] {
            let found = mounts.others(id.as_bytes(), Path::new(dir));
            let others = others.map(|o| o.iter().map(PathBuf::from).collect::<Vec<_>>());
            assert_eq!(found, others, "{id} {dir}");
        }
    }

    /// As gVisor has it for a single file.
    #[test]
    fn a_file_with_a_device_of_its_own_is_one_of_its_file_system() {
        let mounts = Mounts::read(
            b"\
            25 24 0:21 / / rw - overlay none rw\n\
            26 25 0:22 / /sys rw - sysfs none rw\n\
            27 25 0:23 / /srv rw - overlay none rw\n\
            30 25 0:29 /data/tool /opt/tool rw - overlay none rw\n\
            31 25 0:30 /data /run rw - tmpfs none rw\n",
        );
        let others = |id: &str, path| mounts.others(id.as_bytes(), Path::new(path)).unwrap();
        assert_eq!(others("25", "/data/tool"), [Path::new("/opt/tool")]);
        // The second is another file, or none: who asks looks.
        let both = ["/data/tool", "/srv/data/tool"].map(PathBuf::from);
        assert_eq!(others("30", "/opt/tool"), both);
        // The whole of another file system is not asked for.
        assert_eq!(others("25", "/etc"), [] as [PathBuf; 0]);
    }

    #[test]
    fn without_a_line_for_the_root_each_rest_of_a_path_could_be_in_it() {
        let table = b"24 22 254:0 /jail/data/x /opt rw - ext4 /dev/vda rw\n";
        let others = Mounts::read(table).others(b"24", Path::new("/opt/tool"));
        let paths = ["/tool", "/x/tool", "/data/x/tool", "/jail/data/x/tool"];
        assert_eq!(others.unwrap(), paths.map(PathBuf::from));
    }
}
