//! Paths on disk: what the rules `files`, `connect_unix` and `run` take when
//! a grant is built, and whether a path goes through a symbolic link.
//!
//! **No path under a grant goes through a link**, that of a rule neither. Work
//! that may write to a directory and start a program can leave a link behind,
//! which a rule built later would follow; and a rule written with a link
//! would match no path, since the path of an operation goes through it too.
//! (The program of `run` is the exception: `/bin/sh` is a link on most systems,
//! and what counts there is that the work cannot change where it leads.)
//!
//! Each error has something to write that builds, and says nothing of what
//! another grant around does not show.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path, PathBuf};

use super::chain::Access;
use super::net::{wrong, Wrong};
use super::text::{named, ticked, Rule};

/// Whether a system has rules like this one: `windows` has none for files and
/// Unix sockets until the part of `tests/grant_escape.rs` that tries to get
/// around those has passed there. A rule that may not hold is worse than none.
pub(crate) fn offered(rule: &Rule, windows: bool) -> Result<(), Wrong> {
    match rule {
        Rule::Files(..) if windows => wrong(
            "giong has no rules for files on Windows yet",
            "open the file outside the grant and give the work the `File`",
        ),
        Rule::ConnectUnix(_) if windows => wrong(
            "giong has no rules for Unix sockets on Windows yet",
            "connect outside the grant and give the work the `UnixStream`",
        ),
        _ => Ok(()),
    }
}

/// The first symbolic link that `path` (absolute, without `..`) goes through,
/// itself included if `end`. What is not there is no link. (On Windows a
/// junction is one too.) Blocking.
pub(crate) fn link_on(path: &Path, end: bool) -> io::Result<Option<PathBuf>> {
    let mut at = PathBuf::new();
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        at.push(part);
        if !matches!(part, Component::Normal(_)) || !end && parts.peek().is_none() {
            continue;
        }
        match std::fs::symlink_metadata(&at) {
            Ok(there) if there.is_symlink() => return Ok(Some(at)),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

/// What to say of a link that a path goes through.
pub(crate) fn is_a_link(link: &Path) -> String {
    format!("{} is a symbolic link", named(link))
}

/// The directory of the kernel's own files that `path` is at or in, by its
/// name: where they always are. ([`no_kernel_files`] and [`KERNEL`] find them
/// mounted elsewhere.)
fn kernel_dir(path: &Path) -> Option<&'static str> {
    // Memory that is shared by its name is a directory like others.
    if cfg!(target_os = "linux") && path.starts_with("/dev/shm") {
        return None;
    }
    // macOS takes a name in any case.
    let same = |name: &OsStr| match cfg!(target_os = "macos") {
        true => name.eq_ignore_ascii_case("dev"),
        false => name == "dev",
    };
    let top = path.components().nth(1).filter(|_| path.has_root());
    if cfg!(unix) && matches!(top, Some(Component::Normal(name)) if same(name)) {
        return Some("/dev");
    }
    let mut others = ["/proc", "/sys"].into_iter();
    others.find(|at| cfg!(target_os = "linux") && path.starts_with(at))
}

/// Whether a rule may be for the directory `dir`, by its name.
pub(crate) fn may_be_granted(dir: &Path) -> Result<(), Wrong> {
    const FIX: &str = "grant the directories that the work needs, or open the file outside the \
                       grant and give the work the `File`";
    if dir.parent().is_none() {
        let why = if cfg!(unix) {
            "it is the whole file system: the files of /proc in it give the memory and the \
             environment of this process, and those of /dev the disks"
        } else {
            "it is a whole disk"
        };
        return wrong(why, FIX);
    }
    match kernel_dir(dir) {
        Some("/dev") => wrong(
            "the files of /dev are the disks, the terminals and the memory of the machine, and \
             /dev/fd has whatever this process has open",
            FIX,
        ),
        Some(at) => wrong(
            format!(
                "the files of {at} give the memory and the environment of this process, or the \
                 settings of the machine"
            ),
            FIX,
        ),
        None => Ok(()),
    }
}

/// Why the directory `dir` of a `files` rule did not open, by a path without
/// links. `tells`: no other grant is around, so that the error may say where
/// a link leads.
pub(crate) fn not_opened(dir: &Path, access: Access, e: &io::Error, tells: bool) -> Wrong {
    if let Ok(Some(link)) = link_on(dir, true) {
        return through_a_link(&Rule::Files(dir.to_path_buf(), access), dir, &link, tells);
    }
    // One that is gone again.
    #[cfg(unix)]
    if e.raw_os_error() == Some(libc::ELOOP) {
        return Wrong {
            why: "the path goes through a symbolic link".into(),
            fix: "write a path without links".into(),
        };
    }
    match std::fs::symlink_metadata(dir) {
        Ok(there) if !there.is_dir() => Wrong {
            why: "it is a file, and a rule names a directory".into(),
            fix: "open it outside the grant and give the work the `File`".into(),
        },
        _ => Wrong {
            why: format!("the directory cannot be opened ({e})").into(),
            fix: "make the directory before the grant is built, or leave the rule out".into(),
        },
    }
}

/// The error of `rule`, whose `path` goes through `link`.
fn through_a_link(rule: &Rule, path: &Path, link: &Path, tells: bool) -> Wrong {
    let why = is_a_link(link);
    let leads = |rule: &Rule| {
        let real = match std::fs::canonicalize(path) {
            Ok(real) => real,
            // A socket that is not there yet.
            Err(_) => {
                let dir = std::fs::canonicalize(path.parent()?).ok()?;
                dir.join(path.file_name()?)
            }
        };
        // One that leads nowhere is still a link. Without any, `builds` does
        // not come back here.
        if !matches!(link_on(&real, true), Ok(None)) {
            return None;
        }
        let rule = rule.with(real)?;
        super::chain::builds(&rule).is_ok().then(|| rule.text())
    };
    let fix = match tells {
        true => match leads(rule) {
            Some(rule) => {
                format!("write where it leads: `{rule}`, and use that path in the work too")
            }
            None => "write a path without links".to_owned(),
        },
        false => "write a path without links (where this one leads is not said under another \
                  grant)"
            .to_owned(),
    };
    Wrong {
        why: why.into(),
        fix: fix.into(),
    }
}

/// Whether a rule may be for connecting to the socket at `path`, which may not
/// be there yet.
pub(crate) fn socket(path: &Path, tells: bool) -> Result<(), Wrong> {
    match link_on(path, true) {
        Ok(None) => {}
        Ok(Some(link)) => {
            let rule = Rule::ConnectUnix(path.to_path_buf());
            return Err(through_a_link(&rule, path, &link, tells));
        }
        Err(e) => {
            return wrong(
                format!("the path cannot be looked at ({e})"),
                "name a socket whose directories this process may search",
            )
        }
    }
    match std::fs::symlink_metadata(path) {
        Ok(there) if there.is_dir() => wrong(
            "it is a directory, and a rule names a socket",
            format!(
                "write the path of the socket in it, as in `{}`",
                Rule::ConnectUnix(path.join("app.sock")).text()
            ),
        ),
        _ => Ok(()),
    }
}

/// Whether a rule may be for the program `path`, by its name.
pub(crate) fn may_be_run(path: &Path) -> Result<(), Wrong> {
    match kernel_dir(path) {
        Some(at) => through_the_kernel(at),
        None => Ok(()),
    }
}

/// `/proc/self/fd/7` is what this process has open there, and `/proc/self/exe`
/// another program in each process.
fn through_the_kernel(at: &str) -> Result<(), Wrong> {
    wrong(
        format!(
            "it leads through {at}, where the same path is one file now and another later: the \
             work could open any program there"
        ),
        "write the path of the program itself (that of this program is what \
         `std::env::current_exe()` gives), and start it by that path",
    )
}

/// Whether a rule may be for the program at `path`. A link to it is followed.
pub(crate) fn program(path: &Path) -> Result<(), Wrong> {
    for at in way(path) {
        may_be_run(&at)?;
        #[cfg(target_os = "linux")]
        if let Some(kind) = at.parent().and_then(kernel_kind_at) {
            return through_the_kernel(kind);
        }
    }
    match std::fs::metadata(path) {
        Ok(there) if !there.is_dir() => Ok(()),
        Ok(_) => wrong(
            "it is a directory, and a rule names a program",
            "write the path of the program in it",
        ),
        Err(e) if e.kind() == io::ErrorKind::NotFound => wrong(
            "there is no such file",
            "install the program before the grant is built, or leave the rule out",
        ),
        Err(e) => wrong(
            format!("the program cannot be looked at ({e})"),
            "name a program that this process may start",
        ),
    }
}

/// The error of a program that is given as `name`, without its path. Says where
/// that is found now, but not under a grant: that would tell what is there.
pub(crate) fn looked_up(name: &OsStr) -> Wrong {
    let found = match super::chain::enforced() {
        true => None,
        false => in_search_path(name),
    };
    Wrong {
        why: format!(
            "{} is looked up in PATH, which can change",
            ticked(&name.to_string_lossy())
        )
        .into(),
        fix: match found {
            Some(rule) => format!("write the path: `{}`", rule.text()).into(),
            None if cfg!(windows) => {
                r#"write the path of the program, as in `run "C:\\Windows\\System32\\where.exe"`"#
                    .into()
            }
            None => "write the path of the program, as in `run /usr/bin/wc`".into(),
        },
    }
}

/// Where the system would look `name` up now, as a rule.
fn in_search_path(name: &OsStr) -> Option<Rule> {
    let there = |dir: PathBuf| {
        let path = dir.join(name);
        match cfg!(windows) && path.extension().is_none() {
            true => path.with_extension("exe"),
            false => path,
        }
    };
    let dirs = std::env::var_os("PATH")?;
    let mut programs = std::env::split_paths(&dirs).map(there);
    let path = programs.find(|path| path.is_absolute() && is_executable(path))?;
    let rule = Rule::Run(path);
    rule.spelled().is_ok().then_some(rule)
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|there| {
        #[cfg(unix)]
        let runs = std::os::unix::fs::PermissionsExt::mode(&there.permissions()) & 0o111 != 0;
        #[cfg(not(unix))]
        let runs = true;
        runs && there.is_file()
    })
}

/// The directory on the way to the program at `path`, links followed, that
/// `writable` finds, if any: whoever may write there can put another program in
/// its place. Blocking.
pub(crate) fn replaceable<T>(
    path: &Path,
    mut writable: impl FnMut(&Path) -> Option<T>,
) -> Option<T> {
    way(path).find_map(|at| writable(at.parent()?))
}

/// Each name that the system looks up on the way to `path`, links followed, by
/// the path of its directory without links. Blocking.
fn way(path: &Path) -> impl Iterator<Item = PathBuf> {
    /// As many as the kernel follows.
    const LINKS: usize = 40;
    let parts = |path: &Path| {
        let parts = path.components().rev();
        parts
            .map(|part| part.as_os_str().to_owned())
            .collect::<Vec<OsString>>()
    };
    let (mut at, mut links) = (PathBuf::new(), 0);
    let mut left = parts(path);
    std::iter::from_fn(move || loop {
        let name = left.pop()?;
        match Path::new(&name).components().next() {
            Some(Component::Normal(_)) => {}
            Some(Component::ParentDir) => {
                at.pop();
                continue;
            }
            Some(Component::Prefix(_) | Component::RootDir) => {
                at.push(&name);
                continue;
            }
            _ => continue,
        }
        at.push(&name);
        let looked_up = at.clone();
        if let (Ok(to), true) = (std::fs::read_link(&at), links < LINKS) {
            links += 1;
            at.pop();
            left.extend(parts(&to));
        }
        return Some(looked_up);
    })
}

// ------------------------------------- the file systems of the kernel (Linux)

/// The file systems whose files are the kernel itself, and not what somebody
/// wrote: by the name in the mount table, and by `f_type`, `libc` having few
/// of these. (0: `devtmpfs` says that it is `tmpfs`, and is found by its device.)
#[cfg(target_os = "linux")]
const KERNEL: [(&str, i64); 27] = [
    ("proc", 0x9fa0),
    ("sysfs", 0x6265_6572),
    ("devtmpfs", 0),
    ("devpts", 0x1cd1),
    ("cgroup", 0x27_e0eb),
    ("cgroup2", 0x6367_7270),
    ("debugfs", 0x6462_6720),
    ("tracefs", 0x7472_6163),
    ("configfs", 0x6265_6570),
    ("securityfs", 0x7363_6673),
    ("selinuxfs", 0xf97c_ff8c),
    ("bpf", 0xcafe_4a11),
    ("efivarfs", 0xde5e_81e4),
    ("binfmt_misc", 0x4249_4e4d),
    ("fusectl", 0x6573_5543),
    ("mqueue", 0x1980_0202),
    ("pstore", 0x6165_676c),
    ("resctrl", 0x0765_5821),
    ("smackfs", 0x4341_5d53),
    ("nfsd", 0x6e66_7364),
    ("rpc_pipefs", 0x6759_6969),
    ("binder", 0x6c6f_6f70),
    ("functionfs", 0x0a64_7361),
    ("gadgetfs", 0xaee7_1ee7),
    ("xenfs", 0xabba_1974),
    ("openpromfs", 0x9fa1),
    ("s390_hypfs", 0x0068_7970),
];

/// The mount table, of this thread: one may have mounts of its own.
#[cfg(target_os = "linux")]
pub(super) const MOUNTS: &str = "/proc/thread-self/mountinfo";

/// Whether a rule may be for the open directory `dir`, by what is mounted:
/// not if it is on one of [`KERNEL`], or has one of them beneath it.
/// Asked once, when the rule is made: mounting takes rights that data from
/// outside does not have. Blocking.
///
/// (The kernel could refuse to cross a mount, `RESOLVE_NO_XDEV`. But containers
/// mount single files, `/etc/hosts` or a secret, and no rule could reach
/// those.)
#[cfg(target_os = "linux")]
pub(crate) fn no_kernel_files(dir: &Path, open: &std::os::fd::OwnedFd) -> Result<(), Wrong> {
    use std::os::fd::AsRawFd;
    const FIX: &str = "grant the directories that the work needs, beside that one";
    // SAFETY: the descriptor is open, and the place for the answer valid.
    let kind = kernel_kind(|there| unsafe { libc::fstatfs(open.as_raw_fd(), there) });
    if let Some(kind) = kind {
        return wrong(format!("it is on {kind}, {WHAT_THEY_GIVE}"), FIX);
    }
    let table = std::fs::read(MOUNTS).map_err(|e| Wrong {
        why: format!(
            "whether a file system of the kernel is mounted beneath it cannot be told: {MOUNTS} \
             cannot be read ({e})"
        )
        .into(),
        fix: "mount /proc where this process runs, and build the grant before the process gives \
              up its right to open files"
            .into(),
    })?;
    let (dev, _) = crate::fs::which(open).map_err(|e| Wrong {
        why: format!("the directory cannot be looked at ({e})").into(),
        fix: "name a directory that this process may look at".into(),
    })?;
    match kernel_files_in(&table, dir, dev) {
        Some((kind, None)) => wrong(format!("it is on {kind}, {WHAT_THEY_GIVE}"), FIX),
        Some((kind, Some(at))) => wrong(
            format!("{kind} is mounted at {}, {WHAT_THEY_GIVE}", named(&at)),
            FIX,
        ),
        None => Ok(()),
    }
}

/// Which of [`KERNEL`] it is that `ask`, a `statfs`, tells of, by its type.
#[cfg(target_os = "linux")]
fn kernel_kind(ask: impl FnOnce(*mut libc::statfs) -> libc::c_int) -> Option<&'static str> {
    // SAFETY: all-zero is a valid `statfs` (plain integers).
    let mut there: libc::statfs = unsafe { std::mem::zeroed() };
    if ask(&mut there) != 0 {
        return None;
    }
    // Of another width on other targets, where it may be negative.
    #[allow(clippy::unnecessary_cast)]
    let on = there.f_type as i64 & 0xffff_ffff;
    let known = KERNEL.iter().find(|(_, of)| *of != 0 && *of == on);
    known.map(|(kind, _)| *kind)
}

/// [`kernel_kind`] of the directory `dir`. Blocking.
#[cfg(target_os = "linux")]
fn kernel_kind_at(dir: &Path) -> Option<&'static str> {
    use std::os::unix::ffi::OsStrExt;
    let dir = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // SAFETY: a valid C string, and a valid place for the answer.
    kernel_kind(|there| unsafe { libc::statfs(dir.as_ptr(), there) })
}

#[cfg(target_os = "linux")]
const WHAT_THEY_GIVE: &str =
    "whose files give the memory and the environment of this process, or the devices or the \
     settings of the machine";

/// The first of [`KERNEL`] in `table` (as `/proc/self/mountinfo`) that `dir`,
/// which is on the device `dev`, is on, or that is mounted beneath it, and
/// then where. By the device, as `dir` may be a directory in what is mounted,
/// and `devtmpfs` says that it is `tmpfs`.
#[cfg(target_os = "linux")]
fn kernel_files_in(
    table: &[u8],
    dir: &Path,
    dev: libc::dev_t,
) -> Option<(&'static str, Option<PathBuf>)> {
    let dev = format!("{}:{}", libc::major(dev), libc::minor(dev));
    // `36 35 98:0 /root /at rw,noatime master:1 - ext3 /dev/sda1 rw`, with any
    // number of words before the dash.
    table.split(|&b| b == b'\n').find_map(|line| {
        let mut words = line.split(|&b| b == b' ');
        let on = words.nth(2)?;
        let at = words.nth(1)?;
        let kind = words.skip_while(|w| *w != b"-").nth(1)?;
        let (kind, _) = KERNEL.iter().find(|(name, _)| name.as_bytes() == kind)?;
        if on == dev.as_bytes() {
            return Some((*kind, None));
        }
        let at = PathBuf::from(unescaped(at));
        at.starts_with(dir).then_some((*kind, Some(at)))
    })
}

/// A path as the mount table writes it: `\040` for a space.
#[cfg(target_os = "linux")]
pub(super) fn unescaped(word: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    let mut out = Vec::with_capacity(word.len());
    let mut rest = word;
    while let Some((&b, after)) = rest.split_first() {
        let digits = after.get(..3).and_then(|d| std::str::from_utf8(d).ok());
        let byte = digits.and_then(|d| u8::from_str_radix(d, 8).ok());
        match (b, byte) {
            (b'\\', Some(byte)) => {
                out.push(byte);
                rest = &after[3..];
            }
            _ => {
                out.push(b);
                rest = after;
            }
        }
    }
    OsString::from_vec(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Neither rule is taken there, and the others are.
    #[test]
    fn windows_has_no_rules_for_files_and_sockets_yet() {
        let path = || {
            PathBuf::from(match cfg!(windows) {
                true => r"C:\srv\app",
                false => "/srv/app",
            })
        };
        for rule in [
            Rule::Files(path(), Access::ReadOnly),
            Rule::Files(path(), Access::ReadWrite),
            Rule::ConnectUnix(path()),
        ] {
            assert!(offered(&rule, true).is_err(), "{}", rule.text());
            assert!(offered(&rule, false).is_ok(), "{}", rule.text());
            // What `build` answers, where there is no such directory anyway.
            let e = super::super::chain::builds(&rule).err();
            let said = e.map(|e| e.why.into_owned()).unwrap_or_default();
            assert_eq!(said.contains("on Windows yet"), cfg!(windows), "{said}");
        }
        assert!(offered(&Rule::Run(path()), true).is_ok());
        assert!(offered(&Rule::Listen("127.0.0.1:80".into()), true).is_ok());
    }

    /// `devtmpfs` says that it is `tmpfs`, and a mount of it that is above the
    /// directory is not one in it: the device of both tells.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_directory_inside_a_mount_of_the_devices_is_no_rule() {
        let table = b"\
            31 22 0:28 / /srv/jail/dev rw - devtmpfs udev rw\n\
            32 31 0:29 / /srv/jail/dev/shm rw - tmpfs shm rw\n\
            33 22 253:259 / /srv/disk rw - ext4 /dev/vdb rw\n";
        let on = |major, minor| {
            let dir = Path::new("/srv/jail/dev/net");
            kernel_files_in(table, dir, libc::makedev(major, minor))
        };
        assert_eq!(on(0, 28), Some(("devtmpfs", None)));
        for (major, minor) in [(0, 2), (0, 29), (28, 0), (253, 259)] {
            assert_eq!(on(major, minor), None, "{major}:{minor}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_mount_table_is_read_as_the_kernel_writes_it() {
        let table = b"\
            22 1 254:0 / / rw,relatime shared:1 - ext4 /dev/vda rw\n\
            23 22 0:21 / /proc rw,nosuid - proc proc rw\n\
            24 22 0:22 / /sys rw shared:2 master:3 - sysfs sysfs rw\n\
            25 22 0:23 / /srv/a\\040b\\134c/proc rw - proc none rw\n\
            26 22 0:24 /1/net /srv/jail/net rw - proc none rw\n\
            27 22 0:25 / /srv/proc rw - tmpfs proc rw\n\
            28 22 0:26 / /srv/docs rw - fuse.proc - rw\n\
            29 24 0:27 / /sys/fs/cgroup rw - cgroup2 cgroup2 rw\n\
            30 22 0:27 /a /srv/box/cgroup rw - cgroup2 cgroup2 rw\n\
            31 22 0:28 / /srv/box2/dev rw - devtmpfs udev rw\n";
        let found = |dir: &str| {
            let found = kernel_files_in(table, Path::new(dir), libc::makedev(254, 0));
            found.map(|(kind, at)| format!("{kind} {}", at.unwrap().display()))
        };
        for (dir, want) in [
            ("/", Some("proc /proc")),
            ("/proc", Some("proc /proc")),
            ("/sys", Some("sysfs /sys")),
            ("/srv", Some("proc /srv/a b\\c/proc")),
            ("/srv/a b\\c", Some("proc /srv/a b\\c/proc")),
            ("/srv/jail", Some("proc /srv/jail/net")),
            ("/srv/box", Some("cgroup2 /srv/box/cgroup")),
            ("/srv/box2", Some("devtmpfs /srv/box2/dev")),
            ("/srv/a", None),
            ("/srv/proc", None),
            ("/srv/docs", None),
            ("/pro", None),
            ("/etc", None),
        ] {
            assert_eq!(found(dir).as_deref(), want, "{dir}");
        }
        for table in [&b""[..], b"1 2 3\n\n- - -"] {
            assert_eq!(kernel_files_in(table, Path::new("/srv"), 0), None);
        }
    }
}
